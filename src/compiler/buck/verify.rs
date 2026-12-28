//! `BARGO_VERIFY=on`: builds everything a second time without the cache, and
//! compares what each unit made with what the build was given for it.
//!
//! A cached result is wrong when something that shaped it is not in its key.
//! Nothing in a build shows that, until a program misbehaves or rustc refuses
//! two libraries; building again does. A unit that differs is built a third
//! time: one that no two builds make alike is not the cache's fault.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::bail;
use cargo_util::paths;

use super::Outputs;
use crate::GlobalContext;
use crate::util::errors::CargoResult;

const VERIFY_ENV: &str = "BARGO_VERIFY";
pub(super) fn wanted(gctx: &GlobalContext) -> CargoResult<bool> {
    match gctx.get_env(VERIFY_ENV) {
        Ok("on") => Ok(true),
        Ok("" | "off") | Err(_) => Ok(false),
        Ok(other) => bail!(
            "{VERIFY_ENV}={other} is not a setting\n\
             help: use `on` to build again without the cache and compare, or unset it"
        ),
    }
}

/// buck2's directory for all it makes, in `buck-out`, and where bargo puts it
/// aside. A build without the cache is made at the same place as the one it is
/// compared with: a linked program names it, and its signature covers that.
pub(super) struct Space {
    place: PathBuf,
    given: PathBuf,
    again: PathBuf,
}

impl Space {
    /// For the build that made `outputs`, which is put aside. No daemon of
    /// buck2's may be running.
    pub(super) fn new(project: &Path, outputs: &BTreeMap<String, Outputs>) -> CargoResult<Self> {
        let made = outputs.values().find_map(|made| made.out.as_deref());
        let made = made.context("buck2 reported no output to compare")?;
        // `buck-out/v2/art/...`
        let place: PathBuf = Path::new(made).components().take(2).collect();
        let buck_out = project.join("buck-out");
        let space = Self {
            place: project.join(place),
            given: buck_out.join("bargo-given"),
            again: buck_out.join("bargo-again"),
        };
        // Left by a build that was killed.
        remove(&space.given)?;
        remove(&space.again)?;
        rename(&space.place, &space.given)?;
        Ok(space)
    }

    /// Puts aside a build without the cache, for another.
    pub(super) fn next(&self) -> CargoResult<()> {
        rename(&self.place, &self.again)
    }

    /// Whether what a unit made, as `one` was told, is `two`'s.
    fn differing(
        &self,
        one: (&Path, &BTreeMap<String, Outputs>),
        two: &BTreeMap<String, Outputs>,
    ) -> CargoResult<BTreeMap<String, String>> {
        let (dir, one) = one;
        let mut differing = BTreeMap::new();
        for (name, one) in one {
            let two = two
                .get(name)
                .with_context(|| format!("`{name}` was not built again without the cache"))?;
            let (Some(one), Some(two)) = (&one.out, &two.out) else {
                continue;
            };
            let (one, two) = (unit_dir(dir, one), unit_dir(&self.place, two));
            if let Some(file) = first_difference(&one, &two)? {
                differing.insert(name.clone(), file);
            }
        }
        Ok(differing)
    }

    /// The units that the build without the cache made otherwise than the
    /// build put aside first, each with the first file that is not the same.
    /// What they printed is not compared: on macOS `xcrun` names a file at
    /// random in it.
    pub(super) fn from_given(
        &self,
        given: &BTreeMap<String, Outputs>,
        now: &BTreeMap<String, Outputs>,
    ) -> CargoResult<BTreeMap<String, String>> {
        self.differing((&self.given, given), now)
    }

    /// As [`Self::from_given`], but between the two builds without the cache.
    pub(super) fn from_again(
        &self,
        again: &BTreeMap<String, Outputs>,
        now: &BTreeMap<String, Outputs>,
    ) -> CargoResult<BTreeMap<String, String>> {
        self.differing((&self.again, again), now)
    }

    /// Puts the first build back and removes the rest.
    pub(super) fn restore(&self) -> CargoResult<()> {
        if self.given.exists() {
            remove(&self.place)?;
            rename(&self.given, &self.place)?;
        }
        remove(&self.again)
    }
}

impl Drop for Space {
    fn drop(&mut self) {
        // After an error, which is the one to report.
        if let Err(err) = self.restore() {
            tracing::debug!("{err:#}");
        }
    }
}

/// Where `out`, `buck-out/v2/...` as buck2 reported it, is in the build now at
/// `dir`. buck2 may name a unit's directory by what is in it, and link to that
/// from `out`: on Windows by the absolute path the build was made at.
fn unit_dir(dir: &Path, out: &str) -> PathBuf {
    let out = dir.join(Path::new(out).components().skip(2).collect::<PathBuf>());
    let Ok(link) = std::fs::read_link(&out) else {
        return out;
    };
    let parts: Vec<_> = link.components().collect();
    match parts
        .iter()
        .rposition(|part| part.as_os_str() == "buck-out")
    {
        Some(at) => dir.join(parts.iter().skip(at + 2).collect::<PathBuf>()),
        None => paths::normalize_path(&out.with_file_name(link)),
    }
}

fn remove(dir: &Path) -> CargoResult<()> {
    match dir.exists() {
        true => paths::remove_dir_all(dir),
        false => Ok(()),
    }
}

fn rename(from: &Path, to: &Path) -> CargoResult<()> {
    std::fs::rename(from, to)
        .with_context(|| format!("failed to move `{}` to `{}`", from.display(), to.display()))
}

