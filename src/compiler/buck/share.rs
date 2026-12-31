//! Shares the disk of buck2's outputs with a local cache's copy of them.
//!
//! What buck2 fetches from the cache, or uploads to it, is a second copy of
//! the same bytes. Where the cache keeps a blob as a plain file named by its
//! SHA-256 (bazbuck-local: `cas/<hh>/<hex>`, uncompressed), the output is
//! replaced by a clone of that file (APFS) or a hard link to it.
//!
//! Only a file of exactly the output's size is taken: a cache that compresses
//! its blobs, or lays them out otherwise (bazel-remote), is never matched, and
//! sharing does nothing.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;

use cargo_util::Sha256;
use cargo_util::paths;
use serde::Deserialize;
use serde::Serialize;

use crate::CargoResult;

/// Smaller blobs live in the cache's segment files, never as a file of their own.
const MIN_SIZE: u64 = 64 * 1024;
/// What was shared before, so a file is hashed once, not on every build.
const STATE: &str = ".bargo/shared.json";

/// How an output shares the cache's file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    /// A copy-on-write clone: writing to either copy cannot change the other.
    Clone,
    /// A hard link: one file, made read-only, so that nothing writes the
    /// cache's copy through it. Its link count is how many share it.
    Link,
}

/// A file as it was left: unchanged since, it needs no second look.
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]
struct Seen {
    len: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl Seen {
    fn of(meta: &fs::Metadata) -> Seen {
        Seen {
            len: meta.len(),
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }
}

/// Shares every output file under `art` that `cache` holds, skipping output
/// directories in `skip` (units with incremental state whose outputs are not
/// in the shared REAPI cache). Returns the bytes now shared that were not
/// before.
pub(super) fn share(
    project: &Path,
    art: &Path,
    cache: &Path,
    mode: Mode,
    skip: &BTreeSet<PathBuf>,
) -> CargoResult<u64> {
    let state_path = project.join(STATE);
    let mut seen: BTreeMap<PathBuf, Seen> = fs::read(&state_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    seen.retain(|path, _| path.starts_with(art));
    let mut shared = 0;
    // filter_entry prunes a skip directory and its entire subtree in one step,
    // avoiding an O(files × skip_dirs) check per file.
    for entry in walkdir::WalkDir::new(art)
        .into_iter()
        .filter_entry(|e| !e.file_type().is_dir() || !skip.contains(e.path()))
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() < MIN_SIZE || seen.get(path) == Some(&Seen::of(&meta)) {
            continue;
        }
        let hex = Sha256::new().update_path(path)?.finish_hex();
        let blob = cache.join("cas").join(&hex[..2]).join(&hex);
        let same = fs::metadata(&blob).is_ok_and(|b| b.len() == meta.len());
        if same && replace(path, &blob, &meta, mode).is_ok() {
            shared += meta.len();
        }
        // Not in the cache, or not sharable: looked at all the same.
        if let Ok(meta) = fs::metadata(path) {
            seen.insert(path.to_owned(), Seen::of(&meta));
        }
    }
    paths::create_dir_all(state_path.parent().unwrap())?;
    paths::write(&state_path, serde_json::to_vec(&seen)?)?;
    Ok(shared)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_art_cache_project() -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        PathBuf,
        Vec<u8>,
        String,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let art = tmp.path().join("art");
        let cache = tmp.path().join("cache");
        let project = tmp.path().join("project");

        let unit_dir = art.join("some_unit");
        fs::create_dir_all(&unit_dir).unwrap();
        let content = vec![42u8; (MIN_SIZE + 1) as usize];
        fs::write(unit_dir.join("lib.rlib"), &content).unwrap();

        let hex = Sha256::new().update(&content).finish_hex();
        let blob_dir = cache.join("cas").join(&hex[..2]);
        fs::create_dir_all(&blob_dir).unwrap();
        fs::write(blob_dir.join(&hex), &content).unwrap();

        fs::create_dir_all(project.join(".bargo")).unwrap();
        (tmp, art, cache, project, content, hex)
    }

    /// A unit whose output directory is in `skip` (incremental state: unshared
    /// by settle) is not hashed or shared.
    #[test]
    fn skip_dirs_are_not_shared() {
        let (_tmp, art, cache, project, _content, _hex) = setup_art_cache_project();
        let unit_dir = art.join("some_unit");

        let mut skip = BTreeSet::new();
        skip.insert(unit_dir);
        let shared = share(&project, &art, &cache, Mode::Clone, &skip).unwrap();
        assert_eq!(shared, 0, "unshared (incremental) unit must not be shared");
    }

    /// A non-incremental path-package unit (unshared=false in graph) is not
    /// in `skip` and its output IS found in the cache and shared.  This is the
    /// cross-checkout sharing goal: two checkouts of the same workspace share
    /// the same rlib.
    #[test]
    fn non_incremental_local_unit_is_shared() {
        let (_tmp, art, cache, project, _content, _hex) = setup_art_cache_project();

        // skip is empty: the unit's output directory is not in it.
        let shared = share(&project, &art, &cache, Mode::Clone, &BTreeSet::new()).unwrap();
        assert!(
            shared > 0,
            "non-incremental path-package output must be shareable from cache"
        );
    }
}

/// Replaces `path` by `blob`, in one rename, keeping its permissions.
fn replace(path: &Path, blob: &Path, meta: &fs::Metadata, mode: Mode) -> CargoResult<()> {
    let tmp = path.with_extension("bargo-share");
    let _ = fs::remove_file(&tmp);
    let perms = meta.permissions().mode();
    match mode {
        Mode::Clone => {
            // A clone on APFS: `fs::copy` uses `fclonefileat`.
            fs::copy(blob, &tmp)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(perms))?;
        }
        Mode::Link => {
            fs::hard_link(blob, &tmp)?;
            // Shared by every checkout linked to it: no one may write it.
            fs::set_permissions(&tmp, fs::Permissions::from_mode(perms & !0o222))?;
        }
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}
