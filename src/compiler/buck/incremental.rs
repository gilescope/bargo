//! rustc's incremental state: kept for the crates edited here, so that an
//! edit is rebuilt as fast as cargo does, without what it makes being shared.
//!
//! The shared cache is always asked first. On a miss:
//!
//! * with no state from an earlier build, rustc starts from nothing, and
//!   what it makes is shared as any output is;
//! * with state, rustc builds on it, and what it makes, and all that is
//!   built from that, stays in this checkout. rustc means it to be what a
//!   clean build makes; a bug there must not reach another checkout.
//!
//! Which of the two a unit is does not change what it builds, so it is not in
//! its command, and so not in its key: bargo writes it in [`RECORD`], which
//! the action reads. An action that is to be shared empties the state first,
//! whatever is there, so nothing shared was ever built on any.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use cargo_util::Sha256;
use cargo_util::paths;
use memchr::memmem;
use semver::Version;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use crate::util::errors::CargoResult;
use crate::workspace::Workspace;
use crate::workspace::profiles::Lto;
use crate::workspace::profiles::Profile;

/// Holds each unit's state. In `buck-out`, which a confined action may write.
const DIR: &str = "buck-out/bargo-incremental";
/// What rustc is given, in a unit's directory.
const STATE: &str = "state";
/// There once a compile that wrote the state has succeeded: until then the
/// state is a failed or refused attempt's, and is not built on.
const KEPT: &str = "kept";
/// Which units build on their state. Not in `buck-out`: an action may not say.
const RECORD: &str = ".bargo/incremental.json";
/// As release builds have without incremental state, where rustc's default is
/// 256: the program is as fast as cargo's, and an edit is rebuilt as quickly.
pub(super) const RELEASE_UNITS: u32 = 16;
/// The first rustc that writes each session anew: one before it rewrites the
/// last session's optimized files in place, and stopped then leaves them
/// broken.
const OPTIMIZED: Version = Version::new(1, 100, 0);

/// What [`RECORD`] says of a unit.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
struct Entry {
    /// Digest of its command and of all it depends on.
    key: String,
    /// It builds on its state, and what it makes is not shared.
    private: bool,
}

type Record = BTreeMap<String, Entry>;

/// Whether a crate that cargo does not make incremental is: one that may be
/// edited, in a release build, unless the user chose (`unset` is false) or
/// asked for fat LTO, which compiles it all again whatever changed.
pub(super) fn by_default(ws: &Workspace<'_>, unset: bool, local: bool, profile: &Profile) -> bool {
    let fat = match &profile.lto {
        Lto::Bool(fat) => *fat,
        Lto::Named(name) => name.as_str() == "fat",
        Lto::Off => false,
    };
    let rustc = ws.gctx().load_global_rustc(Some(ws));
    unset && local && !fat && rustc.is_ok_and(|rustc| rustc.version >= OPTIMIZED)
}

/// Settles which of `units`, as `rules.bzl` is given them, build on their
/// state, marks what is made of it `unshared`, and tells the actions.
pub(super) fn settle(project: &Path, units: &mut [Value]) -> CargoResult<()> {
    if units.iter().all(|unit| unit["incremental"].is_null()) {
        return Ok(());
    }
    let path = project.join(RECORD);
    // Unreadable, it is written anew: state that is there is then built on.
    let mut record: Record = std::fs::read(&path)
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    let by_name = units
        .iter()
        .map(|unit| (unit["name"].as_str().unwrap_or_default(), unit))
        .collect();
    let mut settled = BTreeMap::new();
    for name in units.iter().filter_map(|unit| unit["name"].as_str()) {
        settle_one(project, &by_name, &record, name, &mut settled);
    }
    let settled: BTreeMap<String, Entry> = settled
        .into_iter()
        .map(|(name, entry)| (name.to_owned(), entry))
        .collect();
    for unit in units.iter_mut() {
        let name = unit["name"].as_str().unwrap_or_default().to_owned();
        let entry = &settled[&name];
        if entry.private {
            unit["unshared"] = json!(true);
        }
        // A library's two actions share its state: the full one's says.
        if unit["incremental"].as_str() == Some(&name) {
            record.insert(name, entry.clone());
        }
    }
    paths::create_dir_all(project.join(".bargo"))?;
    paths::write_if_changed(&path, serde_json::to_vec(&record)?)
}

