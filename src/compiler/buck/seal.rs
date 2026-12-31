//! Knowing what a build script depends on.
//!
//! A build script does not declare what it reads, so nothing else can say
//! when its result is stale. bargo watches instead: a script runs with a
//! [witness](WITNESS_LIB) loaded into it that writes down every path it, and
//! what it starts, looks at. A path outside what every script is
//! [given] is [learned](super::learned), and what is at that path - a
//! file's hash, a directory's entry names, or nothing - joins the script's
//! cache key. A path only [checked](CHECKED) (`stat`, `access`) joins it by
//! what kind of thing is there, not what it holds: `cargo metadata` checks
//! every member's targets exist, and an edit to one is no reason to run a
//! script again. A script that branches on a checked file's size or mtime is
//! not seen to. Looking and not finding counts: a result cached without it
//! would still be served after the file had appeared.
//!
//! A script that turns out to have looked at a path not yet recorded is run
//! again, because its command, and so its cache key, now names that path.
//!
//! Watching is not stopping. `strict` mode instead denies a script
//! everything it was not given, with `sandbox-exec`, and records nothing.
//!
//! macOS and glibc Linux. On macOS with SIP on the witness does not see
//! inside Apple's own binaries, such as `/bin/sh` and the `/usr/bin/cc` shim
//! (`witness.c`); with SIP off the fat (arm64 + arm64e) witness does.  On
//! Linux, not inside statically linked programs (`witness_linux.c`).
//! `strict` is macOS only.
//!
//! Apart from watching, every action is [confined](confinement): on macOS
//! with `sandbox-exec`, no network, and writes only to the build's own
//! directories; on Linux with Landlock, as far as the kernel's goes: writes
//! as on macOS, and TCP (Linux 6.7 on), but not UDP nor sockets that are
//! files, such as Docker's.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::ErrorKind::NotFound;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

/// Starts each line the wrapper prints for a path a script looked at that
/// was not listed for it: `bargo-unlisted<TAB>unit<TAB>path`.
pub(super) const UNLISTED: &str = "bargo-unlisted";

pub(super) const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// The witness library, relative to bargo's project.
pub(super) const WITNESS_LIB: &str = if cfg!(target_os = "macos") {
    ".bargo/libbargo_witness.dylib"
} else {
    ".bargo/libbargo_witness.so"
};
/// Tells the witness where to write.
pub(super) const WITNESS_LOG_ENV: &str = "BARGO_WITNESS_LOG";
/// Loads the witness into a process and, through the environment, its children.
pub(super) const WITNESS_LOAD_ENV: &str = if cfg!(target_os = "macos") {
    "DYLD_INSERT_LIBRARIES"
} else {
    "LD_PRELOAD"
};

/// The operating system and the developer tools. These are not hashed: like
/// the toolchain, they are taken to be the same for everyone on the machine.
#[cfg(target_os = "macos")]
pub(super) const SYSTEM: &[&str] = &[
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
/// The kernel's own files (`/proc`, `/sys`) besides. The Nix store is named
/// by content, as the toolchain is by version.
#[cfg(not(target_os = "macos"))]
pub(super) const SYSTEM: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/etc",
    "/dev",
    "/proc",
    "/sys",
    "/run",
    "/var",
    "/nix/store",
];
/// Other names for parts of [`SYSTEM`].
#[cfg(target_os = "macos")]
const SYSTEM_LINKS: &[&str] = &["/var", "/etc"];
#[cfg(not(target_os = "macos"))]
const SYSTEM_LINKS: &[&str] = &[];
/// Not part of the system: whatever was installed there is somebody's choice.
const NOT_SYSTEM: &str = "/usr/local";

/// cargo's own bookkeeping, which a script running `$CARGO` reads and which
/// changes with every run: never what its result depends on.
pub(super) const CARGO_CACHES: &[&str] = &[
    ".rustc_info.json",
    ".global-cache",
    ".package-cache",
    ".package-cache-mutate",
];

