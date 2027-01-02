//! What build scripts and crates were learned to read: facts bargo can only
//! learn by building.
//!
//! buck2 hashes what an action declares, and a build script does not say what
//! it depends on until it has run. What it then reports is recorded, so later
//! builds key the script's action correctly without anyone writing the facts
//! down by hand.
//!
//! The checkout's own record is [`FILE`], in bargo's project in the target
//! directory: nothing is written into the workspace. [`RECORD`], in the cargo
//! home, keeps what every checkout on this machine learned, by each package's
//! source: a registry crate by its name, version and source, a workspace
//! package by the digest of its directory ([`tree`](super::tree)). A package
//! new to a checkout starts from it, so its scripts are keyed as in a sibling
//! checkout at once instead of running again to be learned.
//!
//! A checkout's facts change only by what its own builds learn, or when a
//! package's source changes: another checkout learning something never
//! changes this one's keys. Paths outside the workspace are taken from
//! [`RECORD`] only for the very same source: the same script, which reads
//! them unless told otherwise by the environment it runs in.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use cargo_util::paths;
use serde::Deserialize;
use serde::Serialize;

use super::seal;
use crate::context::GlobalContext;
use crate::util::errors::CargoResult;
use crate::workspace::PackageId;

/// The checkout's record, in bargo's project directory.
const FILE: &str = ".bargo/learned.toml";
/// Every checkout's record, in the cargo home, by source.
const RECORD: &str = "bargo-learned.toml";
/// Names the commit whose facts this checkout last put in [`RECORD`].
const SHARED: &str = ".bargo/learned-commit";
/// Of [`FILE`] and [`RECORD`]; what another wrote is not read. 6: HOME is
/// `Option<String>`: `None` for builds without HOME set, `Some(path)` for
/// builds with HOME set. An entry or file is used only when its HOME
/// matches the current build's exactly, including None == None.
const VERSION: u32 = 6;
/// Entries kept in [`RECORD`] for each package, per HOME, the oldest dropped first.
const PER_PACKAGE: usize = 16;
/// Global cap across all homes for one package: prevents unbounded growth when
/// many ephemeral HOME values are used with a shared CARGO_HOME.
const TOTAL_PER_PACKAGE: usize = PER_PACKAGE * 4;
const FILE_HEADER: &str = "# What this checkout's build scripts and crates were learned to read.\n\
                           # Written by bargo; safe to delete.\n";
const RECORD_HEADER: &str = "# What build scripts and crates were learned to read, by source.\n\
                             # Starts a package new to a checkout. Written by bargo; safe to delete.\n";

/// The repository's directory, relative to the workspace root. A read of it
/// stands for the commit checked out: see `git_head` in the parent module.
pub(super) const GIT_DIR: &str = ".git";

/// What this checkout knows, and where it keeps it.
pub(super) struct Learned {
    path: PathBuf,
    /// Whether [`FILE`] was there, and bargo's.
    trusted: bool,
    loaded: Contents,
    current: Contents,
    /// [`RECORD`] as read.
    record: Record,
    /// Each package's source: see [`Learned::seed`].
    sources: BTreeMap<PackageId, String>,
    /// The commit checked out, as `git_head` names it.
    commit: String,
    marker: PathBuf,
    /// The user's HOME directory: `None` if `$HOME` was unset, `Some(path)` if set.
    home: Option<String>,
}

/// [`FILE`].
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Contents {
    #[serde(default)]
    version: u32,
    /// The HOME when this file was written; `None` if HOME was unset.
    /// Facts only apply under the exact same HOME (including None).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    home: Option<String>,
    /// Versions of the tools the facts below were learned with.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    tools: BTreeMap<String, String>,
    #[serde(default, rename = "package", skip_serializing_if = "Vec::is_empty")]
    packages: Vec<Package>,
}

