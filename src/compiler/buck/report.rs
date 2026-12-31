//! Prints what cargo's job queue prints for the units buck2 built: the
//! `Compiling` and `Fresh` lines, `Running` under `-v`, rustc's diagnostics
//! and the warning summaries, and cargo's errors for failed units.
//!
//! Which units count as compiled comes from buck2's own records, not from
//! file times: a unit is dirty when the digest of its action (its command and
//! the content of its inputs) differs from the one that last built it here.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;

use anyhow::Context as _;
use cargo_util::ProcessError;
use cargo_util::paths;
use cargo_util_terminal::Verbosity;
use serde_json::Value;

use super::META;
use super::Outputs;
use super::action;
use crate::compiler::CompileKind;
use crate::compiler::MessageFormat;
use crate::compiler::build_runner::BuildRunner;
use crate::compiler::custom_build::CARGO_ERROR_SYNTAX;
use crate::compiler::custom_build::NEW_CARGO_WARNING_SYNTAX;
use crate::compiler::custom_build::OLD_CARGO_WARNING_SYNTAX;
use crate::compiler::custom_build::Severity;
use crate::compiler::job_queue::DiagDedupe;
use crate::compiler::job_queue::FixableWarnings;
use crate::compiler::job_queue::WarningCount;
use crate::compiler::unit::Unit;
use crate::context::WarningHandling;

use crate::util::errors::CargoResult;
use crate::util::interning::InternedString;
use crate::util::machine_message;
use crate::util::machine_message::Message as _;
use crate::workspace::PackageId;

/// buck2's event log of the last build, which [`what_ran`] reads.
pub(super) const EVENT_LOG: &str = "buck-out/bargo-events.json-lines";
/// The digest of the action that last built each unit here, one
/// `name\tdigest` per line, sorted.
const DIGESTS: &str = "buck-out/bargo-digests.tsv";

