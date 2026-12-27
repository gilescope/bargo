//! Pipelining as cargo does it, one rustc per library, across buck2's two
//! actions for it.
//!
//! buck2 hands an action's outputs on only when it ends, so the action that
//! dependents wait for (`--handoff-meta`) must end at the `.rmeta`, while
//! the rustc that wrote it goes on to generate code for the full action.
//! Whichever of the two runs first starts that rustc under a supervisor,
//! detached, in a slot of [`HANDOFF`] named by the library's unit; the slot's
//! lock is held for as long as it runs. Each action then waits for what it
//! needs: the metadata action for [`READY`], the full one for [`STATUS`].
//! An action that finds the lock free and nothing recorded, its rustc having
//! died, starts one again.
//!
//! The supervisor keeps the jobserver token rustc was started with, and
//! gives it back when rustc ends; the full action waits without one.

use std::ffi::OsString;
use std::fs::File;
use std::io::Read as _;
use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context as _;
use cargo_util::paths;

use super::incremental::State;
use crate::CargoResult;
use crate::util::flock;

/// The slots, relative to buck2's project; emptied before and after each
/// build by [`Build`].
pub(super) const HANDOFF: &str = "buck-out/bargo-handoff";
/// Locked by bargo for as long as its build runs: a supervisor that can
/// lock it too ends its rustc, which nothing will wait for.
const BUILD_LOCK: &str = "buck-out/bargo-build.lock";
/// `__bargo-handoff SLOT PROJECT TOKEN -- PROGRAM ARGS...` supervises a
/// library's rustc: see [`supervise`].
pub(super) const SUBCOMMAND: &str = "__bargo-handoff";

/// In a slot: held while its rustc runs.
const LOCK: &str = "lock";
/// In a slot: where rustc writes its outputs.
const OUT: &str = "out";
/// In a slot: rustc's temporary directory, which outlives the action's own.
const TMP: &str = "tmp";
/// In a slot: there once rustc has written the `.rmeta`.
const READY: &str = "ready";
/// In a slot: how rustc ended, written last.
const STATUS: &str = "status";
const STDOUT: &str = "stdout";
const STDERR: &str = "stderr";
/// In a slot: one of the two actions has shown rustc's diagnostics, which
/// the other then only saves.
const SHOWN: &str = "shown";

/// How often a waiting action looks at its slot.
const POLL: Duration = Duration::from_millis(5);
/// How often a supervisor checks that its build still runs.
const WATCH: Duration = Duration::from_millis(200);

/// For as long as a build runs: empties the slots before it, and after it,
/// when any rustc nothing waits for is ending.
pub(super) struct Build {
    dir: PathBuf,
    _lock: File,
}

impl Build {
    pub(super) fn start(project: &Path) -> CargoResult<Build> {
        let dir = project.join(HANDOFF);
        empty(&dir)?;
        let path = project.join(BUILD_LOCK);
        let lock = File::create(&path)
            .with_context(|| format!("failed to create `{}`", path.display()))?;
        flock::lock_exclusive(&lock)
            .with_context(|| format!("failed to lock `{}`", path.display()))?;
        Ok(Build { dir, _lock: lock })
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        let _ = empty(&self.dir);
    }
}

fn empty(dir: &Path) -> CargoResult<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("failed to remove `{}`", dir.display()))
        }
        _ => Ok(()),
    }
}

/// One action's side of a hand-off.
pub(super) struct Handoff {
    slot: PathBuf,
    /// The metadata action, which ends at the `.rmeta`.
    meta: bool,
    /// The incremental state rustc is given, readied as it starts.
    state: Option<State>,
}

/// What an action does next, by its slot.
#[derive(Debug, PartialEq)]
enum Next {
    /// What it waits for is there.
    Take,
    /// rustc runs: wait.
    Wait,
    /// Nothing runs, and nothing it waits for is there: start rustc.
    Start,
}

