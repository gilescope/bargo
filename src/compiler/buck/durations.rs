//! How long each unit took to build on this machine, kept in [`FILE`] in
//! cargo's home for every checkout: what orders the next build's units (see
//! [`super::priority`]). Keyed by package, target, mode and profile, not by
//! version, as a new version builds in about the time the last did. An
//! entry is replaced once it is [`REFRESH`] old, so concurrent builds seldom
//! write; it only ever orders work, so a wrong one costs time, never a
//! wrong output.

use std::collections::BTreeMap;
use std::io::{Read as _, Seek as _, Write as _};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use super::Unit;
use crate::GlobalContext;
use crate::util::errors::CargoResult;

pub(super) const FILE: &str = "bargo-durations.toml";

/// How old an entry is before a new time replaces it, in seconds.
const REFRESH: u64 = 7 * 24 * 60 * 60;

/// Appended to a library's key for its metadata twin.
pub(super) const META_KEY: &str = " meta";

#[derive(Serialize, Deserialize, Default)]
struct Record {
    #[serde(default)]
    unit: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
struct Entry {
    /// Seconds its tool ran, from its token to its end.
    secs: f64,
    /// When it was measured, in seconds since the Unix epoch.
    at: u64,
    /// Bytes of its crate's Rust source, where they were counted: with
    /// `secs`, the rate at which the next build estimates units never timed,
    /// without counting the timed ones' again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
}

/// The key `unit`'s time is kept under.
pub(super) fn key(unit: &Unit) -> String {
    let target = &unit.target;
    let kind = target.kind().description();
    let (package, name, mode) = (unit.pkg.name(), target.name(), unit.mode);
    format!("{package} {name} {kind} {mode:?} {}", unit.profile.name)
}

/// Puts `new` times in `record`, measured at `now`, with their `sizes`
/// where counted: a key not there yet at once, one there only once its entry
/// is [`REFRESH`] old, though a size it lacks is added at once.
fn merge(
    record: &mut BTreeMap<String, Entry>,
    new: BTreeMap<String, f64>,
    sizes: &BTreeMap<String, u64>,
    now: u64,
) {
    for (key, secs) in new {
        let bytes = sizes.get(&key).copied();
        match record.get_mut(&key) {
            Some(e) if now.saturating_sub(e.at) < REFRESH => e.bytes = e.bytes.or(bytes),
            _ => {
                record.insert(
                    key,
                    Entry {
                        secs,
                        at: now,
                        bytes,
                    },
                );
            }
        }
    }
}

/// Each key's time, in seconds, from the record at `path`, and the seconds
/// and bytes of those whose size was counted: none if it is missing or
/// unreadable, as the next build writes it again.
#[cfg_attr(not(unix), allow(dead_code))]
pub(super) fn read(path: &Path) -> (BTreeMap<String, f64>, Option<(f64, u64)>) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let record: Record = toml::from_str(&text).unwrap_or_default();
    let (secs, bytes) = record
        .unit
        .values()
        .filter_map(|e| Some((e.secs, e.bytes.filter(|b| *b > 0)?)))
        .fold((0.0, 0), |(s, b), (secs, bytes)| (s + secs, b + bytes));
    let times = record.unit.into_iter().map(|(k, e)| (k, e.secs)).collect();
    (times, (bytes > 0).then_some((secs, bytes)))
}

/// Merges `new` times, and the `sizes` counted of them, into this machine's
/// record.
pub(super) fn record(
    gctx: &GlobalContext,
    new: BTreeMap<String, f64>,
    sizes: &BTreeMap<String, u64>,
) -> CargoResult<()> {
    if new.is_empty() {
        return Ok(());
    }
    let description = "bargo's record of how long units took to build";
    let lock = gctx
        .cargo_home()
        .open_rw_exclusive_create(FILE, gctx, description)?;
    let mut file = lock.file();
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let mut record: Record = toml::from_str(&text).unwrap_or_default();
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    merge(&mut record.unit, new, sizes, now);
    let text = toml::to_string(&record).context("failed to serialize build times")?;
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(format!("{HEADER}{text}").as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

const HEADER: &str = "# How long each unit took to build on this machine, by bargo.\n\
                      # Orders the next build's work; safe to delete.\n";

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(secs: f64, at: u64) -> Entry {
        Entry {
            secs,
            at,
            bytes: None,
        }
    }

    #[test]
    fn a_new_unit_is_kept_at_once() {
        let mut record = BTreeMap::new();
        merge(
            &mut record,
            BTreeMap::from([("a".to_owned(), 2.0)]),
            &BTreeMap::new(),
            100,
        );
        assert_eq!(record, BTreeMap::from([("a".to_owned(), entry(2.0, 100))]));
    }

    #[test]
    fn a_unit_s_size_is_kept_with_its_time_and_gives_the_rate() {
        let mut record = BTreeMap::new();
        let new = BTreeMap::from([("a".to_owned(), 2.0), ("b".to_owned(), 1.0)]);
        let sizes = BTreeMap::from([("a".to_owned(), 400)]);
        merge(&mut record, new, &sizes, 100);
        assert_eq!(record["a"].bytes, Some(400));
        assert_eq!(record["b"].bytes, None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let text = toml::to_string(&Record { unit: record }).unwrap();
        std::fs::write(&path, text).unwrap();
        // Only the units of known size count towards the rate.
        assert_eq!(read(&path).1, Some((2.0, 400)));
    }

    #[test]
    fn a_unit_s_time_is_replaced_once_a_week_old() {
        let week = REFRESH;
        let mut record = BTreeMap::from([
            ("fresh".to_owned(), entry(1.0, 1000)),
            ("old".to_owned(), entry(1.0, 1000)),
        ]);
        let new = BTreeMap::from([("fresh".to_owned(), 5.0), ("old".to_owned(), 5.0)]);
        let sizes = BTreeMap::new();
        merge(&mut record, new.clone(), &sizes, 1000 + week - 1);
        assert_eq!(record["fresh"], entry(1.0, 1000));
        merge(&mut record, new, &sizes, 1000 + week);
        assert_eq!(record["old"], entry(5.0, 1000 + week));
    }

    #[test]
    fn a_missing_or_broken_record_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert_eq!(read(&path), (BTreeMap::new(), None));
        std::fs::write(&path, "not toml [").unwrap();
        assert_eq!(read(&path), (BTreeMap::new(), None));
        std::fs::write(&path, "[unit.\"a b\"]\nsecs = 1.5\nat = 3\n").unwrap();
        assert_eq!(read(&path).0, BTreeMap::from([("a b".to_owned(), 1.5)]));
    }
}