/// The digest of each action buck2 looked up or ran in the last build, by
/// target name. An action buck2 did not need is absent: a daemon that built
/// it before still holds the result.
pub(super) fn what_ran(root: &Path, buck2_args: &str) -> CargoResult<BTreeMap<String, String>> {
    let log = root.join(EVENT_LOG);
    if let Some(ran) = what_ran_from_log(&log) {
        return Ok(ran);
    }
    // Fallback: subprocess (handles unknown event log formats).
    let output = Command::new("buck2")
        .args(buck2_args.split_whitespace())
        .args([
            "log",
            "what-ran",
            "--format",
            "json",
            "--emit-cache-queries",
        ])
        .arg(EVENT_LOG)
        .current_dir(root)
        .output()
        .context("failed to run `buck2 log what-ran`")?;
    if !output.status.success() {
        anyhow::bail!(
            "`buck2 log what-ran` failed, reading `{}`:\n{}",
            root.join(EVENT_LOG).display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut ran = BTreeMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let identity = record["identity"].as_str().unwrap_or_default();
        let Some(name) = identity
            .strip_prefix("root//:")
            .and_then(|rest| rest.split(' ').next())
        else {
            continue;
        };
        let digest = &record["reproducer"]["details"]["digest"];
        let entry = ran.entry(name.to_owned()).or_insert_with(String::new);
        if record["reproducer"]["executor"] == "CacheQuery"
            && let Some(digest) = digest.as_str()
        {
            *entry = digest.to_owned();
        }
    }
    Ok(ran)
}

/// Parse `what_ran` data directly from the buck2 event log.
///
/// Returns `None` if any line is invalid JSON, or if the log has Event lines
/// but zero `ActionExecution` spans (which would indicate an unknown format).
/// Falls back to the subprocess in either case.
///
/// An action appears in the returned map when buck2 did work for it in this
/// build: it had at least one `ExecutorStage` child span.  Actions whose
/// result the daemon already held from a prior build emit no `ExecutorStage`
/// events and are absent.  When the action had a `CacheQuery` stage, the map
/// value is the action digest; otherwise it is an empty string.
fn what_ran_from_log(log: &Path) -> Option<BTreeMap<String, String>> {
    let text = std::fs::read_to_string(log).ok()?;
    let mut spans: BTreeMap<u64, String> = BTreeMap::new();
    let mut ran: BTreeMap<String, String> = BTreeMap::new();
    let mut event_count = 0u32;
    let mut action_count = 0u32;

    for line in text.lines() {
        let record: Value = serde_json::from_str(line).ok()?; // invalid JSON → fallback
        let ev = match record.get("Event") {
            Some(ev) => {
                event_count += 1;
                ev
            }
            None => continue, // command-metadata line or other non-event: skip
        };
        let span_id = ev["span_id"].as_u64().unwrap_or_default();
        let parent_id = ev["parent_id"].as_u64().unwrap_or_default();
        let start = &ev["data"]["SpanStart"]["data"];

        if let Some(name) = start["ActionExecution"]["key"]["owner"]["TargetLabel"]["label"]["name"]
            .as_str()
            .filter(|n| !n.is_empty())
        {
            spans.insert(span_id, name.to_owned());
            action_count += 1;
        } else if let Some(stage) = start["ExecutorStage"]["stage"].as_object() {
            // Any ExecutorStage child means the action did work in this build;
            // daemon-held actions have no ExecutorStage events at all.
            if let Some(name) = spans.get(&parent_id) {
                let digest = stage
                    .get("CacheQuery")
                    .and_then(|cq| cq["action_digest"].as_str())
                    .unwrap_or_default();
                let entry = ran.entry(name.clone()).or_insert_with(String::new);
                if !digest.is_empty() {
                    *entry = digest.to_owned();
                }
            }
        }
    }

    // Sanity: a non-empty event log that has zero ActionExecution spans
    // suggests a format change.  Fall back to the subprocess.
    if event_count > 0 && action_count == 0 {
        return None;
    }

    Some(ran)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal fixture derived from a real rg build: 4 actions queried the
    /// REAPI cache (and ran locally after a miss); 3 were served from the
    /// daemon's own store without any cache query.
    const FIXTURE: &str = r#"{"command_line_args":["buck2","build"],"expanded_command_line_args":["buck2","build"]}
{"Event":{"span_id":4176,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"ripgrep-build-script-build-bb17f5a35d36ef1f"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4188,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"ripgrep-build-script-build-13c90b9bb2c18bf4"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4227,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"globset-globset-7a2042b77e1a6217"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4240,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"grep-cli-grep_cli-aa105326e9c1bfb1"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4242,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"ripgrep-build-script-build-bb17f5a35d36ef1f"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4243,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"ignore-ignore-45969e8ae719e8d1"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4248,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"globset-globset-7a2042b77e1a6217"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4249,"parent_id":4242,"data":{"SpanStart":{"data":{"ExecutorStage":{"stage":{"CacheQuery":{"action_digest":"bb414b01b205b461125f9b3d5318ca0884ae965ec8453dc2e5506de9204b55f0:141","cache_type":0}}}}}}}}
{"Event":{"span_id":4252,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"grep-grep-6627483d3d8a1d87"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4253,"parent_id":4248,"data":{"SpanStart":{"data":{"ExecutorStage":{"stage":{"CacheQuery":{"action_digest":"f8d36cec9978f96dec82599e9a972f1b8bc6f36800d4468b571b222e320187de:141","cache_type":0}}}}}}}}
{"Event":{"span_id":4254,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"ripgrep-rg-0f9d214382e3a6b5"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4268,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"ignore-ignore-45969e8ae719e8d1"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4267,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"grep-cli-grep_cli-aa105326e9c1bfb1"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4273,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"grep-grep-6627483d3d8a1d87"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4277,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"ripgrep-build-script-build-13c90b9bb2c18bf4"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4281,"parent_id":4277,"data":{"SpanStart":{"data":{"ExecutorStage":{"stage":{"CacheQuery":{"action_digest":"c63d100c55b078f5b475e223d3a116bc54c7bd2df6221caabd78ffddb44bf15e:141","cache_type":0}}}}}}}}
{"Event":{"span_id":4290,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"ripgrep-rg-0f9d214382e3a6b5"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}
{"Event":{"span_id":4293,"parent_id":4290,"data":{"SpanStart":{"data":{"ExecutorStage":{"stage":{"CacheQuery":{"action_digest":"a2160bf228fae8aff46fb0bdeceb8789974bd5828e53c4cfa6b38be49612d071:141","cache_type":0}}}}}}}}
"#;

    #[test]
    fn what_ran_from_log_parses_fixture() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.json-lines");
        std::fs::write(&log, FIXTURE).unwrap();

        let ran = what_ran_from_log(&log).expect("should parse without fallback");

        // The 3 daemon-cached actions (grep-cli, ignore, grep) have no CacheQuery
        // child and must be absent.
        assert!(
            !ran.contains_key("grep-cli-grep_cli-aa105326e9c1bfb1"),
            "daemon-cached action should be absent"
        );
        assert!(
            !ran.contains_key("ignore-ignore-45969e8ae719e8d1"),
            "daemon-cached action should be absent"
        );
        assert!(
            !ran.contains_key("grep-grep-6627483d3d8a1d87"),
            "daemon-cached action should be absent"
        );

        // The 4 actions that had a CacheQuery must be present with their digests.
        assert_eq!(
            ran.get("ripgrep-build-script-build-bb17f5a35d36ef1f")
                .map(String::as_str),
            Some("bb414b01b205b461125f9b3d5318ca0884ae965ec8453dc2e5506de9204b55f0:141"),
        );
        assert_eq!(
            ran.get("globset-globset-7a2042b77e1a6217")
                .map(String::as_str),
            Some("f8d36cec9978f96dec82599e9a972f1b8bc6f36800d4468b571b222e320187de:141"),
        );
        assert_eq!(
            ran.get("ripgrep-build-script-build-13c90b9bb2c18bf4")
                .map(String::as_str),
            Some("c63d100c55b078f5b475e223d3a116bc54c7bd2df6221caabd78ffddb44bf15e:141"),
        );
        assert_eq!(
            ran.get("ripgrep-rg-0f9d214382e3a6b5").map(String::as_str),
            Some("a2160bf228fae8aff46fb0bdeceb8789974bd5828e53c4cfa6b38be49612d071:141"),
        );
        assert_eq!(ran.len(), 4);
    }

    /// Log from a build with BARGO_CACHE_ADDRESS=off: actions run locally
    /// with Prepare+Local stages but no CacheQuery.  Names must appear in ran
    /// with empty digests.
    const FIXTURE_NO_CACHE: &str = concat!(
        r#"{"command_line_args": ["buck2", "build"], "expanded_command_line_args": ["buck2", "build"]}"#,
        "\n",
        r#"{"Event": {"span_id": 100, "parent_id": 0, "data": {"SpanStart": {"data": {"ActionExecution": {"key": {"owner": {"TargetLabel": {"label": {"package": "root//", "name": "foo-foo-aaaa"}}}}, "kind": "Run", "name": {"category": "rustc", "identifier": ""}}}}}}}"#,
        "\n",
        r#"{"Event": {"span_id": 101, "parent_id": 100, "data": {"SpanStart": {"data": {"ExecutorStage": {"stage": {"Prepare": {}}}}}}}}"#,
        "\n",
        r#"{"Event": {"span_id": 102, "parent_id": 100, "data": {"SpanStart": {"data": {"ExecutorStage": {"stage": {"Local": {"command": ["rustc", "--edition", "2021"]}}}}}}}}"#,
        "\n",
        r#"{"Event": {"span_id": 200, "parent_id": 0, "data": {"SpanStart": {"data": {"ActionExecution": {"key": {"owner": {"TargetLabel": {"label": {"package": "root//", "name": "bar-bar-bbbb"}}}}, "kind": "Run", "name": {"category": "rustc", "identifier": ""}}}}}}}"#,
        "\n",
        r#"{"Event": {"span_id": 201, "parent_id": 200, "data": {"SpanStart": {"data": {"ExecutorStage": {"stage": {"Local": {"command": ["rustc", "--edition", "2021"]}}}}}}}}"#,
        "\n",
    );

    /// Log from a build where every action was served from the REAPI cache
    /// (CacheQuery hit, no Local stage).
    const FIXTURE_ALL_HITS: &str = concat!(
        r#"{"command_line_args": ["buck2", "build"], "expanded_command_line_args": ["buck2", "build"]}"#,
        "\n",
        r#"{"Event": {"span_id": 100, "parent_id": 0, "data": {"SpanStart": {"data": {"ActionExecution": {"key": {"owner": {"TargetLabel": {"label": {"package": "root//", "name": "foo-foo-aaaa"}}}}, "kind": "Run", "name": {"category": "rustc", "identifier": ""}}}}}}}"#,
        "\n",
        r#"{"Event": {"span_id": 101, "parent_id": 100, "data": {"SpanStart": {"data": {"ExecutorStage": {"stage": {"CacheQuery": {"action_digest": "abcdef:100", "cache_type": 0}}}}}}}}"#,
        "\n",
    );

    /// Log where buck2 emits Event lines but no ActionExecution spans: an
    /// unknown format that must trigger fallback.
    const FIXTURE_UNKNOWN_FORMAT: &str = r#"{"Event":{"span_id":1,"parent_id":0,"data":{"SpanStart":{"data":{"SomeFutureEvent":{}}}}}}
{"Event":{"span_id":2,"parent_id":0,"data":{"SpanEnd":{}}}}
"#;

    #[test]
    fn what_ran_from_log_fallback_on_invalid_json() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.json-lines");
        std::fs::write(&log, "not json\n").unwrap();
        assert!(
            what_ran_from_log(&log).is_none(),
            "invalid JSON should trigger fallback"
        );
    }

    #[test]
    fn what_ran_from_log_no_cache_address() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.json-lines");
        std::fs::write(&log, FIXTURE_NO_CACHE).unwrap();

        let ran = what_ran_from_log(&log).expect("should parse without fallback");

        // Both actions ran locally (no CacheQuery): present with empty digest.
        assert_eq!(ran.get("foo-foo-aaaa").map(String::as_str), Some(""));
        assert_eq!(ran.get("bar-bar-bbbb").map(String::as_str), Some(""));
        assert_eq!(ran.len(), 2);
    }

    #[test]
    fn what_ran_from_log_all_cache_hits() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.json-lines");
        std::fs::write(&log, FIXTURE_ALL_HITS).unwrap();

        let ran = what_ran_from_log(&log).expect("should parse without fallback");

        assert_eq!(
            ran.get("foo-foo-aaaa").map(String::as_str),
            Some("abcdef:100")
        );
        assert_eq!(ran.len(), 1);
    }

    #[test]
    fn what_ran_from_log_unknown_format_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.json-lines");
        std::fs::write(&log, FIXTURE_UNKNOWN_FORMAT).unwrap();
        assert!(
            what_ran_from_log(&log).is_none(),
            "event log with no ActionExecution spans should fall back to subprocess"
        );
    }

    #[test]
    fn what_ran_from_log_noop_returns_empty_not_fallback() {
        // A noop build: daemon held everything, so ActionExecution spans appear
        // but no ExecutorStage children.  ran is empty but Some (not None).
        let noop = concat!(
            r#"{"command_line_args":["buck2","build"],"expanded_command_line_args":["buck2","build"]}"#,
            "\n",
            r#"{"Event":{"span_id":100,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"foo-foo-aaaa"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}"#,
            "\n",
        );
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.json-lines");
        std::fs::write(&log, noop).unwrap();

        let ran = what_ran_from_log(&log).expect("noop log should not fall back");
        assert!(ran.is_empty(), "noop build: nothing ran");
    }

    /// A cancelled build whose event log was truncated mid-write (last line is
    /// not valid JSON) must fall back to the subprocess, not return partial data.
    #[test]
    fn what_ran_from_log_truncated_log_falls_back() {
        // One completed action (Local stage) followed by a truncated line.
        let truncated = concat!(
            r#"{"command_line_args":["buck2","build"],"expanded_command_line_args":["buck2","build"]}"#,
            "\n",
            r#"{"Event":{"span_id":100,"parent_id":0,"data":{"SpanStart":{"data":{"ActionExecution":{"key":{"owner":{"TargetLabel":{"label":{"package":"root//","name":"foo-foo-aaaa"}}}},"kind":"Run","name":{"category":"rustc","identifier":""}}}}}}}"#,
            "\n",
            r#"{"Event":{"span_id":101,"parent_id":100,"data":{"SpanStart":{"data":{"ExecutorStage":{"stage":{"Local":{"command":["rustc"]}}}}}}}}}"#,
            "\n",
            // Truncated line from a cancelled build:
            r#"{"Event":{"span_id":102,"par"#,
        );
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.json-lines");
        std::fs::write(&log, truncated).unwrap();

        assert!(
            what_ran_from_log(&log).is_none(),
            "truncated log must fall back to subprocess"
        );
    }
}