/// [`RECORD`]: entries oldest first.
#[derive(Default, Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    version: u32,
    #[serde(default, rename = "entry", skip_serializing_if = "Vec::is_empty")]
    entries: Vec<Entry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    /// The commit it was learned at: a checkout of it prefers its entries,
    /// as what a script reads outside its package can differ by commit.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    at: String,
    /// The HOME when this entry was learned; `None` if HOME was unset.
    /// Only used under the exact same HOME (including None).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    home: Option<String>,
    #[serde(flatten)]
    package: Package,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Package {
    name: String,
    version: String,
    /// What the facts were learned of: see [`source`] in the parent module.
    #[serde(default)]
    source: String,
    /// Environment variables the package's build script reads
    /// (`cargo::rerun-if-env-changed`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    env: BTreeSet<String>,
    /// Paths outside the package that its build script reads. Relative ones
    /// are relative to the workspace root.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    read: BTreeSet<String>,
    /// Paths it only checks for (`stat`, `access`), as `read`: keyed by
    /// whether something is there and what kind, not by what it holds. Never
    /// one in `read`, which keys it by more.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    check: BTreeSet<String>,
    /// The workspace's files outside the package that its crates read
    /// (`include_str!`), relative to the workspace root. Apart from `read`,
    /// so that neither keys the other's units.
    #[serde(
        default,
        rename = "compile-read",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    compile_read: BTreeSet<String>,
    /// Which of its crates have the checkout's path built in: see
    /// [`checkout`](super::checkout).
    #[serde(
        default,
        rename = "names-checkout",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    names_checkout: BTreeSet<String>,
    /// Which of its crates have HOME built in to their output: see
    /// [`checkout::HOME`](super::checkout::HOME).
    #[serde(
        default,
        rename = "names-home",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    names_home: BTreeSet<String>,
    /// Environment variables its crates read (`env!`, `option_env!`) that
    /// cargo does not set. Apart from `env`, as `compile_read` is from `read`.
    #[serde(
        default,
        rename = "compile-env",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    compile_env: BTreeSet<String>,
}

impl Learned {
    /// Reads [`FILE`] from `project`, bargo's directory for the checkout's
    /// buck2 project, and [`RECORD`]. Missing, either is empty.
    pub(super) fn load(gctx: &GlobalContext, project: &Path, commit: &str) -> CargoResult<Self> {
        let path = project.join(FILE);
        let planted = planted(&path);
        let trusted = planted.is_none() && path.exists();
        let loaded = match planted {
            Some(why) => {
                gctx.shell().warn(format!(
                    "ignored `{}`: bargo did not write it ({why})\n\
                     note: it names paths on this machine for build scripts to read, \
                     so only bargo may write it; this one may have come with the checkout\n\
                     help: bargo writes it again from what the scripts read",
                    path.display()
                ))?;
                Contents::default()
            }
            None => read(&path),
        };
        let cargo_home = gctx.cargo_home();
        let home = gctx
            .get_env_os("HOME")
            .map(|v| v.to_string_lossy().into_owned());
        // A file written under a different HOME (including the absence of HOME)
        // is not ours: treat it as empty. None != Some(path) catches the case
        // where a build without HOME wrote the file, which the old String
        // representation (empty = unset) let through.
        let loaded = if loaded.home != home {
            tracing::debug!(
                "{} was learned under a different HOME: not read",
                path.display()
            );
            Contents::default()
        } else {
            loaded
        };
        Ok(Learned {
            path,
            trusted,
            current: Contents::clone(&loaded),
            loaded,
            record: read_record(&cargo_home.as_path_unlocked().join(RECORD)),
            sources: BTreeMap::new(),
            commit: commit.to_owned(),
            marker: project.join(SHARED),
            home,
        })
    }

    /// Starts each package of `sources` that is new to this checkout, or
    /// whose source changed, from what [`RECORD`] holds for it: learned of
    /// the same source, at this commit if any was, else the latest. Else, as
    /// a package edited in this checkout is, from what was learned of it at
    /// this commit, but only its variables and the workspace's paths. A path
    /// the script does not read costs at most a cache miss, one it misses is
    /// learned.
    /// `sources` names each package's source, which what is learned of it
    /// is recorded under.
    pub(super) fn seed(&mut self, sources: BTreeMap<PackageId, String>) {
        for (&id, source) in &sources {
            let own = self.current.packages.iter().find(|p| p.is(id));
            if own.is_some_and(|p| &p.source == source) {
                continue;
            }
            let of_id = self
                .record
                .entries
                .iter()
                .filter(|e| e.package.is(id) && e.home == self.home);
            let same = of_id.clone().filter(|e| &e.package.source == source);
            let here = same.clone().find(|e| e.at == self.commit);
            let learned = match (here.or_else(|| same.last()), own) {
                (Some(learned), _) => Some(learned.package.clone()),
                // What it learned of its last source is the better guess.
                (None, Some(_)) => None,
                (None, None) => {
                    // Outside git, every project is at the same "commit".
                    let in_git = self.commit.starts_with("commit-");
                    let mut here = of_id.filter(|e| in_git && e.at == self.commit);
                    here.next_back().map(|other| other.package.in_workspace())
                }
            };
            let package = entry(&mut self.current, &sources, id);
            package.source = source.clone();
            if let Some(learned) = learned {
                package.env = learned.env;
                package.read = learned.read;
                package.check = learned.check;
                package.compile_read = learned.compile_read;
                package.names_checkout = learned.names_checkout;
                package.names_home = learned.names_home;
                package.compile_env = learned.compile_env;
            }
        }
        self.sources = sources;
    }