/// Whether `path` is one every script may look at unrecorded: the system,
/// something under one of `given`, a directory above one, or one of
/// [`CARGO_CACHES`].
pub(super) fn given(path: &str, given: &[String]) -> bool {
    let path = Path::new(path);
    let name = path.file_name().and_then(|name| name.to_str());
    if name.is_some_and(|name| CARGO_CACHES.contains(&name)) {
        return true;
    }
    let mut system = SYSTEM.iter().chain(SYSTEM_LINKS);
    let system = system.any(|dir| path.starts_with(dir)) && !path.starts_with(NOT_SYSTEM);
    // A directory above a given one is only passed through on the way to it.
    let above = |dir: &String| Path::new(dir).starts_with(path);
    system || given.iter().any(|dir| path.starts_with(dir) || above(dir))
}

/// Whether `path` is a bargo executable, the directory it is in, or the
/// `Info.plist` macOS looks for beside it: what a script running `$CARGO`
/// reads of bargo. Never part of a key: what bargo's actions do is keyed by
/// its epoch, and its bytes change with every build of it.
pub(super) fn is_bargo(path: &Path) -> bool {
    let exe = |dir: &Path| {
        ["bargo", "bargo.exe"]
            .iter()
            .any(|name| dir.join(name).is_file())
    };
    let name = path.file_name().and_then(|name| name.to_str());
    match name {
        Some("bargo" | "bargo.exe") => path.is_file(),
        Some("Info.plist") => path.parent().is_some_and(exe),
        _ => path.is_dir() && exe(path),
    }
}

/// Starts a path the witness saw only checked - `stat`, `access` - never
/// opened: such a path is keyed by whether it is there and as what, not by
/// what it holds. An edit to a file that `cargo metadata` only checks the
/// existence of then runs no script again.
pub(super) const CHECKED: char = '?';

/// Before a path the script made, in the witness's log alone: nothing was
/// there, or it could not have.
const MADE: char = '+';

/// `path` without [`CHECKED`], if it was only checked.
pub(super) fn checked(path: &str) -> Option<&str> {
    path.strip_prefix(CHECKED)
}

/// The paths the witness wrote to `log`, which is removed. One both checked
/// and opened is opened: what it holds is what was read.
///
/// One the script made, before anything else it did with it, and that is gone
/// is left out: git and others name such files at random, and keyed on them a
/// script would never settle.
pub(super) fn witnessed(log: &Path) -> BTreeSet<String> {
    let seen = std::fs::read(log).unwrap_or_default();
    let _ = std::fs::remove_file(log);
    let seen = String::from_utf8_lossy(&seen);
    // Whether what was first done with each path was to make it.
    let mut made = BTreeMap::new();
    let mut paths = BTreeSet::new();
    for line in seen.lines() {
        let bare = line.strip_prefix([CHECKED, MADE]).unwrap_or(line);
        let Some(path) = normalize(bare) else {
            continue;
        };
        made.entry(path.clone()).or_insert(line.starts_with(MADE));
        paths.insert(match checked(line) {
            Some(_) => format!("{CHECKED}{path}"),
            None => path,
        });
    }
    // Nothing was there before the script, and nothing is after it.
    let passing = |path: &str| {
        let gone = || std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == NotFound);
        made[path] && gone()
    };
    let seen: BTreeSet<String> = paths
        .into_iter()
        .filter(|path| !passing(checked(path).unwrap_or(path)))
        .collect();
    let opened = |path: &str| checked(path).is_some_and(|path| seen.contains(path));
    seen.iter().filter(|path| !opened(path)).cloned().collect()
}

/// `path` without `.` and `..`, as text. Links are left alone: the name a
/// script used is the name it depends on.
fn normalize(path: &str) -> Option<String> {
    let mut normal = PathBuf::new();
    for part in Path::new(path).components() {
        match part {
            Component::ParentDir => {
                normal.pop();
            }
            Component::CurDir => {}
            other => normal.push(other),
        }
    }
    Some(normal.to_str()?.to_owned())
}

