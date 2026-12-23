//! The process buck2 runs for each unit: `bargo __bargo-action ...`.
//!
//! buck2 hashes the command line, not the environment the daemon happened to
//! start with, so the wrapper clears the inherited environment and sets only
//! what the command line names. Anything that names the checkout arrives as
//! [`ROOT`] or [`PROJECT`] and is resolved here, after the action's cache key
//! is fixed.
//!
//! buck2 runs the wrapper in its project, in the target directory; the tool
//! runs in the workspace, as under cargo.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::OnceLock;

use anyhow::Context as _;
use anyhow::bail;
use cargo_util::Sha256;
use cargo_util::paths;
use cargo_util::{ProcessBuilder, ProcessError};
#[cfg(target_os = "linux")]
use landlock::{
    ABI, AccessFs, AccessNet, CompatLevel, Compatible as _, NetPort, PathBeneath, PathFd,
    PathFdError, Ruleset, RulesetAttr as _, RulesetCreatedAttr as _, RulesetStatus,
};
use serde::{Deserialize, Serialize};

use super::apply::Plan;
#[cfg(windows)]
use super::restricted;
use super::seal;
use super::seal::Write;
use crate::util::errors::CargoResult;

/// First argument selecting the wrapper instead of the normal CLI.
pub const SUBCOMMAND: &str = "__bargo-action";

/// Stands for the workspace root in a unit's arguments and environment, and
/// in the build-script output the wrapper saves.
pub(super) const ROOT: &str = "@BARGO_ROOT@";
/// Stands for buck2's project, which holds `buck-out`, where [`ROOT`] does.
pub(super) const PROJECT: &str = "@BARGO_PROJECT@";
/// Names the workspace root, in buck2's project: not an input of any action,
/// so a cache hit in another checkout is still a hit.
pub(super) const WORKSPACE_FILE: &str = ".bargo/workspace";
/// The shell's PATH, in buck2's project: not an input of any action, as
/// [`WORKSPACE_FILE`] is not. Where an action's PATH is bargo's, the tools it
/// is given are found on it, and only what they are is in its key.
pub(super) const PATH_FILE: &str = ".bargo/path";
/// The build's rustc, which an action's `rustc` is, whatever else the
/// shell's PATH finds: keyed by its toolchain, not an input, as [`PATH_FILE`].
pub(super) const RUSTC_FILE: &str = ".bargo/rustc";
/// The shell's HOME, which actions are given but not keyed by. Not an
/// input, as [`PATH_FILE`] is not.
pub(super) const HOME_FILE: &str = ".bargo/home";
/// Stands for a search of the shell's PATH in a unit's `--read`s: `@PATH@/cc`
/// is the `cc` found there, linked into the action's own PATH and keyed by
/// its content, wherever it was found (`rustc` by its toolchain's version).
pub(super) const TOOL: &str = "@PATH@";
/// What an action's PATH holds besides its tools: the system's, which every
/// action may run without them being learned.
pub(super) const SYSTEM_PATH: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
/// MSVC's environment per target, which bargo finds before the build and a
/// confined action on Windows is given: see `write_msvc`.
pub(super) const MSVC_FILE: &str = ".bargo/msvc.toml";

/// What [`MSVC_FILE`] holds.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Msvc {
    /// The target an action with no `--target` builds for.
    pub host: String,
    /// Each target's variables; `PATH` holds only the directories MSVC adds.
    pub targets: BTreeMap<String, BTreeMap<String, String>>,
}
/// `__bargo-exec NAME=VALUE... -- PROGRAM ARGS...` starts a program with the
/// `DYLD_*` variables given: `sandbox-exec`, a system binary, loses them to
/// System Integrity Protection.
const EXEC: &str = "__bargo-exec";

/// Where [`ROOT`] and [`PROJECT`] are in this checkout.
pub(super) struct Roots {
    pub(super) project: String,
    pub(super) workspace: String,
}

impl Roots {
    /// Puts this checkout's paths in place of the placeholders.
    pub(super) fn expand(&self, text: &[u8]) -> Vec<u8> {
        let text = root_path(text, PROJECT, &self.project);
        root_path(&text, ROOT, &self.workspace)
    }

    pub(super) fn expand_str(&self, text: &str) -> String {
        utf8_in_utf8_out(self.expand(text.as_bytes()))
    }

    /// Puts the placeholders in place of this checkout's paths: the project
    /// first, as it is often inside the workspace.
    fn unroot(&self, text: &[u8]) -> Vec<u8> {
        let mut text = text.to_vec();
        for (path, placeholder) in self.paths() {
            text = unroot_path(&text, path, placeholder);
        }
        text
    }

    /// The paths to unroot, the project first, as it is often inside the
    /// workspace. Not `/`: a cache that executes runs an action with the
    /// project there, and every `/` in what it wrote is not a path to it.
    fn paths(&self) -> impl Iterator<Item = (&str, &'static str)> {
        [
            (self.project.as_str(), PROJECT),
            (self.workspace.as_str(), ROOT),
        ]
        .into_iter()
        .filter(|(path, _)| *path != "/")
    }

    fn unroot_str(&self, text: &str) -> String {
        utf8_in_utf8_out(self.unroot(text.as_bytes()))
    }

    fn named_in(&self, text: &str) -> bool {
        self.paths().any(|(path, _)| {
            text.contains(path) || escaped(path).is_some_and(|e| text.contains(&e))
        })
    }
}

/// A path as a string literal spells it, each `\` doubled: how generated
/// code on Windows names a file (`include_bytes!("C:\\...")`). `None` where
/// that is the path itself.
fn escaped(path: &str) -> Option<String> {
    path.contains('\\').then(|| path.replace('\\', r"\\"))
}

/// Stands for `placeholder`'s path spelled as [`escaped`] does.
fn escaped_placeholder(placeholder: &str) -> String {
    placeholder.replacen("@BARGO_", "@BARGO_ESCAPED_", 1)
}

/// `text` with `path` as `placeholder`, however it is spelled.
fn unroot_path(text: &[u8], path: &str, placeholder: &str) -> Vec<u8> {
    let text = match escaped(path) {
        Some(e) => replace(
            text,
            e.as_bytes(),
            escaped_placeholder(placeholder).as_bytes(),
        ),
        None => text.to_vec(),
    };
    replace(&text, path.as_bytes(), placeholder.as_bytes())
}

/// Undoes [`unroot_path`], with `path` where the placeholder was.
fn root_path(text: &[u8], placeholder: &str, path: &str) -> Vec<u8> {
    let spelled = escaped(path).unwrap_or_else(|| path.to_owned());
    let text = replace(
        text,
        escaped_placeholder(placeholder).as_bytes(),
        spelled.as_bytes(),
    );
    replace(&text, placeholder.as_bytes(), path.as_bytes())
}

/// Text with UTF-8 put in place of UTF-8 is UTF-8.
fn utf8_in_utf8_out(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Text a script wrote, with its `OUT_DIR` as [`OUT_DIR`] and the checkout's
/// paths as placeholders, so that it is the same wherever buck2 ran it.
fn unroot_text(text: &str, out_dir: Option<&str>, roots: &Roots) -> String {
    // `OUT_DIR`, then the unit's output that holds it, then the project they
    // are both in: most specific first.
    let mut text = text.as_bytes().to_vec();
    if let Some(dir) = out_dir {
        text = unroot_path(&text, dir, OUT_DIR);
        if let Some(out) = unit_out(dir) {
            text = unroot_path(&text, out, UNIT_OUT);
        }
    }
    utf8_in_utf8_out(roots.unroot(&text))
}

/// Undoes [`unroot_text`], with `out_dir` where the script's `OUT_DIR` is to
/// be read from now (its view) and `unit` where its unit's output is.
fn root_text(text: &str, out_dir: &str, unit: Option<&str>, roots: &Roots) -> String {
    let mut text = root_path(text.as_bytes(), OUT_DIR, out_dir);
    if let Some(unit) = unit {
        text = root_path(&text, UNIT_OUT, unit);
    }
    utf8_in_utf8_out(roots.expand(&text))
}

/// The unit's output directory a script's `OUT_DIR` is in: `OUT_DIR` less
/// [`SCRIPT_OUT_DIR`].
fn unit_out(out_dir: &str) -> Option<&str> {
    let out = out_dir.strip_suffix(SCRIPT_OUT_DIR)?;
    out.strip_suffix(['/', '\\']).filter(|out| !out.is_empty())
}
/// Stands for a build script's own `OUT_DIR` in what it wrote there: where
/// buck2 puts an output below the root differs between a run and a cache hit.
const OUT_DIR: &str = "@BARGO_OUT_DIR@";
/// Stands for the output directory of a build script's unit, which holds its
/// `OUT_DIR` and whatever it built beside it: substrate-wasm-builder's
/// `wbuild`, which the code it generates names.
const UNIT_OUT: &str = "@BARGO_UNIT_OUT@";

/// What a build script printed, with the checkout's path replaced by [`ROOT`].
pub(super) const SCRIPT_STDOUT: &str = "output";
/// A build script's `OUT_DIR`, inside its unit's output directory.
///
/// Below a `build` directory, as under cargo: scripts such as
/// substrate-wasm-builder take the parent of the `build` directory above
/// `OUT_DIR` as the target directory, and build in it.
pub(super) const SCRIPT_OUT_DIR: &str = "build/out";

/// The build's jobserver: a named pipe holding a byte per job that may run,
/// relative to buck2's project. In `buck-out`, which buck2 does not watch.
///
/// buck2 runs an action per core. A build script that compiles C, left to
/// itself, then starts a compiler per core as well. Each action takes a
/// token before it starts its tool, and gives the tool the pipe, so that the
/// tool's own parallelism comes out of the same pool, as under cargo.
pub(super) const JOBSERVER: &str = "buck-out/bargo-jobserver";

/// Where an action records when it started, when its tool started (after
/// taking a jobserver token) and when its tool ended, if the file exists:
/// bargo creates it for `--timings`. A line per action, tab-separated:
/// unit, then the three times in seconds since the Unix epoch.
pub(super) const TIMINGS: &str = "buck-out/bargo-timings.tsv";

/// Where a failed action leaves its stdout, stderr and exit status, three
/// files per unit (see [`save_failure`]). buck2 keeps no outputs of a failed
/// action, so they cannot come back the way a successful action's do. bargo
/// empties it before each build; failures are not cached.
pub(super) const FAILED: &str = "buck-out/bargo-failed";
/// Build scripts' `OUT_DIR`s with this checkout's paths put back, relative to
/// buck2's project: see [`out_dir_view`].
const OUT_DIRS: &str = "buck-out/bargo-out-dirs";
/// Suffixes of the files in [`FAILED`] for each failed unit.
pub(super) const STDOUT: &str = "stdout";
pub(super) const STDERR: &str = "stderr";
pub(super) const STATUS: &str = "status";
/// Key of a line of rustc's stdout saved among its diagnostics: see [`with_stdout`].
pub(super) const STDOUT_LINE: &str = "$bargo_stdout";

/// Seconds since the Unix epoch, for [`TIMINGS`].
pub(super) fn now() -> f64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0.0, |d| d.as_secs_f64())
}

/// A token from the build's jobserver, given back when dropped.
struct Token {
    pipe: std::fs::File,
    byte: u8,
}

impl Token {
    /// Waits for a token, if the build has a jobserver: until no waiting
    /// unit outranks `unit` (see [`super::priority`]).
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn take(project: &Path, unit: Option<&str>) -> CargoResult<Option<Token>> {
        let path = project.join(JOBSERVER);
        if !cfg!(unix) || !path.exists() {
            return Ok(None);
        }
        let mut pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open the jobserver `{}`", path.display()))?;
        #[cfg(unix)]
        if let Some(unit) = unit
            && let Some(byte) = super::priority::take(project, unit)?
        {
            return Ok(Some(Token { pipe, byte }));
        }
        let mut byte = [0];
        std::io::Read::read_exact(&mut pipe, &mut byte).context("failed to take a job token")?;
        Ok(Some(Token {
            pipe,
            byte: byte[0],
        }))
    }

    /// `CARGO_MAKEFLAGS` naming the jobserver as a descriptor the action's
    /// children inherit, as cargo's does: GNU make before 4.4 stops on the
    /// `fifo:<path>` form.
    #[cfg(unix)]
    fn makeflags(&self) -> CargoResult<String> {
        use std::os::fd::AsRawFd as _;
        rustix::io::fcntl_setfd(&self.pipe, rustix::io::FdFlags::empty())
            .context("failed to let the jobserver be inherited")?;
        let fd = self.pipe.as_raw_fd();
        Ok(format!(
            "-j --jobserver-fds={fd},{fd} --jobserver-auth={fd},{fd}"
        ))
    }

