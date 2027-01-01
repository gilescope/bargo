//! The contents of a package's directory as one digest, in the cache key of
//! its units. buck2 does not track the files: its project, in the target
//! directory, holds none of the workspace's.
//!
//! Each file counts by its git blob id, `sha1("blob <len>\0" + contents)`, so
//! that in a git checkout the ids git already has can stand in for reading
//! the files: `git ls-files` gives the index's, and `git status` names what
//! differs from the index, is untracked or is ignored. Only those are read.
//! Ignored files count: `.gitignore` describes what to commit, not what
//! `include_str!` may read. Outside git, every file is read; the digest is
//! the same either way.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::thread::JoinHandle;

use anyhow::Context as _;
use cargo_util::Sha256;
use sha1::Digest as _;
use sha1::Sha1;

use super::seal::SYSTEM;
use crate::util::errors::CargoResult;

/// What a build, or an older bargo's, leaves in a package's directory, which
/// is not its source:
/// besides these, any directory holding a `CACHEDIR.TAG` (a target directory).
const SKIPPED: &[&str] = &[
    ".git",
    ".bargo",
    "buck-out",
    ".buckconfig",
    ".bargo.buck",
    "Bargo.lock",
];

/// A file's git mode and blob id.
type Entry = (String, String);

/// Directories already listed, so that a workspace's packages, each a
/// directory in it, cost one listing between them.
#[derive(Default)]
pub(crate) struct Trees {
    listed: BTreeMap<PathBuf, BTreeMap<String, Entry>>,
    /// Digests already made, by directory: a package's units share one.
    digests: BTreeMap<PathBuf, String>,
    /// A listing still being made, on a thread of its own.
    listing: Option<(PathBuf, JoinHandle<CargoResult<BTreeMap<String, Entry>>>)>,
    /// Directories excluded from every listing, skipped by absolute path
    /// regardless of whether they hold a CACHEDIR.TAG. Typically the
    /// workspace's target directory, which may hold lock files opened
    /// exclusively by the main thread (a Windows mandatory-lock error).
    ///
    /// Guard in every use: `ex.starts_with(listing_root)` before
    /// `path.starts_with(ex)`, so a listing rooted inside an excluded directory
    /// (e.g. a generated package at `target/gen`) keeps its own files.
    excluded: Vec<PathBuf>,
}

impl Trees {
    /// Starts listing `dir` now, on a thread of its own, as `git status`
    /// walks every directory of a checkout: while cargo resolves, not after.
    /// `excluded` names directories to skip by absolute path in addition to
    /// those identified by CACHEDIR.TAG (e.g. the workspace target directory).
    pub(crate) fn listing(dir: &Path, excluded: Vec<PathBuf>) -> Trees {
        let at = dir.to_owned();
        let excl = excluded.clone();
        let listing = std::thread::spawn(move || list(&at, &excl));
        Trees {
            listing: Some((dir.to_owned(), listing)),
            excluded,
            ..Trees::default()
        }
    }

    /// Reads `path` again, in whichever listing holds it: it may have
    /// changed since, or be new, or gone.
    pub(crate) fn reread(&mut self, path: &Path) -> CargoResult<()> {
        self.finish_listing()?;
        // Use the innermost (longest-prefix) listing so a package-inside-target
        // listing is preferred over the workspace listing.
        let top = self
            .listed
            .iter()
            .filter(|(top, _)| path.starts_with(top.as_path()))
            .max_by_key(|(top, _)| top.as_os_str().len())
            .map(|(top, _)| top.clone());
        let Some(top) = top else {
            return Ok(());
        };
        let rel = path.strip_prefix(&top).expect("`top` holds `path`");
        let rel = rel.to_string_lossy().replace('\\', "/");
        let files = self.listed.get_mut(&top).expect("key just found");
        files.remove(&rel);
        self.digests.clear();
        let path_excluded = self
            .excluded
            .iter()
            .any(|ex| ex.starts_with(&top) && path.starts_with(ex));
        if std::fs::symlink_metadata(path).is_ok() && !skipped(&top, &rel) && !path_excluded {
            files.extend(read(path)?.map(|read| (rel, read)));
        }
        Ok(())
    }

    /// Waits for the listing started early, if one was.
    fn finish_listing(&mut self) -> CargoResult<()> {
        if let Some((at, listing)) = self.listing.take() {
            let files = listing
                .join()
                .unwrap_or_else(|p| std::panic::resume_unwind(p))?;
            self.listed.insert(at, files);
        }
        Ok(())
    }