/// Settles `name`, after all it depends on.
fn settle_one<'a>(
    project: &Path,
    units: &BTreeMap<&'a str, &'a Value>,
    record: &Record,
    name: &'a str,
    settled: &mut BTreeMap<&'a str, Entry>,
) -> Entry {
    if let Some(entry) = settled.get(name) {
        return entry.clone();
    }
    let unit = units.get(name).copied().unwrap_or(&Value::Null);
    let mut key = Sha256::new();
    key.update(unit.to_string().as_bytes());
    let mut private = false;
    let deps = unit["deps"].as_array().into_iter().flatten();
    for dep in deps.filter_map(Value::as_str) {
        let dep = settle_one(project, units, record, dep, settled);
        key.update(dep.key.as_bytes());
        private |= dep.private;
    }
    let key = key.finish_hex();
    if let Some(state) = unit["incremental"].as_str() {
        // As it was when last written: state that its own build left does not
        // make it another action, which would run again for nothing.
        private |= match record.get(name).filter(|entry| entry.key == key) {
            Some(entry) => entry.private,
            None => project.join(DIR).join(state).join(KEPT).exists(),
        };
    }
    let entry = Entry { key, private };
    settled.insert(name, entry.clone());
    entry
}

/// A unit's state, as its action uses it.
#[derive(Clone)]
pub(super) struct State {
    dir: PathBuf,
    private: bool,
}

impl State {
    /// The state of `unit`. What [`RECORD`] does not say is built on nothing.
    pub(super) fn of(project: &Path, unit: &str) -> CargoResult<State> {
        let path = project.join(RECORD);
        let record: Record = serde_json::from_slice(&paths::read_bytes(&path)?)
            .with_context(|| format!("failed to parse `{}`", path.display()))?;
        Ok(State {
            dir: project.join(DIR).join(unit),
            private: record.get(unit).is_some_and(|entry| entry.private),
        })
    }

    /// Whether what is built on it stays in this checkout.
    pub(super) fn private(&self) -> bool {
        self.private
    }

    /// Where rustc keeps it.
    pub(super) fn path(&self) -> PathBuf {
        self.dir.join(STATE)
    }

    /// Readies it for rustc, which must not be running on it: emptied if what
    /// rustc makes is to be shared.
    pub(super) fn ready(&self) -> CargoResult<()> {
        if !self.private && self.dir.exists() {
            paths::remove_dir_all(&self.dir)?;
        }
        paths::create_dir_all(self.path())
    }

    /// Says that the compile which wrote it succeeded: the next may use it.
    pub(super) fn keep(&self) -> CargoResult<()> {
        paths::write(self.dir.join(KEPT), b"")
    }
}

/// Gives the objects in the libraries in `out` names that are the same in
/// every build. rustc puts a tag, drawn at random each run, in those it
/// makes incrementally (`util.<unit>.<tag>.rcgu.o`): with it, a library
/// compiled again to the same code would rebuild all that depends on it.
pub(super) fn settle_names(out: &Path) -> CargoResult<()> {
    let entries =
        std::fs::read_dir(out).with_context(|| format!("failed to read `{}`", out.display()))?;
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "rlib") {
            continue;
        }
        let mut bytes = paths::read_bytes(&path)?;
        if untag(&mut bytes) {
            paths::write(&path, bytes)?;
        }
    }
    Ok(())
}

/// Replaces the tags in `bytes` by as many zeros: an archive's names keep
/// their length, and its members their place. A COFF object also holds its
/// own name in a section of debug info, and a checksum of that section, which
/// is made right again.
fn untag(bytes: &mut [u8]) -> bool {
    const END: &[u8] = b".rcgu.o";
    /// A random `u32` in base 36, which rustc pads.
    const TAG: usize = 7;
    let ends: Vec<usize> = memmem::find_iter(bytes, END).collect();
    let sums = checksums(bytes, &ends);
    let mut changed = false;
    for end in ends {
        let Some(start) = end.checked_sub(TAG) else {
            continue;
        };
        let dotted = start.checked_sub(1).is_some_and(|dot| bytes[dot] == b'.');
        let tag = &mut bytes[start..end];
        if dotted && tag.iter().all(u8::is_ascii_alphanumeric) {
            tag.fill(b'0');
            changed = true;
        }
    }
    for (at, section) in sums {
        let sum = checksum(&bytes[section]).to_le_bytes();
        bytes[at..at + sum.len()].copy_from_slice(&sum);
    }
    changed
}