    #[cfg(not(unix))]
    fn makeflags(&self) -> CargoResult<String> {
        unreachable!("no jobserver token off unix")
    }
}

impl Token {
    /// Gives the token up without giving it back: another process will.
    #[cfg(unix)]
    fn keep(self) -> u8 {
        let byte = self.byte;
        std::mem::forget(self);
        byte
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        let _ = self.pipe.write_all(&[self.byte]);
    }
}

/// This bargo binary, which buck2 runs for each action. Set by [`dispatch`],
/// so unset when cargo is used as a library: no binary of the process runs
/// actions, and `$CARGO` may well name rustup's cargo, which cannot.
static ACTIONS: OnceLock<PathBuf> = OnceLock::new();

/// The binary that runs actions, if this process is bargo.
pub(super) fn runner() -> Option<&'static Path> {
    ACTIONS.get().map(PathBuf::as_path)
}

/// Runs the wrapper and exits if bargo was started as one, as buck2 starts
/// it for each action: no configuration to load, and the environment is set
/// by the wrapper, not inherited. Installed as `cargo`, bargo also stands in
/// for rustup's proxy: see [`as_proxy`]. Otherwise returns.
#[expect(
    clippy::disallowed_methods,
    reason = "runs before cargo, without a `GlobalContext` to read the environment through"
)]
pub fn dispatch() {
    // Resolved: started through the wrapper link, as a program built with
    // `env!("CARGO")` starts it, the link would otherwise point at itself.
    if let Ok(exe) = std::env::current_exe().and_then(std::fs::canonicalize) {
        let _ = ACTIONS.set(exe);
    }
    let mut all = std::env::args_os();
    let invoked = all.next().unwrap_or_default();
    let args: Vec<OsString> = all.collect();
    let result = match args.first().and_then(|a| a.to_str()) {
        Some(SUBCOMMAND) => main(args.into_iter().skip(1)),
        Some(EXEC) => exec(args.into_iter().skip(1)),
        #[cfg(unix)]
        Some(super::handoff::SUBCOMMAND) => super::handoff::supervise(args.into_iter().skip(1)),
        _ if Path::new(&invoked)
            .file_stem()
            .is_some_and(|s| s == "cargo") =>
        {
            match as_proxy(&args, std::env::var_os("RUSTUP_TOOLCHAIN").is_some()) {
                Some(toolchain) => {
                    let plus = args
                        .first()
                        .is_some_and(|a| a.to_string_lossy().starts_with('+'));
                    with_toolchain(&toolchain, args.into_iter().skip(usize::from(plus)))
                }
                None => return,
            }
        }
        _ => return,
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => crate::exit_with_error(e.into(), &mut cargo_util_terminal::Shell::new()),
    }
}

/// Stands for the action's own output directory in its arguments file.
const OWN_OUT: &str = "@BARGO_OUT@";

/// The command line with `--args-file <json>` replaced by what the file
/// holds: one argument per element, a list of strings being one argument in
/// parts, with [`OWN_OUT`] as `--out`. rules.bzl writes it.
fn with_args_file(args: Vec<String>) -> CargoResult<Vec<String>> {
    let Some(at) = args.iter().position(|a| a == "--args-file") else {
        return Ok(args);
    };
    let file = args.get(at + 1).context("`--args-file` without a file")?;
    let text = paths::read(Path::new(file))?;
    let items: Vec<serde_json::Value> =
        serde_json::from_str(&text).with_context(|| format!("`{file}` is not a JSON list"))?;
    let out = args
        .iter()
        .position(|a| a == "--out")
        .and_then(|i| args.get(i + 1));
    let out = out.context("`--args-file` without `--out`")?;
    // Absolute: the tool runs in the workspace, the wrapper in the project.
    let cwd = std::env::current_dir().context("failed to read the action's working directory")?;
    let out = cwd.join(out);
    let out = out.to_str().context("buck2's project path is not UTF-8")?;
    let one = |item: &serde_json::Value| -> CargoResult<String> {
        let text = match item {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Array(parts) => parts
                .iter()
                .map(|p| p.as_str().context("a part that is not a string"))
                .collect::<CargoResult<String>>()?,
            other => bail!("argument `{other}` in `{file}` is not a string"),
        };
        Ok(text.replace(OWN_OUT, out))
    };
    let mut all: Vec<String> = args[..at].to_vec();
    all.extend(args[at + 2..].iter().cloned());
    for item in &items {
        all.push(one(item)?);
    }
    Ok(all)
}

/// The toolchain to run bargo under, as rustup's proxy would run cargo:
/// `+toolchain` if given, else rustup's active one, unless already running
/// under rustup (`under_rustup`) or rustup is not installed.
fn as_proxy(args: &[OsString], under_rustup: bool) -> Option<String> {
    let first = args.first().and_then(|a| a.to_str());
    if let Some(toolchain) = first.and_then(|a| a.strip_prefix('+')) {
        return Some(toolchain.to_owned());
    }
    if under_rustup {
        return None;
    }
    let out = Command::new("rustup")
        .args(["show", "active-toolchain"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let out = String::from_utf8(out.stdout).ok()?;
    out.split_whitespace().next().map(str::to_owned)
}

/// Windows' system variables an action keeps. Without them rustc cannot find
/// MSVC's link.exe and runs the first `link.exe` on PATH: Git's coreutils one
/// on GitHub's runners.
const WINDOWS_ENV: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "PATHEXT",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
];

/// Runs bargo again under `rustup run <toolchain>`, which puts that
/// toolchain's tools first on `PATH`, as `cargo +toolchain` does through
/// rustup's proxy.
///
/// On Windows nothing replaces the process: rustup runs as a child, and its
/// exit code becomes bargo's, as the replaced process's would have.
fn with_toolchain(toolchain: &str, args: impl Iterator<Item = OsString>) -> CargoResult<i32> {
    let exe = std::env::current_exe().context("cannot find bargo's own path")?;
    let run = ProcessBuilder::new("rustup")
        .args(&["run", toolchain])
        .arg(exe)
        .args(&args.collect::<Vec<_>>())
        .exec_replace();
    // A code means rustup ran, and has said why it failed itself.
    if let Some(code) = run.as_ref().err().and_then(exit_code) {
        return Ok(code);
    }
    run.with_context(|| {
        format!("`+{toolchain}` needs rustup, which runs bargo with that toolchain")
    })?;
    Ok(0)
}

fn exit_code(e: &anyhow::Error) -> Option<i32> {
    e.downcast_ref::<ProcessError>()?.code
}

/// buck2 starts each action in a process group of its own, so a buck2 that
/// dies (ctrl-c, kill) leaves the action, and a build script waiting on a
/// socket, running for ever. This ends the action's group when it is
/// orphaned. On Windows a job object does it.
#[cfg(unix)]
fn end_with_parent() {
    use rustix::process::{Signal, getpgrp, getpid, kill_process_group};
    let parent = std::os::unix::process::parent_id();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(200));
            if std::os::unix::process::parent_id() == parent {
                continue;
            }
            // Only a group of our own: otherwise it is the caller's to end.
            if getpgrp() == getpid() {
                let _ = kill_process_group(getpid(), Signal::KILL);
            }
            std::process::exit(1);
        }
    });
}

/// The workspace's files outside `package` that rustc read (`include_str!`,
/// `#[path]`), by its dep-info in `out`, and that `reads` does not list. Paths
/// in the dep-info are relative to `cwd`, where rustc ran. bargo's project is
/// left out: what is there are dependencies' outputs, keyed as such.
fn outside_package(
    out: &Path,
    cwd: &Path,
    roots: &Roots,
    package: &Path,
    reads: &[String],
) -> CargoResult<Vec<String>> {
    let workspace = Path::new(&roots.workspace);
    let project = Path::new(&roots.project);
    let mut found = BTreeSet::new();
    for entry in
        std::fs::read_dir(out).with_context(|| format!("failed to read `{}`", out.display()))?
    {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "d") {
            continue;
        }
        let text = paths::read(&path)?;
        // `target: dep dep...`, a space in a path escaped as `\ `.
        let Some((_, deps)) = text.lines().next().and_then(|line| line.split_once(": ")) else {
            continue;
        };
        let deps = deps.replace("\\ ", "\0");
        for dep in deps.split(' ').filter(|d| !d.is_empty()) {
            let dep = paths::normalize_path(&cwd.join(dep.replace('\0', " ")));
            let inside = dep.starts_with(workspace) && !dep.starts_with(project);
            if inside && !dep.starts_with(package) {
                found.insert(dep.to_string_lossy().into_owned());
            }
        }
    }
    // As paths: on Windows a listed read is spelled with `/`, rustc's with `\`.
    found.retain(|path| !reads.iter().any(|read| Path::new(read) == Path::new(path)));
    Ok(found.into_iter().collect())
}

/// Makes a `.dSYM` beside each executable in `out`, run in `cwd`, where
/// rustc ran, as the executable names its objects relative to it. With
/// `dsymutil`'s parallel linker, where it has one: three times as fast on a
/// big binary as rustc's `packed`, whose `dsymutil` is single-threaded, and
/// as reproducible.
fn make_dsyms(out: &Path, cwd: &Path, path: Option<&std::ffi::OsStr>) -> CargoResult<()> {
    for entry in
        std::fs::read_dir(out).with_context(|| format!("failed to read `{}`", out.display()))?
    {
        let exe = entry?.path();
        if exe.extension().is_some() || !is_executable(&exe) {
            continue;
        }
        let mut dsym = exe.clone().into_os_string();
        dsym.push(".dSYM");
        let run = |extra: &[&str]| {
            let mut cmd = Command::new("dsymutil");
            cmd.args(extra)
                .arg(&exe)
                .arg("-o")
                .arg(&dsym)
                .current_dir(cwd);
            cmd.envs(path.map(|path| ("PATH", path)));
            cmd.output()
                .with_context(|| format!("failed to run `dsymutil` on `{}`", exe.display()))
        };
        let mut made = run(&["--linker=parallel"])?;
        if !made.status.success() {
            // An older `dsymutil`, without the parallel linker.
            made = run(&[])?;
        }
        if !made.status.success() {
            bail!(
                "`dsymutil` failed on `{}`: {}\n\
                 help: `split-debuginfo = \"packed\"` in the profile has rustc run it instead",
                exe.display(),
                String::from_utf8_lossy(&made.stderr).trim()
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_: &Path) -> bool {
    false
}

/// The shell's PATH, as bargo's front wrote it to `file` ([`PATH_FILE`],
/// [`RUSTC_FILE`]): its bytes, as a path need not be UTF-8.
fn path_file(project: &str, file: &str) -> CargoResult<OsString> {
    let bytes = side_file(project, file)?;
    #[cfg(unix)]
    return Ok(std::os::unix::ffi::OsStringExt::from_vec(bytes));
    #[cfg(not(unix))]
    return Ok(String::from_utf8_lossy(&bytes).into_owned().into());
}

/// One of the side files in buck2's project, or under remote execution the
/// action's `BARGO_SIDE_<NAME>`: a remote executor has no such files, and
/// gets their values in its key instead.
#[expect(
    clippy::disallowed_methods,
    reason = "the wrapper runs without a `GlobalContext` to read the environment through"
)]
fn side_file(project: &str, file: &str) -> CargoResult<Vec<u8>> {
    match std::env::var_os(side_env(file)) {
        Some(value) => side_bytes(&value).with_context(|| format!("`{}`", side_env(file))),
        None => paths::read_bytes(&Path::new(project).join(file)),
    }
}

/// A side file's name: `.bargo/home` is `home`.
pub(super) fn side_name(file: &str) -> &str {
    file.trim_start_matches(".bargo/")
}

/// The variable a side file's value travels in when the cache executes.
fn side_env(file: &str) -> String {
    format!("BARGO_SIDE_{}", side_name(file).to_uppercase())
}

/// A side file's bytes as they travel through a buckconfig, which trims and
/// interpolates text: hex, behind a prefix that is there even for none.
pub(super) fn side_value(bytes: &[u8]) -> String {
    format!("{SIDE_PREFIX}{}", hex::encode(bytes))
}

const SIDE_PREFIX: &str = "hex:";

/// The bytes [`side_value`] carries.
pub(super) fn side_bytes(value: &OsStr) -> CargoResult<Vec<u8>> {
    let hex = value.to_str().and_then(|v| v.strip_prefix(SIDE_PREFIX));
    let hex = hex.with_context(|| format!("{value:?} is not `{SIDE_PREFIX}` and hex"))?;
    Ok(hex::decode(hex)?)
}

/// Whether this action runs where the cache put it, not in buck2's project:
/// its side files came in its environment.
#[expect(
    clippy::disallowed_methods,
    reason = "the wrapper runs without a `GlobalContext` to read the environment through"
)]
fn run_by_the_cache() -> bool {
    std::env::var_os(side_env(WORKSPACE_FILE)).is_some()
}

