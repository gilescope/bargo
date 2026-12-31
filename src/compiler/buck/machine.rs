//! Shares the machine's cores between the builds running on it.
//!
//! Each build has a jobserver of its own (see [`super::action::JOBSERVER`]).
//! Several at once, each with a job per core, start several times the rustcs
//! the machine has cores and memory for. So each build says in a file of
//! [`super::MACHINE_DIR`] how many jobs it could use, reads what the others say, and keeps
//! as many tokens in its jobserver as its [`share`] of the machine's jobs.
//!
//! No build asks another for anything, so none waits on one that is stopped
//! or killed: a build's file is locked while it lives, and one that is not
//! locked counts for nothing. Every build has a job at least, so each goes on.
//! Shares are a tick out of date, so for that long there may be more jobs.

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{FileExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Context as _;

use crate::util::errors::CargoResult;
use crate::util::flock;

/// How often a build looks at what it and the others could use.
const TICK: Duration = Duration::from_millis(50);

/// This build among those on the machine, for as long as it lives.
pub(super) struct Machine {
    owed: Arc<Owed>,
    /// Dropped to stop `thread`.
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

/// Tokens to take out of a jobserver as they come back to it.
#[derive(Default)]
pub(super) struct Owed(AtomicU32);

impl Owed {
    #[cfg(test)]
    pub(super) fn of(tokens: u32) -> Owed {
        Owed(AtomicU32::new(tokens))
    }

    /// Whether a token just taken from the pipe is one to keep out of it.
    pub(super) fn settle(&self) -> bool {
        let one_less = |owed: u32| owed.checked_sub(1);
        self.0
            .try_update(Ordering::SeqCst, Ordering::SeqCst, one_less)
            .is_ok()
    }
}

impl Machine {
    /// Joins the builds in `dir` and keeps this build's share of `budget`
    /// jobs, `jobs` at the most, in the empty jobserver `pipe`.
    pub(super) fn join(dir: &Path, budget: u32, jobs: u32, pipe: &Path) -> CargoResult<Machine> {
        let mut builds = Builds::join(dir, budget, jobs)?;
        let open = |write| {
            File::options()
                .read(true)
                .write(write)
                .custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed())
                .open(pipe)
                .with_context(|| format!("failed to open the jobserver `{}`", pipe.display()))
        };
        // Counts what is in the pipe: macOS says 0 of one open to write.
        let (mut pipe, count) = (open(true)?, open(false)?);
        let mut held = builds.share(jobs);
        pipe.write_all(&vec![b'|'; held as usize])
            .context("failed to fill the jobserver")?;
        let owed = Arc::new(Owed::default());
        let (stop, stopped) = channel();
        let thread = {
            let owed = Arc::clone(&owed);
            std::thread::spawn(move || {
                while stopped.recv_timeout(TICK) == Err(RecvTimeoutError::Timeout) {
                    let free = rustix::io::ioctl_fionread(&count).unwrap_or(0);
                    let free = u32::try_from(free).unwrap_or(u32::MAX);
                    let out = held + owed.0.load(Ordering::SeqCst);
                    // With none free, how many more it could use is not known.
                    let wants = match free {
                        0 => jobs,
                        free => jobs.min(out.saturating_sub(free) + 1),
                    };
                    let share = builds.share(wants);
                    keep(&mut pipe, &owed, held, share);
                    held = share;
                }
            })
        };
        Ok(Machine {
            owed,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// What the jobserver's other readers must [`Owed::settle`].
    pub(super) fn owed(&self) -> Arc<Owed> {
        Arc::clone(&self.owed)
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Has `now` tokens in the jobserver `pipe`, in use or not, where `held` were.
/// `pipe` does not block: a token in use is taken once it is back.
fn keep(pipe: &mut File, owed: &Owed, held: u32, now: u32) {
    for _ in held..now {
        if !owed.settle() {
            let _ = pipe.write_all(b"|");
        }
    }
    owed.0.fetch_add(held.saturating_sub(now), Ordering::SeqCst);
    while owed.0.load(Ordering::SeqCst) > 0 && pipe.read_exact(&mut [0]).is_ok() {
        if !owed.settle() {
            // The broker settled the last meanwhile.
            let _ = pipe.write_all(b"|");
        }
    }
}

/// The files of the builds on this machine, this one's among them.
struct Builds {
    dir: PathBuf,
    budget: u32,
    name: String,
    /// Locked for as long as it is open.
    file: File,
    wants: u32,
}

impl Builds {
    fn join(dir: &Path, budget: u32, wants: u32) -> CargoResult<Builds> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to make `{}`", dir.display()))?;
        // Locked before it has a name that others look at.
        let new = tempfile::Builder::new()
            .prefix(".")
            .tempfile_in(dir)
            .with_context(|| format!("failed to make a file in `{}`", dir.display()))?;
        flock::lock_exclusive(new.as_file()).context("failed to lock a build's file")?;
        let hidden = new.path().file_name().and_then(|name| name.to_str());
        let name = hidden.context("a build's file name")?;
        let name = format!("{}{name}", std::process::id());
        let file = new
            .persist(dir.join(&name))
            .context("failed to name a build's file")?;
        let builds = Builds {
            dir: dir.to_owned(),
            budget,
            name,
            file,
            wants,
        };
        builds.say()?;
        Ok(builds)
    }

    /// Tells the others what this build could use.
    fn say(&self) -> CargoResult<()> {
        // Always as long, so that no reader sees part of a longer one.
        let text = format!("{:>10}", self.wants);
        self.file
            .write_all_at(text.as_bytes(), 0)
            .context("failed to write a build's file")
    }

    /// The jobs this build has, of which it could use `wants`.
    fn share(&mut self, wants: u32) -> u32 {
        // Down a job a tick: what frees some often needs them again at once.
        let wants = wants.max(self.wants.saturating_sub(1));
        if wants != self.wants {
            self.wants = wants;
            let _ = self.say();
        }
        let mut all = self.others();
        if all.is_empty() {
            return wants;
        }
        all.push((self.name.clone(), wants));
        // Each build's own order: what it wants, then its name.
        all.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        let me = all.iter().position(|(name, _)| *name == self.name);
        let wants: Vec<u32> = all.iter().map(|(_, wants)| *wants).collect();
        share(self.budget, &wants, me.unwrap_or(0))
    }

    /// The name of each other build that is running, and what it could use.
    fn others(&self) -> Vec<(String, u32)> {
        let mut others = Vec::new();
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') || name == self.name {
                continue;
            }
            let Ok(mut file) = File::open(entry.path()) else {
                continue;
            };
            match flock::try_lock_shared(&file) {
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(_)) => continue,
                Ok(()) => {
                    // Its build was killed.
                    let _ = std::fs::remove_file(entry.path());
                    continue;
                }
            }
            let mut text = String::new();
            let _ = file.read_to_string(&mut text);
            others.push((name, text.trim().parse().unwrap_or(1)));
        }
        others
    }
}

impl Drop for Builds {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.dir.join(&self.name));
    }
}

