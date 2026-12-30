//! `cargo doc` on buck2.
//!
//! rustdoc writes every crate into one directory and updates files all crates
//! share there: the search index, the crate list, trait implementors. buck2
//! wants each action to own its output, so the crates are documented apart and
//! the shared files are built up one of two ways:
//!
//! - Chained, with any rustdoc: each crate's action starts from a copy of the
//!   previous one's shared files and lets rustdoc add to them. Its own pages
//!   are moved aside ([`action::DOC_PAGES`]), so only the shared files travel
//!   down the chain. The last action's shared files cover every crate.
//! - Merged, with a nightly rustdoc that can, when asked for ([`MERGE_ENV`]):
//!   every crate is documented on its own, in parallel, writing its
//!   cross-crate information to a directory of its own, and one final rustdoc
//!   run merges those. Not cargo's bytes: the search index is numbered in
//!   another order.
//!
//! The search index is a tree of content-addressed chunks: only rustdoc can
//! merge two of them, which rules out merging the chain's branches in bargo.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use anyhow::Context as _;
use cargo_util::paths;
use serde_json::Value;
use serde_json::json;

use super::action;
use crate::compiler::BuildRunner;
use crate::compiler::CompileKind;
use crate::compiler::Unit;
use crate::util::errors::CargoResult;

/// How a nightly rustdoc spells documenting crates apart and merging them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Flags {
    /// `--merge=none --parts-out-dir`, then `--merge=finalize --include-parts-dir`.
    Parts,
    /// `--write-doc-meta-dir`, then `--read-doc-meta-dir`: the later names.
    DocMeta,
}

/// How the shared documentation files are built: see the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Chained,
    Merged(Flags),
}

/// Set to `on` to document crates apart and merge them, where a nightly
/// rustdoc can. Off by default: the merged search index holds the same
/// entries numbered in another order, so its files differ from cargo's.
pub(super) const MERGE_ENV: &str = "BARGO_DOC_MERGE";

impl Mode {
    /// Chained, unless merging is asked for ([`MERGE_ENV`]) and rustdoc is
    /// a nightly that can.
    pub(super) fn detect(runner: &BuildRunner<'_, '_>) -> CargoResult<Mode> {
        let gctx = runner.bcx.gctx;
        if !gctx.get_env(MERGE_ENV).is_ok_and(|v| v == "on") {
            return Ok(Mode::Chained);
        }
        let rustdoc = gctx.rustdoc()?;
        let run = |args: &[&str]| -> CargoResult<String> {
            let output = Command::new(rustdoc)
                .args(args)
                .output()
                .with_context(|| format!("failed to run `{}`", rustdoc.display()))?;
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let version = run(&["-vV"])?;
        let release = version.lines().find_map(|l| l.strip_prefix("release: "));
        let nightly = release.is_some_and(|r| r.contains("-nightly") || r.contains("-dev"));
        if !nightly {
            return Ok(Mode::Chained);
        }
        let help = run(&["-Zunstable-options", "--help"])?;
        Ok(if help.contains("--write-doc-meta-dir") {
            Mode::Merged(Flags::DocMeta)
        } else if help.contains("--parts-out-dir") {
            Mode::Merged(Flags::Parts)
        } else {
            Mode::Chained
        })
    }

    /// What a crate's rustdoc run adds when documented apart, writing into
    /// its unit's output.
    pub(super) fn crate_args(self) -> Vec<Value> {
        let parts = json!([-1, format!("/{}", action::DOC_PARTS)]);
        let with = |flag: &str| {
            let mut v = parts.as_array().unwrap().clone();
            v.insert(0, json!(flag));
            Value::Array(v)
        };
        match self {
            Mode::Chained => Vec::new(),
            Mode::Merged(Flags::Parts) => vec![
                json!(["-Zunstable-options"]),
                json!(["--merge=none"]),
                with("--parts-out-dir="),
            ],
            Mode::Merged(Flags::DocMeta) => vec![
                json!(["-Zunstable-options"]),
                json!(["--emit=html-non-static-files"]),
                with("--write-doc-meta-dir="),
            ],
        }
    }
}

/// The documentation units of each kind, and how their files come together.
pub(super) struct Plan<'a> {
    pub mode: Mode,
    /// Each kind's documentation units, dependencies first. Chained, each
    /// starts from the shared files of the one before.
    pub order: BTreeMap<CompileKind, Vec<&'a str>>,
    /// The crates each unit's documentation links to as local: every
    /// documented crate it depends on, directly or not.
    pub linked: BTreeMap<&'a str, BTreeSet<String>>,
}