/// The shell's PATH as [`path_file`] reads it.
pub(super) fn path_file_bytes(path: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    return std::os::unix::ffi::OsStrExt::as_bytes(path).to_vec();
    #[cfg(not(unix))]
    return path.to_string_lossy().into_owned().into_bytes();
}

/// The program named `name` that a search of `path` finds, as a shell's.
pub(super) fn find_tool(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    let found = std::env::split_paths(path).map(|dir| dir.join(name));
    found.into_iter().find(|tool| is_executable(tool))
}

/// The tool a `--read` names, if it names one: see [`TOOL`].
pub(super) fn tool_name(read: &str) -> Option<&str> {
    let name = read.strip_prefix(TOOL)?.strip_prefix('/')?;
    plain_name(name).then_some(name)
}

/// Whether `name` can name one link in an action's tool directory, and be
/// written in a `--read`: not a path, not `.` or `..`, no `=` or control.
pub(super) fn plain_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\', '='])
        && !name.contains(char::is_control)
}

/// The action's PATH: a directory of links, in its scratch, to `tools` as
/// the shell's PATH finds them, then [`SYSTEM_PATH`]. A tool the shell no
/// longer has is not there, as under cargo.
#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "the wrapper runs without a `GlobalContext` to read the environment through"
)]
fn action_path(project: &str, shell: &OsStr, tools: &[String]) -> CargoResult<String> {
    let scratch = std::env::var_os("BUCK_SCRATCH_PATH")
        .context("BUCK_SCRATCH_PATH is unset: is buck2 running this action?")?;
    let bin = Path::new(project).join(scratch).join("bin");
    paths::create_dir_all(&bin)?;
    for name in tools {
        let found = match name.as_str() {
            "rustc" => Some(PathBuf::from(path_file(project, RUSTC_FILE)?)),
            _ => find_tool(name, shell),
        };
        let Some(found) = found else {
            continue;
        };
        let link = bin.join(name);
        if link.symlink_metadata().is_ok() {
            paths::remove_file(&link)?;
        }
        std::os::unix::fs::symlink(&found, &link)
            .with_context(|| format!("failed to link `{}`", link.display()))?;
    }
    let dirs = std::iter::once(bin).chain(SYSTEM_PATH.iter().map(PathBuf::from));
    let path = std::env::join_paths(dirs)?;
    Ok(path
        .into_string()
        .map_err(|_| anyhow::format_err!("PATH is not UTF-8"))?)
}

/// The tools a script was `seen` looking for in [`SYSTEM_PATH`], its PATH
/// but for its `tools`, that the `shell`'s PATH finds elsewhere: reported as
/// [`TOOL`]s, so learned by name and keyed by what the shell finds, not by
/// each place it was looked for. Lookups in the system's directories are seen,
/// but never reported as unlisted.
fn sought_tools(seen: &BTreeSet<String>, tools: &[String], shell: &OsStr) -> BTreeSet<String> {
    let system = std::env::join_paths(SYSTEM_PATH).expect("the system's directories join");
    let sought = seen.iter().filter_map(|path| {
        let path = Path::new(path);
        let dir = path.parent()?.to_str()?;
        let name = path.file_name()?.to_str()?;
        (SYSTEM_PATH.contains(&dir) && !tools.iter().any(|tool| tool == name)).then_some(name)
    });
    sought
        .filter(|name| {
            let found = find_tool(name, shell);
            found.is_some() && found != find_tool(name, &system)
        })
        .map(|name| format!("{TOOL}/{name}"))
        .collect()
}