/// What came of an action's hand-off.
pub(super) enum Handed {
    /// The metadata action's `.rmeta` is in its output.
    Metadata,
    /// rustc ended, before the `.rmeta` if this is the metadata action: its
    /// outputs, for the full action, are in the action's output.
    Ended {
        output: Output,
        /// Whether to show its diagnostics: the other action did not.
        show: bool,
    },
}

impl Handoff {
    pub(super) fn new(project: &str, unit: &str, meta: bool) -> Handoff {
        let slot = Path::new(project).join(HANDOFF).join(unit);
        let state = None;
        Handoff { slot, meta, state }
    }

    pub(super) fn with_state(self, state: Option<State>) -> Handoff {
        Handoff { state, ..self }
    }

    /// Where rustc writes what goes in the action's output.
    pub(super) fn out(&self) -> PathBuf {
        self.slot.join(OUT)
    }

    fn next(&self, lock: &File) -> CargoResult<Next> {
        let ready = self.meta && self.slot.join(READY).exists();
        if ready || self.slot.join(STATUS).exists() {
            return Ok(Next::Take);
        }
        match flock::try_lock_exclusive(lock) {
            Ok(()) => {
                // Ended between the look and the lock?
                if self.slot.join(STATUS).exists() {
                    flock::unlock(lock)?;
                    return Ok(Next::Take);
                }
                Ok(Next::Start)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(Next::Wait),
            Err(std::fs::TryLockError::Error(e)) => Err(e)
                .with_context(|| format!("failed to lock `{}`", self.slot.join(LOCK).display())),
        }
    }

    /// Runs `cmd`, a rustc writing to [`Handoff::out`], or waits for the
    /// other action's, and puts what this action needs of it in `out`.
    /// `token`, taken already and named in `cmd`'s `CARGO_MAKEFLAGS`, goes
    /// to rustc if this action starts it, and is given back if it waits;
    /// `take` takes another, with its `CARGO_MAKEFLAGS`, should the other
    /// action's rustc die. `keep` gives up a token without giving it back.
    pub(super) fn run<T>(
        &self,
        cmd: &Command,
        out: &Path,
        project: &str,
        token: Option<T>,
        take: impl Fn() -> CargoResult<Option<(T, String)>>,
        keep: impl Fn(T) -> u8,
    ) -> CargoResult<Handed> {
        paths::create_dir_all(&self.slot)?;
        let path = self.slot.join(LOCK);
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open `{}`", path.display()))?;
        let mut token = token;
        let mut supervisor: Option<std::process::Child> = None;
        loop {
            // Once started here, the lock is this process's too: only the
            // supervisor says whether rustc still runs.
            let next = match supervisor.as_mut() {
                None => self.next(&lock)?,
                Some(_) if self.done() => Next::Take,
                Some(child) => match child.try_wait()? {
                    None => Next::Wait,
                    // As it wrote the status last.
                    Some(_) if self.done() => Next::Take,
                    Some(status) => anyhow::bail!(
                        "rustc's supervisor ended ({status}) without saying how rustc did"
                    ),
                },
            };
            match next {
                Next::Take => return self.take(out),
                Next::Wait => {
                    // Not needed to wait.
                    drop(token.take());
                    std::thread::sleep(POLL);
                }
                Next::Start => {
                    if let Some(state) = &self.state {
                        state.ready()?;
                    }
                    let (token, makeflags) = match token.take() {
                        Some(token) => (Some(token), None),
                        None => take()?.unzip(),
                    };
                    let byte = token.map(&keep);
                    let started = self.start(cmd, &lock, project, byte, makeflags.as_deref())?;
                    supervisor = Some(started);
                }
            }
        }
    }

    /// Whether what this action waits for is there.
    fn done(&self) -> bool {
        self.meta && self.slot.join(READY).exists() || self.slot.join(STATUS).exists()
    }

    /// Starts rustc under a detached supervisor, which inherits `lock`, held.
    fn start(
        &self,
        cmd: &Command,
        lock: &File,
        project: &str,
        token: Option<u8>,
        makeflags: Option<&str>,
    ) -> CargoResult<std::process::Child> {
        for leftover in [READY, STATUS, STDOUT, STDERR, SHOWN] {
            let _ = std::fs::remove_file(self.slot.join(leftover));
        }
        empty(&self.out())?;
        paths::create_dir_all(self.out())?;
        let tmp = self.slot.join(TMP);
        paths::create_dir_all(&tmp)?;
        let exe = std::env::current_exe().context("failed to find bargo to supervise rustc")?;
        let mut sup = Command::new(exe);
        sup.arg(SUBCOMMAND).arg(&self.slot).arg(project);
        sup.arg(token.map_or("-".to_owned(), |byte| byte.to_string()));
        sup.arg("--").arg(cmd.get_program()).args(cmd.get_args());
        sup.env_clear();
        for (key, value) in cmd.get_envs() {
            if let Some(value) = value {
                sup.env(key, value);
            }
        }
        // The action's own is removed when it ends; rustc goes on.
        sup.env("TMPDIR", &tmp);
        if let Some(makeflags) = makeflags {
            sup.env("CARGO_MAKEFLAGS", makeflags);
        }
        if let Some(dir) = cmd.get_current_dir() {
            sup.current_dir(dir);
        }
        // Its own group, which buck2 does not end with the action, and no
        // pipe of the action's, which buck2 would read to the end.
        sup.process_group(0);
        sup.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // A lock is the open file's: inherited, it is held until the last
        // process with the file open, the supervisor, ends.
        rustix::io::fcntl_setfd(lock, rustix::io::FdFlags::empty())
            .context("failed to let the hand-off lock be inherited")?;
        sup.spawn().context("failed to start rustc's supervisor")
    }

    /// Puts what this action needs from the slot in `out`.
    fn take(&self, out: &Path) -> CargoResult<Handed> {
        let from = self.out();
        let to = |name: &std::ffi::OsStr| out.join(name);
        if self.meta && self.slot.join(READY).exists() {
            for entry in std::fs::read_dir(&from)? {
                let path = entry?.path();
                if path.extension().is_some_and(|x| x == "rmeta") {
                    let name = path.file_name().context("a file without a name")?;
                    std::fs::copy(&path, to(name))
                        .with_context(|| format!("failed to copy `{}`", path.display()))?;
                }
            }
            return Ok(Handed::Metadata);
        }
        let status = paths::read(&self.slot.join(STATUS))?;
        let status: i32 = status
            .trim()
            .parse()
            .context("a hand-off status that is not one")?;
        let output = Output {
            status: ExitStatus::from_raw(status),
            stdout: paths::read_bytes(&self.slot.join(STDOUT)).unwrap_or_default(),
            stderr: paths::read_bytes(&self.slot.join(STDERR)).unwrap_or_default(),
        };
        if !self.meta {
            let (from_text, to_text) = (path_text(&from)?, path_text(out)?);
            for entry in std::fs::read_dir(&from)? {
                let path = entry?.path();
                let name = path.file_name().context("a file without a name")?;
                if path.extension().is_some_and(|x| x == "d") {
                    // It names the outputs where rustc wrote them.
                    let text = paths::read(&path)?.replace(from_text, to_text);
                    paths::write(to(name), text)?;
                } else if path.is_file() {
                    std::fs::copy(&path, to(name))
                        .with_context(|| format!("failed to copy `{}`", path.display()))?;
                }
            }
        }
        let show = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.slot.join(SHOWN))
            .is_ok();
        Ok(Handed::Ended { output, show })
    }
}