/// What a failed action printed and how it ended, by unit name.
pub(super) struct Failure {
    status: ExitStatus,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
}

/// The failures the last build's actions saved (see [`action::FAILED`]), by
/// unit name: a library's metadata-only twin counts as its library.
pub(super) fn failures(root: &Path) -> CargoResult<BTreeMap<String, Failure>> {
    let dir = root.join(action::FAILED);
    let mut failures = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(failures);
    };
    let mut names = BTreeSet::new();
    for entry in entries {
        let file = entry?.file_name();
        let file = file.to_string_lossy();
        if let Some(name) = file.strip_suffix(&format!(".{}", action::STATUS)) {
            names.insert(name.to_owned());
        }
    }
    for name in names {
        let read = |suffix: &str| paths::read_bytes(&dir.join(format!("{name}.{suffix}")));
        let raw = String::from_utf8_lossy(&read(action::STATUS)?)
            .trim()
            .to_owned();
        let raw: i64 = raw
            .parse()
            .with_context(|| format!("bad exit status `{raw}` saved for `{name}`"))?;
        let failure = Failure {
            status: status_from_raw(raw)?,
            stdout: read(action::STDOUT)?,
            stderr: read(action::STDERR)?,
        };
        let unit = name.strip_suffix(META).unwrap_or(&name).to_owned();
        failures.entry(unit).or_insert(failure);
    }
    Ok(failures)
}

