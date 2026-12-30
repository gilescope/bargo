//! Hands out jobserver tokens to the waiting unit that heads the longest
//! chain of work still to do, each unit's cost estimated by its source.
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
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::Context as _;
use serde_json::Value;

use super::META;
use super::machine::Owed;
use crate::CargoResult;

/// Holds the path of the broker's socket. The socket itself lives in a
/// private temporary directory, as a socket's path may be only about 100
/// bytes long.
pub(super) const BROKER: &str = "buck-out/bargo-broker";

/// Each unit's priority: its cost and the costs of the longest chain of
/// units after it. cargo's counts the units after it instead, all costing
/// the same, so a short unit heading a long chain waits behind one that
/// many short ones follow.
pub(super) fn priorities(graph: &Value, costs: &BTreeMap<String, u64>) -> BTreeMap<String, u64> {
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
        // A library's own metadata twin is no step before it: one rustc
        // makes both.
        let twin = |dep: &str| dep.strip_suffix(META) == Some(names[i]);
        let deps = deps.iter().filter_map(Value::as_str).filter(|d| !twin(d));
        for dep in deps.filter_map(|d| index.get(d)) {
            dependents[*dep].push(i);
        }
    }
    // A library's metadata twin is compiled from the same source.
    let cost = |name: &str| {
        let own = costs.get(name);
        let twin = || costs.get(name.strip_suffix(META)?);
        own.or_else(twin).copied().unwrap_or(1).max(1)
    };
    // Depth first after each unit; `entered` keeps a cycle, which buck2
    // would refuse anyway, from looping here.
    let mut entered = vec![false; names.len()];
    let mut longest: Vec<Option<u64>> = vec![None; names.len()];
    for start in 0..names.len() {
        let mut stack = vec![(start, false)];
        while let Some((at, expanded)) = stack.pop() {
            if longest[at].is_some() {
                continue;
            }
            if expanded {
                let after = dependents[at].iter().filter_map(|d| longest[*d]).max();
                longest[at] = Some(cost(names[at]).saturating_add(after.unwrap_or(0)));
            } else if !entered[at] {
                entered[at] = true;
                stack.push((at, true));
                stack.extend(dependents[at].iter().map(|d| (*d, false)));
            }
        }
    }
    let longest = longest.into_iter().map(Option::unwrap_or_default);
    names.iter().map(|n| (*n).to_owned()).zip(longest).collect()
}

/// A unit's name, its crate's root file, its package's directory and the key
/// of its time in [`super::durations`].
pub(super) type Root = (String, PathBuf, PathBuf, String);

/// What each unit costs to build, in milliseconds: its time on this machine
/// (`times`, in seconds, by key), or else its crate's source size at the
/// rate of this build's timed units; in bytes when none was timed. Either is
/// closer than cargo's one cost for all. A size is the `recorded` one, else
/// counted, and only when some unit is untimed: those counted whole are
/// returned, by key, to be recorded; one not wholly read costs what was.
pub(super) fn costs(
    roots: &[Root],
    times: &BTreeMap<String, f64>,
    recorded: &BTreeMap<String, u64>,
) -> (BTreeMap<String, u64>, BTreeMap<String, u64>) {
    let start = std::time::Instant::now();
    let mut sizes = BTreeMap::new();
    let mut sized = BTreeMap::new();
    if roots.iter().any(|(.., key)| !times.contains_key(key)) {
        let mut by_path = BTreeMap::new();
        for (_, path, package, key) in roots {
            let size = match recorded.get(key) {
                Some(size) => *size,
                None => {
                    let size = *by_path
                        .entry(path)
                        .or_insert_with(|| source_size(path, package));
                    if let Ok(size) = size {
                        sized.insert(key.clone(), size);
                    }
                    size.unwrap_or_else(|read| read)
                }
            };
            sizes.insert(key, size);
        }
    }
    tracing::debug!(
        "sizes of {} crate roots counted in {:?}",
        sized.len(),
        start.elapsed()
    );
    // Seconds a byte, from this build's units both timed and sized, so that
    // the rest are estimated in the same unit as the timed.
    let (secs, bytes) = sizes
        .iter()
        .filter_map(|(key, size)| Some((*times.get(*key)?, *size)))
        .filter(|(_, size)| *size > 0)
        .fold((0.0, 0), |(secs, bytes), (s, b)| (secs + s, bytes + b));
    let rate = (bytes > 0).then(|| secs / bytes as f64);
    let ms = |secs: f64| (secs * 1000.0).round() as u64;
    let mut costs = BTreeMap::new();
    for (name, _, _, key) in roots {
        // Sized above whenever some unit is untimed, as this one is.
        let size = || sizes.get(key).copied().unwrap_or_default();
        let cost = match (times.get(key), rate) {
            (Some(secs), _) => ms(*secs),
            (None, Some(rate)) => ms(size() as f64 * rate),
            (None, None) => size(),
        };
        costs.insert(name.clone(), cost);
        if let Some(secs) = times.get(&format!("{key}{}", super::durations::META_KEY)) {
            costs.insert(format!("{name}{META}"), ms(*secs));
        }
    }
    (costs, sized)
}