fn path_text(path: &Path) -> CargoResult<&str> {
    path.to_str().context("path is not UTF-8")
}

/// The supervisor: runs rustc, notes the `.rmeta` and how rustc ended in
/// the slot, and gives the token back. Ends rustc if the build ends first.
pub(super) fn supervise(args: impl Iterator<Item = OsString>) -> CargoResult<i32> {
    let mut args = args;
    let mut next = |what: &str| {
        args.next()
            .with_context(|| format!("{SUBCOMMAND} needs {what}"))
    };
    let slot = PathBuf::from(next("a slot")?);
    let project = PathBuf::from(next("a project")?);
    let token = next("a token")?;
    let token: Option<u8> = match token.to_str() {
        Some("-") => None,
        Some(byte) => Some(byte.parse().context("a token that is not a byte")?),
        None => anyhow::bail!("a token that is not a byte"),
    };
    anyhow::ensure!(next("`--`")? == "--", "{SUBCOMMAND} expects `--`");
    let program = next("a program")?;
    let rest: Vec<OsString> = args.collect();

    let started = super::action::now();
    let (status, stdout, stderr) =
        run_rustc(&slot, &project, &program, &rest).unwrap_or_else(|e| {
            let program = program.to_string_lossy();
            let error = format!("error: failed to run `{program}`: {e:#}\n");
            // As a process that exited 1.
            (1 << 8, Vec::new(), error.into_bytes())
        });
    // For the library's full action, which only collects the result: all of
    // rustc, from its start, as dependents that need its code wait for all.
    if let Some(unit) = slot.file_name().and_then(|n| n.to_str()) {
        let line = format!("{unit}\t{started}\t{started}\t{}\n", super::action::now());
        let timings = std::fs::OpenOptions::new()
            .append(true)
            .open(project.join(super::action::TIMINGS));
        // Gone with the build; a lost line only thins the record.
        if let Ok(mut timings) = timings {
            let _ = timings.write_all(line.as_bytes());
        }
    }
    let _ = paths::write(slot.join(STDOUT), &stdout);
    let _ = paths::write(slot.join(STDERR), &stderr);
    // Last: what the actions wait for.
    let tmp = slot.join(format!("{STATUS}.tmp"));
    paths::write(&tmp, status.to_string())?;
    std::fs::rename(&tmp, slot.join(STATUS))?;
    if let Some(byte) = token {
        // The build's jobserver; gone if the build is.
        let pipe = std::fs::OpenOptions::new()
            .write(true)
            .open(project.join(super::action::JOBSERVER));
        if let Ok(mut pipe) = pipe {
            let _ = pipe.write_all(&[byte]);
        }
    }
    Ok(0)
}

