//! Applying build-script output inside the action that needs it.
//!
//! What a build script prints decides the flags and environment of the units
//! that use it. Worked out by bargo, that would mean waiting for every script
//! before writing their dependents' commands: a buck2 invocation per layer of
//! scripts. Instead each unit's command carries a [`Plan`], and the wrapper
//! reads the scripts' saved output when the action runs and applies it with
//! cargo's own functions. The output files are the action's inputs, so their
//! content is in its cache key.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use cargo_util::ProcessBuilder;
use cargo_util::paths;
use cargo_util_schemas::manifest::RustVersion;
use serde::Deserialize;
use serde::Serialize;

use super::action;
use super::upstream;
use super::upstream::LinkConsumer;
use super::upstream::ScriptTargets;
use crate::compiler::custom_build::BuildOutput;
use crate::util::errors::CargoResult;

/// How to apply build-script output to one unit's command.
///
/// Every list of scripts holds indexes into [`Plan::scripts`], which is in the
/// order of the wrapper's `--script-output` arguments.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Plan {
    /// The build scripts whose output is used.
    pub(super) scripts: Vec<Script>,
    /// Scripts whose libraries are linked, in link order, each with whether it
    /// is the unit's own package's (`add_native_deps`).
    pub(super) to_link: Vec<(usize, bool)>,
    pub(super) pass_l_flag: bool,
    /// The target being compiled, for scripts' link arguments.
    pub(super) consumer: Option<LinkConsumer>,
    /// Scripts of host-only dependencies, for the dynamic library search
    /// path (`add_plugin_deps`).
    pub(super) plugins: Vec<usize>,
    /// The unit's own package's scripts: `--cfg`, `--check-cfg` and
    /// environment (`add_custom_flags`).
    pub(super) custom: Vec<usize>,
    /// For a build script: its dependencies' scripts, each with that
    /// package's `links` value and the name it is depended on by
    /// (`add_dep_metadata_env`).
    pub(super) dep_metadata: Vec<(usize, Option<String>, String)>,
    pub(super) any_build_script_metadata: bool,
}

/// What [`BuildOutput::parse`] needs to know about a script's package.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Script {
    pub(super) library_name: Option<String>,
    pub(super) package: String,
    pub(super) nightly_features_allowed: bool,
    pub(super) msrv: Option<String>,
    pub(super) targets: ScriptTargets,
}

impl Plan {
    pub(super) fn is_empty(&self) -> bool {
        self.to_link.is_empty()
            && self.plugins.is_empty()
            && self.custom.is_empty()
            && self.dep_metadata.is_empty()
    }

    /// Adds the flags and environment to `cmd`. `outputs` are the scripts'
    /// output directories. Returns each `OUT_DIR` a `DEP_*` variable names by
    /// a [view](action::out_dir_view), as the view and itself.
    pub(super) fn apply(
        &self,
        cmd: &mut ProcessBuilder,
        roots: &action::Roots,
        outputs: &[PathBuf],
    ) -> CargoResult<Vec<(PathBuf, PathBuf)>> {
        anyhow::ensure!(
            outputs.len() == self.scripts.len(),
            "{} build script outputs for {} build scripts",
            outputs.len(),
            self.scripts.len()
        );
        let mut views = Vec::new();
        let mut parsed = Vec::new();
        for (at, (script, dir)) in self.scripts.iter().zip(outputs).enumerate() {
            let mut out_dir = dir.join(action::SCRIPT_OUT_DIR);
            // Read by a script, which is not told of the placeholders there.
            let read = self.dep_metadata.iter().any(|(dep, ..)| *dep == at);
            if read && let Some(view) = action::out_dir_view(&out_dir, roots)? {
                views.push((view.clone(), out_dir));
                out_dir = view;
            }
            parsed.push(script.parse(roots, dir, &out_dir)?);
        }
        if !self.to_link.is_empty() {
            let to_link: Vec<_> = self
                .to_link
                .iter()
                .map(|(at, own)| (&parsed[*at], *own))
                .collect();
            let consumer = self.consumer.clone().unwrap_or_default();
            upstream::apply_native_deps(cmd, &to_link, self.pass_l_flag, &consumer);
        }
        if !self.plugins.is_empty() {
            let plugins = self.plugins.iter().map(|at| &parsed[*at]);
            // Paths a host dependency's script reports in the build output.
            upstream::apply_plugin_deps(cmd, plugins, Path::new(&roots.workspace))?;
        }
        upstream::apply_custom_flags(cmd, self.custom.iter().map(|at| &parsed[*at]));
        let deps = self.dep_metadata.iter();
        let deps = deps.map(|(at, links, name)| (&parsed[*at], links.as_deref(), name.as_str()));
        upstream::apply_dep_metadata_env(cmd, deps, self.any_build_script_metadata);
        Ok(views)
    }
}

impl Script {
    /// Parses what the script saved in `dir`, as cargo would have, with its
    /// `OUT_DIR` at `out_dir`.
    fn parse(&self, roots: &action::Roots, dir: &Path, out_dir: &Path) -> CargoResult<BuildOutput> {
        let saved = paths::read_bytes(&dir.join(action::SCRIPT_STDOUT))?;
        // Saved with placeholders; this is the checkout, and `out_dir` the script's.
        let saved = action::load_stdout(&saved, out_dir, roots)?;
        let msrv: Option<RustVersion> = self
            .msrv
            .as_deref()
            .map(str::parse)
            .transpose()
            .with_context(|| format!("invalid rust-version for `{}`", self.package))?;
        BuildOutput::parse(
            &saved,
            self.library_name.clone(),
            &self.package,
            out_dir,
            out_dir,
            self.nightly_features_allowed,
            &self.targets.targets(),
            &msrv,
        )
    }
}