#[cfg(unix)]
fn status_from_raw(raw: i64) -> CargoResult<ExitStatus> {
    use std::os::unix::process::ExitStatusExt as _;
    Ok(ExitStatus::from_raw(i32::try_from(raw)?))
}

#[cfg(windows)]
fn status_from_raw(raw: i64) -> CargoResult<ExitStatus> {
    use std::os::windows::process::ExitStatusExt as _;
    Ok(ExitStatus::from_raw(u32::try_from(raw)?))
}

/// What one build reported, for [`report`].
pub(super) struct Built<'a, 'b> {
    pub units: &'b BTreeMap<String, &'a Unit>,
    /// The units buck2 was asked for.
    pub all: &'b BTreeSet<&'b str>,
    pub outputs: &'b BTreeMap<String, Outputs>,
    pub ran: &'b BTreeMap<String, String>,
    pub failed: &'b BTreeMap<String, Failure>,
}

/// Prints each unit's lines in dependency order, as the job queue would
/// have, and records the digests of what built. Returns the units that were
/// fresh, or the first failure.
pub(super) fn report(
    runner: &BuildRunner<'_, '_>,
    root: &Path,
    built: &Built<'_, '_>,
) -> CargoResult<Reported> {
    let gctx = runner.bcx.gctx;
    let digests = root.join(DIGESTS);
    let mut known = load_digests(&digests);
    let changed = |name: &str| {
        let meta = format!("{name}{META}");
        [name, meta.as_str()].iter().any(|action| {
            built
                .ran
                .get(*action)
                .is_some_and(|digest| digest.is_empty() || known.get(*action) != Some(digest))
        })
    };
    let order = order(runner, built);
    let blocked = blocked(runner, built, &order);
    let mut last_of_package: BTreeMap<PackageId, &str> = BTreeMap::new();
    for name in &order {
        last_of_package.insert(built.units[*name].pkg.package_id(), name);
    }

    let dedupe = DiagDedupe::new(gctx);
    let warnings = gctx.warning_handling().unwrap_or_default();
    let wrapper = &runner.bcx.rustc().workspace_wrapper;
    let mut printed: BTreeSet<(PackageId, bool)> = BTreeSet::new();
    let mut errors: Vec<anyhow::Error> = Vec::new();
    let mut fresh = BTreeSet::new();
    let mut unused = Vec::new();
    // What is now in each documentation slot: see `doc_slot`.
    let mut slots = BTreeMap::new();
    for name in order.iter().copied() {
        if blocked.contains(name) {
            continue;
        }
        let unit = built.units[name];
        let id = unit.pkg.package_id();
        let failed = built.failed.get(name);
        // Every crate's documentation shares one directory, as with the job
        // queue: what another build put in this crate's place makes it dirty.
        let slot = unit.mode.is_doc().then(|| doc_slot(unit));
        let current = built.ran.get(name).or(known.get(name)).cloned();
        let displaced = slot
            .as_ref()
            .is_some_and(|s| known.get(s) != current.as_ref());
        let dirty = failed.is_some() || changed(name) || displaced;
        if let (Some(slot), Some(current)) = (slot, current.filter(|_| failed.is_none())) {
            slots.insert(slot, current);
        }
        if !dirty {
            fresh.insert(name.to_owned());
        }
        // As the job queue does: documenting a package is noted apart from
        // compiling it.
        let doc = unit.mode.is_doc();
        if dirty && printed.insert((id, doc)) {
            let verb = if doc {
                "Documenting"
            } else if unit.mode.is_check() {
                "Checking"
            } else {
                "Compiling"
            };
            gctx.shell().status(verb, &unit.pkg)?;
        } else if !dirty && last_of_package[&id] == name && printed.insert((id, doc)) {
            gctx.shell().verbose(|c| c.status("Fresh", &unit.pkg))?;
        }
        // The command the job queue would have run, with cargo's paths;
        // built only where it is shown.
        let cmd = || super::command(runner, unit, &BTreeMap::new()).map(|(cmd, ..)| cmd);
        if dirty && gctx.shell().verbosity() == Verbosity::Verbose {
            // Built before the shell is locked: building it may print.
            let cmd = cmd()?;
            gctx.shell().status("Running", cmd)?;
        }

        if unit.mode.is_run_custom_build() {
            if dirty && gctx.extra_verbose() {
                echo_script(runner, root, unit, failed, built.outputs.get(name))?;
            }
            if let Some(failure) = failed {
                // What it logged before it failed, as the job queue keeps it.
                print_log_messages(runner, unit, &logged(&failure.stdout), true)?;
                errors.push(script_error(unit, &cmd()?, failure));
                continue;
            }
            let logged_error = logged_error(runner, unit);
            let outputs = runner.build_script_outputs.lock().unwrap();
            let hash = runner.get_run_build_script_metadata(unit);
            let messages = outputs.get(hash).map(|o| o.log_messages.clone());
            drop(outputs);
            let show_warnings = logged_error.is_some() || unit.show_warnings(gctx);
            print_log_messages(runner, unit, &messages.unwrap_or_default(), show_warnings)?;
            errors.extend(logged_error);
            continue;
        }

        let stderr = match (
            failed,
            built.outputs.get(name).and_then(|o| o.stderr.as_ref()),
        ) {
            (Some(failure), _) => action::with_stdout(&failure.stdout, &failure.stderr)?,
            (None, Some(stderr)) => std::fs::read(root.join(stderr)).unwrap_or_default(),
            (None, None) => Vec::new(),
        };
        let seen = replay(
            runner,
            unit,
            &String::from_utf8_lossy(&stderr),
            &dedupe,
            warnings,
        )?;
        if let Some(names) = &seen.unused {
            unused.push((unit.clone(), names.clone()));
        }
        let denied = warnings == WarningHandling::Deny && 0 < seen.count.lints;
        if 0 < seen.count.total {
            let message = warning_count_message(unit, &seen.count, wrapper);
            if denied {
                gctx.shell().error(message)?;
            } else {
                gctx.shell().warn(message)?;
            }
        }
        if let Some(failure) = failed {
            errors.push(compile_error(unit, &cmd()?, failure, &seen));
        } else if denied && !runner.bcx.build_config.keep_going && !seen.count.supplanted_by_errors
        {
            errors.push(anyhow::format_err!(
                "warnings are denied by `build.warnings` configuration"
            ));
        }
    }

    // What built here is fresh next time; what failed is not.
    for (action, digest) in built.ran {
        let unit = action.strip_suffix(META).unwrap_or(action);
        if !digest.is_empty() && !built.failed.contains_key(unit) {
            known.insert(action.clone(), digest.clone());
        }
    }
    known.extend(slots);
    save_digests(&digests, &known)?;

    let mut errors = errors.into_iter();
    let Some(first) = errors.next() else {
        return Ok(Reported { fresh, unused });
    };
    // As the job queue does: later failures as they come, the first one last.
    for error in errors {
        crate::display_error(&error, &mut gctx.shell());
    }
    Err(first)
}