/// What compiling the crate whose root is `root` costs, in bytes of Rust.
/// A `lib.rs` or `main.rs` counts its directory and below, but not `bin/`,
/// another package's or a build's; any other root, as `src/bin/a.rs` or
/// `tests/x.rs`, counts itself and its own directory (`src/bin/a/`), as its
/// neighbours are other crates. A root in `package`'s own directory, as
/// `build.rs` is, counts alone. `Err` holds what was read when something
/// there could not be, a missing path aside.
pub(super) fn source_size(root: &Path, package: &Path) -> Result<u64, u64> {
    let file = || match std::fs::metadata(root) {
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(_) => Err(0),
    };
    let Some(dir) = root.parent().filter(|dir| *dir != package) else {
        return file();
    };
    let name = root.file_name().and_then(|n| n.to_str());
    if !matches!(name, Some("lib.rs" | "main.rs")) {
        let own = root
            .file_stem()
            .map_or(Ok(0), |stem| rust_bytes(&dir.join(stem)));
        return match (file(), own) {
            (Ok(a), Ok(b)) => Ok(a + b),
            (a, b) => Err(a.unwrap_or_else(|a| a) + b.unwrap_or_else(|b| b)),
        };
    }
    rust_bytes(dir)
}

/// Bytes of Rust in `dir` and below, but not in `bin/`, `target/` or
/// another package. A link to a file counts; one to a directory is not
/// followed, as it may lead anywhere. One read of each directory, and one
/// `stat` beside it of each Rust file, are all it asks of the system. `Err`
/// holds what was read when something could not be, a missing path aside.
fn rust_bytes(dir: &Path) -> Result<u64, u64> {
    let mut size = 0;
    let mut whole = true;
    let mut dirs = vec![(dir.to_owned(), true)];
    'dirs: while let Some((dir, top)) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                whole &= e.kind() == std::io::ErrorKind::NotFound;
                continue;
            }
        };
        let (mut here, mut below) = (0, Vec::new());
        for entry in entries {
            let Ok(entry) = entry else {
                whole = false;
                continue;
            };
            let name = entry.file_name();
            // Another package's directory, seen from inside it.
            if !top && name == "Cargo.toml" {
                continue 'dirs;
            }
            let Ok(kind) = entry.file_type() else {
                whole = false;
                continue;
            };
            if kind.is_dir() {
                if !matches!(name.to_str(), Some("bin" | "target")) {
                    below.push((entry.path(), false));
                }
            } else if Path::new(&name).extension().is_some_and(|e| e == "rs") {
                let meta = if kind.is_symlink() {
                    std::fs::metadata(entry.path())
                } else {
                    entry.metadata()
                };
                match meta {
                    Ok(meta) if meta.is_file() => here += meta.len(),
                    // A link to nothing, or to a directory.
                    Ok(_) => {}
                    Err(e) => whole &= e.kind() == std::io::ErrorKind::NotFound,
                }
            }
        }
        size += here;
        dirs.append(&mut below);
    }
    if whole { Ok(size) } else { Err(size) }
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
    queue: Mutex<BTreeMap<(Reverse<u64>, u64), (String, UnixStream)>>,
    /// Each unit's priority, once found: until then all are equal, so the
    /// first come is served first and no token waits on finding them.
    priorities: OnceLock<BTreeMap<String, u64>>,
    waiter: Condvar,
    stop: AtomicBool,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, BTreeMap<(Reverse<u64>, u64), (String, UnixStream)>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Broker {
    /// Starts giving out the tokens of the jobserver `pipe`, but for those `owed`.
    pub(super) fn start(
        project: &Path,
        pipe: &Path,
        owed: Arc<Owed>,
        priorities: impl FnOnce() -> BTreeMap<String, u64> + Send + 'static,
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
            priorities: OnceLock::new(),
        });
        let finding = Arc::clone(&shared);
        std::thread::spawn(move || {
            let found = priorities();
            // Under the queue's lock, so that no waiter is queued unranked
            // after those waiting are ranked.
            let mut queue = finding.queue();
            let waiting = std::mem::take(&mut *queue);
            for ((_, arrival), (unit, stream)) in waiting {
                let priority = found.get(&unit).copied().unwrap_or(1);
                queue.insert((Reverse(priority), arrival), (unit, stream));
            }
            let set = finding.priorities.set(found);
            debug_assert!(set.is_ok(), "priorities found twice");
        });
        let accepting = Arc::clone(&shared);
        std::thread::spawn(move || accept(&listener, &accepting));
        let giving = Arc::clone(&shared);
        std::thread::spawn(move || give(reader, &giving, &owed));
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

    /// The priorities, once found.
    #[cfg(test)]
    fn ready(&self) -> Option<&BTreeMap<String, u64>> {
        self.shared.priorities.get()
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

/// Queues each unit that asks for a token, by its priority: by arrival
/// until the priorities are found.
fn accept(listener: &UnixListener, shared: &Shared) {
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
        unit.truncate(unit.trim_end().len());
        let mut queue = shared.queue();
        let found = shared.priorities.get();
        let priority = found.and_then(|p| p.get(&unit)).copied().unwrap_or(1);
        queue.insert((Reverse(priority), arrival), (unit, stream));
        drop(queue);
        shared.waiter.notify_one();
    }
}