/// Runs rustc, writing [`READY`] once it reports the `.rmeta`: its raw
/// status, stdout and stderr.
fn run_rustc(
    slot: &Path,
    project: &Path,
    program: &OsString,
    args: &[OsString],
) -> CargoResult<(i32, Vec<u8>, Vec<u8>)> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let done = Arc::clone(&done);
        let lock = project.join(BUILD_LOCK);
        let pid = rustix::process::Pid::from_child(&child);
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(WATCH);
                // Lockable: the build that wanted this has ended.
                let ended = File::open(&lock).map_or(true, |f| flock::try_lock_shared(&f).is_ok());
                if ended && !done.load(Ordering::Relaxed) {
                    let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
                    return;
                }
            }
        })
    };
    let mut stdout = child.stdout.take().context("rustc's stdout")?;
    let reader = std::thread::spawn(move || {
        let mut all = Vec::new();
        let _ = stdout.read_to_end(&mut all);
        all
    });
    let mut stderr = std::io::BufReader::new(child.stderr.take().context("rustc's stderr")?);
    let mut all = Vec::new();
    let mut ready = false;
    loop {
        let at = all.len();
        let n = std::io::BufRead::read_until(&mut stderr, b'\n', &mut all)?;
        if n == 0 {
            break;
        }
        if !ready && emitted_metadata(&all[at..]) {
            paths::write(slot.join(READY), "")?;
            ready = true;
        }
    }
    let status = child.wait()?;
    done.store(true, Ordering::Relaxed);
    let _ = watcher.join();
    let stdout = reader.join().unwrap_or_default();
    Ok((status.into_raw(), stdout, all))
}