/// The units in dependency order; among units whose dependencies are all
/// placed, those with the most dependents first, as cargo's queue starts them.
fn order<'b>(runner: &BuildRunner<'_, '_>, built: &Built<'_, 'b>) -> Vec<&'b str> {
    let names: BTreeMap<&Unit, &'b str> = built
        .all
        .iter()
        .map(|name| (built.units[*name], *name))
        .collect();
    let deps = |name: &str| -> BTreeSet<&'b str> {
        let deps = runner.unit_deps(built.units[name]).iter();
        deps.filter_map(|dep| names.get(&dep.unit).copied())
            .collect()
    };
    let mut waiting: BTreeMap<&'b str, BTreeSet<&'b str>> =
        built.all.iter().map(|name| (*name, deps(name))).collect();
    // As cargo's dependency queue: the more units wait on one, transitively,
    // the sooner it starts.
    let mut direct: BTreeMap<&'b str, BTreeSet<&'b str>> = BTreeMap::new();
    for (name, deps) in &waiting {
        for dep in deps {
            direct.entry(dep).or_default().insert(name);
        }
    }
    let mut dependents: BTreeMap<&'b str, usize> = BTreeMap::new();
    for name in waiting.keys() {
        let mut seen = BTreeSet::new();
        let mut stack = vec![*name];
        while let Some(at) = stack.pop() {
            if seen.insert(at) {
                stack.extend(direct.get(at).into_iter().flatten().copied());
            }
        }
        dependents.insert(name, seen.len());
    }
    let mut order = Vec::with_capacity(waiting.len());
    while !waiting.is_empty() {
        let ready = waiting.iter().filter(|(_, deps)| deps.is_empty());
        let next = ready.map(|(name, _)| *name).max_by_key(|name| {
            (
                dependents.get(name).copied().unwrap_or(0),
                std::cmp::Reverse(*name),
            )
        });
        // A cycle cannot happen in cargo's unit graph; place the rest as they come.
        let next = next.unwrap_or_else(|| *waiting.keys().next().unwrap());
        waiting.remove(next);
        for deps in waiting.values_mut() {
            deps.remove(next);
        }
        order.push(next);
    }
    order
}