    /// Variables recorded for `id`'s build script.
    pub(super) fn env(&self, id: PackageId) -> impl Iterator<Item = &str> {
        let found = self.current.packages.iter().find(|p| p.is(id));
        found
            .into_iter()
            .flat_map(|p| p.env.iter().map(String::as_str))
    }

    /// Records `names` for `id`'s build script and returns the ones that are new.
    pub(super) fn learn_env(&mut self, id: PackageId, names: &[String]) -> Vec<String> {
        if names.is_empty() {
            return Vec::new();
        }
        let env = &mut entry(&mut self.current, &self.sources, id).env;
        names
            .iter()
            .filter(|n| env.insert(n.to_string()))
            .cloned()
            .collect()
    }

    /// Variables recorded for `id`'s crates.
    pub(super) fn compile_env(&self, id: PackageId) -> impl Iterator<Item = &str> {
        let found = self.current.packages.iter().find(|p| p.is(id));
        found
            .into_iter()
            .flat_map(|p| p.compile_env.iter().map(String::as_str))
    }

    /// Records `names` for `id`'s crates and returns the ones that are new.
    pub(super) fn learn_compile_env(&mut self, id: PackageId, names: Vec<String>) -> Vec<String> {
        if names.is_empty() {
            return names;
        }
        let known = &mut entry(&mut self.current, &self.sources, id).compile_env;
        names
            .into_iter()
            .filter(|name| known.insert(name.clone()))
            .collect()
    }

