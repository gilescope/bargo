//! The process buck2 runs for each unit: `bargo __bargo-action ...`.
//!
//! buck2 hashes the command line, not the environment the daemon happened to
//! start with, so the wrapper clears the inherited environment and sets only
//! what the command line names. Anything that names the checkout arrives as
//! [`ROOT`] and is resolved here, after the action's cache key is fixed.

use std::ffi::OsString;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context as _;
use anyhow::bail;

use super::seal;
use crate::util::errors::CargoResult;

/// First argument selecting the wrapper instead of the normal CLI.
pub const SUBCOMMAND: &str = "__bargo-action";

/// Stands for the workspace root in a unit's arguments and environment, and
/// in the build-script output the wrapper saves.
pub(super) const ROOT: &str = "@BARGO_ROOT@";

/// What a build script printed, with the checkout's path replaced by [`ROOT`].
pub(super) const SCRIPT_STDOUT: &str = "output";
/// A build script's `OUT_DIR`, inside its unit's output directory.
pub(super) const SCRIPT_OUT_DIR: &str = "out";

/// Runs one unit's command. Returns the exit code to finish with.
#[expect(
    clippy::disallowed_methods,
    reason = "the wrapper runs without a `GlobalContext` to read the environment through"
)]
pub fn main(args: impl Iterator<Item = OsString>) -> CargoResult<i32> {
    let args = args
        .map(|a| a.into_string())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|a| anyhow::format_err!("non-UTF-8 argument to {SUBCOMMAND}: {a:?}"))?;
    let root = std::env::current_dir().context("failed to read the action's working directory")?;
    let root = root.to_str().context("workspace root is not UTF-8")?;
    let expand = |s: &str| s.replace(ROOT, root);

    let mut out = None;
    let mut stderr = None;
    let mut cwd = None;
    let mut script = false;
    let mut sealed = None;
    let mut strict = false;
    let mut reads = Vec::new();
    let mut env = Vec::new();
    let mut args = args.iter();
    loop {
        match args.next().map(String::as_str) {
            Some("--out") => out = args.next().map(PathBuf::from),
            Some("--stderr") => stderr = args.next().map(PathBuf::from),
            Some("--cwd") => cwd = args.next().map(|dir| expand(dir)),
            Some("--script") => script = true,
            Some("--seal") => sealed = args.next(),
            Some("--strict") => strict = true,
            Some("--read") => {
                // What is at the path follows the `=`. It is only here to be
                // part of the command, and so of the action's cache key.
                let read = args.next().context("--read needs PATH=IDENTITY")?;
                let (path, _) = read
                    .rsplit_once('=')
                    .context("--read needs PATH=IDENTITY")?;
                reads.push(expand(path));
            }
            Some("--env") => {
                let pair = args.next().context("--env needs KEY=VALUE")?;
                let (key, value) = pair.split_once('=').context("--env needs KEY=VALUE")?;
                env.push((key, expand(value)));
            }
            Some("--") => break,
            other => bail!("unexpected argument to {SUBCOMMAND}: {other:?}"),
        }
    }
    let out = out.context("--out is required")?;
    // Saved as an output of its own, so a cache hit can replay warnings.
    let stderr = stderr.context("--stderr is required")?;
    let program = expand(args.next().context("no program after `--`")?);

    // buck2 creates the parent of a directory output, not the directory.
    let made = if script {
        out.join(SCRIPT_OUT_DIR)
    } else {
        out.clone()
    };
    std::fs::create_dir_all(&made)
        .with_context(|| format!("failed to create `{}`", made.display()))?;

    let sealed = sealed.filter(|_| cfg!(target_os = "macos"));
    let tag = format!("bargo-seal-{}-{:?}", std::process::id(), Instant::now());
    let tag: String = tag.chars().filter(char::is_ascii_alphanumeric).collect();
    let mut cmd = if sealed.is_some() {
        let real = |path: &Path| -> CargoResult<String> {
            let path = path
                .canonicalize()
                .with_context(|| format!("failed to resolve `{}`", path.display()))?;
            Ok(path.to_str().context("path is not UTF-8")?.to_owned())
        };
        let var = |name: &str| env.iter().find(|(key, _)| *key == name).map(|(_, v)| v);
        let home = |name: &str, default: &str| {
            let home = var(name).cloned();
            home.or_else(|| var("HOME").map(|home| format!("{home}/{default}")))
        };
        // The script's package, its output, the other units' outputs, and the toolchain.
        let mut allowed = vec![
            real(Path::new(cwd.as_deref().unwrap_or(root)))?,
            real(&out)?,
            real(&Path::new(root).join("buck-out"))?,
        ];
        allowed.extend(home("CARGO_HOME", ".cargo").map(|cargo| format!("{cargo}/bin")));
        allowed.extend(home("RUSTUP_HOME", ".rustup"));
        // The link itself, which is not under what it points to.
        reads.push(format!("{root}/buck-out"));
        // Read by the system's libraries when a process starts.
        reads.extend(var("HOME").map(|home| format!("{home}/.CFUserTextEncoding")));
        // Looking for a program looks at each directory on PATH. Finding
        // one there is another matter: reading it is denied like any file.
        let mut searched = Vec::new();
        let path = var("PATH").map(|path| std::env::split_paths(path).collect::<Vec<_>>());
        for dir in path.unwrap_or_default() {
            let way = seal::resolution(&dir);
            searched.extend(way.passed);
            reads.extend(way.links);
        }
        // An allowed path that is a link, or is reached through one.
        for read in reads.clone() {
            let way = seal::resolution(Path::new(&read));
            searched.extend(way.passed);
            reads.extend(way.links);
            reads.extend(way.end);
        }
        let mut cmd = Command::new(seal::SANDBOX_EXEC);
        cmd.arg("-p")
            .arg(seal::profile(&tag, &allowed, &reads, &searched));
        cmd.arg(seal::logged(Path::new(&program), &out)?);
        cmd
    } else {
        Command::new(&program)
    };
    cmd.args(args.map(|a| expand(a)));
    if !script {
        // Keeps the checkout's absolute path out of debuginfo and `file!()`.
        cmd.arg(format!("--remap-path-prefix={root}=."));
    }
    if let Some(cwd) = &cwd {
        cmd.current_dir(cwd);
    }
    cmd.env_clear();
    // buck2 sets this per action; it is absolute, so it survives `--cwd`.
    cmd.envs(std::env::var_os("TMPDIR").map(|tmp| ("TMPDIR", tmp)));
    cmd.envs(env);
    cmd.stdin(Stdio::null());
    let started = Instant::now();
    let output = cmd
        .output()
        .with_context(|| format!("failed to run `{program}`"))?;

    if sealed.is_some() {
        seal::forget(&out);
    }
    if let Some(unit) = sealed.filter(|_| !strict) {
        // The log is written asynchronously.
        std::thread::sleep(Duration::from_millis(200));
        let denied = seal::denials(&tag, started.elapsed())?;
        if !denied.is_empty() {
            // A script that carried on after a denial did not see what it
            // would have seen: its result is not to be kept either way.
            let mut err = std::io::stderr().lock();
            for path in denied {
                let path = path.replace(root, ROOT);
                writeln!(err, "{}\t{unit}\t{path}", seal::DENIED)?;
            }
            return Ok(1);
        }
    }
    if script {
        // The script saw absolute paths; what is saved must not name the checkout.
        let stdout = replace(&output.stdout, root.as_bytes(), ROOT.as_bytes());
        write(&out.join(SCRIPT_STDOUT), &stdout)?;
        std::io::stderr().write_all(&output.stderr)?;
    } else {
        show_diagnostics(&output.stderr)?;
    }
    write(&stderr, &output.stderr)?;
    Ok(output.status.code().unwrap_or(1))
}