/// Units that never ran because something they depend on failed.
fn blocked<'b>(
    runner: &BuildRunner<'_, '_>,
    built: &Built<'_, 'b>,
    order: &[&'b str],
) -> BTreeSet<&'b str> {
    let mut blocked = BTreeSet::new();
    let mut broken: BTreeSet<&Unit> = built
        .failed
        .keys()
        .filter_map(|name| built.units.get(name).copied())
        .collect();
    for name in order {
        let unit = built.units[*name];
        if runner
            .unit_deps(unit)
            .iter()
            .any(|dep| broken.contains(&dep.unit))
        {
            blocked.insert(*name);
            broken.insert(unit);
        }
    }
    blocked
}

/// Echoes what a script that ran printed, each line marked with its
/// package, as the job queue does under `-vv`; stdout before stderr, as
/// they were saved apart.
fn echo_script(
    runner: &BuildRunner<'_, '_>,
    root: &Path,
    unit: &Unit,
    failed: Option<&Failure>,
    outputs: Option<&Outputs>,
) -> CargoResult<()> {
    let (stdout, stderr) = match (failed, outputs) {
        (Some(failure), _) => (failure.stdout.clone(), failure.stderr.clone()),
        (None, Some(outputs)) => {
            let read = |path: Option<std::path::PathBuf>| {
                path.and_then(|path| std::fs::read(root.join(path)).ok())
            };
            let out = outputs.out.as_ref();
            let stdout = read(out.map(|out| Path::new(out).join(action::SCRIPT_STDOUT)));
            let stderr = read(outputs.stderr.as_ref().map(Into::into));
            let roots = action::Roots {
                project: super::utf8(root)?.to_owned(),
                workspace: super::utf8(runner.bcx.ws.root())?.to_owned(),
            };
            let out_dir = runner.files().out_dir(unit);
            let stdout = action::load_stdout(&stdout.unwrap_or_default(), &out_dir, &roots)?;
            (stdout, stderr.unwrap_or_default())
        }
        (None, None) => return Ok(()),
    };
    let id = unit.pkg.package_id();
    let prefix = format!("[{} {}] ", id.name(), id.version());
    let gctx = runner.bcx.gctx;
    for line in String::from_utf8_lossy(&stdout).lines() {
        writeln!(gctx.shell().out(), "{prefix}{line}")?;
    }
    for line in String::from_utf8_lossy(&stderr).lines() {
        let mut shell = gctx.shell();
        shell.print_ansi_stderr(format!("{prefix}{line}").as_bytes())?;
        shell.err().write_all(b"\n")?;
    }
    Ok(())
}

/// What [`replay`] saw of a unit's diagnostics.
struct Seen {
    count: WarningCount,
    errors: usize,
    warnings: usize,
    /// The dependencies rustc reported the crate does not use.
    unused: Option<BTreeSet<InternedString>>,
}

/// What [`report`] learned from the units' output.
pub(super) struct Reported {
    /// The units that were up to date before this build.
    pub(super) fresh: BTreeSet<String>,
    /// Each unit's unused dependencies, for cargo's `unused_dependencies`.
    pub(super) unused: Vec<(Unit, BTreeSet<InternedString>)>,
}

/// The variables a crate read and was not given, by its saved rustc output:
/// first in it if it compiled, else in an error for each `env!`.
pub(super) fn env_read(stderr: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(stderr);
    let first = text.lines().next().unwrap_or_default();
    if first.contains(action::ENV_LINE)
        && let Ok(mut line) = serde_json::from_str::<Value>(first)
    {
        return serde_json::from_value(line[action::ENV_LINE].take()).unwrap_or_default();
    }
    let undefined = |line: &str| {
        let error: Value = serde_json::from_str(line).ok()?;
        let name = error["message"]
            .as_str()?
            .strip_prefix("environment variable `")?
            .strip_suffix("` not defined at compile time")?;
        Some(name.to_owned())
    };
    text.lines().filter_map(undefined).collect()
}