/// Gives each token the pipe yields to the first waiter, while any wait.
fn give(mut pipe: File, shared: &Shared, owed: &Owed) {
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
        if owed.settle() {
            continue;
        }
        loop {
            let Some((_, (_, mut waiter))) = shared.queue().pop_first() else {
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
    fn the_longest_remaining_path_comes_first() {
        // cargo's count puts `wide`, with three units after it, before
        // `head`, with one; but the one after `head` is the longest.
        let graph = serde_json::json!({"units": [
            {"name": "wide", "deps": []},
            {"name": "a", "deps": ["wide"]},
            {"name": "b", "deps": ["wide"]},
            {"name": "c", "deps": ["wide"]},
            {"name": "head", "deps": []},
            {"name": "long-meta", "deps": ["head"]},
            {"name": "long", "deps": ["head"]},
            {"name": "top", "deps": ["long-meta", "a"]},
        ]});
        let costs = BTreeMap::from([
            ("wide".to_owned(), 1),
            ("a".to_owned(), 2),
            ("b".to_owned(), 3),
            ("c".to_owned(), 4),
            ("head".to_owned(), 1),
            ("long".to_owned(), 100),
            ("top".to_owned(), 10),
        ]);
        let got = priorities(&graph, &costs);
        let want = BTreeMap::from([
            ("a".to_owned(), 12),
            ("b".to_owned(), 3),
            ("c".to_owned(), 4),
            // Its twin's cost: the metadata comes from the same source.
            ("head".to_owned(), 111),
            ("long".to_owned(), 100),
            ("long-meta".to_owned(), 110),
            ("top".to_owned(), 10),
            ("wide".to_owned(), 13),
        ]);
        assert_eq!(got, want);
    }

    #[test]
    fn a_unit_of_unknown_cost_costs_one() {
        let graph = serde_json::json!({"units": [
            {"name": "base", "deps": []},
            {"name": "top", "deps": ["base"]},
        ]});
        let got = priorities(&graph, &BTreeMap::new());
        let want = BTreeMap::from([("base".to_owned(), 2), ("top".to_owned(), 1)]);
        assert_eq!(got, want);
    }

    #[test]
    fn a_recorded_time_replaces_the_estimate() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().to_owned();
        let crate_of = |name: &str, len: usize| {
            let root = package.join(name).join("lib.rs");
            std::fs::create_dir_all(root.parent().unwrap()).unwrap();
            std::fs::write(&root, vec![b' '; len]).unwrap();
            let key = format!("k{name}");
            (name.to_owned(), root, package.clone(), key)
        };
        let roots = [crate_of("a", 100), crate_of("b", 100), crate_of("c", 50)];
        // Seconds by key: `a` and its metadata twin were timed.
        let times = BTreeMap::from([
            ("ka".to_owned(), 2.0),
            (format!("ka{}", super::super::durations::META_KEY), 0.5),
        ]);
        let (got, sized) = costs(&roots, &times, &BTreeMap::new());
        // In milliseconds; the others at `a`'s rate, 20 ms a byte.
        let want = BTreeMap::from([
            ("a".to_owned(), 2000),
            ("a-meta".to_owned(), 500),
            ("b".to_owned(), 2000),
            ("c".to_owned(), 1000),
        ]);
        assert_eq!(got, want);
        // What was sized, by key, to be recorded beside the times.
        assert_eq!(sized["kb"], 100);
        // Nothing timed: bytes, as before.
        let (bytes, _) = costs(&roots, &BTreeMap::new(), &BTreeMap::new());
        assert_eq!(bytes["c"], 50);
    }

    #[test]
    fn a_recorded_size_is_not_counted_again() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().to_owned();
        let crate_of = |name: &str, len: usize| {
            let root = package.join(name).join("lib.rs");
            std::fs::create_dir_all(root.parent().unwrap()).unwrap();
            std::fs::write(&root, vec![b' '; len]).unwrap();
            (name.to_owned(), root, package.clone(), format!("k{name}"))
        };
        let roots = [crate_of("a", 100), crate_of("b", 100)];
        // `z`, of another build, is in the record but not in the rate.
        let times = BTreeMap::from([("ka".to_owned(), 2.0), ("kz".to_owned(), 1000.0)]);
        let recorded = BTreeMap::from([
            ("ka".to_owned(), 200),
            ("kb".to_owned(), 50),
            ("kz".to_owned(), 1),
        ]);
        // `a`'s 2 s over its 200 recorded bytes: 10 ms a byte, and `b` at
        // its recorded size, its directory not read.
        let (got, sized) = costs(&roots, &times, &recorded);
        assert_eq!(got["a"], 2000);
        assert_eq!(got["b"], 500);
        assert!(sized.is_empty());
        // Everything timed: nothing is sized.
        let times = BTreeMap::from([("ka".to_owned(), 2.0), ("kb".to_owned(), 1.0)]);
        let (_, sized) = costs(&roots, &times, &BTreeMap::new());
        assert!(sized.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_size_not_wholly_read_is_not_recorded() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().to_owned();
        let root = package.join("src/lib.rs");
        let hidden = package.join("src/m");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(&root, [b' '; 100]).unwrap();
        std::fs::write(hidden.join("x.rs"), [b' '; 50]).unwrap();
        let mode = |m| std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(m));
        mode(0o000).unwrap();
        if std::fs::read_dir(&hidden).is_ok() {
            mode(0o755).unwrap();
            eprintln!("skipping: a directory without permissions is still read here, as root");
            return;
        }
        let roots = [("a".to_owned(), root, package.clone(), "ka".to_owned())];
        let (_, sized) = costs(&roots, &BTreeMap::new(), &BTreeMap::new());
        mode(0o755).unwrap();
        // Counted again next build, rather than kept short for a week.
        assert!(sized.is_empty(), "{sized:?}");
    }

    #[test]
    fn a_crate_costs_the_rust_source_beside_its_root() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path();
        let write = |path: &str, len: usize| {
            let path = package.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![b' '; len]).unwrap();
        };
        write("Cargo.toml", 1000);
        write("build.rs", 7);
        write("src/lib.rs", 100);
        write("src/m/x.rs", 50);
        write("src/notes.md", 1000);
        // Another package's, and build products: not this crate's.
        write("src/nested/Cargo.toml", 10);
        write("src/nested/src/lib.rs", 1000);
        write("src/target/debug/build/out.rs", 1000);
        // Other targets' roots, each its own crate.
        write("src/bin/a.rs", 20);
        write("src/bin/a/helper.rs", 5);
        write("src/bin/b.rs", 1000);
        write("tests/x.rs", 3);
        write("tests/y.rs", 1000);
        // A module that is a link, as generated source may be.
        write("gen/real.rs", 30);
        std::os::unix::fs::symlink(package.join("gen/real.rs"), package.join("src/m/gen.rs"))
            .unwrap();
        let size = |root: &str| source_size(&package.join(root), package).unwrap();
        assert_eq!(size("src/lib.rs"), 180);
        assert_eq!(size("src/bin/a.rs"), 25);
        assert_eq!(size("tests/x.rs"), 3);
        // A root in the package's directory, beside its other targets'
        // directories: itself alone.
        assert_eq!(size("build.rs"), 7);
        assert_eq!(size("missing/main.rs"), 0);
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
        let (ready, wait) = std::sync::mpsc::channel::<()>();
        let broker = Broker::start(dir.path(), &pipe, Arc::default(), move || {
            wait.recv().unwrap();
            priorities
        })
        .unwrap();
        // Until its priorities are found, the broker gives out tokens to
        // those who ask, first come first served.
        let first = {
            let project = dir.path().to_owned();
            std::thread::spawn(move || take(&project, "early").unwrap())
        };
        tokens.write_all(b"z").unwrap();
        assert_eq!(first.join().unwrap(), Some(b'z'));

        // Those still waiting when the priorities are found are ranked by
        // them, whenever they came: here lowest first.
        let (sent, got) = std::sync::mpsc::channel();
        for (n, unit) in ["low", "mid", "high"].into_iter().enumerate() {
            let (project, sent) = (dir.path().to_owned(), sent.clone());
            std::thread::spawn(move || {
                let byte = take(&project, unit).unwrap().expect("a broker");
                sent.send((unit, byte)).unwrap();
            });
            let start = Instant::now();
            while broker.waiting() <= n {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "waiters never came"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        ready.send(()).unwrap();
        let start = Instant::now();
        while broker.ready().is_none() {
            assert!(start.elapsed() < Duration::from_secs(10), "no priorities");
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut order = Vec::new();
        for byte in [b'a', b'b', b'c'] {
            tokens.write_all(&[byte]).unwrap();
            order.push(got.recv_timeout(Duration::from_secs(10)).unwrap());
        }
        assert_eq!(order, [("high", b'a'), ("mid", b'b'), ("low", b'c')]);

        // Those who come once they are found are ranked as they come.
        for (n, unit) in ["low", "high"].into_iter().enumerate() {
            let (project, sent) = (dir.path().to_owned(), sent.clone());
            std::thread::spawn(move || {
                let byte = take(&project, unit).unwrap().expect("a broker");
                sent.send((unit, byte)).unwrap();
            });
            let start = Instant::now();
            while broker.waiting() <= n {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "waiters never came"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let mut order = Vec::new();
        for byte in [b'd', b'e'] {
            tokens.write_all(&[byte]).unwrap();
            order.push(got.recv_timeout(Duration::from_secs(10)).unwrap());
        }
        assert_eq!(order, [("high", b'd'), ("low", b'e')]);
    }

    #[test]
    fn a_token_that_is_owed_goes_to_no_unit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("buck-out")).unwrap();
        let pipe = dir.path().join("jobserver");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let tokens = File::options().read(true).write(true).open(&pipe);
        let mut tokens = tokens.unwrap();
        let owed = Arc::new(Owed::of(1));
        let _broker = Broker::start(dir.path(), &pipe, owed, BTreeMap::new).unwrap();
        // Another build is to have the job `a` stands for.
        tokens.write_all(b"ab").unwrap();
        assert_eq!(take(dir.path(), "unit").unwrap(), Some(b'b'));
    }

    #[test]
    fn no_broker_is_no_token() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(take(dir.path(), "unit").unwrap(), None);
    }
}