/// A `sandbox-exec` profile that denies nothing, for [`confinement`] to add to.
pub(super) const ALLOW_ALL: &str = "(version 1)\n(allow default)\n";

/// A rule of where a confined action may write: later rules win.
#[derive(Debug, PartialEq)]
pub(super) enum Write {
    Allow(String),
    Deny(String),
}

/// `sandbox-exec` rules that confine an action, whatever a crafted
/// repository's build script or proc macro tries: no network, the cache on
/// this machine included, beyond `cargo fix`'s servers at `ports` on this
/// machine, and writes only as `writes` lets: each path writable if `true`,
/// the later of two that cover a path deciding. Appended to a profile, as
/// later rules win.
///
/// Not denied: talking to other programs through the system's services,
/// beyond asking Launch Services to open something or Apple events to script
/// it, either of which would run it outside.
pub(super) fn confinement(writes: &[Write], ports: &[u16]) -> String {
    let mut rules = "(deny network*)\n(deny file-write* (subpath \"/\"))\n".to_owned();
    for port in ports {
        rules += &format!("(allow network-outbound (remote ip \"localhost:{port}\"))\n");
    }
    // `/dev/null`, terminals and the descriptors a process is handed.
    rules += "(allow file-write* (subpath \"/dev\"))\n";
    for write in writes {
        let (rule, path) = match write {
            Write::Allow(path) => ("allow", path),
            Write::Deny(path) => ("deny", path),
        };
        rules += &format!("({rule} file-write* (subpath \"{}\"))\n", quote(path));
    }
    rules += "(deny mach-lookup\n\
              \x20 (global-name \"com.apple.coreservices.launchservicesd\")\n\
              \x20 (global-name \"com.apple.coreservices.appleevents\"))\n";
    rules
}

/// A rule denying every read under `path`: after the others, as the last
/// rule that matches wins.
pub(super) fn unreadable(path: &str) -> String {
    format!("(deny file-read* (subpath \"{}\"))\n", quote(path))
}

/// A `sandbox-exec` profile that denies every read except the system,
/// everything under `subpaths`, and exactly the paths in `literals`. The
/// directories in `searched` can be looked at, but not into.
pub(super) fn profile(subpaths: &[String], literals: &[String], searched: &[String]) -> String {
    let mut profile = "(version 1)\n\
                       (allow default)\n\
                       (deny file-read* (subpath \"/\"))\n\
                       (allow file-read* (literal \"/\"))\n"
        .to_owned();
    // Later rules win.
    for path in SYSTEM {
        profile += &format!("(allow file-read* (subpath \"{path}\"))\n");
    }
    profile += &format!("(deny file-read* (subpath \"{NOT_SYSTEM}\"))\n");
    let mut ancestors = BTreeSet::new();
    for path in subpaths.iter().chain(literals) {
        ancestors.extend(Path::new(path).ancestors().skip(1).filter_map(Path::to_str));
    }
    // Resolving a path looks at each directory above it.
    let searched = searched.iter().map(String::as_str);
    let looked_at = SYSTEM_LINKS.iter().copied().chain(["/tmp"]);
    for path in looked_at.chain(ancestors).chain(searched) {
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

fn quote(path: &str) -> String {
    path.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_ignored_only_if_it_was_made_first_and_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
        let left = at("left");
        std::fs::write(&left, "").unwrap();
        let log = dir.path().join("log");
        let (gone, read, checked) = (at("gone"), at("read"), at("checked"));
        let lines = [
            // Made, then looked at in every way: ignored, being gone.
            format!("+{gone}\n{gone}\n?{gone}\n+{gone}\n"),
            // Looked for first: what was there then matters.
            format!("{read}\n+{read}\n?{checked}\n+{checked}\n"),
            format!("+{left}\n"),
        ];
        std::fs::write(&log, lines.concat()).unwrap();
        assert_eq!(witnessed(&log), BTreeSet::from([checked, left, read]));
    }
}