/// Shows a unit's saved rustc output as the job queue shows it live, and
/// counts it as the job queue does.
fn replay(
    runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    stderr: &str,
    dedupe: &DiagDedupe<'_>,
    warnings: WarningHandling,
) -> CargoResult<Seen> {
    #[derive(serde::Deserialize)]
    struct Diagnostic {
        rendered: Option<String>,
        message: String,
        level: String,
        #[serde(default)]
        children: Vec<Child>,
        code: Option<Value>,
    }
    #[derive(serde::Deserialize)]
    struct Child {
        #[serde(default)]
        spans: Vec<Span>,
    }
    #[derive(serde::Deserialize)]
    struct Span {
        suggestion_applicability: Option<String>,
    }

    let gctx = runner.bcx.gctx;
    let format = runner.bcx.build_config.message_format;
    let mut seen = Seen {
        count: WarningCount::default(),
        errors: 0,
        warnings: 0,
        unused: None,
    };
    for line in stderr.lines() {
        if !line.starts_with('{') {
            // Not rustc's JSON, such as a linker's output: shown as it is.
            let mut shell = gctx.shell();
            shell.print_ansi_stderr(line.as_bytes())?;
            shell.err().write_all(b"\n")?;
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            // Looks like JSON but is not, such as a proc macro's `{`: as it is.
            let mut shell = gctx.shell();
            shell.print_ansi_stderr(line.as_bytes())?;
            shell.err().write_all(b"\n")?;
            continue;
        };
        if let Some(names) = value.get("unused_extern_names") {
            // Kept to themselves, as the job queue does.
            seen.unused = Some(serde_json::from_value(names.clone())?);
            continue;
        }
        if value.get(action::ENV_LINE).is_some() {
            continue;
        }
        if let Some(stdout) = value[action::STDOUT_LINE].as_str() {
            writeln!(gctx.shell().out(), "{stdout}")?;
            continue;
        }
        let Ok(diag) = serde_json::from_value::<Diagnostic>(value) else {
            // An artifact notification and the like, which cargo keeps to itself.
            continue;
        };
        let Some(rendered) = diag.rendered else {
            continue;
        };
        if diag.message.starts_with("aborting due to")
            || diag.message.ends_with("warning emitted")
            || diag.message.ends_with("warnings emitted")
        {
            continue;
        }
        match diag.level.as_str() {
            "warning" => seen.warnings += 1,
            "error" => seen.errors += 1,
            _ => {}
        }
        let lint = diag.code.is_some();
        if let MessageFormat::Json {
            render_diagnostics: false,
            ansi,
            ..
        } = format
        {
            emit_json(runner, unit, line, ansi)?;
            continue;
        }
        if diag.level == "warning" && lint && warnings == WarningHandling::Allow {
            continue;
        }
        let fixable = diag.children.iter().any(|child| {
            child
                .spans
                .iter()
                .any(|span| span.suggestion_applicability.as_deref() == Some("MachineApplicable"))
        });
        let rendered = rendered.strip_suffix('\n').unwrap_or(&rendered);
        let emitted = dedupe.emit_diag(rendered)?;
        match diag.level.as_str() {
            "warning" => bump(&mut seen.count, lint && unit.is_local(), emitted, fixable),
            "error" => {
                seen.count.fixable = FixableWarnings::NotAllowed;
                seen.count.supplanted_by_errors = true;
            }
            _ => {}
        }
    }
    Ok(seen)
}

/// One rustc diagnostic as a `compiler-message`, as the job queue writes it.
fn emit_json(runner: &BuildRunner<'_, '_>, unit: &Unit, line: &str, ansi: bool) -> CargoResult<()> {
    let mut message: Value = serde_json::from_str(line)?;
    // rustc is always asked for colour, so the choice can be made here.
    if !ansi && let Some(rendered) = message["rendered"].as_str() {
        message["rendered"] = anstream::adapter::strip_str(rendered).to_string().into();
    }
    let msg = machine_message::FromCompiler {
        package_id: unit.pkg.package_id().to_spec(),
        manifest_path: unit.pkg.manifest_path(),
        target: &unit.target,
        message: serde_json::value::to_raw_value(&message)?,
    };
    writeln!(runner.bcx.gctx.shell().out(), "{}", msg.to_json_string())?;
    Ok(())
}

/// cargo's error for a unit rustc failed to compile.
fn compile_error(
    unit: &Unit,
    cmd: &impl std::fmt::Display,
    failure: &Failure,
    seen: &Seen,
) -> anyhow::Error {
    let process = ProcessError::new(
        &format!("process didn't exit successfully: {cmd}"),
        Some(failure.status),
        None,
    );
    let process = anyhow::Error::new(process);
    if unit.mode.is_doc() {
        // The job queue's rustdoc words it so, whatever rustdoc printed.
        let process = super::super::verbose_if_simple_exit_code(process);
        return process.context(format!("could not document `{}`", unit.pkg.name()));
    }
    let process = if seen.errors == 0 {
        // As the job queue: an error without diagnostics is shown in full.
        process
    } else {
        super::super::verbose_if_simple_exit_code(process)
    };
    let warnings = match seen.warnings {
        0 => String::new(),
        1 => "; 1 warning emitted".to_string(),
        count => format!("; {count} warnings emitted"),
    };
    let errors = match seen.errors {
        0 => String::new(),
        1 => " due to 1 previous error".to_string(),
        count => format!(" due to {count} previous errors"),
    };
    let name = super::super::descriptive_pkg_name(&unit.pkg.name(), &unit.target, &unit.mode);
    process.context(format!("could not compile {name}{errors}{warnings}"))
}

/// cargo's error for a build script that failed, with what it printed.
fn script_error(unit: &Unit, cmd: &impl std::fmt::Display, failure: &Failure) -> anyhow::Error {
    let output = Output {
        status: failure.status,
        stdout: failure.stdout.clone(),
        stderr: failure.stderr.clone(),
    };
    let process = ProcessError::new(
        &format!("process didn't exit successfully: {cmd}"),
        Some(failure.status),
        Some(&output),
    );
    anyhow::Error::new(process).context(format!(
        "failed to run custom build command for `{}`",
        unit.pkg
    ))
}

/// cargo's error for a build script that succeeded but logged errors.
fn logged_error(runner: &BuildRunner<'_, '_>, unit: &Unit) -> Option<anyhow::Error> {
    let outputs = runner.build_script_outputs.lock().unwrap();
    let hash = runner.get_run_build_script_metadata(unit);
    let output = outputs.get(hash)?;
    let errs = output
        .log_messages
        .iter()
        .any(|(s, _)| *s == Severity::Error);
    errs.then(|| {
        anyhow::format_err!("build script logged errors").context(format!(
            "failed to run custom build command for `{}`",
            unit.pkg
        ))
    })
}