    /// The digest of everything under `dir`: see the module docs.
    pub(super) fn identity(&mut self, dir: &Path) -> CargoResult<String> {
        self.finish_listing()?;
        if let Some(digest) = self.digests.get(dir) {
            return Ok(digest.clone());
        }
        // Find the innermost listing whose root covers `dir`, then check
        // whether the path from that root to `dir` was skipped (by exclusion,
        // by CACHEDIR.TAG, or by name). If so, give `dir` its own listing so
        // the digest is never the empty-files hash.
        let found = self
            .listed
            .iter()
            .filter(|(top, _)| dir.starts_with(top.as_path()))
            .max_by_key(|(top, _)| top.as_os_str().len())
            .map(|(top, _)| {
                let rel = dir.strip_prefix(top).expect("`top` holds `dir`");
                (top.clone(), rel.to_string_lossy().replace('\\', "/"))
            });
        let needs_own = match &found {
            None => true,
            Some((top, rel)) => {
                let under_excl = self.excluded.iter().any(|ex| dir.starts_with(ex));
                !rel.is_empty() && (under_excl || skipped(top, rel))
            }
        };
        let top = if needs_own {
            if !self.listed.contains_key(dir) {
                let local_excl: Vec<PathBuf> = self
                    .excluded
                    .iter()
                    .filter(|ex| ex.starts_with(dir) && *ex != dir)
                    .cloned()
                    .collect();
                self.listed.insert(dir.to_owned(), list(dir, &local_excl)?);
            }
            dir.to_owned()
        } else {
            found.map(|(top, _)| top).expect("`found` is `Some`")
        };
        let rel = dir.strip_prefix(&top).expect("`top` holds `dir`");
        let prefix = match rel.to_string_lossy().replace('\\', "/") {
            rel if rel.is_empty() => rel,
            rel => rel + "/",
        };
        let files = self.listed[&top].range(prefix.clone()..);
        let files = files.take_while(|(path, _)| path.starts_with(&prefix));
        let mut hash = Sha256::new();
        for (path, (mode, id)) in files {
            hash.update(path[prefix.len()..].as_bytes()).update(b"\0");
            hash.update(mode.as_bytes()).update(b"\0");
            hash.update(id.as_bytes()).update(b"\0");
        }
        let digest = format!("tree-{}", hash.finish_hex());
        self.digests.insert(dir.to_owned(), digest.clone());
        Ok(digest)
    }

    /// The digest of one file from the listing.  Changes only when `file`
    /// changes; edits to other files in the same package are invisible.
    /// Used for the build-script compilation action key: compiling build.rs
    /// depends on build.rs alone, not on the rest of the package.
    pub(super) fn file_identity(&mut self, file: &Path) -> CargoResult<String> {
        self.finish_listing()?;
        // Reuse the innermost listing that already covers `file`; load one
        // from the file's parent when none does.
        let top = self
            .listed
            .iter()
            .filter(|(top, _)| file.starts_with(top.as_path()))
            .max_by_key(|(top, _)| top.as_os_str().len())
            .map(|(top, _)| top.clone());
        let top = match top {
            Some(top) => top,
            None => {
                let dir = file
                    .parent()
                    .filter(|d| !d.as_os_str().is_empty())
                    .unwrap_or(file);
                if !self.listed.contains_key(dir) {
                    let local_excl: Vec<PathBuf> = self
                        .excluded
                        .iter()
                        .filter(|ex| ex.starts_with(dir) && *ex != dir)
                        .cloned()
                        .collect();
                    self.listed.insert(dir.to_owned(), list(dir, &local_excl)?);
                }
                dir.to_owned()
            }
        };
        let rel = file.strip_prefix(&top).expect("`top` holds `file`");
        let rel = rel.to_string_lossy().replace('\\', "/");
        let mut hash = Sha256::new();
        if let Some((mode, id)) = self.listed[&top].get(&*rel) {
            hash.update(mode.as_bytes()).update(b"\0");
            hash.update(id.as_bytes()).update(b"\0");
        }
        // An absent file hashes as empty, so deletion triggers a cache miss.
        Ok(format!("file-{}", hash.finish_hex()))
    }
}