/// Whether `line` is rustc's report of the `.rmeta` it wrote
/// (`--json=artifacts`): `{"artifact":"…rmeta","emit":"metadata"}`.
fn emitted_metadata(line: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return false;
    };
    value["emit"] == "metadata" && value["artifact"].as_str().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(meta: bool) -> (tempfile::TempDir, Handoff, File) {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().to_str().unwrap().to_owned();
        let handoff = Handoff::new(&project, "lib", meta);
        paths::create_dir_all(&handoff.slot).unwrap();
        let lock = File::create(handoff.slot.join(LOCK)).unwrap();
        (dir, handoff, lock)
    }

    #[test]
    fn supervisor_times_the_whole_compile_for_the_full_unit() {
        let (dir, handoff, _lock) = slot(false);
        let project = dir.path();
        // Held, as by the build: else the supervisor ends rustc at once.
        paths::create_dir_all(project.join("buck-out")).unwrap();
        let build = File::create(project.join(BUILD_LOCK)).unwrap();
        flock::lock_exclusive(&build).unwrap();
        let timings = project.join(super::super::action::TIMINGS);
        std::fs::write(&timings, "").unwrap();
        let args = [
            handoff.slot.as_os_str(),
            project.as_os_str(),
            "-".as_ref(),
            "--".as_ref(),
            "sh".as_ref(),
            "-c".as_ref(),
            "sleep 0.3".as_ref(),
        ];
        supervise(args.into_iter().map(OsString::from)).unwrap();
        let text = std::fs::read_to_string(&timings).unwrap();
        let fields: Vec<&str> = text.trim_end().split('\t').collect();
        let [unit, started, running, ended] = fields[..] else {
            panic!("no timing line for the unit in {text:?}");
        };
        assert_eq!(unit, "lib");
        let secs = |f: &str| f.parse::<f64>().unwrap();
        // Its dependents wait for all of rustc, not only its code generation.
        assert_eq!(started, running);
        assert!(secs(ended) - secs(running) >= 0.3, "{text:?}");
    }

    #[test]
    fn nothing_there_starts_rustc() {
        let (_dir, full, lock) = slot(false);
        assert_eq!(full.next(&lock).unwrap(), Next::Start);
    }

    #[test]
    fn running_rustc_is_waited_for() {
        let (_dir, full, lock) = slot(false);
        // Another open file: as another process holds it.
        let held = File::open(full.slot.join(LOCK)).unwrap();
        flock::lock_exclusive(&held).unwrap();
        assert_eq!(full.next(&lock).unwrap(), Next::Wait);
        // The metadata action waits only until the `.rmeta`.
        let meta = Handoff {
            slot: full.slot.clone(),
            meta: true,
            state: None,
        };
        assert_eq!(meta.next(&lock).unwrap(), Next::Wait);
        paths::write(full.slot.join(READY), "").unwrap();
        assert_eq!(meta.next(&lock).unwrap(), Next::Take);
        assert_eq!(full.next(&lock).unwrap(), Next::Wait);
    }

    #[test]
    fn ended_rustc_is_taken() {
        let (_dir, full, lock) = slot(false);
        paths::write(full.slot.join(STATUS), "0").unwrap();
        assert_eq!(full.next(&lock).unwrap(), Next::Take);
    }

    #[test]
    fn metadata_artifact_is_recognised() {
        let line = br#"{"artifact":"/x/libbase-1.rmeta","emit":"metadata"}"#;
        assert!(emitted_metadata(line));
        assert!(!emitted_metadata(
            br#"{"artifact":"/x/libbase-1.rlib","emit":"link"}"#
        ));
        assert!(!emitted_metadata(
            br#"{"$message_type":"diagnostic","rendered":"x"}"#
        ));
    }
}