/// The `cargo::warning`s and `cargo::error`s in a script's stdout.
fn logged(stdout: &[u8]) -> Vec<(Severity, String)> {
    let stdout = String::from_utf8_lossy(stdout);
    let lines = stdout.lines().filter_map(|line| {
        if let Some(error) = line.strip_prefix(CARGO_ERROR_SYNTAX) {
            return Some((Severity::Error, error.to_owned()));
        }
        let warning = line.strip_prefix(OLD_CARGO_WARNING_SYNTAX);
        let warning = warning.or_else(|| line.strip_prefix(NEW_CARGO_WARNING_SYNTAX));
        warning.map(|warning| (Severity::Warning, warning.to_owned()))
    });
    lines.collect()
}

/// A script's `cargo::warning`s and `cargo::error`s, as the job queue shows
/// them when the script finishes: warnings only if `show_warnings`.
fn print_log_messages(
    runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    messages: &[(Severity, String)],
    show_warnings: bool,
) -> CargoResult<()> {
    let any_error = messages.iter().any(|(s, _)| *s == Severity::Error);
    if messages.is_empty() || !(show_warnings || any_error) {
        return Ok(());
    }
    let mut shell = runner.bcx.gctx.shell();
    for (severity, message) in messages {
        let message = format!("{}@{}: {message}", unit.pkg.name(), unit.pkg.version());
        match severity {
            Severity::Error => shell.error(message)?,
            Severity::Warning => shell.warn(message)?,
        }
    }
    Ok(())
}

/// The key, among the digests, of what a documentation unit's crate last had
/// in its kind's shared documentation directory.
fn doc_slot(unit: &Unit) -> String {
    let kind = match &unit.kind {
        CompileKind::Host => "host".to_owned(),
        CompileKind::Target(t) => t.short_name().to_owned(),
    };
    format!("doc:{kind}:{}", unit.target.crate_name())
}

fn load_digests(path: &Path) -> BTreeMap<String, String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines = text.lines().filter_map(|line| line.split_once('\t'));
    lines
        .map(|(name, digest)| (name.to_owned(), digest.to_owned()))
        .collect()
}

fn save_digests(path: &Path, digests: &BTreeMap<String, String>) -> CargoResult<()> {
    let text: String = digests
        .iter()
        .map(|(name, digest)| format!("{name}\t{digest}\n"))
        .collect();
    paths::write(path, text)
}

/// Counts one warning; `local_lint` if it is a lint in a local package.
///
/// `DrainState::bump_warning_count`'s, copied rather than shared so that
/// `job_queue` stays as upstream wrote it and merges cleanly; the
/// `*_as_the_job_queue_does` tests keep the two in step.
fn bump(count: &mut WarningCount, local_lint: bool, emitted: bool, fixable: bool) {
    count.total += 1;
    if local_lint {
        count.lints += 1;
    }
    if !emitted {
        count.duplicates += 1;
    } else if fixable {
        count.fixable = match count.fixable {
            FixableWarnings::NotAllowed => FixableWarnings::NotAllowed,
            FixableWarnings::Zero => FixableWarnings::Positive(1),
            FixableWarnings::Positive(n) => FixableWarnings::Positive(n + 1),
        };
    }
}

/// The line summing up a unit's warnings, such as "`foo` (lib) generated 1
/// warning". `DrainState::report_warning_count`'s, copied as [`bump`] is.
fn warning_count_message(
    unit: &Unit,
    count: &WarningCount,
    rustc_workspace_wrapper: &Option<std::path::PathBuf>,
) -> String {
    use std::fmt::Write as _;
    let mut message =
        super::super::descriptive_pkg_name(&unit.pkg.name(), &unit.target, &unit.mode);
    message.push_str(" generated ");
    match count.total {
        1 => message.push_str("1 warning"),
        n => {
            let _ = write!(message, "{n} warnings");
        }
    };
    match count.duplicates {
        0 => {}
        1 => message.push_str(" (1 duplicate)"),
        n => {
            let _ = write!(message, " ({n} duplicates)");
        }
    }
    // `cargo fix` only for a local unit with fixable warnings and no errors,
    // and it has no option for build scripts or rustdoc.
    let FixableWarnings::Positive(fixable) = count.fixable else {
        return message;
    };
    if !unit.is_local()
        || unit.target.is_custom_build()
        || unit.mode.is_doc()
        || unit.mode.is_doc_scrape()
    {
        return message;
    }
    let clippy = std::ffi::OsStr::new("clippy-driver");
    let is_clippy = rustc_workspace_wrapper.as_ref().and_then(|x| x.file_stem()) == Some(clippy);
    let command = if is_clippy {
        "cargo clippy --fix"
    } else {
        "cargo fix"
    };
    let mut args = format!("{} -p {}", unit.target.description_named(), unit.pkg.name());
    if unit.mode.is_rustc_test() && !(unit.target.is_test() || unit.target.is_bench()) {
        args.push_str(" --tests");
    }
    let plural = if fixable > 1 { "s" } else { "" };
    #[expect(clippy::disallowed_methods, reason = "consistency with clippy")]
    let cli_lints = std::env::var_os("CLIPPY_ARGS")
        .and_then(|lints| lints.into_string().ok())
        .filter(|_| is_clippy)
        // Clippy takes lints through the CLI, each flag separated by "__CLIPPY_HACKERY__".
        .map(|lints| {
            format!(
                " -- {}",
                lints.replace("__CLIPPY_HACKERY__", " ").trim_ascii_end()
            )
        })
        .unwrap_or_default();
    let _ = write!(
        message,
        " (run `{command} --{args}{cli_lints}` to apply {fixable} suggestion{plural})"
    );
    message
}
