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
    /// Bytes of each unit's crate source, by key, once counted: the rate at
    /// which units never timed are estimated, without counting again. Apart
    /// from the times, as a unit only fetched from the cache has a size but
    /// no time.
    #[serde(default)]
    size: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
struct Entry {
    /// Seconds its tool ran, from its token to its end.
    secs: f64,
    /// When it was measured, in seconds since the Unix epoch.
    at: u64,
}

/// The key `unit`'s time is kept under.
pub(super) fn key(unit: &Unit) -> String {
    let target = &unit.target;
    let kind = target.kind().description();
    let (package, name, mode) = (unit.pkg.name(), target.name(), unit.mode);
    format!("{package} {name} {kind} {mode:?} {}", unit.profile.name)
}

/// Puts `new` times and `sizes` in `record`, measured at `now`: a time not
/// there yet at once, one there only once its entry is [`REFRESH`] old; a
/// size whenever it differs. Whether anything changed.
fn merge(
    record: &mut Record,
    new: BTreeMap<String, f64>,
    sizes: &BTreeMap<String, u64>,
    now: u64,
) -> bool {
    let mut changed = false;
    for (key, secs) in new {
        let stale = record
            .unit
            .get(&key)
            .is_none_or(|e| now.saturating_sub(e.at) >= REFRESH);
        if stale {
            record.unit.insert(key, Entry { secs, at: now });
            changed = true;
        }
    }
    for (key, bytes) in sizes {
        changed |= record.size.insert(key.clone(), *bytes) != Some(*bytes);
    }
    changed
}

/// Each key's time, in seconds, and size, in bytes, from the record at
/// `path`: none if it is missing or unreadable, as the next build writes it
/// again.
#[cfg_attr(not(unix), allow(dead_code))]
pub(super) fn read(path: &Path) -> (BTreeMap<String, f64>, BTreeMap<String, u64>) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let record: Record = toml::from_str(&text).unwrap_or_default();
    let times = record.unit.into_iter().map(|(k, e)| (k, e.secs)).collect();
    (times, record.size)
}

/// Merges `new` times and `sizes` into this machine's record, which is not
/// written again when that changes nothing.
pub(super) fn record(
    gctx: &GlobalContext,
    new: BTreeMap<String, f64>,
    sizes: &BTreeMap<String, u64>,
) -> CargoResult<()> {
    if new.is_empty() && sizes.is_empty() {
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
    if !merge(&mut record, new, sizes, now) {
        return Ok(());
    }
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
        Entry { secs, at }
    }

    #[test]
    fn a_new_unit_is_kept_at_once() {
        let mut record = Record::default();
        let new = BTreeMap::from([("a".to_owned(), 2.0)]);
        merge(&mut record, new, &BTreeMap::new(), 100);
        assert_eq!(
            record.unit,
            BTreeMap::from([("a".to_owned(), entry(2.0, 100))])
        );
    }

    #[test]
    fn sizes_are_kept_apart_from_times_and_outlive_a_refresh() {
        let mut record = Record::default();
        let sizes = BTreeMap::from([("a".to_owned(), 400)]);
        let new = BTreeMap::from([("a".to_owned(), 2.0)]);
        assert!(merge(&mut record, new.clone(), &sizes, 100));
        // A week on, `a` is timed again but not sized: its size stays.
        assert!(merge(
            &mut record,
            new.clone(),
            &BTreeMap::new(),
            100 + REFRESH
        ));
        assert_eq!(record.size["a"], 400);
        // A size alone, of a unit that did not run, is kept too.
        let b = BTreeMap::from([("b".to_owned(), 7)]);
        assert!(merge(&mut record, BTreeMap::new(), &b, 100 + REFRESH));
        assert_eq!(record.size["b"], 7);
        // Nothing new: nothing to write.
        assert!(!merge(&mut record, new, &sizes, 101 + REFRESH));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(&path, toml::to_string(&record).unwrap()).unwrap();
        assert_eq!(
            read(&path).1,
            BTreeMap::from([("a".to_owned(), 400), ("b".to_owned(), 7)])
        );
    }

    #[test]
    fn a_unit_s_time_is_replaced_once_a_week_old() {
        let week = REFRESH;
        let unit = BTreeMap::from([
            ("fresh".to_owned(), entry(1.0, 1000)),
            ("old".to_owned(), entry(1.0, 1000)),
        ]);
        let new = BTreeMap::from([("fresh".to_owned(), 5.0), ("old".to_owned(), 5.0)]);
        let mut record = Record {
            unit,
            ..Record::default()
        };
        let sizes = BTreeMap::new();
        merge(&mut record, new.clone(), &sizes, 1000 + week - 1);
        assert_eq!(record.unit["fresh"], entry(1.0, 1000));
        merge(&mut record, new, &sizes, 1000 + week);
        assert_eq!(record.unit["old"], entry(5.0, 1000 + week));
    }

    #[test]
    fn a_missing_or_broken_record_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert_eq!(read(&path), (BTreeMap::new(), BTreeMap::new()));
        std::fs::write(&path, "not toml [").unwrap();
        assert_eq!(read(&path), (BTreeMap::new(), BTreeMap::new()));
        std::fs::write(&path, "[unit.\"a b\"]\nsecs = 1.5\nat = 3\n").unwrap();
        assert_eq!(read(&path).0, BTreeMap::from([("a b".to_owned(), 1.5)]));
    }
}
