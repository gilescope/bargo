//! Sealing a build script: it may read only what it has been allowed.
//!
//! A build script does not declare what it reads, so nothing else can say
//! when its result is stale. Run sealed, a read or an existence check
//! outside the allowed set fails, and the kernel logs the path. bargo records
//! that path in `Bargo.lock` and runs the script again with it allowed and
//! with what is at the path in the script's cache key.
//!
//! macOS only, through `sandbox-exec`.
//!
//! The log is not a dependable witness: the kernel limits how many denials
//! it reports, across the whole machine, and drops the rest. A dropped denial
//! is not learned, and the script carries on as if the path could not be
//! read. So learning is a convenience; what holds is the denial itself.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::Context as _;

use crate::util::errors::CargoResult;

/// Starts each line the wrapper prints for a denied path:
/// `bargo-denied<TAB>unit<TAB>path`.
pub(super) const DENIED: &str = "bargo-denied";

pub(super) const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// The operating system and the developer tools. These are not hashed: like
/// the toolchain, they are taken to be the same for everyone on the machine.
const SYSTEM: &[&str] = &[
    "/System",
    "/usr",
    "/bin",
    "/sbin",
    "/dev",
    "/private/var",
    "/private/etc",
    "/Library",
    "/Applications",
];

/// A `sandbox-exec` profile that denies every read except the system,
/// everything under `subpaths`, and exactly the paths in `literals`. The
/// directories in `searched` can be looked at, but not into.
///
/// `tag` is added to the log entry of each denial, so [`denials`] can tell
/// this script's from any other's.
pub(super) fn profile(
    tag: &str,
    subpaths: &[String],
    literals: &[String],
    searched: &[String],
) -> String {
    let mut profile = format!(
        "(version 1)\n\
         (allow default)\n\
         (deny file-read* (subpath \"/\") (with message \"{tag}\"))\n\
         (allow file-read* (literal \"/\"))\n"
    );
    // Later rules win.
    for path in SYSTEM {
        profile += &format!("(allow file-read* (subpath \"{path}\"))\n");
    }
    // Not part of the system: whatever was installed there is somebody's choice.
    profile += &format!("(deny file-read* (subpath \"/usr/local\") (with message \"{tag}\"))\n");
    let mut ancestors = BTreeSet::new();
    for path in subpaths.iter().chain(literals) {
        ancestors.extend(Path::new(path).ancestors().skip(1).filter_map(Path::to_str));
    }
    // Resolving a path looks at each directory above it.
    let searched = searched.iter().map(String::as_str);
    for path in ["/tmp", "/var", "/etc"]
        .into_iter()
        .chain(ancestors)
        .chain(searched)
    {
        profile += &format!("(allow file-read-metadata (literal \"{}\"))\n", quote(path));
    }
    for path in subpaths {
        profile += &format!("(allow file-read* (subpath \"{}\"))\n", quote(path));
    }
    for path in literals {
        profile += &format!("(allow file-read* (literal \"{}\"))\n", quote(path));
    }
    profile
}

/// Every path the system looks at to resolve `path`: each directory on the
/// way, each symbolic link, and each link's target in turn.
///
/// A sandbox rule names one path, and a link is a different path from what
/// it points to, so allowing only `path` would deny the way there.
pub(super) fn resolution(path: &Path) -> Resolution {
    let mut seen = Resolution::default();
    let parts = |path: &Path| {
        let parts = path.components().rev();
        parts
            .map(|c| PathBuf::from(c.as_os_str()))
            .collect::<Vec<_>>()
    };
    // What is left to walk, last part first.
    let mut todo = parts(path);
    let mut at = PathBuf::new();
    // Bounded, so that a loop of links ends.
    for _ in 0..4096 {
        let Some(part) = todo.pop() else { break };
        if part == Path::new("..") {
            at.pop();
            continue;
        }
        if part != Path::new(".") {
            // Pushing the root starts again from it.
            at.push(part);
        }
        let Some(here) = at.to_str().map(str::to_owned) else {
            return seen;
        };
        match std::fs::read_link(&at) {
            Ok(target) => {
                seen.links.insert(here);
                // The target is resolved from the directory the link is in.
                at.pop();
                todo.extend(parts(&target));
            }
            Err(_) => {
                seen.passed.insert(here);
            }
        }
    }
    seen.end = at.to_str().map(str::to_owned);
    seen
}

/// What [`resolution`] found.
#[derive(Default)]
pub(super) struct Resolution {
    /// Directories, and at the end the file, that are not links.
    pub(super) passed: BTreeSet<String>,
    /// Symbolic links that were followed.
    pub(super) links: BTreeSet<String>,
    /// Where it all leads, if that could be worked out.
    pub(super) end: Option<String>,
}

/// Name of the copy of the script that is run, in its output directory.
const SIGNED: &str = "bargo-sealed-script";

/// A copy of `program`, in `out`, whose denials the kernel will log.
///
/// It logs nothing for a binary that carries only the signature the linker
/// gave it, which is what rustc produces. Signing it again is enough.
pub(super) fn logged(program: &Path, out: &Path) -> CargoResult<std::path::PathBuf> {
    let signed = out.canonicalize()?.join(SIGNED);
    std::fs::copy(program, &signed)
        .with_context(|| format!("failed to copy `{}`", program.display()))?;
    let status = Command::new("/usr/bin/codesign")
        .args(["--sign", "-", "--force"])
        .arg(&signed)
        .output()
        .context("failed to run `/usr/bin/codesign`")?;
    anyhow::ensure!(
        status.status.success(),
        "`codesign` failed on `{}`: {}",
        signed.display(),
        String::from_utf8_lossy(&status.stderr)
    );
    Ok(signed)
}

/// Removes what [`logged`] made, so that it is not kept with the output.
pub(super) fn forget(out: &Path) {
    let _ = std::fs::remove_file(out.join(SIGNED));
}

fn quote(path: &str) -> String {
    path.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The paths the script tagged `tag` was denied in the last `window`.
pub(super) fn denials(tag: &str, window: Duration) -> CargoResult<BTreeSet<String>> {
    let output = Command::new("/usr/bin/log")
        .args(["show", "--style", "ndjson", "--last"])
        .arg(format!("{}s", window.as_secs() + 3))
        .arg("--predicate")
        .arg(format!("eventMessage CONTAINS \"{tag}\""))
        .output()
        .context("failed to run `/usr/bin/log` to read what the sealed build script was denied")?;
    let mut denied = BTreeSet::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let message = entry["eventMessage"].as_str().unwrap_or_default();
        // `Sandbox: cat(733) deny(1) file-read-data /some/path`, then the tag.
        let report = message.lines().next().unwrap_or_default();
        let path = report
            .split_once(" deny(")
            .and_then(|(_, rest)| rest.split_once(") "))
            .and_then(|(_, rest)| rest.split_once(' '));
        if let Some((_operation, path)) = path {
            denied.insert(path.to_owned());
        }
    }
    Ok(denied)
}
