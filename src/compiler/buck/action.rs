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

/// Stands for the workspace root in a unit's arguments and environment.
pub(super) const ROOT: &str = "@BARGO_ROOT@";

/// rustc's JSON diagnostics for a unit, kept in its output directory so a
/// cache hit can replay warnings.
pub(super) const DIAGNOSTICS: &str = "bargo-diagnostics.jsonl";

/// Variables buck2 sets per action that the tool still needs.
const KEEP: &[&str] = &["TMPDIR", "BUCK_SCRATCH_PATH"];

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
    let mut env = Vec::new();
    let mut args = args.iter();
    loop {
        match args.next().map(String::as_str) {
            Some("--out") => out = args.next().map(PathBuf::from),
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
    let program = args.next().context("no program after `--`")?;

    // buck2 creates the parent of a directory output, not the directory.
    std::fs::create_dir_all(&out)
        .with_context(|| format!("failed to create `{}`", out.display()))?;

    let mut cmd = Command::new(program);
    cmd.args(args.map(|a| expand(a)));
    // Keeps the checkout's absolute path out of debuginfo and `file!()`.
    cmd.arg(format!("--remap-path-prefix={root}=."));
    cmd.env_clear();
    cmd.envs(KEEP.iter().filter_map(|k| Some((k, std::env::var_os(k)?))));
    cmd.envs(env);
    cmd.stderr(Stdio::piped());
    let output = cmd
        .output()
        .with_context(|| format!("failed to run `{program}`"))?;

    report(&out, &output.stderr)?;
    Ok(output.status.code().unwrap_or(1))
}

/// Saves the tool's stderr for replay and shows the human-readable part.
fn report(out: &Path, stderr: &[u8]) -> CargoResult<()> {
    let path = out.join(DIAGNOSTICS);
    std::fs::write(&path, stderr)
        .with_context(|| format!("failed to write `{}`", path.display()))?;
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