    /// Paths recorded for `id`'s build script: relative ones are in the
    /// workspace, absolute ones this machine's. One only checked starts with
    /// [`CHECKED`](seal::CHECKED).
    pub(super) fn reads(&self, id: PackageId) -> impl Iterator<Item = String> + '_ {
        let found = self.current.packages.iter().find(|p| p.is(id));
        found.into_iter().flat_map(|p| {
            let read = p.read.iter().cloned();
            let check = p
                .check
                .iter()
                .map(|path| format!("{}{path}", seal::CHECKED));
            read.chain(check)
        })
    }

    /// Records `paths` for `id`'s build script, those only checked starting
    /// with [`CHECKED`](seal::CHECKED), and returns the ones that are new.
    pub(super) fn learn_reads(&mut self, id: PackageId, paths: BTreeSet<String>) -> Vec<String> {
        // A check of the repository is as a read: it stands for the commit.
        let (mut read, mut check) = (BTreeSet::new(), BTreeSet::new());
        for path in paths {
            match seal::checked(&path) {
                Some(bare) if !in_git(bare) => check.insert(bare.to_owned()),
                Some(bare) => read.insert(bare.to_owned()),
                None => read.insert(path),
            };
        }
        let package = entry(&mut self.current, &self.sources, id);
        let mut new = Vec::new();
        for path in collapse_git(read) {
            package.check.remove(&path);
            if package.read.insert(path.clone()) {
                new.push(path);
            }
        }
        for path in check {
            if !package.read.contains(&path) && package.check.insert(path.clone()) {
                new.push(format!("{}{path}", seal::CHECKED));
            }
        }
        new
    }

    /// Files outside the package recorded for `id`'s crates.
    pub(super) fn compile_reads(&self, id: PackageId) -> impl Iterator<Item = &str> {
        let found = self.current.packages.iter().find(|p| p.is(id));
        found
            .into_iter()
            .flat_map(|p| p.compile_read.iter().map(String::as_str))
    }

    /// Records `paths` for `id`'s crates and returns the ones that are new.
    pub(super) fn learn_compile_reads(
        &mut self,
        id: PackageId,
        paths: BTreeSet<String>,
    ) -> Vec<String> {
        let known = &mut entry(&mut self.current, &self.sources, id).compile_read;
        paths
            .into_iter()
            .filter(|p| known.insert(p.clone()))
            .collect()
    }

    /// Whether `id`'s crate `name` is recorded to name its checkout.
    pub(super) fn names_checkout(&self, id: PackageId, name: &str) -> bool {
        let found = self.current.packages.iter().find(|p| p.is(id));
        found.is_some_and(|p| p.names_checkout.contains(name))
    }

    /// Records that `id`'s crate `name` names its checkout; whether it is new.
    pub(super) fn learn_checkout(&mut self, id: PackageId, name: String) -> bool {
        let known = &mut entry(&mut self.current, &self.sources, id).names_checkout;
        known.insert(name)
    }

    /// Whether `id`'s crate `name` is recorded to embed HOME in its output.
    pub(super) fn names_home(&self, id: PackageId, name: &str) -> bool {
        let found = self.current.packages.iter().find(|p| p.is(id));
        found.is_some_and(|p| p.names_home.contains(name))
    }

    /// Records that `id`'s crate `name` embeds HOME in its output; whether new.
    pub(super) fn learn_home(&mut self, id: PackageId, name: String) -> bool {
        let known = &mut entry(&mut self.current, &self.sources, id).names_home;
        known.insert(name)
    }

    /// Writes [`FILE`] if this build changed it, and shares what changed in
    /// [`RECORD`]: everything, the first time at a commit.
    pub(super) fn save(mut self, gctx: &GlobalContext, buck2_version: &str) -> CargoResult<()> {
        self.tidy();
        let shared = std::fs::read_to_string(&self.marker).ok();
        let first = shared.as_deref() != Some(self.commit.as_str());
        let changed: Vec<&Package> = match first {
            true => self.current.packages.iter().collect(),
            false => {
                let current = self.current.packages.iter();
                current
                    .filter(|p| !self.loaded.packages.contains(p))
                    .collect()
            }
        };
        if !changed.is_empty() {
            self.share(gctx, &changed)?;
        }
        if first {
            paths::create_dir_all(self.marker.parent().unwrap())?;
            paths::write(&self.marker, &self.commit)?;
        }
        self.write(buck2_version)
    }

    /// After a failed build: what was learned is kept for this checkout's
    /// next build, but shared with no other until a build succeeds. Without
    /// the marker the next successful build shares every package at its
    /// commit, these included.
    pub(super) fn keep(mut self, buck2_version: &str) -> CargoResult<()> {
        self.tidy();
        if self.current != self.loaded && self.marker.exists() {
            paths::remove_file(&self.marker)?;
        }
        self.write(buck2_version)
    }

    fn tidy(&mut self) {
        // Nothing learned is nothing to look up.
        self.current.packages.retain(|p| !p.is_empty());
        // Sorted, so the file does not depend on the order units were built in.
        let packages = &mut self.current.packages;
        packages.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    }

    /// Writes [`FILE`], unless it already says what was learned.
    fn write(&mut self, buck2_version: &str) -> CargoResult<()> {
        if self.current == self.loaded && self.trusted {
            return Ok(());
        }
        self.current.version = VERSION;
        self.current.home = self.home.clone();
        let tools = &mut self.current.tools;
        tools.insert("buck2".to_owned(), buck2_version.to_owned());
        let text = toml::to_string(&self.current).context("failed to serialize learned reads")?;
        paths::create_dir_all(self.path.parent().unwrap())?;
        paths::write(&self.path, format!("{FILE_HEADER}{text}"))?;
        // Readable by its owner alone, as git never checks a file out: see [`planted`].
        #[cfg(unix)]
        std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to restrict `{}`", self.path.display()))?;
        Ok(())
    }

    /// Puts `packages` in [`RECORD`] at this commit, replacing what was
    /// there for the same source and commit: a union would only grow.
    fn share(&self, gctx: &GlobalContext, packages: &[&Package]) -> CargoResult<()> {
        let description = "bargo's record of what build scripts were learned to read";
        let lock = gctx
            .cargo_home()
            .open_rw_exclusive_create(RECORD, gctx, description)?;
        let mut file = lock.file();
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let mut record: Record = toml::from_str(&text).unwrap_or_default();
        // Another version's facts were learned otherwise: not carried on.
        // Bargos of two versions on one machine empty it in turn.
        if record.version != VERSION {
            tracing::debug!("dropping the record of version {}", record.version);
            record = Record::default();
        }
        // Written before entries named their source: nothing starts from them.
        record.entries.retain(|e| !e.package.source.is_empty());
        for &package in packages {
            let entries = &mut record.entries;
            entries.retain(|e| {
                !(e.package.same(package) && e.at == self.commit && e.home == self.home)
            });
            entries.push(Entry {
                at: self.commit.clone(),
                home: self.home.clone(),
                package: package.clone(),
            });
            trim_entries(entries, package, &self.home);
        }
        record.version = VERSION;
        let text = toml::to_string(&record).context("failed to serialize learned reads")?;
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(format!("{RECORD_HEADER}{text}").as_bytes())?;
        #[cfg(unix)]
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }
}

