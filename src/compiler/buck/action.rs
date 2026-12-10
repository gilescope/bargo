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

use anyhow::Context as _;
use anyhow::bail;

use crate::util::errors::CargoResult;

/// First argument selecting the wrapper instead of the normal CLI.
pub const SUBCOMMAND: &str = "__bargo-action";

/// Stands for the workspace root in a unit's arguments and environment, and
/// in the build-script output the wrapper saves.
pub(super) const ROOT: &str = "@BARGO_ROOT@";

/// rustc's JSON diagnostics for a unit, kept in its output directory so a
/// cache hit can replay warnings.
pub(super) const DIAGNOSTICS: &str = "bargo-diagnostics.jsonl";

/// What a build script printed, with the checkout's path replaced by [`ROOT`].
pub(super) const SCRIPT_STDOUT: &str = "output";
/// A build script's `OUT_DIR`, inside its unit's output directory.
pub(super) const SCRIPT_OUT_DIR: &str = "out";
const SCRIPT_STDERR: &str = "stderr";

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
    let mut cwd = None;
    let mut script = false;
    let mut env = Vec::new();
    let mut args = args.iter();
    loop {
        match args.next().map(String::as_str) {
            Some("--out") => out = args.next().map(PathBuf::from),
            Some("--cwd") => cwd = args.next().map(|dir| expand(dir)),
            Some("--script") => script = true,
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
    let program = expand(args.next().context("no program after `--`")?);

    // buck2 creates the parent of a directory output, not the directory.
    let made = if script {
        out.join(SCRIPT_OUT_DIR)
    } else {
        out.clone()
    };
    std::fs::create_dir_all(&made)
        .with_context(|| format!("failed to create `{}`", made.display()))?;

    let mut cmd = Command::new(&program);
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
    let output = cmd
        .output()
        .with_context(|| format!("failed to run `{program}`"))?;

    if script {
        // The script saw absolute paths; what is saved must not name the checkout.
        let stdout = replace(&output.stdout, root.as_bytes(), ROOT.as_bytes());
        write(&out.join(SCRIPT_STDOUT), &stdout)?;
        write(&out.join(SCRIPT_STDERR), &output.stderr)?;
        std::io::stderr().write_all(&output.stderr)?;
    } else {
        report(&out, &output.stderr)?;
    }
    Ok(output.status.code().unwrap_or(1))
}

/// Saves rustc's stderr for replay and shows the human-readable part.
fn report(out: &Path, stderr: &[u8]) -> CargoResult<()> {
    write(&out.join(DIAGNOSTICS), stderr)?;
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
