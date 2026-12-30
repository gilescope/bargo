//! Which packages' actions run unconfined: trusted as cargo trusts every
//! package. Only the user says so, never a repository.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use cargo_util_config::Scope;
use cargo_util_schemas::core::{PackageIdSpec, SourceKind};

use super::{CONFINE_ENV, action, report};
use crate::context::ConfigValue;
use crate::context::Definition;
use crate::context::GlobalContext;
use crate::util::errors::CargoResult;
use crate::workspace::PackageId;
use crate::workspace::PackageIdSpecQuery as _;

/// Packages to let out, as `-p` names them, separated by commas. From the
/// process's environment only, as [`CONFINE_ENV`] is.
const ENV: &str = "BARGO_UNCONFINED";
/// The same for every build on the machine, as a list in `$CARGO_HOME`'s
/// configuration; anywhere else it is ignored.
const KEY: &str = "bargo.unconfined";

/// The packages of `ids` that the user lets out, said once a build.
pub(super) fn packages(
    gctx: &GlobalContext,
    ids: impl Iterator<Item = PackageId>,
) -> CargoResult<BTreeSet<PackageId>> {
    let ids: BTreeSet<PackageId> = ids.collect();
    let mut let_out = by_env(gctx, &ids)?;
    // Nothing is confined, so there is nothing to let anything out of.
    if !gctx.get_env(CONFINE_ENV).is_ok_and(|v| v == "off") {
        for (id, by) in by_config(gctx, &ids)? {
            let_out.entry(id).or_insert(by);
        }
    }
    for (id, by) in &let_out {
        gctx.shell().status("Unconfined", format!("{id} ({by})"))?;
    }
    Ok(let_out.into_keys().collect())
}

/// Those that [`ENV`] names. A name that matches none is an error, as a
/// misspelt one would otherwise leave its package confined without a word.
fn by_env(
    gctx: &GlobalContext,
    ids: &BTreeSet<PackageId>,
) -> CargoResult<BTreeMap<PackageId, String>> {
    let mut let_out = BTreeMap::new();
    let Ok(names) = gctx.get_env(ENV) else {
        return Ok(let_out);
    };
    let names = names.split(',').map(str::trim);
    for name in names.filter(|name| !name.is_empty()) {
        let spec = PackageIdSpec::parse(name)
            .with_context(|| format!("{ENV} names `{name}`, which is not a package"))?;
        let mut matched = ids.iter().filter(|id| spec.matches(**id)).peekable();
        if matched.peek().is_none() {
            bail!(
                "{ENV} names `{name}`, which is not in this build\n\
                 help: name packages as `-p` does: `name` or `name@version`"
            );
        }
        let_out.extend(matched.map(|id| (*id, ENV.to_owned())));
    }
    Ok(let_out)
}

/// Those that [`KEY`] names in the user's own configuration. It is for every
/// build, so a name that matches none is no mistake, and a bare name is the
/// crate on crates.io: any repository can call a package of its own `v8`.
fn by_config(
    gctx: &GlobalContext,
    ids: &BTreeSet<PackageId>,
) -> CargoResult<BTreeMap<PackageId, String>> {
    let mut let_out = BTreeMap::new();
    let config = gctx.config()?.values();
    let Some(list) = config.get("bargo") else {
        return Ok(let_out);
    };
    let Some(list) = list.table("bargo")?.0.get("unconfined") else {
        return Ok(let_out);
    };
    let home = home_config(gctx);
    let elsewhere = config
        .get("source")
        .and_then(|source| defined_elsewhere(source, &home));
    let mut ignored = BTreeSet::new();
    for (name, by) in list.string_list(KEY)? {
        if !is(&by, &home) {
            ignored.insert(by.to_string());
            continue;
        }
        let spec = PackageIdSpec::parse(&name)
            .with_context(|| format!("`{KEY}` in {by} names `{name}`, which is not a package"))?;
        let matched = ids.iter().filter(|id| spec.matches(**id));
        let matched: Vec<_> = matched
            .filter(|id| spec.url().is_some() || id.source_id().is_crates_io())
            .collect();
        // The repository's lock file picks the commit, and a host may serve
        // one from anyone's fork as this repository's.
        let git = matches!(spec.kind(), Some(SourceKind::Git(_)));
        if git || matched.iter().any(|id| id.source_id().is_git()) {
            bail!(
                "`{KEY}` in {by} names `{name}`, a git package\n\
                 note: a repository that uses it picks the commit, so its address does \
                 not say what is trusted\n\
                 help: name it in {ENV} for the builds that need it"
            );
        }
        for id in matched {
            match elsewhere {
                Some(elsewhere) if !id.source_id().is_path() => gctx.shell().warn(format!(
                    "`{name}` stays confined: {elsewhere} changes where crates come from\n\
                     help: if you trust this repository's copy, name it in {ENV}"
                ))?,
                _ => {
                    let_out.insert(*id, by.to_string());
                }
            }
        }
    }
    for by in ignored {
        gctx.shell().warn(format!(
            "`{KEY}` in {by} is ignored: only your own configuration can let packages out\n\
             help: move it to {}",
            home.display()
        ))?;
    }
    Ok(let_out)
}

/// The user's own configuration file, there or not.
fn home_config(gctx: &GlobalContext) -> PathBuf {
    PathBuf::from(gctx.diagnostic_home_config())
}

/// Whether `by` is the file `home`: found by its own path, not on the
/// command line, which a repository's alias can write.
fn is(by: &Definition, home: &Path) -> bool {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let path = by.origin().as_path();
    by.scope() == Scope::Path && path.is_some_and(|path| real(path) == real(home))
}

/// Where a value in `value` was set, if not in `home`.
fn defined_elsewhere<'a>(value: &'a ConfigValue, home: &Path) -> Option<&'a Definition> {
    match value {
        ConfigValue::Table(table, _) => table
            .values()
            .filter_map(|value| defined_elsewhere(value, home))
            // The same one each time, whatever the table's order.
            .min_by_key(|by| by.to_string()),
        value => Some(value.definition()).filter(|by| !is(by, home)),
    }
}

/// Adds to a failure of `id`'s that may be for want of what confinement
/// denied how to let `id` out: the action cannot say it, as what names a
/// package differs between checkouts that share the action.
pub(super) fn explain(gctx: &GlobalContext, id: PackageId, failure: &mut report::Failure) {
    if !failure.stderr.ends_with(action::CONFINED_NOTE.as_bytes()) {
        return;
    }
    let (name, version) = (id.name(), id.version());
    let mut help = format!(
        "help: if `{name}` needs more, and you trust it, let it out of confinement: for one \
         build, with {ENV}={name}@{version}\n"
    );
    let source = id.source_id();
    if !source.is_git() {
        let spec = PackageIdSpec::new(name.to_string());
        let spec = match source.is_crates_io() {
            true => spec,
            false => spec
                .with_url(source.url().clone())
                .with_kind(source.kind().clone()),
        };
        help.push_str(&format!(
            "      or, for every build on this machine, in {}:\n      \
             [bargo]\n      unconfined = [\"{spec}\"]\n",
            home_config(gctx).display()
        ));
    }
    failure.stderr.extend_from_slice(help.as_bytes());
}