/// Where the COFF objects in the archive `bytes` keep the checksum of each
/// section that holds one of `names` (offsets, in order), and that section.
/// Only a checksum that is right is listed, so nothing misread is changed.
fn checksums(bytes: &[u8], names: &[usize]) -> Vec<(usize, Range<usize>)> {
    /// An archive's magic, and the header of each member.
    const MAGIC: &[u8] = b"!<arch>\n";
    const HEADER: usize = 60;
    let mut sums = Vec::new();
    if !bytes.starts_with(MAGIC) {
        return sums;
    }
    let mut at = MAGIC.len();
    while let Some(header) = bytes.get(at..at + HEADER) {
        let size = std::str::from_utf8(&header[48..58]).unwrap_or_default();
        let Ok(size) = size.trim_end().parse::<usize>() else {
            break;
        };
        let start = at + HEADER;
        let Some(object) = start
            .checked_add(size)
            .and_then(|end| bytes.get(start..end))
        else {
            break;
        };
        for (sum, section) in coff_checksums(object).unwrap_or_default() {
            let (sum, section) = (start + sum, start + section.start..start + section.end);
            let next = names.partition_point(|&name| name < section.start);
            let named = names.get(next).is_some_and(|name| section.contains(name));
            if named && le32(bytes, sum) == Some(checksum(&bytes[section.clone()])) {
                sums.push((sum, section));
            }
        }
        // Members start at even offsets.
        at = start + size + size % 2;
    }
    sums
}

/// Where a COFF object keeps the checksum of each of its sections, and that
/// section. `None` if it is not one. The form for over 65,279 sections is not
/// read: its checksums are left as they are.
/// <https://learn.microsoft.com/windows/win32/debug/pe-format>
fn coff_checksums(object: &[u8]) -> Option<Vec<(usize, Range<usize>)>> {
    const SYMBOL: usize = 18;
    const STATIC: u8 = 3;
    let field = |at: usize| le32(object, at).map(|value| value as usize);
    let half =
        |at: usize| Some(usize::from(*object.get(at)?) | usize::from(*object.get(at + 1)?) << 8);
    let (sections, symbols, count) = (half(2)?, field(8)?, field(12)?);
    let headers = 20 + half(16)?;
    let mut sums = Vec::new();
    let mut index = 0;
    while index < count {
        let at = symbols + index * SYMBOL;
        let symbol = object.get(at..at + SYMBOL)?;
        let (section, class, records) = (half(at + 12)?, symbol[16], symbol[17]);
        // A static symbol with a record after it stands for its section.
        if class == STATIC && records > 0 && (1..=sections).contains(&section) {
            let header = headers + (section - 1) * 40;
            let (size, start) = (field(header + 16)?, field(header + 20)?);
            object.get(start..start + size)?;
            sums.push((at + SYMBOL + 8, start..start + size));
        }
        index += 1 + usize::from(records);
    }
    Some(sums)
}