/// The jobs of `budget` that the build at `me` gets, where `wants` is what
/// each could use, least first and otherwise in an order all of them agree
/// on: what it wants if that is no more than an equal share, and of what
/// those leave, an equal share. One at least.
fn share(budget: u32, wants: &[u32], me: usize) -> u32 {
    if let [alone] = wants {
        return *alone;
    }
    let mut left = budget;
    let mut among = u32::try_from(wants.len()).unwrap_or(u32::MAX);
    let mut got = 0;
    for wants in &wants[..=me] {
        got = (left / among).min(*wants);
        left -= got;
        among -= 1;
    }
    got.max(1)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn shares(budget: u32, wants: &[u32]) -> Vec<u32> {
        (0..wants.len()).map(|i| share(budget, wants, i)).collect()
    }

    #[test]
    fn builds_share_what_the_machine_has() {
        assert_eq!(shares(24, &[16, 16, 16, 16]), [6, 6, 6, 6]);
        // Nothing is left over, and nothing given twice.
        assert_eq!(shares(24, &[16; 5]).iter().sum::<u32>(), 24);
        // What one does not want, the others have.
        assert_eq!(shares(24, &[2, 16]), [2, 16]);
        assert_eq!(shares(24, &[2, 16, 16]), [2, 11, 11]);
        // All go on, however many they are.
        assert_eq!(shares(2, &[16; 5]), [1; 5]);
        // A build alone has the jobs it was given: `-j` is the user's.
        assert_eq!(shares(24, &[40]), [40]);
    }

    /// A jobserver without tokens, held open.
    struct Pipe {
        path: PathBuf,
        /// See [`Machine::join`] for why there are two.
        read: File,
        write: File,
    }

    impl Pipe {
        fn new(path: PathBuf) -> Pipe {
            let made = std::process::Command::new("mkfifo").arg(&path).status();
            assert!(made.unwrap().success());
            let write = File::options().read(true).write(true).open(&path).unwrap();
            let read = File::open(&path).unwrap();
            Pipe { path, read, write }
        }

        fn tokens(&self) -> u64 {
            rustix::io::ioctl_fionread(&self.read).unwrap()
        }

        /// Takes the `n` tokens there are, as jobs that start do.
        fn take(&self, n: usize) {
            assert_eq!(self.tokens(), n as u64);
            (&self.read).read_exact(&mut vec![0; n]).unwrap();
        }
    }

    /// Waits for `what` to hold: the builds learn of each other in time.
    fn until(what: &str, holds: impl Fn() -> bool) {
        let start = Instant::now();
        while !holds() {
            assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_build_makes_way_for_another_and_takes_its_place_back() {
        let dir = tempfile::tempdir().unwrap();
        let builds = dir.path().join("builds");
        let one = Pipe::new(dir.path().join("one"));
        let two = Pipe::new(dir.path().join("two"));

        let first = Machine::join(&builds, 6, 4, &one.path).unwrap();
        // Alone, it has all its jobs from the start.
        // All in use, so it could use more.
        one.take(4);

        let second = Machine::join(&builds, 6, 4, &two.path).unwrap();
        // An equal share from the start.
        two.take(3);

        // The first one's jobs end: one token is not put back in use.
        (&one.write).write_all(b"||||").unwrap();
        until("the first gives a job up", || one.tokens() == 3);
        one.take(3);

        drop(second);
        until("the first has its fourth job again", || one.tokens() == 1);
        drop(first);
        assert_eq!(std::fs::read_dir(&builds).unwrap().count(), 0);
    }

    #[test]
    fn jobs_a_build_has_no_use_for_go_to_another() {
        let dir = tempfile::tempdir().unwrap();
        let builds = dir.path().join("builds");
        let one = Pipe::new(dir.path().join("one"));
        let two = Pipe::new(dir.path().join("two"));
        // Uses none of its jobs.
        let _idle = Machine::join(&builds, 6, 4, &one.path).unwrap();
        let _busy = Machine::join(&builds, 6, 4, &two.path).unwrap();
        two.take(3);
        until("the busy one has a fourth job", || two.tokens() == 1);
    }

    #[test]
    fn a_build_that_was_killed_counts_for_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let builds = dir.path().join("builds");
        std::fs::create_dir(&builds).unwrap();
        std::fs::write(builds.join("killed"), "4").unwrap();
        let one = Pipe::new(dir.path().join("one"));
        let _build = Machine::join(&builds, 4, 4, &one.path).unwrap();
        one.take(4);
        assert!(!builds.join("killed").exists());
    }
}
