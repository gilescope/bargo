//! Fills `xcrun`'s cache before a build, on macOS.
//!
//! `cc` and rustc find Xcode's tools and SDK through `xcrun`, which keeps the
//! answers in a file in the user's temporary directory. A confined action
//! cannot write that file, so with an answer missing each link looks for it
//! again, for a second or more, and warns. Nor may it be let: what is in the
//! file is what the user's next `cc` runs.

use std::path::Path;
use std::process::{Command, Stdio};

use cargo_util::paths;

use crate::{CargoResult, GlobalContext};

/// The [`state`] the cache was last filled in, in the project's `.bargo`.
const FILLED: &str = ".bargo/xcrun";
/// Which Xcode is used, if the shell says.
const NAMED: [&str; 2] = ["DEVELOPER_DIR", "SDKROOT"];

/// Has `xcrun` look for what a link needs, unless nothing changed since it
/// last did. Runs unconfined, so only the system's own programs, and as the
/// shell alone says: a `DEVELOPER_DIR` of the project's `[env]` would name a
/// program of the project's to run.
///
/// `xcrun` writes a shared sqlite database (`xcrun_db`) in the user's temp
/// directory. Concurrent bargo builds can race to write it and each one that
/// loses emits "couldn't create cache file", which the confined linker then
/// sees as a warning. Serialise fills with an exclusive file lock so that only
/// one build populates the cache at a time; any later build re-checks and
/// finds the answers already there.
pub(super) fn fill_cache(gctx: &GlobalContext, project: &Path) -> CargoResult<()> {
    let filled = project.join(FILLED);
    let now = state(gctx);
    if std::fs::read_to_string(&filled).is_ok_and(|then| then == now) {
        return Ok(());
    }
    // Serialise concurrent fills: xcrun_db is a shared sqlite file and xcrun
    // emits a warning when another process holds it.
    let lock_path = std::env::temp_dir().join("xcrun_db.bargo-fill-lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap_or_else(|_| std::fs::File::create(&lock_path).unwrap());
    // Block until the previous bargo has finished filling the cache.
    let _ = lock_file.lock();
    // After acquiring the lock, re-check: a parallel build may have filled it.
    if std::fs::read_to_string(&filled).is_ok_and(|then| then == now) {
        return Ok(());
    }
    let run = |program: &str, args: &[&str], sdk: Option<&str>| {
        let mut command = Command::new(program);
        // Actions are not given it.
        command.args(args).env_remove("TOOLCHAINS");
        for name in NAMED {
            match gctx.get_env_os(name) {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        if let Some(sdk) = sdk {
            command.env("SDKROOT", sdk);
        }
        command.stdin(Stdio::null()).stderr(Stdio::null()).output()
    };
    // No Xcode, or none that works: for the link to report.
    let sdk = ["--sdk", "macosx", "--show-sdk-path"];
    if let Ok(found) = run("/usr/bin/xcrun", &sdk, None) {
        let sdk = String::from_utf8_lossy(&found.stdout);
        for compiler in ["/usr/bin/cc", "/usr/bin/c++"] {
            let _ = run(compiler, &["--version"], None);
            // As rustc runs it to link.
            let _ = run(compiler, &["--version"], Some(sdk.trim()));
        }
    }
    paths::write(filled, state(gctx))
}

/// What says that the answers may be others: the Xcode in use, and the cache.
fn state(gctx: &GlobalContext) -> String {
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let named = NAMED.map(|name| gctx.get_env_os(name));
    let selected = std::fs::read_link("/var/db/xcode_select_link").ok();
    let developer = named[0].as_ref().map(Into::into).or(selected);
    // Where it is with none selected.
    let developer =
        developer.unwrap_or_else(|| "/Applications/Xcode.app/Contents/Developer".into());
    // `Contents`, which an update of Xcode replaces.
    let xcode = developer.parent().map(modified);
    let cache = std::env::temp_dir().join("xcrun_db");
    format!("{named:?} {developer:?} {xcode:?} {:?}\n", modified(&cache))
}