/// Deletes the object files rustc leaves beside a library on macOS
/// (`-C split-debuginfo=unpacked`). The rlib holds the same objects, which
/// is what a binary's debug map names; an executable brings a `.dSYM`.
fn drop_objects(out: &Path) -> CargoResult<()> {
    for entry in
        std::fs::read_dir(out).with_context(|| format!("failed to read `{}`", out.display()))?
    {
        let path = entry?.path();
        if path.extension().is_some_and(|x| x == "o") {
            paths::remove_file(&path)?;
        }
    }
    Ok(())
}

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
    let args = with_args_file(args)?;
    #[cfg(unix)]
    end_with_parent();
    let project =
        std::env::current_dir().context("failed to read the action's working directory")?;
    let project = project
        .to_str()
        .context("buck2's project path is not UTF-8")?;
    let workspace = String::from_utf8(side_file(project, WORKSPACE_FILE)?)
        .context("the workspace path is not UTF-8")?;
    let roots = Roots {
        project: project.to_owned(),
        workspace: workspace.trim_end().to_owned(),
    };
    let root = roots.workspace.as_str();
    let expand = |s: &str| roots.expand_str(s);

    let started = now();
    let mut unit = None;
    let mut out = None;
    let mut stderr = None;
    let mut cwd = None;
    let mut script = false;
    let mut unconfined = false;
    let mut sealed = None;
    let mut strict = false;
    let mut reads = Vec::new();
    let mut tools = Vec::new();
    let mut env: Vec<(String, String)> = Vec::new();
    let mut plan: Option<Plan> = None;
    let mut script_outputs = Vec::new();
    let mut seed = None;
    let mut pages = None;
    let mut linked = Vec::new();
    let mut objects_dropped = false;
    let mut dsym = false;
    let mut package = None;
    let mut fix_ports: Vec<u16> = Vec::new();
    let mut handoff = None;
    let mut handoff_meta = false;
    let mut args = args.iter();
    loop {
        match args.next().map(String::as_str) {
            // Absolute: the tool runs in the workspace.
            Some("--out") => out = args.next().map(|out| Path::new(project).join(out)),
            Some("--stderr") => stderr = args.next().map(|err| Path::new(project).join(err)),
            Some("--cwd") => cwd = args.next().map(|dir| expand(dir)),
            Some("--script") => script = true,
            Some("--unconfined") => unconfined = true,
            // Only here to be part of the command.
            Some("--epoch" | "--rustc") => drop(args.next()),
            Some("--unit") => unit = args.next(),
            Some("--seal") => sealed = args.next(),
            // Only for the key: see `rules.bzl`.
            Some("--seal-epoch") => drop(args.next()),
            Some("--strict") => strict = true,
            Some("--read") => {
                // What is at the path follows the `=`. It is only here to be
                // part of the command, and so of the action's cache key.
                let read = args.next().context("--read needs PATH=IDENTITY")?;
                let (path, _) = read
                    .rsplit_once('=')
                    .context("--read needs PATH=IDENTITY")?;
                if let Some(name) = tool_name(path) {
                    tools.push(name.to_owned());
                    continue;
                }
                // `../` reaches above the workspace: as the witness reports it.
                let (mark, path) = match seal::checked(path) {
                    Some(path) => (seal::CHECKED.to_string(), path),
                    None => (String::new(), path),
                };
                let path = paths::normalize_path(Path::new(&expand(path)));
                reads.push(format!("{mark}{}", path.to_string_lossy()));
            }
            Some("--env") => {
                let pair = args.next().context("--env needs KEY=VALUE")?;
                let (key, value) = pair.split_once('=').context("--env needs KEY=VALUE")?;
                env.push((key.to_owned(), expand(value)));
            }
            Some("--sealed-env") => {
                let pair = args.next().context("--sealed-env needs KEY=SEALED")?;
                let (key, sealed) = pair
                    .split_once('=')
                    .context("--sealed-env needs KEY=SEALED")?;
                let value = super::secret_env::unseal(Path::new(project), key, sealed)?;
                env.push((key.to_owned(), value));
            }
            Some("--apply") => {
                let json = args.next().context("--apply needs a plan")?;
                let parsed = serde_json::from_str(json).context("--apply is not a plan")?;
                plan = Some(parsed);
            }
            Some("--script-output") => {
                let dir = args.next().context("--script-output needs a directory")?;
                script_outputs.push(PathBuf::from(expand(dir)));
            }
            Some("--seed") => seed = args.next().map(|dir| PathBuf::from(expand(dir))),
            Some("--pages") => pages = args.next(),
            Some("--linked") => linked.extend(args.next()),
            Some("--drop-objects") => objects_dropped = true,
            Some("--dsym") => dsym = true,
            Some("--package") => package = args.next().map(|dir| expand(dir)),
            Some("--handoff") => handoff = args.next(),
            Some("--handoff-meta") => handoff_meta = true,
            Some("--fix-port") => {
                let port = args.next().context("--fix-port needs a port")?;
                fix_ports.push(port.parse().context("--fix-port is not a port")?);
            }
            Some("--") => break,
            other => bail!("unexpected argument to {SUBCOMMAND}: {other:?}"),
        }
    }
    let out = out.context("--out is required")?;
    // Saved as an output of its own, so a cache hit can replay warnings.
    let stderr = stderr.context("--stderr is required")?;
    let program = expand(args.next().context("no program after `--`")?);

    // What the build scripts this unit uses printed, as flags and environment.
    let mut extra_args = Vec::new();
    if let Some(plan) = &plan {
        let mut applied = ProcessBuilder::new(&program);
        // Added to rather than replaced, and only what the command set.
        let dylib = paths::dylib_path_envvar();
        match env.iter().find(|(key, _)| key == dylib) {
            Some((_, value)) => applied.env(dylib, value),
            None => applied.env_remove(dylib),
        };
        plan.apply(&mut applied, &roots, &script_outputs)?;
        extra_args.extend(applied.get_args().cloned());
        for (key, value) in applied.get_envs() {
            let value = value.as_ref().and_then(|v| v.to_str());
            if let Some(value) = value {
                env.retain(|(k, _)| k != key);
                env.push((key.clone(), value.to_owned()));
            }
        }
    }

    // buck2 creates the parent of a directory output, not the directory.
    let made = if script {
        out.join(SCRIPT_OUT_DIR)
    } else {
        out.clone()
    };
    std::fs::create_dir_all(&made)
        .with_context(|| format!("failed to create `{}`", made.display()))?;
    if let Some(seed) = &seed {
        // Copies, not links: rustdoc rewrites the shared files in place, and
        // these are another action's output.
        copy_tree(seed, &out.join(DOC_HTML))?;
    }
    for crate_name in &linked {
        // Empty: rustdoc only asks whether it is there.
        paths::create_dir_all(out.join(DOC_HTML).join(crate_name))?;
    }

    // Given no PATH, the action's is bargo's, of the tools found on the shell's.
    let shell_path = if env.iter().any(|(key, _)| key == "PATH") {
        None
    } else {
        Some(path_file(project, PATH_FILE)?)
    };
    #[cfg(unix)]
    if let Some(shell) = &shell_path {
        let path = action_path(project, shell, &tools)?;
        env.push(("PATH".to_owned(), path));
    }
    #[cfg(not(unix))]
    anyhow::ensure!(tools.is_empty(), "tools on PATH need a Unix system");
    if !env.iter().any(|(key, _)| key == "HOME") {
        let home = path_file(project, HOME_FILE)?;
        if let Some(home) = home.to_str().filter(|home| !home.is_empty()) {
            env.push(("HOME".to_owned(), home.to_owned()));
        }
    }

    let sealed = sealed.filter(|_| cfg!(any(target_os = "macos", target_os = "linux")));
    // What a script may look at without it being recorded: its package, its
    // output, the other units' outputs, bargo's own files, and the toolchain.
    let mut given = Vec::new();
    let mut witness_log = None;
    let mut profile = None;
    if sealed.is_some() {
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
        given = vec![
            real(Path::new(cwd.as_deref().unwrap_or(root)))?,
            real(&out)?,
            real(&Path::new(project).join("buck-out"))?,
            // As given, if reached through a link.
            format!("{project}/buck-out"),
            format!("{project}/.bargo"),
        ];
        // Absent under remote execution, which gets its side files in the
        // environment.
        let side = Path::new(project).join(".bargo");
        if side.exists() {
            given.push(real(&side)?);
        }
        // Downloaded sources are named by version or commit, so Cargo.lock
        // fixes what is in them: recording what `cargo metadata` in a script
        // reads there would put every dependency's files in its key. Not
        // `bin`: what is installed there changes in place, so is learned.
        for dir in ["registry", "git"] {
            given.extend(home("CARGO_HOME", ".cargo").map(|cargo| format!("{cargo}/{dir}")));
        }
        given.extend(home("RUSTUP_HOME", ".rustup"));
        // Read by the system's libraries when a process starts.
        given.extend(var("HOME").map(|home| format!("{home}/.CFUserTextEncoding")));
        // The bargo `$CARGO` runs: never recorded (see `seal::is_bargo`), so
        // given, or a strict seal would deny a script that runs it.
        if let Ok(exe) = std::env::current_exe().and_then(|exe| exe.canonicalize())
            && let (Some(exe), Some(dir)) = (exe.to_str(), exe.parent())
        {
            given.push(exe.to_owned());
            given.extend(dir.join("Info.plist").to_str().map(str::to_owned));
        }
        let tmp = std::env::var_os("TMPDIR").and_then(|tmp| tmp.into_string().ok());
        given.extend(tmp);
        // A listed repository stands for its commit: what is under it, git's
        // to read as it likes, is covered.
        let git = format!("{root}/{}", super::learned::GIT_DIR);
        if reads.contains(&git) {
            given.push(git);
        }

        let path = var("PATH").map(|path| std::env::split_paths(path).collect::<Vec<_>>());
        let witness = format!("{project}/{}", seal::WITNESS_LIB);
        if strict {
            // Looking for a program looks at each directory on PATH. Finding
            // one there is another matter: reading it is denied like any file.
            let mut literals = reads.clone();
            let mut searched = Vec::new();
            for dir in path.unwrap_or_default() {
                let way = seal::resolution(&dir);
                searched.extend(way.passed);
                literals.extend(way.links);
            }
            // An allowed path that is a link, or is reached through one.
            for read in reads.iter().chain(&given) {
                let way = seal::resolution(Path::new(read));
                searched.extend(way.passed);
                literals.extend(way.links);
                literals.extend(way.end);
            }
            profile = Some(seal::profile(&given, &literals, &searched));
        } else if Path::new(&witness).exists() {
            let log = format!("{}/bargo-witness.log", real(&out)?);
            env.push((seal::WITNESS_LOAD_ENV.to_owned(), witness));
            env.push((seal::WITNESS_LOG_ENV.to_owned(), log.clone()));
            witness_log = Some(log);
        }
    }
    let confinable =
        cfg!(any(target_os = "linux", windows)) || cfg!(target_os = "macos") && sandbox_exec();
    // Windows lets actions write only their outputs, so there the crates
    // `cargo fix` fixes, which write the workspace's sources, run unconfined.
    let confined = confinable && !unconfined && !(cfg!(windows) && !fix_ports.is_empty());
    // `cargo fix` writes its fixes to the workspace's sources.
    let fixing = (!fix_ports.is_empty()).then_some(root);
    // Windows' are granted on the directories: see `restricted`.
    let writes = (confined && !cfg!(windows))
        .then(|| write_rules(project, fixing))
        .transpose()?;
    if cfg!(target_os = "macos")
        && let Some(writes) = writes.as_deref()
    {
        let profile = profile.get_or_insert_with(|| seal::ALLOW_ALL.to_owned());
        profile.push_str(&seal::confinement(writes, &fix_ports));
    }
    // The values bargo seals were read above, for this action alone: on
    // macOS the program reads none of them, its own or another's. Linux and
    // Windows confine writes only (see the README).
    if let Some(profile) = profile.as_mut() {
        let real = Path::new(project).canonicalize();
        let real = real.with_context(|| format!("failed to resolve `{project}`"))?;
        for project in [real.as_path(), Path::new(project)] {
            let sealed = super::secret_env::dir(project);
            let sealed = sealed
                .to_str()
                .context("bargo's project path is not UTF-8")?;
            profile.push_str(&seal::unreadable(sealed));
        }
    }
    #[cfg(windows)]
    let program = match confined {
        true => program,
        false => unlabelled(project, program)?,
    };
    let mut cmd = Command::new(match profile {
        Some(_) => seal::SANDBOX_EXEC,
        None => program.as_str(),
    });
    if let Some(profile) = profile {
        cmd.arg("-p").arg(profile);
        let dyld = env.iter().filter(|(key, _)| key.starts_with("DYLD_"));
        let dyld: Vec<_> = dyld.map(|(key, value)| format!("{key}={value}")).collect();
        // Strict denies bargo its own libraries, so the program runs without
        // them, and unwatched.
        if !dyld.is_empty() && !strict {
            let exe =
                std::env::current_exe().context("failed to find bargo to start the program")?;
            cmd.arg(exe).arg(EXEC).args(dyld).arg("--");
        }
        cmd.arg(&program);
    }
    #[cfg(unix)]
    let handoff = handoff.map(|unit| super::handoff::Handoff::new(project, unit, handoff_meta));
    #[cfg(not(unix))]
    let handoff: Option<std::convert::Infallible> = {
        anyhow::ensure!(
            handoff.is_none() && !handoff_meta,
            "`--handoff` needs a Unix system"
        );
        None
    };
    // rustc writes where the other action finds it, and copies from there.
    #[cfg(unix)]
    let into_slot = handoff
        .as_ref()
        .map(|h| (out.display().to_string(), h.out()));
    #[cfg(not(unix))]
    let into_slot: Option<(String, PathBuf)> = None;
    let into_slot = |arg: String| match &into_slot {
        Some((from, to)) => arg.replace(from, &to.display().to_string()),
        None => arg,
    };
    let mut all: Vec<OsString> = args.map(|a| into_slot(expand(a)).into()).collect();
    all.extend(extra_args);
    if !script {
        // Keeps the checkout's absolute paths out of debuginfo and `file!()`.
        // The last that matches wins: the project, often in the workspace,
        // after it; and cargo's own (`trim-paths`) after both.
        let ours = [root, project].map(|dir| format!("--remap-path-prefix={dir}=.").into());
        let cargo_s = all
            .iter()
            .position(|a| a.to_string_lossy().starts_with("--remap-path-prefix"));
        let at = cargo_s.unwrap_or(all.len());
        all.splice(at..at, ours);
    }
    let programs = leading_programs(&all);
    cmd.args(all.drain(..programs));
    match argfile_text(&all)?.filter(|_| !script) {
        Some(text) => {
            // In the action's own scratch, so it is not part of the output
            // and no other action shares it. buck2 always sets it.
            let scratch = std::env::var_os("BUCK_SCRATCH_PATH")
                .context("BUCK_SCRATCH_PATH is unset: is buck2 running this action?")?;
            let dir = Path::new(project).join(scratch);
            let file = dir.join("rustc.args");
            paths::create_dir_all(&dir)?;
            paths::write(&file, text)?;
            cmd.arg(format!("@{}", file.display()));
        }
        None => {
            cmd.args(all);
        }
    }
    // In the workspace, as cargo runs rustc, for its relative paths.
    cmd.current_dir(cwd.as_deref().unwrap_or(root));
    cmd.env_clear();
    // buck2 sets this per action; it is absolute, so it survives `--cwd`.
    cmd.envs(std::env::var_os("TMPDIR").map(|tmp| ("TMPDIR", tmp)));
    if cfg!(windows) {
        // What the system and rustc's search for MSVC's link.exe (vswhere,
        // the registry) need. Machine facts, like PATH: not in the key.
        cmd.envs(
            WINDOWS_ENV
                .iter()
                .filter_map(|key| Some((*key, std::env::var_os(key)?))),
        );
    }
    let unit = unit.map(String::as_str);
    let token = Token::take(Path::new(project), unit)?;
    let running = now();
    // Not in the action's command: set as the action runs.
    let makeflags = token.as_ref().map(Token::makeflags).transpose()?;
    // Windows builds have no jobserver (see `Jobserver::new`), and a confined
    // action may not make the one rustc would make itself.
    #[cfg(windows)]
    let (makeflags, _jobs) = if confined {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        let jobs = restricted::Jobs::new(u32::try_from(cpus - 1)?)?;
        (Some(jobs.makeflags()), Some(jobs))
    } else {
        (makeflags, None)
    };
    if let Some(makeflags) = makeflags {
        env.retain(|(key, _)| key != "CARGO_MAKEFLAGS");
        env.push(("CARGO_MAKEFLAGS".to_owned(), makeflags));
    }
    if script {
        // A script that runs `$CARGO` builds on the job queue: as a buck2
        // project it would sit inside this one's output.
        env.retain(|(key, _)| key != super::BACKEND_ENV);
        env.push((super::BACKEND_ENV.to_owned(), "cargo".to_owned()));
        // Confined, it could only fail to reach the network, where it asks
        // for nothing the build has not fetched: `cargo metadata` updating
        // the index, as substrate's wasm-builder runs it.
        if confined && !env.iter().any(|(key, _)| key == "CARGO_NET_OFFLINE") {
            env.push(("CARGO_NET_OFFLINE".to_owned(), "true".to_owned()));
        }
    } else if let Some((_, out_dir)) = env.iter_mut().find(|(key, _)| key == "OUT_DIR") {
        if let Some(view) = out_dir_view(Path::new(out_dir.as_str()), &roots)? {
            *out_dir = view.to_str().context("path is not UTF-8")?.to_owned();
        }
    }
    let script_out_dir = env
        .iter()
        .find(|(key, _)| script && key == "OUT_DIR")
        .map(|(_, dir)| dir.clone());
    if cfg!(windows) && confined {
        let target = env
            .iter()
            .find(|(key, _)| key == "TARGET")
            .map(|(_, t)| t.clone());
        let target = target.or_else(|| target_arg(cmd.get_args()));
        msvc_env(project, target.as_deref(), &mut env)?;
    }
    // Their own temporary directory, which they may write: in the action,
    // under buck2's own for it, inside `buck-out`, so made here.
    #[cfg(windows)]
    if confined {
        let temp = restricted::temp_dir();
        paths::create_dir_all(&temp)?;
        let temp = temp.to_str().context("temporary directory is not UTF-8")?;
        env.retain(|(key, _)| !["TMP", "TEMP"].iter().any(|k| key.eq_ignore_ascii_case(k)));
        env.extend(["TMP", "TEMP"].map(|key| (key.to_owned(), temp.to_owned())));
    }
    cmd.envs(env);
    cmd.stdin(Stdio::null());
    // Last: the wrapper itself is confined too, and has written all it
    // writes outside buck2's outputs.
    #[cfg(target_os = "linux")]
    let confined = match &writes {
        Some(writes) => landlock(writes, &fix_ports)? != RulesetStatus::NotEnforced,
        None => false,
    };
    let timing = || {
        // A library's full action only collects what rustc made: the
        // supervisor times rustc for it.
        let collected = handoff.is_some() && !handoff_meta;
        let Some(unit) = unit.filter(|_| !collected) else {
            return;
        };
        let line = format!("{unit}\t{started}\t{running}\t{}\n", now());
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(Path::new(project).join(TIMINGS));
        // Absent unless timings were asked for; a lost line only thins the report.
        if let Ok(mut file) = file {
            let _ = file.write_all(line.as_bytes());
        }
    };
    #[cfg(windows)]
    let ran = if confined {
        let output = restricted::output(&restricted::restriction()?, &cmd);
        drop(token);
        output.map(|output| Some((output, true)))
    } else {
        run_tool(&mut cmd, &out, project, handoff.as_ref(), token, unit)
    };
    #[cfg(not(windows))]
    let ran = run_tool(&mut cmd, &out, project, handoff.as_ref(), token, unit);
    let Some((mut output, show)) = ran.with_context(|| format!("failed to run `{program}`"))?
    else {
        timing();
        // Its diagnostics are the full action's to show and save.
        write(&stderr, b"")?;
        return Ok(0);
    };
    let denied = |text: &[u8]| {
        let text = String::from_utf8_lossy(text);
        DENIALS.iter().any(|denial| text.contains(denial))
    };
    let failed = !output.status.success();
    // A build script's failure always earns the note: scripts often swallow
    // the denial ("301 grammars failed to fetch"). A proc macro runs in rustc,
    // so there only a failure that shows a denial does, or every type error
    // would carry it.
    if confined && failed && (script || denied(&output.stderr) || denied(&output.stdout)) {
        output.stderr.extend_from_slice(CONFINED_NOTE.as_bytes());
    }
    timing();

    if let (Some(unit), Some(log)) = (sealed, &witness_log) {
        let seen = seal::witnessed(Path::new(log));
        // A path only checked is listed by a check of it or a read: a read
        // keys it by more than a check would.
        let listed = |path: &String| {
            reads.contains(path)
                || seal::checked(path).is_some_and(|bare| reads.iter().any(|r| r == bare))
        };
        let unlisted = seen.iter().filter(|path| {
            let bare = seal::checked(path).unwrap_or(path);
            !seal::given(bare, &given) && !listed(path) && !seal::is_bargo(Path::new(bare))
        });
        let mut unlisted: Vec<String> = unlisted.cloned().collect();
        if let Some(shell) = &shell_path {
            // A tool is sought by a check along PATH as much as by a run.
            let bare = seen
                .iter()
                .map(|path| seal::checked(path).unwrap_or(path).to_owned());
            unlisted.extend(sought_tools(&bare.collect(), &tools, shell));
        }
        if !unlisted.is_empty() {
            // Not kept: the command did not name these paths, so its cache
            // key says nothing about what is at them.
            let mut err = std::io::stderr().lock();
            for path in unlisted {
                let path = roots.unroot_str(&path);
                writeln!(err, "{}\t{unit}\t{path}", seal::UNLISTED)?;
            }
            // buck2 may keep a failed action's output: not a nested build's
            // target directory, whatever else.
            drop_caches(&out)?;
            return Ok(1);
        }
    }
    if let (Some(unit), Some(package)) = (&unit, package.filter(|_| output.status.success())) {
        let at = Path::new(cwd.as_deref().unwrap_or(root));
        let unlisted = outside_package(&out, at, &roots, Path::new(&package), &reads)?;
        if !unlisted.is_empty() {
            // As a script's: not kept, the command not naming them.
            let mut err = std::io::stderr().lock();
            for path in unlisted {
                writeln!(
                    err,
                    "{}\t{unit}\t{}",
                    seal::UNLISTED,
                    roots.unroot_str(&path)
                )?;
            }
            return Ok(1);
        }
    }
    unroot_dep_info(&out, &roots)?;
    if !output.status.success()
        && show
        && let Some(unit) = &unit
    {
        save_failure(project, unit, &output)?;
        if run_by_the_cache() {
            // Kept where bargo cannot look: said instead.
            writeln!(std::io::stderr().lock(), "{}", failure_line(unit, &output)?)?;
        }
    }
    if objects_dropped && output.status.success() {
        drop_objects(&out)?;
    }
    if dsym && output.status.success() {
        let at = Path::new(cwd.as_deref().unwrap_or(root));
        let path = cmd.get_envs().find(|(key, _)| *key == "PATH");
        make_dsyms(&out, at, path.and_then(|(_, path)| path))?;
        // In the `.dSYM` now, which a binary from the cache brings.
        drop_objects(&out)?;
    }
    if let Some(crate_name) = pages.filter(|_| output.status.success()) {
        split_pages(&out, crate_name)?;
    }
    if script {
        drop_caches(&out)?;
        unroot(&out, script_out_dir.as_deref(), &roots)?;
        // The script saw absolute paths; what is saved must not name the checkout.
        let stdout = save_stdout(&output.stdout, script_out_dir.as_deref(), &roots);
        write(&out.join(SCRIPT_STDOUT), &stdout)?;
        let mut err = std::io::stderr().lock();
        if output.status.success() {
            err.write_all(&output.stderr)?;
        } else {
            // buck2 keeps no output of a failed action, and the reason is
            // often on stdout: cc-rs reports a compiler's errors there.
            // Shown as cargo shows a failed script's output.
            err.write_all(b"--- stdout\n")?;
            err.write_all(&output.stdout)?;
            err.write_all(b"\n--- stderr\n")?;
            err.write_all(&output.stderr)?;
        }
        write(&stderr, &output.stderr)?;
    } else {
        if show {
            show_diagnostics(&output.stderr)?;
        }
        write(&stderr, &with_stdout(&output.stdout, &output.stderr)?)?;
    }
    Ok(output.status.code().unwrap_or(1))
}