/// Shows the human-readable part of rustc's JSON diagnostics.
fn show_diagnostics(stderr: &[u8]) -> CargoResult<()> {
    let mut err = std::io::stderr().lock();
    for line in String::from_utf8_lossy(stderr).lines() {
        match rendered(line) {
            Some(Some(text)) => err.write_all(text.as_bytes())?,
            // A JSON message with nothing to show, such as an artifact notification.
            Some(None) => {}
            None => writeln!(err, "{line}")?,
        }
    }
    Ok(())
}

/// The human-readable text of one line of rustc's `--error-format=json` output.
///
/// The outer `None` means the line is not a JSON message at all.
pub(super) fn rendered(line: &str) -> Option<Option<String>> {
    let message: serde_json::Value = serde_json::from_str(line).ok()?;
    let message = message.as_object()?;
    let rendered = message.get("rendered").and_then(|r| r.as_str());
    Some(rendered.map(str::to_owned))
}

fn write(path: &Path, contents: &[u8]) -> CargoResult<()> {
    std::fs::write(path, contents).with_context(|| format!("failed to write `{}`", path.display()))
}

/// `haystack` with every `from` replaced by `to`.
fn replace(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut replaced = Vec::with_capacity(haystack.len());
    let mut rest = haystack;
    while let Some(at) = rest.windows(from.len()).position(|w| w == from) {
        replaced.extend_from_slice(&rest[..at]);
        replaced.extend_from_slice(to);
        rest = &rest[at + from.len()..];
    }
    replaced.extend_from_slice(rest);
    replaced
}