impl<'a> Plan<'a> {
    pub(super) fn new(
        runner: &BuildRunner<'_, '_>,
        units: &'a BTreeMap<String, &Unit>,
        known: &BTreeSet<&str>,
    ) -> CargoResult<Plan<'a>> {
        let docs: Vec<&'a str> = units
            .iter()
            .filter(|(name, unit)| unit.mode.is_doc() && known.contains(name.as_str()))
            .map(|(name, _)| name.as_str())
            .collect();
        let mode = if docs.is_empty() {
            Mode::Chained
        } else {
            Mode::detect(runner)?
        };
        let (sorted, direct) = topological(runner, units, &docs);
        let mut order: BTreeMap<CompileKind, Vec<&'a str>> = BTreeMap::new();
        let mut linked: BTreeMap<&'a str, BTreeSet<String>> = BTreeMap::new();
        for name in sorted {
            order.entry(units[name].kind).or_default().push(name);
            // Dependencies come first, so theirs are complete.
            let mut crates = BTreeSet::new();
            for dep in direct.get(name).into_iter().flatten() {
                crates.extend(linked[dep].iter().cloned());
                crates.insert(units[*dep].target.crate_name());
            }
            linked.insert(name, crates);
        }
        Ok(Plan {
            mode,
            order,
            linked,
        })
    }

    /// The unit whose output the chained `name` starts from.
    pub(super) fn previous(&self, name: &str, kind: CompileKind) -> Option<&'a str> {
        let chain = self.order.get(&kind)?;
        let at = chain.iter().position(|n| *n == name)?;
        at.checked_sub(1).map(|before| chain[before])
    }

    /// The name of the action that merges one kind's documentation.
    pub(super) fn merge_name(kind: CompileKind) -> String {
        let kind = match kind {
            CompileKind::Host => "host".to_owned(),
            CompileKind::Target(t) => t.short_name().replace(['.', '/'], "_"),
        };
        format!("doc-merge-{kind}")
    }

    /// The units holding the shared files of each kind's documentation.
    pub(super) fn finals(&self) -> BTreeMap<CompileKind, String> {
        self.order
            .iter()
            .filter_map(|(kind, chain)| {
                let last = match self.mode {
                    Mode::Chained => chain.last()?.to_string(),
                    Mode::Merged(_) => Plan::merge_name(*kind),
                };
                Some((*kind, last))
            })
            .collect()
    }

    /// The merge actions, for `rules.bzl`: rustdoc run once over every
    /// crate's cross-crate information, as cargo's own merge runs it.
    pub(super) fn merge_units(
        &self,
        runner: &BuildRunner<'_, '_>,
        units: &BTreeMap<String, &Unit>,
        env: &BTreeMap<String, Value>,
        private: &BTreeSet<Unit>,
    ) -> CargoResult<Vec<Value>> {
        let Mode::Merged(flags) = self.mode else {
            return Ok(Vec::new());
        };
        let rustdoc = paths::resolve_executable(runner.bcx.gctx.rustdoc()?)?;
        let rustdoc = rustdoc.to_str().context("rustdoc's path is not UTF-8")?;
        let (merge, include) = match flags {
            Flags::Parts => (Some("--merge=finalize"), "--include-parts-dir="),
            Flags::DocMeta => (None, "--read-doc-meta-dir="),
        };
        let mut merges = Vec::new();
        for (kind, chain) in &self.order {
            let mut args = vec![
                json!(["-o"]),
                json!([-1, format!("/{}", action::DOC_HTML)]),
                json!(["-Zunstable-options"]),
                // Suppresses the warning that no edition was given.
                json!(["--edition=2015"]),
            ];
            args.extend(merge.map(|m| json!([m])));
            let flags = chain.first().map(|n| units[*n].rustdocflags.clone());
            args.extend(flags.iter().flat_map(|f| f.iter()).map(|f| json!([f])));
            for (index, _) in chain.iter().enumerate() {
                args.push(json!([include, index, format!("/{}", action::DOC_PARTS)]));
            }
            merges.push(json!({
                "name": Plan::merge_name(*kind),
                "doc": true,
                "program": [rustdoc],
                "args": args,
                "env": env,
                "deps": chain,
                "srcs": [],
                "private": chain.iter().any(|name| private.contains(units[*name])),
            }));
        }
        Ok(merges)
    }
}