/// The target a rustc command builds for, when it names one.
fn target_arg<'a>(args: impl Iterator<Item = &'a std::ffi::OsStr>) -> Option<String> {
    let mut args = args.map(|arg| arg.to_string_lossy());
    while let Some(arg) = args.next() {
        if arg == "--target" {
            return args.next().map(|target| target.into_owned());
        }
        if let Some(target) = arg.strip_prefix("--target=") {
            return Some(target.to_owned());
        }
    }
    None
}

/// Adds MSVC's environment for `target` (else the host) to `env`, as bargo
/// found it before the build ([`MSVC_FILE`]): its directories go before the
/// action's `PATH`. Set as the action runs, so not in its key.
fn msvc_env(
    project: &str,
    target: Option<&str>,
    env: &mut Vec<(String, String)>,
) -> CargoResult<()> {
    let file = Path::new(project).join(MSVC_FILE);
    let Ok(text) = std::fs::read_to_string(&file) else {
        return Ok(());
    };
    let mut found: Msvc =
        toml::from_str(&text).with_context(|| format!("failed to read `{}`", file.display()))?;
    let target = target.unwrap_or(&found.host).to_owned();
    let Some(vars) = found.targets.remove(&target) else {
        return Ok(());
    };
    for (key, value) in vars {
        let existing = env.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(&key));
        match existing {
            Some((_, path)) if key == "PATH" => *path = format!("{value};{path}"),
            Some((_, old)) => *old = value,
            None => env.push((key, value)),
        }
    }
    Ok(())
}

/// Runs `cmd`, or with a hand-off shares its rustc with the library's other
/// action: what it printed and whether to show it, or `None` when this is
/// the metadata action and its `.rmeta` is in `out`. `token` is given back
/// once the tool has ended, or goes with a rustc that outlives the action.
#[cfg(unix)]
fn run_tool(
    cmd: &mut Command,
    out: &Path,
    project: &str,
    handoff: Option<&super::handoff::Handoff>,
    token: Option<Token>,
    unit: Option<&str>,
) -> CargoResult<Option<(std::process::Output, bool)>> {
    use super::handoff::Handed;
    let Some(handoff) = handoff else {
        let output = cmd.output()?;
        drop(token);
        return Ok(Some((output, true)));
    };
    let take = || -> CargoResult<Option<(Token, String)>> {
        let Some(token) = Token::take(Path::new(project), unit)? else {
            return Ok(None);
        };
        let makeflags = token.makeflags()?;
        Ok(Some((token, makeflags)))
    };
    Ok(
        match handoff.run(cmd, out, project, token, take, Token::keep)? {
            Handed::Metadata => None,
            Handed::Ended { output, show } => Some((output, show)),
        },
    )
}

#[cfg(not(unix))]
fn run_tool(
    cmd: &mut Command,
    _out: &Path,
    _project: &str,
    _handoff: Option<&std::convert::Infallible>,
    token: Option<Token>,
    _unit: Option<&str>,
) -> CargoResult<Option<(std::process::Output, bool)>> {
    let output = cmd.output()?;
    drop(token);
    Ok(Some((output, true)))
}

/// What a denied program prints, in English: macOS's sandbox denies with
/// EPERM, Landlock with EACCES, Windows with its access errors, and a name
/// is looked up without the network. A note, so a miss in another language
/// costs only the note.
const DENIALS: [&str; 6] = [
    "Operation not permitted",
    "blocked by sandbox",
    "Permission denied",
    "resolve host",
    "Access is denied",
    "forbidden by its access permissions",
];

/// Whether macOS's `sandbox-exec`, which confines actions there, is here.
fn sandbox_exec() -> bool {
    Path::new(seal::SANDBOX_EXEC).exists()
}

/// Added to what a confined build script or compile (a proc macro) that
/// failed printed, when it shows a denial: neither says why it wanted what
/// was denied.
const CONFINED_NOTE: &str = "\nnote: bargo ran it without the network, and able to write only to \
                             the build's own directories\n\
                             help: if it needs more, and you trust it, name its package in \
                             BARGO_UNCONFINED, as `-p` does: what it builds then is kept \
                             apart from confined builds'\n";

/// Where a confined action may write, for [`seal::confinement`], in order,
/// later rules winning: the system's temporary directory; the workspace when
/// `fixing` it, but not its repository; never bargo's project, whose files
/// start every action, except buck2's outputs, its scratch and per-action
/// temporary directories among them.
fn write_rules(project: &str, fixing: Option<&str>) -> CargoResult<Vec<Write>> {
    let project = Path::new(project);
    let mut writes = vec![Write::Allow(resolve(Path::new("/tmp"))?)];
    // buck2 sets it per action.
    #[expect(
        clippy::disallowed_methods,
        reason = "an action has no `GlobalContext`: buck2 sets its environment"
    )]
    let tmp = std::env::var_os("TMPDIR").map(PathBuf::from);
    if let Some(tmp) = tmp {
        writes.push(Write::Allow(resolve(&tmp)?));
    }
    if let Some(workspace) = fixing.map(Path::new) {
        writes.push(Write::Allow(resolve(workspace)?));
        writes.push(Write::Deny(resolve(&workspace.join(".git"))?));
    }
    writes.push(Write::Deny(resolve(project)?));
    writes.push(Write::Allow(resolve(&project.join("buck-out"))?));
    writes.dedup();
    Ok(writes)
}

/// `path` with every link resolved, as the kernel sees it: when it does not
/// exist yet, its parent's, so a rule for it still matches once it does.
fn resolve(path: &Path) -> CargoResult<String> {
    let failed = || format!("failed to resolve `{}`", path.display());
    let real = match path.canonicalize() {
        Ok(real) => real,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) else {
                return Err(err).with_context(failed);
            };
            PathBuf::from(resolve(parent)?).join(leaf)
        }
        Err(err) => return Err(err).with_context(failed),
    };
    real.into_os_string()
        .into_string()
        .map_err(|_| anyhow::format_err!("`{}` is not UTF-8", path.display()))
}

/// The paths `writes` lets be written, for Landlock, which only allows: a
/// directory allowed with a later denied path inside stands for its other
/// entries, links among them left out, as Landlock would follow them; one
/// with a later denied ancestor is not allowed.
#[cfg_attr(not(any(target_os = "linux", test)), expect(dead_code))]
fn allowed(writes: &[Write]) -> Vec<PathBuf> {
    fn expand(path: &Path, denied: &[&Path], allowed: &mut Vec<PathBuf>) {
        if denied.iter().any(|denied| path.starts_with(denied)) {
            return;
        }
        if !denied.iter().any(|denied| denied.starts_with(path)) {
            allowed.push(path.to_owned());
            return;
        }
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
            let link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
            if !link {
                expand(&entry.path(), denied, allowed);
            }
        }
    }
    let mut allowed = Vec::new();
    for (at, write) in writes.iter().enumerate() {
        let Write::Allow(path) = write else {
            continue;
        };
        let later = writes[at + 1..].iter().filter_map(|write| match write {
            Write::Deny(path) => Some(Path::new(path.as_str())),
            Write::Allow(_) => None,
        });
        expand(Path::new(path), &later.collect::<Vec<_>>(), &mut allowed);
    }
    allowed
}

/// Why actions here would run unconfined, wholly or in part, for bargo to
/// warn once per build: the wrappers fall back to running them unconfined
/// rather than fail.
pub(super) enum Unconfined {
    #[cfg_attr(windows, expect(dead_code, reason = "Windows always confines"))]
    Wholly(String),
    /// With what would confine them fully.
    #[cfg_attr(
        not(any(target_os = "linux", windows)),
        expect(dead_code, reason = "Landlock and Windows alone are partial")
    )]
    Partly { why: String, help: &'static str },
}

pub(super) fn unconfinable() -> Option<Unconfined> {
    #[cfg(target_os = "macos")]
    let why = {
        (!sandbox_exec())
            .then(|| Unconfined::Wholly(format!("`{}` is missing", seal::SANDBOX_EXEC)))
    };
    #[cfg(target_os = "linux")]
    let why = landlock_gaps();
    #[cfg(windows)]
    let why = Some(Unconfined::Partly {
        why: "on Windows bargo confines only their writes: a build script or proc macro \
              can still read what you can, and use the network"
            .to_owned(),
        help: "build in WSL2, where bargo confines them as on Linux",
    });
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let why = Some(Unconfined::Wholly(
        "bargo confines actions only on macOS, Linux and Windows".to_owned(),
    ));
    why
}

/// What this kernel's Landlock leaves unconfined of what [`landlock`] asks
/// for: the probe asks for each as a hard requirement, as the `landlock`
/// crate otherwise degrades without a word. Device ioctls (Linux 6.10) are
/// asked for but not reported: no write goes through them.
#[cfg(target_os = "linux")]
fn landlock_gaps() -> Option<Unconfined> {
    let hard = || Ruleset::default().set_compatibility(CompatLevel::HardRequirement);
    let writes = hard().handle_access(AccessFs::from_write(ABI::V1));
    if writes.and_then(|ruleset| ruleset.create()).is_err() {
        return Some(Unconfined::Wholly(
            "this kernel's Landlock confines nothing\n\
             note: Landlock needs Linux 5.13 or later, with `landlock` among its \
             security modules (`lsm=`), and a container whose seccomp filter lets it through"
                .to_owned(),
        ));
    }
    let truncate = hard().handle_access(AccessFs::Truncate);
    let tcp = hard().handle_access(AccessNet::BindTcp | AccessNet::ConnectTcp);
    let gaps = [
        (
            truncate.and_then(|ruleset| ruleset.create()).is_err(),
            "truncating files (Linux 6.2)",
        ),
        (
            tcp.and_then(|ruleset| ruleset.create()).is_err(),
            "the network (Linux 6.7)",
        ),
    ];
    let missing: Vec<&str> = gaps
        .iter()
        .filter(|(gap, _)| *gap)
        .map(|(_, what)| *what)
        .collect();
    (!missing.is_empty()).then(|| Unconfined::Partly {
        why: format!(
            "this kernel's Landlock confines writes, but not {}",
            missing.join(", nor ")
        ),
        help: "a newer kernel confines them fully",
    })
}