/// Every file under `dir`, by git where it can.
fn list(dir: &Path, excluded: &[PathBuf]) -> CargoResult<BTreeMap<String, Entry>> {
    let files = match from_git(dir, excluded)? {
        Some(files) => files,
        None => walk(dir, "", excluded)?,
    };
    // A package always holds at least a Cargo.toml; an empty listing is a bug.
    debug_assert!(
        !files.is_empty() || !dir.join("Cargo.toml").exists(),
        "package at {} listed as empty",
        dir.display()
    );
    Ok(files)
}

/// Whether `path`, relative to the package, is the build's rather than source.
fn skipped(dir: &Path, path: &str) -> bool {
    let mut at = dir.to_path_buf();
    for part in path.split('/') {
        if SKIPPED.contains(&part) {
            return true;
        }
        at.push(part);
        if at.join("CACHEDIR.TAG").is_file() {
            return true;
        }
    }
    false
}

/// Every file under `dir.join(under)`, read: keys are relative to `dir`.
/// `excluded` lists directories to skip by absolute path, in addition to
/// those identified by CACHEDIR.TAG.
fn walk(dir: &Path, under: &str, excluded: &[PathBuf]) -> CargoResult<BTreeMap<String, Entry>> {
    let start = dir.join(under);
    let mut files = BTreeMap::new();
    let entries = walkdir::WalkDir::new(&start)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            // The package itself is listed, whatever its name or tag.
            let package = e.path() == dir;
            let name_skipped = !package && SKIPPED.iter().any(|name| e.file_name() == *name);
            let cachedir_tag =
                !package && e.file_type().is_dir() && e.path().join("CACHEDIR.TAG").exists();
            // A package at `/`, as a container's `WORKDIR` can leave it.
            let system = SYSTEM.iter().any(|dir| e.path() == Path::new(dir));
            // Skip directories named explicitly (e.g. the workspace's target/),
            // regardless of CACHEDIR.TAG. `starts_with` covers both the exact
            // match and walks started inside an excluded dir (e.g., from_git
            // naming an untracked subdir of target/ as the walk root).
            let path_excluded =
                e.file_type().is_dir() && excluded.iter().any(|ex| e.path().starts_with(ex));
            !name_skipped && !cachedir_tag && !system && !path_excluded
        });
    for entry in entries {
        // Gone since it was named, as a directory made under one name and
        // renamed: it holds nothing now.
        let gone = |e: &walkdir::Error| {
            e.io_error()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        };
        let entry = match entry {
            Err(e) if gone(&e) => continue,
            entry => entry.with_context(|| format!("failed to read `{}`", start.display()))?,
        };
        if entry.file_type().is_dir() {
            continue;
        }
        let rel = entry.path().strip_prefix(dir).expect("walked under `dir`");
        let rel = rel.to_string_lossy().replace('\\', "/");
        if let Some(read) = read(entry.path())? {
            files.insert(rel, read);
        }
    }
    Ok(files)
}

/// A file's or symbolic link's git mode and blob id, from what is on disk.
/// `None` for anything else: a named pipe, which reading would block on
/// until it is written, a socket or a device is no source.
fn read(path: &Path) -> CargoResult<Option<Entry>> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("failed to read `{}`", path.display()))?;
    if metadata.file_type().is_symlink() {
        let to = std::fs::read_link(path)?;
        let to = to.to_string_lossy().replace('\\', "/");
        return Ok(Some((
            "120000".to_owned(),
            blob_id(&mut to.as_bytes(), to.len())?,
        )));
    }
    if !metadata.is_file() {
        return Ok(None);
    }
    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to read `{}`", path.display()))?;
    let len = usize::try_from(metadata.len()).context("file too large")?;
    let id = blob_id(&mut std::io::BufReader::new(file), len)
        .with_context(|| format!("failed to read `{}`", path.display()))?;
    Ok(Some((mode(&metadata).to_owned(), id)))
}

#[cfg(unix)]
fn mode(metadata: &std::fs::Metadata) -> &'static str {
    use std::os::unix::fs::PermissionsExt as _;
    if metadata.permissions().mode() & 0o111 != 0 {
        "100755"
    } else {
        "100644"
    }
}

#[cfg(not(unix))]
fn mode(_: &std::fs::Metadata) -> &'static str {
    "100644"
}