/// `docs` with every unit after the documentation units it depends on, and
/// those each depends on directly. Workspace members go as late as their
/// dependencies allow: chained, a change to one redoes only the units after it.
fn topological<'a>(
    runner: &BuildRunner<'_, '_>,
    units: &'a BTreeMap<String, &Unit>,
    docs: &[&'a str],
) -> (Vec<&'a str>, BTreeMap<&'a str, Vec<&'a str>>) {
    let by_unit: BTreeMap<&Unit, &'a str> = docs.iter().map(|name| (units[*name], *name)).collect();
    let mut waiting: BTreeMap<&'a str, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<&'a str, Vec<&'a str>> = BTreeMap::new();
    let mut direct = BTreeMap::new();
    for name in docs {
        let deps: Vec<&'a str> = runner
            .unit_deps(units[*name])
            .iter()
            .filter_map(|dep| by_unit.get(&dep.unit).copied())
            .collect();
        waiting.insert(name, deps.len());
        for dep in &deps {
            dependents.entry(*dep).or_default().push(name);
        }
        direct.insert(*name, deps);
    }
    let key = |name: &'a str| (units[name].is_local(), name);
    let mut ready: BTreeSet<(bool, &'a str)> = waiting
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(name, _)| key(name))
        .collect();
    let mut order = Vec::with_capacity(docs.len());
    while let Some(next) = ready.pop_first() {
        let name = next.1;
        order.push(name);
        for dependent in dependents.get(name).into_iter().flatten() {
            let left = waiting
                .get_mut(dependent)
                .expect("every dependent is waiting");
            *left -= 1;
            if *left == 0 {
                ready.insert(key(dependent));
            }
        }
    }
    debug_assert_eq!(order.len(), docs.len(), "documentation units form a cycle");
    (order, direct)
}

/// Puts each kind's documentation where cargo puts it: every crate's pages,
/// then the shared files over them.
pub(super) fn uplift(
    runner: &BuildRunner<'_, '_>,
    units: &BTreeMap<String, &Unit>,
    plan: &Plan<'_>,
    root: &Path,
    out_of: &dyn Fn(&str) -> CargoResult<String>,
) -> CargoResult<()> {
    let finals = plan.finals();
    for (kind, chain) in &plan.order {
        let Some(first) = chain.first() else {
            continue;
        };
        let dest = runner.files().output_dir(units[*first]);
        for name in chain {
            let crate_name = units[*name].target.crate_name();
            // Stale pages of removed items go, as the job queue removes them.
            for dir in [dest.join(&crate_name), dest.join("src").join(&crate_name)] {
                if dir.exists() {
                    paths::remove_dir_all(&dir)?;
                }
            }
            let pages = root.join(out_of(name)?).join(action::DOC_PAGES);
            if pages.exists() {
                action::copy_tree(&pages, &dest)?;
            }
        }
        let shared = root.join(out_of(&finals[kind])?).join(action::DOC_HTML);
        action::copy_tree(&shared, &dest)?;
    }
    Ok(())
}