/// Confines this wrapper, and so the program it starts, as
/// [`seal::confinement`] does on macOS, as far as the kernel's Landlock
/// goes: writes as [`allowed`]; TCP connections only to `ports`, and no
/// listening (Linux 6.7 on). Not confined: UDP, and sockets that are files.
/// Not enforced, when the kernel's Landlock confines nothing.
#[cfg(target_os = "linux")]
fn landlock(writes: &[Write], ports: &[u16]) -> CargoResult<RulesetStatus> {
    let abi = ABI::V5;
    let write = AccessFs::from_write(abi);
    // Listening too: a script could serve forged results at the cache's
    // port while the cache is down.
    let tcp = AccessNet::BindTcp | AccessNet::ConnectTcp;
    let failed = "failed to set up Landlock to confine the action";
    let mut ruleset = Ruleset::default()
        .handle_access(write)
        .and_then(|ruleset| ruleset.handle_access(tcp))
        .and_then(|ruleset| ruleset.create())
        .context(failed)?;
    // `/dev/null`, terminals and the descriptors a process is handed.
    for path in allowed(writes).into_iter().chain([PathBuf::from("/dev")]) {
        let access = match path.is_dir() {
            true => write,
            false => write & AccessFs::from_file(abi),
        };
        let fd = match PathFd::new(&path) {
            Ok(fd) => fd,
            // Gone since it was listed: nothing to allow.
            Err(PathFdError::OpenCall { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                continue;
            }
            Err(err) => return Err(err).context(failed),
        };
        let rule = PathBeneath::new(fd, access);
        ruleset = ruleset
            .add_rule(rule)
            .with_context(|| format!("{failed}: cannot allow writing `{}`", path.display()))?;
    }
    for port in ports {
        let rule = NetPort::new(*port, AccessNet::ConnectTcp);
        ruleset = ruleset
            .add_rule(rule)
            .with_context(|| format!("{failed}: cannot allow port {port}"))?;
    }
    let status = ruleset.restrict_self().context(failed)?;
    Ok(status.ruleset)
}

/// [`EXEC`]: sets the `DYLD_*` variables and becomes the program.
fn exec(mut args: impl Iterator<Item = OsString>) -> CargoResult<i32> {
    let mut vars = Vec::new();
    for arg in args.by_ref().take_while(|arg| arg != "--") {
        let arg = arg
            .into_string()
            .map_err(|a| anyhow::format_err!("non-UTF-8 argument to {EXEC}: {a:?}"))?;
        let (key, value) = arg
            .split_once('=')
            .with_context(|| format!("{EXEC} needs NAME=VALUE, not `{arg}`"))?;
        vars.push((key.to_owned(), value.to_owned()));
    }
    let program = args
        .next()
        .with_context(|| format!("no program after `{EXEC} --`"))?;
    let mut cmd = Command::new(&program);
    cmd.args(args).envs(vars);
    #[cfg(unix)]
    let err = cmd.exec();
    #[cfg(not(unix))]
    let err = std::io::Error::other("only macOS's sandbox-exec starts programs this way");
    Err(err).with_context(|| format!("failed to run `{}`", program.to_string_lossy()))
}

/// Where a documentation unit has rustdoc write, under its output: the files
/// shared by every crate (search index, crate list, trait implementors).
pub(super) const DOC_HTML: &str = "html";
/// Where a documentation unit keeps its crate's own pages, moved out of
/// [`DOC_HTML`] so that the next unit is seeded with the shared files alone.
pub(super) const DOC_PAGES: &str = "pages";
/// Where rustdoc writes a crate's cross-crate information when it documents
/// crates apart, for a final run to merge.
pub(super) const DOC_PARTS: &str = "parts";

/// Moves `crate_name`'s pages and source pages from [`DOC_HTML`] to [`DOC_PAGES`].
fn split_pages(out: &Path, crate_name: &str) -> CargoResult<()> {
    let html = out.join(DOC_HTML);
    let pages = out.join(DOC_PAGES);
    for dir in [PathBuf::from(crate_name), Path::new("src").join(crate_name)] {
        let from = html.join(&dir);
        if from.exists() {
            let to = pages.join(&dir);
            paths::create_dir_all(to.parent().expect("pages are in a directory"))?;
            std::fs::rename(&from, &to).with_context(|| {
                format!("failed to move `{}` to `{}`", from.display(), to.display())
            })?;
        }
    }
    // rustdoc's lock: nothing reads it, and it would differ by nothing but
    // existing.
    let _ = std::fs::remove_file(html.join(".lock"));
    Ok(())
}

/// Copies the files under `from` into `to`, creating directories as needed.
/// Sorted, so a failure part way always leaves the same files.
pub(super) fn copy_tree(from: &Path, to: &Path) -> CargoResult<()> {
    for entry in walkdir::WalkDir::new(from).sort_by_file_name() {
        let entry = entry.with_context(|| format!("failed to read `{}`", from.display()))?;
        let rel = entry
            .path()
            .strip_prefix(from)
            .expect("walkdir yields paths under its root");
        let dst = to.join(rel);
        if entry.file_type().is_dir() {
            paths::create_dir_all(&dst)?;
        } else if entry.file_name() != ".lock" {
            if dst.exists() {
                paths::remove_file(&dst)?;
            }
            std::fs::copy(entry.path(), &dst).with_context(|| {
                format!(
                    "failed to copy `{}` to `{}`",
                    entry.path().display(),
                    dst.display()
                )
            })?;
        }
    }
    Ok(())
}

/// rustc's `stderr` with its `stdout` before it, each line of that marked
/// with [`STDOUT_LINE`]: what a proc macro prints, which cargo passes on to
/// its own stdout, comes back with a cache hit like the diagnostics do.
pub(super) fn with_stdout(stdout: &[u8], stderr: &[u8]) -> CargoResult<Vec<u8>> {
    let mut saved = Vec::with_capacity(stdout.len() + stderr.len());
    for line in String::from_utf8_lossy(stdout).lines() {
        serde_json::to_writer(&mut saved, &serde_json::json!({ STDOUT_LINE: line }))?;
        saved.push(b'\n');
    }
    saved.extend_from_slice(stderr);
    Ok(saved)
}

/// Keeps what a failed action printed and how it ended, for bargo to report
/// as cargo would: buck2 keeps no output of a failed action.
fn save_failure(project: &str, unit: &str, output: &std::process::Output) -> CargoResult<()> {
    let status = raw_status(output.status);
    write_failure(
        Path::new(project),
        unit,
        &output.stdout,
        &output.stderr,
        status,
    )
}

fn write_failure(
    project: &Path,
    unit: &str,
    stdout: &[u8],
    stderr: &[u8],
    status: i64,
) -> CargoResult<()> {
    let failed = project.join(FAILED);
    paths::create_dir_all(&failed)?;
    write(&failed.join(format!("{unit}.{STDOUT}")), stdout)?;
    write(&failed.join(format!("{unit}.{STDERR}")), stderr)?;
    write(
        &failed.join(format!("{unit}.{STATUS}")),
        status.to_string().as_bytes(),
    )
}

/// Starts a line of an action's output carrying its failure, when it ran
/// where bargo cannot read what [`save_failure`] kept: a cache that executes
/// returns no output of a failed action, only what it printed.
pub(super) const FAILURE_LINE: &str = "bargo-failed\t";

/// The longest [`FAILURE_LINE`]: under the 64 KiB EarthBuild keeps of a
/// step's output, with room for what else the action printed.
const FAILURE_LINE_MAX: usize = 48 << 10;

/// `output`'s failure as one [`FAILURE_LINE`] of at most [`FAILURE_LINE_MAX`]
/// bytes: a longer stream loses its middle, as its start holds the first
/// error and its end the summary. Not byte for byte: output that is not
/// UTF-8 is read lossily.
fn failure_line(unit: &str, output: &std::process::Output) -> CargoResult<String> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Escaping can grow text up to six times, so shrink until it fits.
    let mut keep = FAILURE_LINE_MAX / 2;
    loop {
        let failure = serde_json::json!({
            "unit": unit,
            "status": raw_status(output.status),
            "stdout": snip(&stdout, keep),
            "stderr": snip(&stderr, keep),
        });
        let line = format!("{FAILURE_LINE}{failure}");
        if line.len() <= FAILURE_LINE_MAX || keep == 0 {
            return Ok(line);
        }
        keep /= 2;
    }
}

/// `text` with its middle cut out when it is longer than `keep` bytes.
fn snip(text: &str, keep: usize) -> std::borrow::Cow<'_, str> {
    if text.len() <= keep {
        return text.into();
    }
    let head = text.floor_char_boundary(keep / 2);
    let tail = text.ceil_char_boundary(text.len() - keep / 2);
    let snipped = tail - head;
    format!(
        "{}[... {snipped} bytes snipped ...]{}",
        &text[..head],
        &text[tail..]
    )
    .into()
}

/// Keeps every failure that buck2's `output` reports in a [`FAILURE_LINE`]
/// in `project`, as [`save_failure`] would have. A failing script's output
/// is in `output` too, so a line is taken only at a line's start (past
/// buck2's indent), well formed and for a unit of this build (`built`);
/// what looked like a report and was not is returned, to be said.
pub(super) fn restore_failures(
    project: &Path,
    output: &str,
    built: impl Fn(&str) -> bool,
) -> CargoResult<Vec<anyhow::Error>> {
    #[derive(serde::Deserialize)]
    struct Failure {
        unit: String,
        status: i64,
        stdout: String,
        stderr: String,
    }
    let parse = |report: &str| -> CargoResult<Failure> {
        let f: Failure = serde_json::from_str(report).context("a failed action's report")?;
        // A file name: what the action printed must not choose a path.
        let named = f
            .unit
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if !named || f.unit.is_empty() || f.unit.starts_with('.') || !built(&f.unit) {
            bail!(
                "a failed action's report names `{}`, not a unit of this build",
                f.unit
            );
        }
        Ok(f)
    };
    let mut skipped = Vec::new();
    // buck2 prints a failure once and again in its summary: twice is once.
    for line in output.lines() {
        let Some(report) = line.trim_start().strip_prefix(FAILURE_LINE) else {
            continue;
        };
        match parse(report) {
            Ok(f) => write_failure(
                project,
                &f.unit,
                f.stdout.as_bytes(),
                f.stderr.as_bytes(),
                f.status,
            )?,
            Err(e) => skipped.push(e),
        }
    }
    Ok(skipped)
}

/// `status` as the operating system reported it, from which
/// [`ExitStatusExt::from_raw`](std::os::unix::process::ExitStatusExt::from_raw)
/// rebuilds it.
#[cfg(unix)]
fn raw_status(status: std::process::ExitStatus) -> i64 {
    use std::os::unix::process::ExitStatusExt as _;
    status.into_raw().into()
}

#[cfg(windows)]
fn raw_status(status: std::process::ExitStatus) -> i64 {
    // Windows has no `into_raw`: the code is the whole status, and its bits
    // are the `u32` that `ExitStatusExt::from_raw` takes back.
    let code = status.code().unwrap_or(1);
    u32::from_ne_bytes(code.to_ne_bytes()).into()
}