/// Those of `differing` that none of their dependencies explains.
pub(super) fn causes<'a>(
    differing: &'a BTreeMap<String, String>,
    deps: impl Fn(&str) -> Vec<String>,
) -> BTreeSet<&'a str> {
    let explained = |name: &str| deps(name).iter().any(|dep| differing.contains_key(dep));
    let names = differing.keys().map(String::as_str);
    names.filter(|name| !explained(name)).collect()
}

/// The first file, from the unit's own directory, that is not the same.
fn first_difference(one: &Path, two: &Path) -> CargoResult<Option<String>> {
    let (ones, twos) = (files(one)?, files(two)?);
    for file in ones.union(&twos) {
        let same = ones.contains(file)
            && twos.contains(file)
            && contents(&one.join(file))? == contents(&two.join(file))?;
        if !same {
            let base = Path::new(one.file_name().unwrap_or_default());
            return Ok(Some(base.join(file).display().to_string()));
        }
    }
    Ok(None)
}

/// Every file and symbolic link in `dir`, relative to it, but for `.pdb`s: no
/// two links on Windows make the same one, and nothing is built from it.
fn files(dir: &Path) -> CargoResult<BTreeSet<PathBuf>> {
    let mut files = BTreeSet::new();
    for entry in walkdir::WalkDir::new(dir) {
        let entry = entry?;
        let pdb = entry.path().extension().is_some_and(|ext| ext == "pdb");
        if !entry.file_type().is_dir() && !pdb {
            files.insert(entry.path().strip_prefix(dir)?.to_owned());
        }
    }
    Ok(files)
}

/// What `file` holds, or where it links to.
fn contents(file: &Path) -> CargoResult<Vec<u8>> {
    if file.is_symlink() {
        let link = std::fs::read_link(file)?;
        return Ok(link.into_os_string().into_encoded_bytes());
    }
    paths::read_bytes(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_build_is_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path().join("buck-out/v2");
        let make = |text: &str| {
            paths::create_dir_all(place.join("art/u")).unwrap();
            paths::write(place.join("art/u/f"), text).unwrap();
        };
        let out = Some("buck-out/v2/art/u".to_owned());
        let outputs = || {
            let made = Outputs {
                out: out.clone(),
                stderr: None,
            };
            BTreeMap::from([("u".to_owned(), made)])
        };
        make("given");
        let space = Space::new(dir.path(), &outputs()).unwrap();
        make("again");
        let found = space.from_given(&outputs(), &outputs()).unwrap();
        assert_eq!(Path::new(&found["u"]), Path::new("u").join("f"));
        space.next().unwrap();
        make("again");
        assert!(space.from_again(&outputs(), &outputs()).unwrap().is_empty());
        drop(space);
        assert_eq!(paths::read(&place.join("art/u/f")).unwrap(), "given");
        assert_eq!(
            std::fs::read_dir(dir.path().join("buck-out"))
                .unwrap()
                .count(),
            1
        );
    }

    /// buck2 names a unit's directory by what is in it, and links to that.
    #[cfg(unix)]
    #[test]
    fn a_unit_s_directory_may_be_a_link() {
        for absolute in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let place = dir.path().join("buck-out/v2");
            let make = |text: &str| {
                let real = Path::new("art/u").join(text).join("out");
                paths::create_dir_all(place.join(&real)).unwrap();
                paths::write(place.join(&real).join("f"), text).unwrap();
                paths::create_dir_all(place.join("art/cfg/u")).unwrap();
                let to = match absolute {
                    true => place.join(&real),
                    false => Path::new("../../..").join(&real),
                };
                super::super::symlink_dir(&to, &place.join("art/cfg/u/out")).unwrap();
            };
            let out = Some("buck-out/v2/art/cfg/u/out".to_owned());
            let outputs = BTreeMap::from([("u".to_owned(), Outputs { out, stderr: None })]);
            make("given");
            let space = Space::new(dir.path(), &outputs).unwrap();
            make("other");
            let found = space.from_given(&outputs, &outputs).unwrap();
            assert_eq!(Path::new(&found["u"]), Path::new("out").join("f"));
            space.next().unwrap();
            make("other");
            assert!(space.from_again(&outputs, &outputs).unwrap().is_empty());
        }
    }

    #[test]
    fn a_pdb_is_not_compared() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("1/out"), dir.path().join("2/out"));
        for (out, text) in [(&one, "one"), (&two, "two")] {
            paths::create_dir_all(out).unwrap();
            paths::write(out.join("app.pdb"), text).unwrap();
            paths::write(out.join("app.exe"), "same").unwrap();
        }
        assert_eq!(first_difference(&one, &two).unwrap(), None);
        paths::write(two.join("z"), "").unwrap();
        let found = first_difference(&one, &two).unwrap().unwrap();
        assert_eq!(Path::new(&found), Path::new("out").join("z"));
    }

    #[test]
    fn a_file_only_one_build_made_is_a_difference() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        paths::create_dir_all(&one).unwrap();
        paths::create_dir_all(&two).unwrap();
        paths::write(two.join("extra"), "").unwrap();
        assert!(first_difference(&one, &two).unwrap().is_some());
    }

    #[test]
    fn what_a_dependency_explains_is_no_cause() {
        let differing = ["app", "base", "mid"].map(|n| (n.to_owned(), String::new()));
        let differing = BTreeMap::from(differing);
        let deps = |name: &str| match name {
            "app" => vec!["mid".to_owned()],
            "mid" => vec!["base".to_owned()],
            _ => Vec::new(),
        };
        assert_eq!(causes(&differing, deps), BTreeSet::from(["base"]));
    }
}