fn le32(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// The checksum COFF objects hold of a section: CRC-32 with neither its first
/// nor its last inversion.
fn checksum(section: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new_with_initial(!0);
    hasher.update(section);
    !hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(source: &str) -> Vec<Value> {
        vec![
            json!({"name": "util", "deps": [], "incremental": "util", "args": source}),
            json!({"name": "app", "deps": ["util"], "incremental": "app"}),
            json!({"name": "other", "deps": [], "incremental": "other"}),
        ]
    }

    /// The names of the units that `settle` marks as not to be shared.
    fn unshared(project: &Path, source: &str) -> Vec<String> {
        let mut units = units(source);
        settle(project, &mut units).unwrap();
        let unshared = units.iter().filter(|unit| unit["unshared"] == true);
        unshared
            .map(|unit| unit["name"].as_str().unwrap().to_owned())
            .collect()
    }

    fn built(project: &Path, unit: &str) {
        let state = State::of(project, unit).unwrap();
        state.ready().unwrap();
        state.keep().unwrap();
    }

    #[test]
    fn a_unit_is_unshared_once_it_changes_on_kept_state() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        assert!(unshared(project, "one").is_empty());
        for unit in ["util", "app", "other"] {
            built(project, unit);
        }
        // Nothing changed: still the action that was shared.
        assert!(unshared(project, "one").is_empty());
        // `app`'s own command is the same, but not what it depends on.
        assert_eq!(unshared(project, "two"), ["util", "app"]);
        assert_eq!(unshared(project, "two"), ["util", "app"]);
    }

    #[test]
    fn what_is_built_from_an_unshared_unit_is_unshared() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        unshared(project, "one");
        built(project, "util");
        // `app` came from the cache: it has no state, but links `util`.
        assert_eq!(unshared(project, "two"), ["util", "app"]);
    }

    #[test]
    fn state_of_an_attempt_that_failed_is_not_built_on() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        unshared(project, "one");
        let state = State::of(project, "util").unwrap();
        state.ready().unwrap();
        paths::write(state.path().join("session"), b"").unwrap();
        // Never kept. Another command, as once what it reads is learned.
        assert!(unshared(project, "two").is_empty());
        let state = State::of(project, "util").unwrap();
        state.ready().unwrap();
        assert!(!state.path().join("session").exists());
    }

    #[test]
    fn a_shared_unit_never_starts_from_state() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path();
        unshared(project, "one");
        built(project, "util");
        let state = State::of(project, "util").unwrap();
        paths::write(state.path().join("session"), b"").unwrap();
        // Run again as it was, its output having been deleted.
        assert!(unshared(project, "one").is_empty());
        state.ready().unwrap();
        assert!(!state.path().join("session").exists());
        // Edited, it does.
        built(project, "util");
        paths::write(state.path().join("session"), b"").unwrap();
        unshared(project, "two");
        let state = State::of(project, "util").unwrap();
        state.ready().unwrap();
        assert!(state.path().join("session").exists());
    }

    #[test]
    fn tags_in_object_names_are_replaced() {
        let mut bytes = b"#1/40 util.05f9a1eal0.1p3evd9.rcgu.o\0code".to_vec();
        assert!(untag(&mut bytes));
        assert_eq!(bytes, b"#1/40 util.05f9a1eal0.0000000.rcgu.o\0code");
        // One made without incremental state has no tag.
        let mut bytes = b"util.util.0b1c2d3e4f5a6b7c-cgu.0.rcgu.o".to_vec();
        assert!(!untag(&mut bytes));
    }

    /// A library with one COFF object, whose one section holds `text`.
    fn coff_library(text: &[u8]) -> Vec<u8> {
        let (raw, symbols) = (60u32, 60 + text.len() as u32);
        let mut object = Vec::new();
        object.extend(0x8664u16.to_le_bytes());
        object.extend(1u16.to_le_bytes());
        object.extend(0u32.to_le_bytes());
        object.extend(symbols.to_le_bytes());
        object.extend(2u32.to_le_bytes());
        object.extend([0; 4]);
        object.extend(b".debug$S");
        object.extend([0; 8]);
        object.extend((text.len() as u32).to_le_bytes());
        object.extend(raw.to_le_bytes());
        object.extend([0; 16]);
        object.extend(text);
        // The section's symbol: section 1, static, one auxiliary record.
        object.extend(b".debug$S");
        object.extend([0, 0, 0, 0, 1, 0, 0, 0, 3, 1]);
        object.extend((text.len() as u32).to_le_bytes());
        object.extend([0; 4]);
        object.extend(checksum(text).to_le_bytes());
        object.extend([0; 6]);
        let mut library = b"!<arch>\n".to_vec();
        library.extend(format!("{:<48}{:<10}`\n", "a.o/", object.len()).bytes());
        library.extend(object);
        library
    }

    /// A COFF object holds its own name, in a section it holds a checksum of.
    #[test]
    fn a_section_s_checksum_follows_the_tag_in_it() {
        let mut library = coff_library(b"util.cgu.1p3evd9.rcgu.o");
        assert!(untag(&mut library));
        assert!(library == coff_library(b"util.cgu.0000000.rcgu.o"));
    }
}