/// Drops oldest entries for `package` at `home` beyond [`PER_PACKAGE`].
/// Also drops the oldest entries across ALL homes beyond [`TOTAL_PER_PACKAGE`]
/// to prevent unbounded growth with many ephemeral HOME directories.
fn trim_entries(entries: &mut Vec<Entry>, package: &Package, home: &Option<String>) {
    // Per-home quota.
    let kept = entries
        .iter()
        .filter(|e| e.package.same_id(package) && &e.home == home)
        .count();
    let mut excess = kept.saturating_sub(PER_PACKAGE);
    entries.retain(|e| {
        let drop = excess > 0 && e.package.same_id(package) && &e.home == home;
        excess -= usize::from(drop);
        !drop
    });
    // Global quota across all homes.
    let total = entries
        .iter()
        .filter(|e| e.package.same_id(package))
        .count();
    let mut excess = total.saturating_sub(TOTAL_PER_PACKAGE);
    entries.retain(|e| {
        let drop = excess > 0 && e.package.same_id(package);
        excess -= usize::from(drop);
        !drop
    });
}

/// `reads` with every path in the repository as the repository: whatever a
/// script read there, what it learned is the commit, and the files git
/// reads differ between clones of one commit.
fn collapse_git(reads: BTreeSet<String>) -> BTreeSet<String> {
    let collapse = |path: String| {
        if in_git(&path) {
            GIT_DIR.to_owned()
        } else {
            path
        }
    };
    reads.into_iter().map(collapse).collect()
}

/// Whether `path` is the repository or in it.
fn in_git(path: &str) -> bool {
    let rest = path.strip_prefix(GIT_DIR);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether `path` is in the workspace: relative, and never above it.
fn in_workspace(path: &str) -> bool {
    let drive = path.as_bytes().get(1) == Some(&b':');
    if path.is_empty() || path.starts_with('/') || path.contains('\\') || drive {
        return false;
    }
    !path.split('/').any(|part| part == "..")
}

/// Why `path` is not a file bargo wrote, if it is not. Git checks a file out
/// readable by all, and bargo writes [`FILE`] readable by its owner alone,
/// so one that came with a checkout is told apart. Windows has no such
/// mode: there a file that came with the checkout is not told apart.
fn planted(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.is_symlink() {
        return Some("it is a link".to_owned());
    }
    #[cfg(unix)]
    {
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o600 {
            return Some(format!("mode {mode:o}, where bargo writes 600"));
        }
    }
    None
}

/// Reads [`RECORD`]. Unreadable, or another version's, it is empty: that
/// only costs script runs.
fn read_record(path: &Path) -> Record {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let record: Record = toml::from_str(&text).unwrap_or_default();
    match record.version {
        VERSION => record,
        version => {
            tracing::debug!("{} is of version {version}: not read", path.display());
            Record::default()
        }
    }
}

/// Reads [`FILE`]. Another version's, or one that does not parse, is empty:
/// that only costs script runs, and is never a reason to fail.
fn read(path: &Path) -> Contents {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let contents: Contents = toml::from_str(&text).unwrap_or_default();
    match contents.version {
        VERSION => contents,
        version => {
            tracing::debug!("{} is of version {version}: not read", path.display());
            Contents::default()
        }
    }
}

/// The entry for `id` in `contents`, added if it has none.
fn entry<'a>(
    contents: &'a mut Contents,
    sources: &BTreeMap<PackageId, String>,
    id: PackageId,
) -> &'a mut Package {
    let packages = &mut contents.packages;
    let at = packages.iter().position(|p| p.is(id)).unwrap_or_else(|| {
        packages.push(Package {
            name: id.name().to_string(),
            version: id.version().to_string(),
            source: sources.get(&id).cloned().unwrap_or_default(),
            ..Package::default()
        });
        packages.len() - 1
    });
    &mut packages[at]
}

impl Package {
    fn same_id(&self, other: &Package) -> bool {
        self.name == other.name && self.version == other.version
    }

    fn same(&self, other: &Package) -> bool {
        self.same_id(other) && self.source == other.source
    }

    fn is(&self, id: PackageId) -> bool {
        self.name == id.name().as_str() && self.version == id.version().to_string()
    }

