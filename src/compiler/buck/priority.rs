//! Hands out jobserver tokens as cargo's job queue does: a unit that more
//! units wait for, directly or not, runs first.
//!
//! buck2 starts ready actions first come, first served, as many as it has
//! slots. bargo gives it many more slots than there are jobs, so that every
//! ready action starts and waits for a token, and which runs is decided
//! here: each asks the [`Broker`] in bargo's front for one, naming its unit,
//! and the broker gives each token the pipe yields to the waiting unit of
//! the highest priority. Priorities stay out of every action's command, so
//! out of its cache key.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Context as _;
use serde_json::Value;

use crate::CargoResult;

/// Holds the path of the broker's socket. The socket itself lives in a
/// private temporary directory, as a socket's path may be only about 100
/// bytes long.
pub(super) const BROKER: &str = "buck-out/bargo-broker";

/// Each unit's priority, as cargo's: one for itself and one for each unit
/// that depends on it, directly or not.
pub(super) fn priorities(graph: &Value) -> BTreeMap<String, u32> {
    let units = graph["units"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let names: Vec<&str> = units.iter().filter_map(|u| u["name"].as_str()).collect();
    let index: BTreeMap<&str, usize> = names.iter().enumerate().map(|(i, n)| (*n, i)).collect();
    let mut dependents = vec![Vec::new(); names.len()];
    for (i, unit) in units.iter().enumerate() {
        let deps = unit["deps"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        for dep in deps.iter().filter_map(|d| index.get(d.as_str()?)) {
            dependents[*dep].push(i);
        }
    }
    // Marked with the unit being counted, so never cleared.
    let mut seen = vec![usize::MAX; names.len()];
    let mut stack = Vec::new();
    let mut out = BTreeMap::new();
    for (i, name) in names.iter().enumerate() {
        let mut count = 0;
        stack.push(i);
        while let Some(at) = stack.pop() {
            if seen[at] != i {
                seen[at] = i;
                count += 1;
                stack.extend(&dependents[at]);
            }
        }
        out.insert((*name).to_owned(), count);
    }
    out
}

/// Gives the build's jobserver tokens out by priority, for as long as it lives.
pub(super) struct Broker {
    shared: Arc<Shared>,
    socket: PathBuf,
    record: PathBuf,
    /// Written to, to wake the thread reading the pipe when the build ends.
    pipe: File,
    _dir: tempfile::TempDir,
}

struct Shared {
    /// Waiters, highest priority first, then first come.
    queue: Mutex<BTreeMap<(Reverse<u32>, u64), UnixStream>>,
    waiter: Condvar,
    stop: AtomicBool,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, BTreeMap<(Reverse<u32>, u64), UnixStream>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Broker {
    /// Starts giving out the tokens of the jobserver `pipe`.
    pub(super) fn start(
        project: &Path,
        pipe: &Path,
        priorities: BTreeMap<String, u32>,
    ) -> CargoResult<Broker> {
        let dir = tempfile::Builder::new()
            .prefix("bargo")
            .tempdir()
            .context("failed to make a directory for the job broker")?;
        let socket = dir.path().join("s");
        let listener = UnixListener::bind(&socket)
            .with_context(|| format!("failed to listen on `{}`", socket.display()))?;
        let open = || {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(pipe)
                .with_context(|| format!("failed to open the jobserver `{}`", pipe.display()))
        };
        let (reader, waker) = (open()?, open()?);
        let shared = Arc::new(Shared {
            queue: Mutex::new(BTreeMap::new()),
            waiter: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let accepting = Arc::clone(&shared);
        std::thread::spawn(move || accept(&listener, &accepting, &priorities));
        let giving = Arc::clone(&shared);
        std::thread::spawn(move || give(reader, &giving));
        let record = project.join(BROKER);
        let path = socket
            .to_str()
            .context("the job broker's path is not UTF-8")?;
        std::fs::write(&record, path)
            .with_context(|| format!("failed to write `{}`", record.display()))?;
        Ok(Broker {
            shared,
            socket,
            record,
            pipe: waker,
            _dir: dir,
        })
    }

    /// How many units wait for a token.
    #[cfg(test)]
    fn waiting(&self) -> usize {
        self.shared.queue().len()
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.record);
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.waiter.notify_all();
        // Wakes each thread where it may block: in `accept`, and reading.
        let _ = UnixStream::connect(&self.socket);
        let _ = self.pipe.write_all(b"+");
    }
}

/// Queues each unit that asks for a token, by its priority.
fn accept(listener: &UnixListener, shared: &Shared, priorities: &BTreeMap<String, u32>) {
    for (arrival, stream) in (0u64..).zip(listener.incoming()) {
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        let Ok(stream) = stream else { continue };
        // One that never says which unit it is holds no one else up long.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
        let mut unit = String::new();
        if BufReader::new(&stream).read_line(&mut unit).is_err() {
            continue;
        }
        let priority = priorities.get(unit.trim_end()).copied().unwrap_or(1);
        shared.queue().insert((Reverse(priority), arrival), stream);
        shared.waiter.notify_one();
    }
}

/// Gives each token the pipe yields to the first waiter, while any wait.
fn give(mut pipe: File, shared: &Shared) {
    loop {
        let mut queue = shared.queue();
        while queue.is_empty() && !shared.stop.load(Ordering::SeqCst) {
            queue = shared
                .waiter
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(queue);
        let mut token = [0];
        if shared.stop.load(Ordering::SeqCst) || pipe.read_exact(&mut token).is_err() {
            return;
        }
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        loop {
            let Some((_, mut waiter)) = shared.queue().pop_first() else {
                // Every waiter went: the token goes back for whoever comes.
                let _ = pipe.write_all(&token);
                break;
            };
            // Fails for a waiter that is gone, killed with its build.
            if waiter.write_all(&token).is_ok() {
                break;
            }
        }
    }
}

/// Waits for a token for `unit` from the build's broker, or `None` if the
/// build has none: one that did not start it, as on a build of an older
/// bargo, or one that is over.
pub(super) fn take(project: &Path, unit: &str) -> CargoResult<Option<u8>> {
    let Ok(socket) = std::fs::read_to_string(project.join(BROKER)) else {
        return Ok(None);
    };
    let Ok(mut broker) = UnixStream::connect(socket.trim_end()) else {
        return Ok(None);
    };
    broker
        .write_all(format!("{unit}\n").as_bytes())
        .context("failed to ask for a job token")?;
    let mut token = [0];
    broker
        .read_exact(&mut token)
        .context("the build ended before a job token came")?;
    Ok(Some(token[0]))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn a_unit_more_wait_for_comes_first() {
        let graph = serde_json::json!({"units": [
            {"name": "leaf", "deps": []},
            {"name": "base", "deps": []},
            {"name": "mid", "deps": ["base"]},
            {"name": "top", "deps": ["mid", "base"]},
        ]});
        let got = priorities(&graph);
        let want = BTreeMap::from([
            ("base".to_owned(), 3),
            ("leaf".to_owned(), 1),
            ("mid".to_owned(), 2),
            ("top".to_owned(), 1),
        ]);
        assert_eq!(got, want);
    }

    #[test]
    fn tokens_go_to_the_waiting_unit_of_highest_priority() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("buck-out")).unwrap();
        let pipe = dir.path().join("jobserver");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        let mut tokens = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe)
            .unwrap();
        let priorities = BTreeMap::from([
            ("low".to_owned(), 1),
            ("high".to_owned(), 9),
            ("mid".to_owned(), 5),
        ]);
        let broker = Broker::start(dir.path(), &pipe, priorities).unwrap();

        let (sent, got) = std::sync::mpsc::channel();
        for unit in ["low", "high", "mid"] {
            let (project, sent) = (dir.path().to_owned(), sent.clone());
            std::thread::spawn(move || {
                let byte = take(&project, unit).unwrap().expect("a broker");
                sent.send((unit, byte)).unwrap();
            });
        }
        let start = Instant::now();
        while broker.waiting() < 3 {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "waiters never came"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut order = Vec::new();
        for byte in [b'a', b'b', b'c'] {
            tokens.write_all(&[byte]).unwrap();
            order.push(got.recv_timeout(Duration::from_secs(10)).unwrap());
        }
        assert_eq!(order, [("high", b'a'), ("mid", b'b'), ("low", b'c')]);
    }

    #[test]
    fn no_broker_is_no_token() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(take(dir.path(), "unit").unwrap(), None);
    }
}