/// `program`, or where it lies in `buck-out` a copy of it outside, which an
/// action let out runs: Windows starts a program at the lower of its
/// parent's integrity level and its file's label, and what confined actions
/// build in `buck-out` is labelled Low, which may not write the user's files.
/// A file bargo writes anew takes no label.
#[cfg(windows)]
#[expect(
    clippy::disallowed_methods,
    reason = "the wrapper runs without a `GlobalContext` to read the environment through"
)]
fn unlabelled(project: &str, program: String) -> CargoResult<String> {
    let mut at = Path::new(project).join(&program);
    if !at.starts_with(Path::new(project).join("buck-out")) {
        return Ok(program);
    }
    // Named without `.exe`, which Windows adds when it starts a program.
    if !at.exists() && at.extension().is_none() {
        at.as_mut_os_string().push(std::env::consts::EXE_SUFFIX);
    }
    let file = at.file_name().context("a program has a name")?;
    // One directory an action's, as its scratch is.
    let scratch = std::env::var("BUCK_SCRATCH_PATH").unwrap_or_default();
    let dir = Path::new(project)
        .join(".bargo/unlabelled")
        .join(Sha256::new().update(scratch.as_bytes()).finish_hex());
    paths::create_dir_all(&dir)?;
    let copy = dir.join(file);
    paths::write(&copy, paths::read_bytes(&at)?)?;
    Ok(copy
        .to_str()
        .context("program path is not UTF-8")?
        .to_owned())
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
pub(super) fn replace(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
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

/// Removes the cache directories a script left in its output, such as the
/// target directory of a build it ran, which cargo marks with a
/// [`CACHEDIR.TAG`](https://bford.info/cachedir/). They are what its result
/// was made from, not its result, and can be large.
fn drop_caches(out: &Path) -> CargoResult<()> {
    let mut walk = walkdir::WalkDir::new(out).into_iter();
    while let Some(entry) = walk.next() {
        let entry = entry?;
        if entry.file_type().is_dir() && entry.path().join("CACHEDIR.TAG").is_file() {
            walk.skip_current_dir();
            paths::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// Text files a script wrote that name its `OUT_DIR` or the checkout, with
/// [`OUT_DIR`] and [`ROOT`] in their place, so that its result is the same in
/// every checkout. Generated code often names a file it includes by absolute
/// path, as substrate-wasm-builder's `wasm_binary.rs` does; [`out_dir_view`]
/// puts the paths back.
/// What a script printed, as saved: its `OUT_DIR` as [`OUT_DIR`], then the
/// checkout's paths as placeholders. buck2 may run an action in a scratch
/// directory and keep its output elsewhere, so a `DEP_*_ROOT` saved as the
/// script printed it names a directory that is gone.
pub(super) fn save_stdout(stdout: &[u8], out_dir: Option<&str>, roots: &Roots) -> Vec<u8> {
    let stdout = match out_dir {
        // `OUT_DIR` first: it is inside the project.
        Some(dir) => unroot_path(stdout, dir, OUT_DIR),
        None => stdout.to_vec(),
    };
    roots.unroot(&stdout)
}

/// What [`save_stdout`] saved, with `out_dir`, where the script's `OUT_DIR`
/// is now, and this checkout's paths put back.
pub(super) fn load_stdout(saved: &[u8], out_dir: &Path, roots: &Roots) -> CargoResult<Vec<u8>> {
    let out_dir = out_dir.to_str().context("path is not UTF-8")?;
    Ok(roots.expand(&root_path(saved, OUT_DIR, out_dir)))
}

fn unroot(out: &Path, out_dir: Option<&str>, roots: &Roots) -> CargoResult<()> {
    for entry in walkdir::WalkDir::new(out) {
        let entry = entry?;
        if !entry.file_type().is_file() || entry.metadata()?.len() > MAX_TEXT {
            continue;
        }
        let bytes = paths::read_bytes(entry.path())?;
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        // Not only the checkout: under a cache that executes the project is
        // `/`, never replaced, and a file may name only the unit's output.
        let own = out_dir.map(|dir| unit_out(dir).unwrap_or(dir));
        let names_own = own.is_some_and(|own| {
            text.contains(own) || escaped(own).is_some_and(|e| text.contains(&e))
        });
        if names_own || roots.named_in(text) {
            paths::write(entry.path(), unroot_text(text, out_dir, roots))?;
        }
    }
    Ok(())
}

/// rustc's dep-info in `out`, with the checkout's paths as placeholders. It
/// names outputs and sources by absolute path: kept as written, a crate built
/// again in another checkout differs from the cached one, and so does every
/// dependent's key. Read only in the action, by [`outside_package`], before.
fn unroot_dep_info(out: &Path, roots: &Roots) -> CargoResult<()> {
    for entry in std::fs::read_dir(out)? {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "d") || !path.is_file() {
            continue;
        }
        let text = paths::read(&path)?;
        if roots.named_in(&text) {
            paths::write(&path, roots.unroot_str(&text))?;
        }
    }
    Ok(())
}

/// Larger files are left as they are: generated code is small.
const MAX_TEXT: u64 = 4 << 20;

/// Past this many bytes of arguments rustc gets them in an `@argfile`:
/// Windows refuses a command line over 32 KiB (os error 206).
const ARGFILE_OVER: usize = 24 << 10;

/// How many arguments come before the first flag: the programs a wrapper
/// such as clippy-driver runs (`clippy-driver <rustc> <flags>`), which it
/// reads from its command line, not from an argfile.
fn leading_programs(args: &[OsString]) -> usize {
    args.iter()
        .take_while(|a| !a.to_string_lossy().starts_with('-'))
        .count()
}

/// The text of an `@argfile` for `args`, one argument a line, if they are
/// too long for a command line.
fn argfile_text(args: &[OsString]) -> CargoResult<Option<String>> {
    let len: usize = args.iter().map(|a| a.len() + 1).sum();
    if len <= ARGFILE_OVER {
        return Ok(None);
    }
    let args = args
        .iter()
        .map(|a| a.to_str().context("an argument to rustc is not UTF-8"))
        .collect::<CargoResult<Vec<_>>>()?;
    if let Some(bad) = args.iter().find(|a| a.contains('\n')) {
        bail!(
            "the arguments to rustc are {len} bytes, too many for a command line, \
             and `{bad}` holds a newline, which an argfile cannot"
        );
    }
    Ok(Some(args.join("\n")))
}

/// A script's `OUT_DIR` as this checkout sees it: if a file in it names
/// [`ROOT`] or [`OUT_DIR`], a copy of the directory with the paths put back in
/// those files (`OUT_DIR` as the copy itself) and links to the rest. `None`
/// if no file needs it.
///
/// The copy is in [`OUT_DIRS`], named by what it is made from, so that both
/// of a pipelined library's actions see `OUT_DIR` at one path: a path in
/// generated code is in the crate's hash, and a dependent compiled against
/// one action's metadata must link with the other's library. Made once,
/// whole, by renaming it into place, so the two may race to make it.
fn out_dir_view(out_dir: &Path, roots: &Roots) -> CargoResult<Option<PathBuf>> {
    let named = |path: &Path| -> CargoResult<Option<String>> {
        if std::fs::metadata(path)?.len() > MAX_TEXT {
            return Ok(None);
        }
        let bytes = paths::read_bytes(path)?;
        // Every placeholder, escaped or not, starts so.
        Ok(String::from_utf8(bytes)
            .ok()
            .filter(|t| t.contains("@BARGO_")))
    };
    let mut files: Vec<_> = walkdir::WalkDir::new(out_dir)
        .into_iter()
        .collect::<Result<_, _>>()?;
    files.sort_by(|a, b| a.path().cmp(b.path()));
    let mut hash = Sha256::new();
    for part in [
        out_dir.as_os_str().as_encoded_bytes(),
        roots.project.as_bytes(),
        roots.workspace.as_bytes(),
    ] {
        hash.update(part).update(b"\0");
    }
    let mut with_placeholders = Vec::new();
    for entry in files.iter().filter(|e| e.file_type().is_file()) {
        if let Some(text) = named(entry.path())? {
            let relative = entry.path().strip_prefix(out_dir)?;
            hash.update(relative.as_os_str().as_encoded_bytes())
                .update(b"\0");
            hash.update(text.as_bytes()).update(b"\0");
            with_placeholders.push((entry.path(), text));
        }
    }
    if with_placeholders.is_empty() {
        return Ok(None);
    }
    let dirs = Path::new(&roots.project).join(OUT_DIRS);
    let name = hash.finish_hex();
    let view = dirs.join(&name);
    if view.is_dir() {
        return Ok(Some(view));
    }
    let view_str = view.to_str().context("path is not UTF-8")?;
    let unit = unit_out(out_dir.to_str().context("path is not UTF-8")?);
    let making = dirs.join(format!("{name}.{}", std::process::id()));
    if making.exists() {
        paths::remove_dir_all(&making)?;
    }
    for entry in &files {
        let relative = entry.path().strip_prefix(out_dir)?;
        let here = making.join(relative);
        if entry.file_type().is_dir() {
            paths::create_dir_all(&here)?;
        } else if let Some((_, text)) = with_placeholders.iter().find(|(p, _)| *p == entry.path()) {
            paths::write(&here, root_text(text, view_str, unit, roots))?;
        } else {
            // Windows allows symlinks only with developer mode or as admin.
            super::symlink_file(entry.path(), &here)
                .or_else(|_| std::fs::copy(entry.path(), &here).map(drop))
                .with_context(|| format!("failed to link `{}`", here.display()))?;
        }
    }
    let mut renamed = std::fs::rename(&making, &view);
    // Windows refuses a rename while something, a virus scanner or the
    // indexer, has a file in the directory open; a moment later it allows it.
    for _ in 0..20 {
        match &renamed {
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied => {
                if view.is_dir() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                renamed = std::fs::rename(&making, &view);
            }
            _ => break,
        }
    }
    if let Err(error) = renamed {
        // The other action of the pair made it first: the same, from the same.
        paths::remove_dir_all(&making)?;
        if !view.is_dir() {
            return Err(error).with_context(|| format!("failed to make `{}`", view.display()));
        }
    }
    Ok(Some(view))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    /// A cache that executes runs an action with buck2's project at `/`:
    /// that is no path to unroot, or every `/` in a generated file would be.
    #[test]
    fn a_project_at_the_root_is_not_unrooted() {
        let roots = Roots {
            project: "/".to_owned(),
            workspace: "/w".to_owned(),
        };
        let text = "// GENERATED from /w/src/x.isle in /buck-out/v2";
        assert_eq!(
            roots.unroot_str(text),
            format!("// GENERATED from {ROOT}/src/x.isle in /buck-out/v2")
        );
        assert!(!roots.named_in("// no path here"));
    }

    /// A cache that executes runs an action where bargo cannot read the
    /// files it keeps of a failure, so the failure travels as a line of its
    /// output, and becomes the same files.
    #[cfg(unix)]
    #[test]
    fn a_failure_printed_as_a_line_is_the_failure_saved() {
        use std::os::unix::process::ExitStatusExt as _;
        let output = std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: b"out\nline two\n".to_vec(),
            stderr: b"{\"rendered\":\"error[E0425]: x\\n\"}\n".to_vec(),
        };
        let saved = tempfile::tempdir().unwrap();
        let carried = tempfile::tempdir().unwrap();
        let saved_at = saved.path().to_str().unwrap();
        save_failure(saved_at, "u", &output).unwrap();
        let line = failure_line("u", &output).unwrap();
        assert!(!line.contains('\n'), "one line: {line}");
        let skipped = restore_failures(carried.path(), &line, |_| true).unwrap();
        assert!(skipped.is_empty(), "{skipped:?}");
        for file in [STDOUT, STDERR, STATUS] {
            let name = format!("u.{file}");
            let read = |at: &Path| std::fs::read(at.join(FAILED).join(&name)).unwrap();
            assert_eq!(read(saved.path()), read(carried.path()), "{name}");
        }
    }

    /// A side file's value passes through a buckconfig, which trims and
    /// interpolates text: it travels as hex, so every byte survives.
    #[test]
    fn a_side_value_carries_any_bytes() {
        for bytes in [&b""[..], b"a b ", b"$(config x.y)", b"\xff\n/bin"] {
            let value = side_value(bytes);
            assert!(!value.is_empty(), "set even when empty");
            assert!(
                value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b':')
            );
            assert_eq!(side_bytes(value.as_ref()).unwrap(), bytes);
        }
        assert!(side_bytes("ff".as_ref()).is_err());
    }

    /// EarthBuild cuts a step's output at 64 KiB: a longer report would be
    /// cut short and not parse. The start holds the first error, the end
    /// cargo's summary, so the middle goes.
    #[cfg(unix)]
    #[test]
    fn a_long_failure_is_snipped_in_the_middle() {
        use std::os::unix::process::ExitStatusExt as _;
        let mut stderr = b"FIRST ".to_vec();
        stderr.extend(std::iter::repeat_n(b"\xc3\xa9\n".as_slice(), 50_000).flatten());
        stderr.extend_from_slice(b" LAST");
        let output = std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: vec![b'"'; 100_000],
            stderr,
        };
        let line = failure_line("u", &output).unwrap();
        assert!(line.len() <= FAILURE_LINE_MAX, "{} bytes", line.len());
        let carried = tempfile::tempdir().unwrap();
        restore_failures(carried.path(), &line, |_| true).unwrap();
        let stderr = std::fs::read_to_string(carried.path().join(FAILED).join("u.stderr")).unwrap();
        assert!(stderr.starts_with("FIRST é"), "{}", &stderr[..20]);
        assert!(stderr.ends_with("é\n LAST"));
        assert!(stderr.contains(" bytes snipped ...]"));
        let stdout = std::fs::read_to_string(carried.path().join(FAILED).join("u.stdout")).unwrap();
        assert!(stdout.contains(" bytes snipped ...]"));
    }

    /// A failing script's output passes through to buck2's, so a line that
    /// looks like a report may not be one: only a well-formed report, at the
    /// start of a line, for a unit of this build, is kept; the rest is said.
    #[cfg(unix)]
    #[test]
    fn only_reports_of_this_build_s_units_are_kept() {
        use std::os::unix::process::ExitStatusExt as _;
        let failed = |unit| std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: format!("error from {unit}\n").into_bytes(),
        };
        let line = |unit| failure_line(unit, &failed(unit)).unwrap();
        let mut output = vec![
            format!("    {}", line("u")),
            format!("{FAILURE_LINE}junk"),
            format!("x {}", line("v")),
            line("other"),
            line("u"),
        ];
        output.extend(["../x", "a/b", ".h", ""].map(line));
        let project = tempfile::tempdir().unwrap();
        let built = |unit: &str| ["u", "v", "../x", "a/b", ".h", ""].contains(&unit);
        let skipped = restore_failures(project.path(), &output.join("\n"), built).unwrap();
        assert_eq!(skipped.len(), 6, "{skipped:?}");
        let mut kept: Vec<_> = std::fs::read_dir(project.path().join(FAILED))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        kept.sort();
        assert_eq!(kept, ["u.status", "u.stderr", "u.stdout"]);
    }

    #[test]
    fn tool_name_is_one_link_in_the_action_s_bin() {
        assert_eq!(tool_name("@PATH@/cc"), Some("cc"));
        assert_eq!(
            tool_name("@PATH@/x86_64-linux-gnu-gcc"),
            Some("x86_64-linux-gnu-gcc")
        );
        for read in [
            "@PATH@",
            "@PATH@/",
            "@PATH@/.",
            "@PATH@/..",
            "@PATH@/a/b",
            "@PATH@x",
            "/usr/bin/cc",
            "@PATH@/a\nb",
            "@PATH@/a=b",
        ] {
            assert_eq!(tool_name(read), None, "{read:?}");
        }
    }

    #[test]
    fn msvc_env_comes_from_the_toml_bargo_wrote() {
        let project = std::env::temp_dir().join(format!("bargo-msvc-{}", std::process::id()));
        let vars = |path: &str| {
            BTreeMap::from([
                ("LIB".to_owned(), r"C:\VC\lib".to_owned()),
                ("PATH".to_owned(), path.to_owned()),
            ])
        };
        let msvc = Msvc {
            host: "x86_64-pc-windows-msvc".to_owned(),
            targets: BTreeMap::from([
                ("x86_64-pc-windows-msvc".to_owned(), vars(r"C:\VC\bin")),
                ("aarch64-pc-windows-msvc".to_owned(), vars(r"C:\VC\arm")),
            ]),
        };
        let file = project.join(MSVC_FILE);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, toml::to_string(&msvc).unwrap()).unwrap();
        let project = project.to_str().unwrap();

        let mut env = vec![("PATH".to_owned(), r"C:\mine".to_owned())];
        msvc_env(project, None, &mut env).unwrap();
        assert_eq!(
            env,
            [
                ("PATH".to_owned(), r"C:\VC\bin;C:\mine".to_owned()),
                ("LIB".to_owned(), r"C:\VC\lib".to_owned()),
            ]
        );
        let mut env = Vec::new();
        msvc_env(project, Some("aarch64-pc-windows-msvc"), &mut env).unwrap();
        assert!(env.contains(&("PATH".to_owned(), r"C:\VC\arm".to_owned())));
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn a_short_command_line_stays_on_the_command_line() {
        assert_eq!(argfile_text(&os(&["--crate-name", "x"])).unwrap(), None);
    }

    #[test]
    fn a_long_command_line_goes_in_an_argfile_one_argument_a_line() {
        let long = "L".repeat(ARGFILE_OVER);
        let text = argfile_text(&os(&["--cfg", &long])).unwrap().unwrap();
        assert_eq!(text, format!("--cfg\n{long}"));
    }

    #[test]
    fn a_wrapper_keeps_the_rustc_it_wraps_on_the_command_line() {
        let long = "L".repeat(ARGFILE_OVER);
        let args = os(&["/toolchain/bin/rustc", "--cfg", &long]);
        assert_eq!(leading_programs(&args), 1);
        let text = argfile_text(&args[1..]).unwrap().unwrap();
        assert_eq!(text, format!("--cfg\n{long}"));
    }

    fn roots() -> Roots {
        Roots {
            project: "/w/target/bargo".to_owned(),
            workspace: "/w".to_owned(),
        }
    }

    /// buck2 can run an action in a scratch directory and keep its output
    /// elsewhere (content-based paths): `DEP_*_ROOT` must name where it is kept.
    #[test]
    fn a_script_s_stdout_names_its_out_dir_where_it_is_kept() {
        let ran = "/w/target/bargo/buck-out/v2/art/root/__s__/output_artifacts/out/build/out";
        let stdout = format!("cargo::metadata=root={ran}/i\ncargo::rerun-if-changed=/w/build.rs\n");
        let saved = save_stdout(stdout.as_bytes(), Some(ran), &roots());
        let kept = Path::new("/v/target/bargo/buck-out/v2/art/root/__s__/4297acb6/out/build/out");
        let other = Roots {
            project: "/v/target/bargo".to_owned(),
            workspace: "/v".to_owned(),
        };
        let loaded = String::from_utf8(load_stdout(&saved, kept, &other).unwrap()).unwrap();
        assert_eq!(
            loaded,
            format!(
                "cargo::metadata=root={}/i\ncargo::rerun-if-changed=/v/build.rs\n",
                kept.display()
            )
        );
    }

    /// substrate-wasm-builder builds in the parent of the `build` directory
    /// above `OUT_DIR`, and names the wasm there in the code it generates: a
    /// path in the unit's output beside `OUT_DIR`, which moves with it.
    #[test]
    fn a_path_beside_out_dir_in_the_unit_s_output_moves_too() {
        let ran = "/buck-out/v2/art/root/__s__/output_artifacts/out/build/out";
        let wasm = "/buck-out/v2/art/root/__s__/output_artifacts/out/wbuild/r/r.wasm";
        let text = format!("include_bytes!(\"{wasm}\"); include!(\"{ran}/x.rs\");");
        // Not [`roots`]: its workspace, `/w`, is in `/wbuild`.
        let here = Roots {
            project: "/work/target/bargo".to_owned(),
            workspace: "/work".to_owned(),
        };
        let saved = unroot_text(&text, Some(ran), &here);
        let kept = "/v/target/bargo/buck-out/v2/art/root/__s__/4297acb6/out/build/out";
        let other = Roots {
            project: "/v/target/bargo".to_owned(),
            workspace: "/v".to_owned(),
        };
        assert_eq!(
            root_text(&saved, kept, unit_out(kept), &other),
            "include_bytes!(\"/v/target/bargo/buck-out/v2/art/root/__s__/4297acb6/out/\
             wbuild/r/r.wasm\"); include!(\"/v/target/bargo/buck-out/v2/art/root/__s__/\
             4297acb6/out/build/out/x.rs\");"
        );
    }

    /// Under a cache that executes the project is `/`, which is never
    /// replaced: a file naming only the script's own output is still one to
    /// rewrite.
    #[test]
    fn a_file_naming_only_its_unit_s_output_is_rewritten_where_the_project_is_root() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let out_dir = out.join(SCRIPT_OUT_DIR);
        std::fs::create_dir_all(&out_dir).unwrap();
        let unit = out.to_str().unwrap();
        let file = out_dir.join("wasm_binary.rs");
        std::fs::write(&file, format!("include_bytes!(\"{unit}/wbuild/r.wasm\")")).unwrap();
        let at_root = Roots {
            project: "/".to_owned(),
            workspace: "/".to_owned(),
        };
        unroot(&out, out_dir.to_str(), &at_root).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("include_bytes!(\"{UNIT_OUT}/wbuild/r.wasm\")")
        );
    }

    /// Generated code names a file in a string literal, which on Windows
    /// doubles each `\`: `include_bytes!("C:\\w\\...")`.
    #[test]
    fn a_windows_path_spelled_as_a_string_literal_moves_too() {
        let here = Roots {
            project: r"C:\w\target\bargo".to_owned(),
            workspace: r"C:\w".to_owned(),
        };
        let there = Roots {
            project: r"D:\v\target\bargo".to_owned(),
            workspace: r"D:\v".to_owned(),
        };
        let ran = r"C:\w\target\bargo\buck-out/v2/art/__s__/output_artifacts/out/build/out";
        let kept = r"D:\v\target\bargo\buck-out/v2/art/__s__/7eb866710487ad70/out/build/out";
        let text = format!(
            "include_bytes!(\"{}\\\\blob.bin\"); // {}\\src and {ran}\n",
            ran.replace('\\', r"\\"),
            r"C:\w".replace('\\', r"\\"),
        );
        let saved = unroot_text(&text, Some(ran), &here);
        assert!(!saved.contains(r"C:\"), "{saved}");
        assert_eq!(
            root_text(&saved, kept, unit_out(kept), &there),
            format!(
                "include_bytes!(\"{}\\\\blob.bin\"); // {}\\src and {kept}\n",
                kept.replace('\\', r"\\"),
                r"D:\v".replace('\\', r"\\"),
            )
        );
    }

    #[test]
    fn a_script_s_stdout_without_its_out_dir_is_unrooted_only() {
        let saved = save_stdout(b"cargo::rustc-cfg=x /w/a\n", None, &roots());
        assert_eq!(saved, format!("cargo::rustc-cfg=x {ROOT}/a\n").into_bytes());
    }

    #[test]
    fn an_argument_with_a_newline_cannot_go_in_an_argfile() {
        let long = "L".repeat(ARGFILE_OVER);
        let err = argfile_text(&os(&["a\nb", &long])).unwrap_err();
        assert!(err.to_string().contains("newline"), "{err}");
    }

    #[test]
    fn a_denied_path_inside_an_allowed_one_leaves_its_siblings() {
        let dir = std::env::temp_dir().join(format!("bargo-allowed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for path in [
            "ws/.git/hooks",
            "ws/src",
            "ws/target/bargo/buck-out",
            "ws/target/debug",
        ] {
            std::fs::create_dir_all(dir.join(path)).unwrap();
        }
        std::fs::write(dir.join("ws/Cargo.toml"), "").unwrap();
        let at = |path: &str| dir.join(path).to_str().unwrap().to_owned();
        let writes = [
            Write::Allow(at("ws")),
            Write::Deny(at("ws/.git")),
            Write::Deny(at("ws/target/bargo")),
            Write::Allow(at("ws/target/bargo/buck-out")),
            Write::Allow(at("tmp")),
        ];
        let mut got = allowed(&writes);
        got.sort();
        let mut expected: Vec<_> = ["tmp", "ws/Cargo.toml", "ws/src", "ws/target/bargo/buck-out"]
            .into_iter()
            .chain(["ws/target/debug"])
            .map(|path| dir.join(path))
            .collect();
        expected.sort();
        assert_eq!(got, expected);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A fresh directory under the system's temporary one, which confined
    /// actions may write.
    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bargo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn a_project_under_the_temporary_directory_keeps_bargo_s_files_out() {
        let dir = temp("project-in-tmp");
        let project = dir.join("target/bargo");
        std::fs::create_dir_all(project.join(".bargo")).unwrap();
        std::fs::create_dir_all(project.join("buck-out")).unwrap();
        let writes = write_rules(project.to_str().unwrap(), None).unwrap();
        let bargo_s = project.join(".bargo/unconfined");
        let got = allowed(&writes);
        assert!(!got.iter().any(|path| bargo_s.starts_with(path)), "{got:?}");
        assert!(got.contains(&project.join("buck-out")), "{got:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_an_allowed_directory_is_not_followed() {
        let dir = temp("link");
        std::fs::create_dir_all(dir.join("ws/.git")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        std::os::unix::fs::symlink(dir.join("outside"), dir.join("ws/link")).unwrap();
        std::fs::write(dir.join("ws/lib.rs"), "").unwrap();
        let at = |path: &str| dir.join(path).to_str().unwrap().to_owned();
        let got = allowed(&[Write::Allow(at("ws")), Write::Deny(at("ws/.git"))]);
        assert_eq!(got, [dir.join("ws/lib.rs")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_later_denied_ancestor_takes_back_an_allowed_path() {
        let got = allowed(&[
            Write::Allow("/a/b".to_owned()),
            Write::Deny("/a".to_owned()),
        ]);
        assert_eq!(got, Vec::<PathBuf>::new());
    }

    #[test]
    fn a_missing_path_is_denied_by_its_real_name() {
        let dir = temp("missing");
        let named = std::env::temp_dir().join(dir.file_name().unwrap());
        let writes = write_rules(named.join("target/bargo").to_str().unwrap(), None).unwrap();
        let project = dir.join("target/bargo");
        let denied = Write::Deny(project.to_str().unwrap().to_owned());
        assert!(writes.contains(&denied), "{writes:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