    fn is_empty(&self) -> bool {
        self.env.is_empty()
            && self.read.is_empty()
            && self.check.is_empty()
            && self.compile_read.is_empty()
            && self.names_checkout.is_empty()
            && self.names_home.is_empty()
            && self.compile_env.is_empty()
    }

    /// What of it holds for a package of another source: its variables,
    /// and the workspace's paths, which are each checkout's own files.
    fn in_workspace(&self) -> Package {
        let keep = |paths: &BTreeSet<String>| {
            let kept = paths.iter().filter(|p| in_workspace(p));
            kept.cloned().collect::<BTreeSet<_>>()
        };
        Package {
            env: self.env.clone(),
            read: keep(&self.read),
            check: keep(&self.check),
            compile_read: keep(&self.compile_read),
            names_checkout: self.names_checkout.clone(),
            names_home: self.names_home.clone(),
            compile_env: self.compile_env.clone(),
            ..Package::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_workspace_s_paths_hold_for_another_source() {
        for path in ["build.rs", ".git", "a/b.txt"] {
            assert!(in_workspace(path), "{path}");
        }
        let elsewhere = [
            "/etc/hosts",
            "../outside.txt",
            "a/../../outside.txt",
            "../.cargo/config.toml",
            "",
            r"C:\Windows\x",
            r"..\outside.txt",
        ];
        for path in elsewhere {
            assert!(!in_workspace(path), "{path}");
        }
    }

    #[test]
    fn reads_under_the_repository_collapse_to_it() {
        let recorded = [
            "Cargo.toml",
            ".git/HEAD",
            ".git/objects/19",
            ".github/x",
            ".git",
        ];
        let collapsed = collapse_git(recorded.iter().map(|s| s.to_string()).collect());
        let expected = ["Cargo.toml", ".git", ".github/x"];
        assert_eq!(collapsed, expected.iter().map(|s| s.to_string()).collect());
    }

    fn pkg(name: &str, source: &str) -> Package {
        Package {
            name: name.to_owned(),
            version: "0.1.0".to_owned(),
            source: source.to_owned(),
            ..Package::default()
        }
    }

    fn entry(home: Option<&str>, pkg: Package) -> Entry {
        Entry {
            at: String::new(),
            home: home.map(str::to_owned),
            package: pkg,
        }
    }

    #[test]
    fn trim_entries_keeps_other_home_s_entries_when_full() {
        // h2's entry must survive even when h1 fills and overflows PER_PACKAGE.
        let h1 = Some("/h1".to_owned());
        let h2 = Some("/h2".to_owned());
        let p = pkg("p", "src");
        let h2_entry = entry(Some("/h2"), pkg("p", "src-h2"));
        let mut entries: Vec<Entry> = vec![h2_entry]; // oldest entry: from h2
        for i in 0..PER_PACKAGE {
            entries.push(entry(Some("/h1"), pkg("p", &format!("src-h1-{i}"))));
        }
        // h1 now has PER_PACKAGE entries; add one more to trigger the trim.
        entries.push(entry(Some("/h1"), pkg("p", "src-h1-new")));
        trim_entries(&mut entries, &p, &h1);
        let h1_count = entries.iter().filter(|e| e.home == h1).count();
        let h2_count = entries.iter().filter(|e| e.home == h2).count();
        assert_eq!(
            h1_count, PER_PACKAGE,
            "h1 entries must be trimmed to PER_PACKAGE"
        );
        assert_eq!(h2_count, 1, "h2 entry must not be evicted");
    }

    #[test]
    fn trim_entries_unset_home_is_independent_of_set_home() {
        // An entry learned with HOME unset (None) counts only against the
        // None quota, not against any Some(path) quota.
        let none_home: Option<String> = None;
        let h1 = Some("/h1".to_owned());
        let p = pkg("q", "src");
        let mut entries: Vec<Entry> = Vec::new();
        for i in 0..PER_PACKAGE {
            entries.push(entry(None, pkg("q", &format!("src-none-{i}"))));
        }
        entries.push(entry(None, pkg("q", "src-none-new")));
        // Trim the None quota; h1 entries must be unaffected.
        for i in 0..3 {
            entries.push(entry(Some("/h1"), pkg("q", &format!("src-h1-{i}"))));
        }
        trim_entries(&mut entries, &p, &none_home);
        let none_count = entries.iter().filter(|e| e.home.is_none()).count();
        let h1_count = entries.iter().filter(|e| e.home == h1).count();
        assert_eq!(none_count, PER_PACKAGE);
        assert_eq!(h1_count, 3, "h1 entries must be unaffected by None trim");
    }
}
