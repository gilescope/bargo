//! `--timings` for the buck2 backend, and each unit's time for
//! [`durations`], recorded on every build.
//!
//! cargo's report is drawn from events its job queue logs as units start and
//! finish. Here buck2 runs the units, so each action records its own times
//! in [`action::TIMINGS`] and bargo logs the same events from them after the
//! build. A unit's bar is split in two: `token`, waiting for a jobserver
//! token, and `run`, its tool running. Time a unit spent queued in buck2 is
//! the gap before its bar. Cache hits run nothing and have no bar.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context as _;

use super::META;
use super::Unit;
use super::action;
use super::durations;
use crate::compiler::BuildRunner;
use crate::compiler::timings::Timings;
use crate::util::cpu::State;
use crate::util::errors::CargoResult;
use crate::util::log_message::LogMessage;

/// Collects each unit's times while buck2 runs, and with `--timings` what
/// else the report needs.
pub(super) struct Recorder {
    file: PathBuf,
    /// Each unit's crate source size, by its [`durations::key`], where the
    /// job broker counted it, to be recorded. One counted after the build
    /// ends is lost, and counted again next time.
    pub(super) sizes: Arc<Mutex<BTreeMap<String, u64>>>,
    stop: Arc<AtomicBool>,
    sampler: Option<JoinHandle<Vec<(f64, f64)>>>,
}

impl Recorder {
    /// Starts recording; the machine's CPU use too if `--timings` was passed.
    pub(super) fn start(runner: &BuildRunner<'_, '_>, root: &Path) -> CargoResult<Self> {
        let file = root.join(action::TIMINGS);
        // Left by a build that was killed.
        let _ = std::fs::remove_file(&file);
        let stop = Arc::new(AtomicBool::new(false));
        let start = runner.bcx.gctx.invocation_instant();
        let sampler = runner.bcx.logger.is_some().then(|| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || sample_cpu(start, &stop))
        });
        Ok(Recorder {
            file,
            sizes: Arc::default(),
            stop,
            sampler,
        })
    }

    /// Makes the file actions record into, once `buck-out` exists. Kept
    /// across buck2 invocations within the build.
    pub(super) fn ready(&self) -> CargoResult<()> {
        let open = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file);
        open.with_context(|| format!("failed to create `{}`", self.file.display()))?;
        Ok(())
    }

    /// Puts each tool's time, from its token to its end, and the sizes the
    /// broker counted, in this machine's record ([`durations`]): before a failure is reported, so a build that
    /// fails late still keeps what it measured. Not that of a unit in
    /// `failed`, which ended at its first error.
    pub(super) fn record<T>(
        &self,
        runner: &BuildRunner<'_, '_>,
        units: &BTreeMap<String, &Unit>,
        failed: &BTreeMap<String, T>,
    ) -> CargoResult<()> {
        let gctx = runner.bcx.gctx;
        let text = std::fs::read_to_string(&self.file).unwrap_or_default();
        // A unit run twice, because a script learned something, keeps its last run.
        let mut ran = BTreeMap::new();
        for line in text.lines() {
            let mut fields = line.split('\t');
            let name = fields.next().unwrap_or_default();
            let times: Vec<f64> = fields.filter_map(|f| f.parse().ok()).collect();
            let [_, running, ended] = times[..] else {
                continue;
            };
            let (full, meta) = name.strip_suffix(META).map_or((name, false), |f| (f, true));
            if failed.contains_key(name) || failed.contains_key(full) {
                continue;
            }
            let Some(unit) = units.get(full) else {
                continue;
            };
            let suffix = if meta { durations::META_KEY } else { "" };
            ran.insert(format!("{}{suffix}", durations::key(unit)), ended - running);
        }
        // Taken, not held, while the record is written.
        let sizes = std::mem::take(&mut *self.sizes.lock().unwrap_or_else(PoisonError::into_inner));
        if let Err(e) = durations::record(gctx, ran, &sizes) {
            // It only orders the next build's work.
            gctx.shell()
                .warn(format!("failed to record how long units took: {e:#}"))?;
        }
        Ok(())
    }

    /// Logs every unit that ran, and writes the report.
    pub(super) fn finish(
        mut self,
        runner: &BuildRunner<'_, '_>,
        units: &BTreeMap<String, &Unit>,
    ) -> CargoResult<()> {
        self.stop.store(true, Ordering::Relaxed);
        let cpu = self.sampler.take().and_then(|s| s.join().ok());
        let text = std::fs::read_to_string(&self.file)?;
        let _ = std::fs::remove_file(&self.file);

        // Times are wall-clock in the actions and relative to the start of
        // this bargo in the report.
        let gctx = runner.bcx.gctx;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        let begun = now - gctx.invocation_instant().elapsed().as_secs_f64();

        // A unit run twice, because a script learned something, keeps its last run.
        let mut runs: BTreeMap<&str, [f64; 3]> = BTreeMap::new();
        for line in text.lines() {
            let mut fields = line.split('\t');
            let name = fields.next().unwrap_or_default();
            let times: Vec<f64> = fields.filter_map(|f| f.parse().ok()).collect();
            if let [started, running, ended] = times[..] {
                runs.insert(name, [started - begun, running - begun, ended - begun]);
            }
        }
        let Some(logger) = runner.bcx.logger else {
            return Ok(());
        };
        let index = |name: &str| units.get(name).map(|unit| runner.bcx.unit_to_index[*unit]);
        let mut events = Vec::new();
        for (name, [started, running, ended]) in &runs {
            if let Some(full) = name.strip_suffix(META) {
                // The metadata twin of a library: its end is when dependents could start.
                if let Some(index) = index(full) {
                    let unblocked = Vec::new();
                    let rmeta = LogMessage::UnitRmetaFinished {
                        index,
                        elapsed: *ended,
                        unblocked,
                    };
                    events.push((*ended, rmeta));
                }
                continue;
            }
            let Some(index) = index(name) else { continue };
            let section = |section: &str, elapsed| LogMessage::UnitSectionStarted {
                index,
                elapsed,
                section: section.to_owned(),
            };
            let elapsed = *started;
            events.push((*started, LogMessage::UnitStarted { index, elapsed }));
            events.push((*started, section("token", *started)));
            events.push((*running, section("run", *running)));
            let unblocked = Vec::new();
            let done = LogMessage::UnitFinished {
                index,
                elapsed: *ended,
                unblocked,
            };
            events.push((*ended, done));
        }
        events.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, event) in events {
            logger.log(event);
        }

        let mut timings = Timings::new(runner.bcx);
        timings.set_cpu_usage(cpu.unwrap_or_default());
        timings.finished(runner, &None)
    }
}

/// CPU use of the whole machine every 100 ms until `stop`, as cargo samples it.
fn sample_cpu(start: Instant, stop: &AtomicBool) -> Vec<(f64, f64)> {
    let mut samples = Vec::new();
    let Ok(mut previous) = State::current() else {
        return samples;
    };
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        let Ok(current) = State::current() else { break };
        let busy = 100.0 - current.idle_since(&previous);
        samples.push((start.elapsed().as_secs_f64(), busy));
        previous = current;
    }
    samples
}