/// git's id for a blob of `len` bytes read from `data`.
fn blob_id(data: &mut impl std::io::Read, len: usize) -> std::io::Result<String> {
    let mut sha = Sha1::new();
    sha.update(format!("blob {len}\0").as_bytes());
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = data.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    Ok(hex(&sha.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Runs git in `dir`, or `None` if it fails: not a repository, or no git.
fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

/// The files under `dir` with git's ids where git vouches for them, or
/// `None` where git cannot help: not a repository, or not SHA-1 ids.
fn from_git(dir: &Path, excluded: &[PathBuf]) -> CargoResult<Option<BTreeMap<String, Entry>>> {
    let Some(about) = git(dir, &["rev-parse", "--show-prefix", "--show-object-format"]) else {
        return Ok(None);
    };
    let about = String::from_utf8_lossy(&about);
    let mut lines = about.lines();
    let prefix = lines.next().unwrap_or_default().to_owned();
    if lines.next() != Some("sha1") {
        return Ok(None);
    }
    let Some(listed) = git(dir, &["ls-files", "--stage", "-z"]) else {
        return Ok(None);
    };
    let Some(status) = git(
        dir,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=normal",
            // Not `traditional`, which looks through every ignored directory
            // (all of `target/`) to see whether it is ignored as a whole:
            // 18 s against 0.09 s in a workspace of 3,000 files.
            "--ignored=matching",
            "--",
            ".",
        ],
    ) else {
        return Ok(None);
    };
    let mut files = parse_ls_files(&listed);
    for changed in parse_status(&status, &prefix) {
        match changed.strip_suffix('/') {
            // Untracked or ignored as a whole; empty for the package itself.
            Some(under) => {
                if under.is_empty() || !skipped(dir, under) {
                    files.extend(walk(dir, under, excluded)?);
                }
            }
            None => {
                files.remove(&changed);
                let path = dir.join(&changed);
                let path_excluded = excluded
                    .iter()
                    .any(|ex| ex.starts_with(dir) && path.starts_with(ex));
                if std::fs::symlink_metadata(&path).is_ok()
                    && !skipped(dir, &changed)
                    && !path_excluded
                {
                    files.extend(read(&path)?.map(|read| (changed, read)));
                }
            }
        }
    }
    // Tracked files under what a build leaves behind are not source either.
    files.retain(|path, _| {
        !skipped(dir, path)
            && !excluded
                .iter()
                .any(|ex| ex.starts_with(dir) && dir.join(path).starts_with(ex))
    });
    Ok(Some(files))
}

/// `git ls-files --stage -z`: each stage-0 entry's path, mode and id. Gitlinks
/// (submodules) have no file to stand for and are left out.
fn parse_ls_files(listed: &[u8]) -> BTreeMap<String, Entry> {
    let mut files = BTreeMap::new();
    for record in listed.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let record = String::from_utf8_lossy(record);
        let Some((meta, path)) = record.split_once('\t') else {
            continue;
        };
        let mut meta = meta.split(' ');
        let (Some(mode), Some(id), Some("0")) = (meta.next(), meta.next(), meta.next()) else {
            continue;
        };
        if mode != "160000" {
            files.insert(path.to_owned(), (mode.to_owned(), id.to_owned()));
        }
    }
    files
}

/// `git status --porcelain=v2 -z`: the paths, relative to the directory
/// git ran in, whose contents the index's ids do not give. A directory
/// untracked or ignored as a whole ends in `/`; `/` alone is the directory
/// git ran in, when one holding it is.
fn parse_status(status: &[u8], prefix: &str) -> Vec<String> {
    let mut changed = Vec::new();
    let mut records = status.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        let record = String::from_utf8_lossy(record);
        let path = match record.as_bytes().first() {
            Some(b'?' | b'!') => record.get(2..),
            Some(b'1') => {
                // `1 XY ...`: Y is the work tree against the index.
                let worktree_differs = record.as_bytes().get(3) != Some(&b'.');
                worktree_differs
                    .then(|| record.splitn(9, ' ').nth(8))
                    .flatten()
            }
            Some(b'2') => {
                // A rename: the original path follows as its own record.
                records.next();
                let worktree_differs = record.as_bytes().get(3) != Some(&b'.');
                worktree_differs
                    .then(|| record.splitn(10, ' ').nth(9))
                    .flatten()
            }
            Some(b'u') => record.splitn(11, ' ').nth(10),
            _ => None,
        };
        // Paths are relative to the repository's top.
        let Some(path) = path else {
            continue;
        };
        if let Some(rel) = path.strip_prefix(prefix) {
            // `path == prefix` means the directory itself is the entry (e.g. the
            // whole package dir is untracked). Keep the `/` to trigger the walk.
            let rel = if rel.is_empty() && path.ends_with('/') {
                "/"
            } else {
                rel
            };
            changed.push(rel.to_owned());
        } else if path.ends_with('/') && prefix.starts_with(path) {
            // Untracked or ignored, and the package is inside: all of it.
            changed.push("/".to_owned());
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::Trees;
    use super::blob_id;
    use super::from_git;
    use super::parse_ls_files;
    use super::parse_status;
    use super::walk;

    #[test]
    fn blob_ids_are_git_s() {
        // `printf 'a\n' | git hash-object --stdin`
        let id = blob_id(&mut &b"a\n"[..], 2).unwrap();
        assert_eq!(id, "78981922613b2afb6025042ff6bd878ac1994e85");
    }

    #[test]
    fn ls_files_keeps_stage_zero_files() {
        let listed = b"100644 78981922613b2afb6025042ff6bd878ac1994e85 0\ta.rs\0\
            160000 1111111111111111111111111111111111111111 0\tsub\0\
            100644 2222222222222222222222222222222222222222 1\tconflict.rs\0";
        let files = parse_ls_files(listed);
        assert_eq!(files.len(), 1);
        assert_eq!(files["a.rs"].1, "78981922613b2afb6025042ff6bd878ac1994e85");
    }

    #[test]
    fn status_names_what_the_index_does_not_give() {
        let z = "0000000000000000000000000000000000000000";
        let status = format!(
            "1 A. N... 000000 100644 100644 {z} {z} lib/staged.rs\0\
             1 .M N... 100644 100644 100644 {z} {z} lib/edited.rs\0\
             2 R. N... 100644 100644 100644 {z} {z} R100 lib/moved.rs\0lib/old.rs\0\
             ? lib/new/\0\
             ! lib/x.log\0\
             ? elsewhere.rs\0"
        );
        let changed = parse_status(status.as_bytes(), "lib/");
        assert_eq!(changed, ["edited.rs", "new/", "x.log"]);
    }

    #[test]
    fn status_of_a_directory_holding_the_package_takes_all_of_it() {
        // The package is inside an ignored directory of an enclosing repository.
        let changed = parse_status(b"! target/\0", "target/tmp/lib/");
        assert_eq!(changed, ["/"]);
    }

    #[test]
    fn status_of_the_package_directory_itself_takes_all_of_it() {
        // `git status` from inside an untracked dir reports the dir itself.
        let changed = parse_status(b"? target/gen/dep/\0", "target/gen/dep/");
        assert_eq!(changed, ["/"]);
    }

    #[test]
    fn a_directory_inside_a_listed_one_has_its_own_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::create_dir_all(top.join("sub/src")).unwrap();
        std::fs::write(top.join("a.rs"), "a").unwrap();
        std::fs::write(top.join("sub/src/lib.rs"), "lib").unwrap();
        std::fs::write(top.join("subway.rs"), "not in sub").unwrap();
        let mut both = Trees::default();
        let whole = both.identity(top).unwrap();
        let inside = both.identity(&top.join("sub")).unwrap();
        let alone = Trees::default().identity(&top.join("sub")).unwrap();
        assert_eq!(inside, alone);
        assert_ne!(inside, whole);
    }

    /// A listing started early, on a thread of its own, digests as one
    /// made when asked for: of the directory, and of one inside it.
    #[test]
    fn a_listing_started_early_digests_the_same() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::create_dir_all(top.join("sub/src")).unwrap();
        std::fs::write(top.join("a.rs"), "a").unwrap();
        std::fs::write(top.join("sub/src/lib.rs"), "lib").unwrap();
        let mut early = Trees::listing(top, vec![]);
        let mut late = Trees::default();
        assert_eq!(early.identity(top).unwrap(), late.identity(top).unwrap());
        let sub = top.join("sub");
        assert_eq!(early.identity(&sub).unwrap(), late.identity(&sub).unwrap());
    }

    /// One listing at the workspace root serves per-package digests: the digest
    /// of a member package is the same whether computed from the shared workspace
    /// listing or from a fresh listing of that member alone, and also matches
    /// a fresh listing of the same files copied to another directory (verifying
    /// content-based, not path-based, hashing).
    #[test]
    fn shared_listing_digest_matches_copy_in_fresh_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("util/src")).unwrap();
        std::fs::create_dir_all(ws.join("app/src")).unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(ws.join("util/Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(ws.join("util/src/lib.rs"), "pub fn a() {}").unwrap();
        std::fs::write(ws.join("app/Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(ws.join("app/src/main.rs"), "fn main() {}").unwrap();

        // Digest from a shared (workspace-root) listing.
        let mut shared = Trees::default();
        let util_from_shared = shared.identity(&ws.join("util")).unwrap();
        let app_from_shared = shared.identity(&ws.join("app")).unwrap();

        // Same digest from a fresh independent listing of each member.
        let mut alone = Trees::default();
        let util_alone = alone.identity(&ws.join("util")).unwrap();
        let app_alone = alone.identity(&ws.join("app")).unwrap();
        assert_eq!(
            util_from_shared, util_alone,
            "shared listing must match fresh"
        );
        assert_eq!(
            app_from_shared, app_alone,
            "shared listing must match fresh"
        );

        // Copy util/ to a completely different path and verify the hash matches:
        // tree digests are content-based, not path-based.
        let copy = tempfile::tempdir().unwrap();
        let util_copy = copy.path().join("util_copy");
        std::fs::create_dir_all(util_copy.join("src")).unwrap();
        std::fs::write(util_copy.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(util_copy.join("src/lib.rs"), "pub fn a() {}").unwrap();
        let copy_digest = Trees::default().identity(&util_copy).unwrap();
        assert_eq!(
            util_alone, copy_digest,
            "digest must not depend on absolute path"
        );

        // Editing util/src/lib.rs changes util's digest but not app's.
        std::fs::write(ws.join("util/src/lib.rs"), "pub fn b() {}").unwrap();
        let mut updated = Trees::default();
        let util2 = updated.identity(&ws.join("util")).unwrap();
        let app2 = updated.identity(&ws.join("app")).unwrap();
        assert_ne!(util_from_shared, util2, "util digest must change on edit");
        assert_eq!(
            app_from_shared, app2,
            "app digest must not change on util edit"
        );
    }

    /// A file written while the listing is made, as cargo writes its
    /// lockfile while it resolves, counts once read again.
    #[test]
    fn a_file_read_again_counts_as_it_now_is() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        std::fs::write(top.join("a.rs"), "a").unwrap();
        let mut early = Trees::listing(top, vec![]);
        let lock = top.join("Cargo.lock");
        std::fs::write(&lock, "written while listing").unwrap();
        early.reread(&lock).unwrap();
        assert_eq!(
            early.identity(top).unwrap(),
            Trees::default().identity(top).unwrap()
        );
        std::fs::remove_file(&lock).unwrap();
        early.reread(&lock).unwrap();
        assert_eq!(
            early.identity(top).unwrap(),
            Trees::default().identity(top).unwrap()
        );
    }

    /// A directory gone by the time it is walked, as cargo's target
    /// directory made under another name and renamed, holds nothing.
    #[test]
    fn a_directory_gone_before_its_walk_holds_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(walk(tmp.path(), "gone", &[]).unwrap().is_empty());
    }

    /// The walker skips the workspace's target/ by its absolute path, even
    /// when target/ holds no CACHEDIR.TAG. Without path exclusion a target/
    /// created by `mkdir` before the first build, or by another tool, is
    /// walked: build outputs would appear in the hash and cause spurious
    /// rebuilds, and on Windows the walker would reach lock files held
    /// exclusively by the main thread (OS error 33).
    #[test]
    fn walk_skips_target_by_path_no_cachedir_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join("target/debug")).unwrap();
        std::fs::write(dir.join("target/debug/artifact.o"), b"output").unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), b"pub fn a() {}").unwrap();
        // Without exclusion the walker enters target/ (no CACHEDIR.TAG).
        let no_excl = walk(dir, "", &[]).unwrap();
        assert!(
            no_excl.keys().any(|p| p.starts_with("target")),
            "baseline: target/ walked when not excluded: {no_excl:?}"
        );
        // With the target dir excluded by path, it is skipped regardless.
        let excl = walk(dir, "", &[dir.join("target")]).unwrap();
        assert!(
            !excl.keys().any(|p| p.starts_with("target")),
            "target/ must be skipped by path: {excl:?}"
        );
        assert!(excl.contains_key("src/lib.rs"), "src must still be listed");
    }

    /// from_git skips the workspace's target/ by its absolute path, even
    /// when target/ is untracked/ignored with no CACHEDIR.TAG.
    #[test]
    fn git_skips_target_by_path_no_cachedir_tag() {
        if Command::new("git").arg("--version").output().is_err() {
            eprintln!("skipping: no `git` on PATH");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("pkg");
        let write = |path: &str, text: &str| {
            let p = dir.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        write("src/lib.rs", "pub fn a() {}\n");
        // target/ exists with no CACHEDIR.TAG and is not in .gitignore
        write("target/debug/artifact.o", "output\n");
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&dir)
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?}"
            );
        };
        git(&["init", "-q"]);
        git(&["add", "src/lib.rs"]);
        // Without exclusion the untracked target/ is walked.
        let no_excl = from_git(&dir, &[]).unwrap().expect("git repo");
        assert!(
            no_excl.keys().any(|p| p.starts_with("target")),
            "baseline: target/ walked when not excluded: {no_excl:?}"
        );
        // With the target dir excluded by path, it is skipped.
        let excl = from_git(&dir, &[dir.join("target")])
            .unwrap()
            .expect("git repo");
        assert!(
            !excl.keys().any(|p| p.starts_with("target")),
            "target/ must be skipped by path: {excl:?}"
        );
        assert!(excl.contains_key("src/lib.rs"), "src must still be listed");
    }

    /// A package at `/`, as a container's `WORKDIR` leaves it, holds the
    /// system's directories, which are not its source: `/proc` cannot even
    /// be read in some containers.
    #[cfg(unix)]
    #[test]
    fn a_package_at_the_root_is_not_the_system() {
        assert!(walk(Path::new("/"), "dev", &[]).unwrap().is_empty());
    }

    /// Only the system's own: a package's `dev` is source like any other.
    #[test]
    fn a_package_s_own_dev_is_source() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("dev")).unwrap();
        std::fs::write(tmp.path().join("dev/a.rs"), "a").unwrap();
        let files = walk(tmp.path(), "", &[]).unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), ["dev/a.rs"]);
    }

    /// A walk starting inside an excluded directory (e.g., from_git named an
    /// untracked subdir of target/) must return nothing, not read locked files.
    #[test]
    fn walk_started_inside_excluded_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let inner = dir.join("target/bargo");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("debug.lock"), b"lock contents").unwrap();
        // Walk starting INSIDE the excluded `target/`: must return nothing.
        let files = walk(&inner, "", &[dir.join("target")]).unwrap();
        assert!(
            files.is_empty(),
            "walk inside excluded dir must return empty: {files:?}"
        );
    }

    /// `from_git` called on a package directory that is INSIDE an excluded
    /// path must not drop all files in the final `retain` step.
    #[test]
    fn from_git_retain_inside_excluded_keeps_files() {
        if Command::new("git").arg("--version").output().is_err() {
            eprintln!("skipping: no `git` on PATH");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("target/gen");
        let write = |path: &str, text: &str| {
            let p = pkg.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        };
        write("src/lib.rs", "pub fn gen() {}\n");
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&pkg)
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "git {args:?}"
            );
        };
        git(&["init", "-q"]);
        git(&["add", "src/lib.rs"]);
        // Listed with `excluded = [<parent>/target]`; pkg's root is INSIDE that.
        let excl = [tmp.path().join("target")];
        let files = from_git(&pkg, &excl).unwrap().expect("git repo");
        assert!(
            files.contains_key("src/lib.rs"),
            "retain must not drop files when dir is inside excluded: {files:?}"
        );
    }

    /// A package inside the workspace's excluded directory (e.g., target/gen)
    /// must get its own listing and not an empty digest.
    #[test]
    fn identity_of_package_inside_excluded_is_not_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let pkg = ws.join("target/gen");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(pkg.join("src/lib.rs"), "pub fn gen() {}\n").unwrap();
        // Workspace listing excludes target/.
        let mut trees = Trees::listing(ws, vec![ws.join("target")]);
        let digest = trees.identity(&pkg).unwrap();
        // Must equal a fresh listing rooted at the package.
        let fresh = Trees::default().identity(&pkg).unwrap();
        assert_eq!(
            digest, fresh,
            "package inside excluded dir must have same digest as direct listing"
        );
    }

    /// After a package-inside-excluded listing is created, `reread` on a file
    /// in that package must update the innermost listing, not the workspace one.
    #[test]
    fn reread_updates_innermost_listing_for_package_inside_excluded() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let pkg = ws.join("target/gen");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(pkg.join("src/lib.rs"), "v1\n").unwrap();
        let mut trees = Trees::listing(ws, vec![ws.join("target")]);
        let before = trees.identity(&pkg).unwrap();
        // Modify the file and reread it.
        std::fs::write(pkg.join("src/lib.rs"), "v2\n").unwrap();
        trees.reread(&pkg.join("src/lib.rs")).unwrap();
        let after = trees.identity(&pkg).unwrap();
        let fresh = Trees::default().identity(&pkg).unwrap();
        assert_ne!(before, after, "identity must change after reread");
        assert_eq!(
            after, fresh,
            "identity after reread must match fresh listing"
        );
    }

    /// A package inside a directory that holds a CACHEDIR.TAG (the usual case:
    /// the workspace's target/ has the tag, and the package is generated inside
    /// it at target/gen/dep) must get its own listing and not an empty digest.
    #[test]
    fn identity_of_package_skipped_by_cachedir_tag_is_not_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let pkg = ws.join("target/gen");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(pkg.join("src/lib.rs"), "pub fn gen() {}\n").unwrap();
        std::fs::write(
            pkg.join("Cargo.toml"),
            "[package]\nname=\"gen\"\nversion=\"0.1.0\"\n",
        )
        .unwrap();
        // CACHEDIR.TAG on target/, not on target/gen itself.
        std::fs::write(
            ws.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        // Workspace listing with target/ NOT path-excluded: relies on tag.
        let mut trees = Trees::listing(ws, vec![]);
        let digest = trees.identity(&pkg).unwrap();
        let fresh = Trees::default().identity(&pkg).unwrap();
        assert_eq!(
            digest, fresh,
            "package skipped by CACHEDIR.TAG must have same digest as direct listing"
        );
        assert_ne!(
            digest,
            format!("tree-{}", cargo_util::Sha256::new().finish_hex()),
            "digest must not be empty"
        );
    }

    /// The walk root itself is never skipped for CACHEDIR.TAG even when it
    /// holds one: `dir` is the package, and listing it was explicitly asked for.
    #[test]
    fn walk_root_with_cachedir_tag_is_not_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("src.rs"), "code").unwrap();
        std::fs::write(
            dir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        let files = walk(dir, "", &[]).unwrap();
        assert!(files.contains_key("src.rs"), "root with tag must be listed");
    }

    /// Nor for its name, which a listing leaves out below its root.
    #[test]
    fn a_package_named_as_what_is_skipped_is_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(super::SKIPPED[0]);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("lib.rs"), "code").unwrap();
        assert!(walk(&dir, "", &[]).unwrap().contains_key("lib.rs"));
    }

    /// A named pipe is no source, and reading one blocks until it is written.
    #[cfg(unix)]
    #[test]
    fn pipes_are_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "a").unwrap();
        let made = Command::new("mkfifo").arg(tmp.path().join("pipe")).status();
        assert!(made.unwrap().success());
        let files = walk(tmp.path(), "", &[]).unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), ["a.rs"]);
    }

    #[test]
    fn git_s_ids_and_reading_agree() {
        if Command::new("git").arg("--version").output().is_err() {
            eprintln!("skipping: no `git` on PATH");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("lib");
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(".gitignore", "/target\n*.log\nign/\n");
        write("src/lib.rs", "pub fn a() {}\n");
        write("src/staged.rs", "staged\n");
        // A build's directory, by its tag, though committed.
        let tag = "Signature: 8a477f597d28d172789f06886806bc55";
        write("src/out/CACHEDIR.TAG", tag);
        write("src/out/tracked.rs", "built\n");
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(ok.status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        write("src/lib.rs", "pub fn edited() {}\n");
        write("new/untracked.rs", "new\n");
        write("x.log", "ignored\n");
        write("ign/inside.rs", "ignored dir\n");
        write(
            "target/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55",
        );
        write("target/debug/out", "build output\n");

        let from_git = from_git(&dir, &[]).unwrap().expect("a git repository");
        let read = walk(&dir, "", &[]).unwrap();
        assert_eq!(from_git, read);
        assert!(read.contains_key("x.log") && read.contains_key("ign/inside.rs"));
        assert!(!read.keys().any(|p| p.starts_with("target")));
        assert!(!read.keys().any(|p| p.starts_with("src/out")));
    }
}
