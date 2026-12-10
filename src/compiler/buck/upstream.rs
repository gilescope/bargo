//! Copies of cargo code the buck2 backend needs in another shape.
//!
//! Each is cargo's logic lifted out of a function that also needs a build
//! context (or is nested in one), so the wrapper can run it inside an action.
//! Copying keeps bargo's changes to cargo's own files to a few lines, so
//! merges from upstream stay clean. The cost is drift: the `tripwire` test
//! hashes the upstream code each copy follows and fails when an upstream
//! merge changes it, naming the copy to bring up to date.

use std::env;
use std::path::Path;
use std::path::PathBuf;

use cargo_util::ProcessBuilder;
use cargo_util::paths;
use cargo_util_schemas::core::CrateType;
use cargo_util_schemas::manifest::TomlDebugInfo;
use serde::Deserialize;
use serde::Serialize;

use crate::compiler::BuildOutput;
use crate::compiler::BuildRunner;
use crate::compiler::CompileMode;
use crate::compiler::LibraryPath;
use crate::compiler::LinkArgTarget;
use crate::compiler::Unit;
use crate::compiler::envify;
use crate::compiler::filter_dynamic_search_path;
use crate::util::errors::CargoResult;
use crate::util::machine_message::{self, Message as _};
use crate::workspace::Edition;
use crate::workspace::PackageId;
use crate::workspace::Target;
use crate::workspace::manifest::TargetSourcePath;
use crate::workspace::profiles::Profile;

/// The script outputs to link, in order, each with whether it is the current
/// package's, added to `rustc` as `-L`, `-l` and `-C link-arg`.
///
/// Follows `add_native_deps`, nested in `rustc` in `compiler/mod.rs`.
pub(super) fn apply_native_deps(
    rustc: &mut ProcessBuilder,
    to_link: &[(&BuildOutput, bool)],
    pass_l_flag: bool,
    consumer: &LinkConsumer,
) {
    let mut library_paths = vec![];
    for (output, _) in to_link {
        library_paths.extend(output.library_paths.iter());
    }

    // Stable, and not the derived order: paths of one kind keep their order.
    library_paths.sort_by_key(|p| match p {
        LibraryPath::CargoArtifact(_) => 0,
        LibraryPath::External(_) => 1,
    });

    for path in library_paths.iter() {
        rustc.arg("-L").arg(path.as_ref());
    }

    for (output, current) in to_link {
        if *current && pass_l_flag {
            for name in output.library_links.iter() {
                rustc.arg("-l").arg(name);
            }
        }

        for (lt, arg) in &output.linker_args {
            // cdylib link args leak through transitive dependencies, kept for
            // compatibility: https://github.com/rust-lang/cargo/issues/9562
            if consumer.accepts(lt) && (*current || *lt == LinkArgTarget::Cdylib) {
                rustc.arg("-C").arg(format!("link-arg={}", arg));
            }
        }
    }
}

/// The outputs of host-only dependencies' build scripts, added to the dynamic
/// library search path.
///
/// Follows `add_plugin_deps` in `compiler/mod.rs`.
pub(super) fn apply_plugin_deps<'a>(
    rustc: &mut ProcessBuilder,
    outputs: impl Iterator<Item = &'a BuildOutput>,
    root_output: &Path,
) -> CargoResult<()> {
    let var = paths::dylib_path_envvar();
    let search_path = rustc.get_env(var).unwrap_or_default();
    let mut search_path = env::split_paths(&search_path).collect::<Vec<_>>();
    for output in outputs {
        search_path.append(&mut filter_dynamic_search_path(
            output.library_paths.iter().map(AsRef::as_ref),
            root_output,
        ));
    }
    let search_path = paths::join_paths(&search_path, var)?;
    rustc.env(var, &search_path);
    Ok(())
}

/// The outputs of the package's own build scripts: `--cfg`, `--check-cfg`
/// and environment.
///
/// Follows `add_custom_flags` in `compiler/mod.rs`.
pub(super) fn apply_custom_flags<'a>(
    cmd: &mut ProcessBuilder,
    outputs: impl Iterator<Item = &'a BuildOutput>,
) {
    for output in outputs {
        for cfg in output.cfgs.iter() {
            cmd.arg("--cfg").arg(cfg);
        }
        for check_cfg in &output.check_cfgs {
            cmd.arg("--check-cfg").arg(check_cfg);
        }
        for (name, value) in output.env.iter() {
            cmd.env(name, value);
        }
    }
}

/// The `DEP_*` variables for a build script: each dependency's script output,
/// with its package's `links` value and the name it is depended on by.
///
/// Follows the loop over `lib_deps` in `build_work`, `custom_build.rs`.
pub(super) fn apply_dep_metadata_env<'a>(
    cmd: &mut ProcessBuilder,
    deps: impl Iterator<Item = (&'a BuildOutput, Option<&'a str>, &'a str)>,
    any_build_script_metadata: bool,
) {
    for (script_output, links, name) in deps {
        for (key, value) in script_output.metadata.iter() {
            if let Some(links) = links {
                cmd.env(&format!("DEP_{}_{}", envify(links), envify(key)), value);
            }
            if any_build_script_metadata {
                cmd.env(
                    &format!("CARGO_DEP_{}_{}", envify(name), envify(key)),
                    value,
                );
            }
        }
    }
}

/// What a [`machine_message::Artifact`] says about a unit, but its files.
///
/// Follows `link_targets` in `compiler/mod.rs`.
pub(super) struct ArtifactInfo {
    package_id: PackageId,
    manifest_path: PathBuf,
    target: Target,
    profile: Profile,
    mode: CompileMode,
    features: Vec<String>,
    executable: Option<PathBuf>,
}

impl ArtifactInfo {
    pub(super) fn new(build_runner: &BuildRunner<'_, '_>, unit: &Unit) -> CargoResult<Self> {
        let mut target = Target::clone(&unit.target);
        if let TargetSourcePath::Metabuild = target.src_path() {
            // Give it something to serialize.
            let build_dir = build_runner.bcx.ws.build_dir();
            let path = unit.pkg.manifest().metabuild_path(build_dir);
            target.set_src_path(TargetSourcePath::Path(path));
        }
        Ok(ArtifactInfo {
            package_id: unit.pkg.package_id(),
            manifest_path: PathBuf::from(unit.pkg.manifest_path()),
            target,
            profile: unit.profile.clone(),
            mode: unit.mode,
            features: unit.features.iter().map(|s| s.to_string()).collect(),
            executable: build_runner.get_executable(unit)?,
        })
    }

    /// The `compiler-artifact` message for the unit's `filenames`.
    pub(super) fn message(&self, filenames: Vec<PathBuf>, fresh: bool) -> String {
        let profile = &self.profile;
        let debuginfo = match profile.debuginfo.into_inner() {
            TomlDebugInfo::None => machine_message::ArtifactDebuginfo::Int(0),
            TomlDebugInfo::Limited => machine_message::ArtifactDebuginfo::Int(1),
            TomlDebugInfo::Full => machine_message::ArtifactDebuginfo::Int(2),
            TomlDebugInfo::LineDirectivesOnly => {
                machine_message::ArtifactDebuginfo::Named("line-directives-only")
            }
            TomlDebugInfo::LineTablesOnly => {
                machine_message::ArtifactDebuginfo::Named("line-tables-only")
            }
        };
        let art_profile = machine_message::ArtifactProfile {
            opt_level: profile.opt_level.as_str(),
            debuginfo: Some(debuginfo),
            debug_assertions: profile.debug_assertions,
            overflow_checks: profile.overflow_checks,
            test: self.mode.is_any_test(),
        };
        machine_message::Artifact {
            package_id: self.package_id.to_spec(),
            manifest_path: self.manifest_path.clone(),
            target: &self.target,
            profile: art_profile,
            features: self.features.clone(),
            filenames,
            executable: self.executable.clone(),
            fresh,
        }
        .to_json_string()
    }
}

/// The `build-script-executed` message for a build script's output.
///
/// Follows `emit_build_output` in `custom_build.rs`.
pub(super) fn build_output_message(
    output: &BuildOutput,
    out_dir: &Path,
    package_id: PackageId,
) -> String {
    let library_paths = output
        .library_paths
        .iter()
        .map(|l| l.as_ref().display().to_string())
        .collect::<Vec<_>>();
    machine_message::BuildScript {
        package_id: package_id.to_spec(),
        linked_libs: &output.library_links,
        linked_paths: &library_paths,
        cfgs: &output.cfgs,
        env: &output.env,
        out_dir,
    }
    .to_json_string()
}

/// What deciding whether a script's link argument applies needs to know about
/// the target being linked, which the wrapper has no [`Target`] for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LinkConsumer {
    test_mode: bool,
    cdylib: bool,
    /// The binary's name, if the target is one.
    bin: Option<String>,
    test: bool,
    bench: bool,
    exe_example: bool,
}

impl LinkConsumer {
    pub(super) fn new(target: &Target, mode: CompileMode) -> Self {
        LinkConsumer {
            test_mode: mode.is_any_test(),
            cdylib: target.is_cdylib(),
            bin: target.is_bin().then(|| target.name().to_owned()),
            test: target.is_test(),
            bench: target.is_bench(),
            exe_example: target.is_exe_example(),
        }
    }

    /// Whether `lt` applies to this target.
    ///
    /// Follows `LinkArgTarget::applies_to` in `custom_build.rs`.
    fn accepts(&self, lt: &LinkArgTarget) -> bool {
        match lt {
            LinkArgTarget::All => true,
            LinkArgTarget::Cdylib => !self.test_mode && self.cdylib,
            LinkArgTarget::Bin => self.bin.is_some(),
            LinkArgTarget::SingleBin(name) => self.bin.as_ref() == Some(name),
            LinkArgTarget::Test => self.test,
            LinkArgTarget::Bench => self.bench,
            LinkArgTarget::Example => self.exe_example,
        }
    }
}

/// The kinds of target a package has, which [`BuildOutput::parse`] checks a
/// script's instructions against.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ScriptTargets {
    bins: Vec<String>,
    cdylib: bool,
    test: bool,
    bench: bool,
    example: bool,
}

impl From<&[Target]> for ScriptTargets {
    fn from(targets: &[Target]) -> Self {
        let any = |is: fn(&Target) -> bool| targets.iter().any(is);
        let bins = targets.iter().filter(|t| t.is_bin());
        ScriptTargets {
            bins: bins.map(|t| t.name().to_owned()).collect(),
            cdylib: any(Target::is_cdylib),
            test: any(Target::is_test),
            bench: any(Target::is_bench),
            example: any(Target::is_example),
        }
    }
}

impl ScriptTargets {
    /// Stand-ins with these kinds, for [`BuildOutput::parse`]: it asks only
    /// which kinds there are, and the binaries' names.
    pub(super) fn targets(&self) -> Vec<Target> {
        // Target paths must be absolute; parse never reads them.
        let (none, edition) = (env::temp_dir(), Edition::default());
        let mut targets: Vec<Target> = self
            .bins
            .iter()
            .map(|name| Target::bin_target(name, None, none.clone(), None, edition))
            .collect();
        if self.cdylib {
            let crate_types = vec![CrateType::Cdylib];
            targets.push(Target::lib_target(
                "cdylib",
                crate_types,
                none.clone(),
                edition,
            ));
        }
        if self.test {
            targets.push(Target::test_target("test", none.clone(), None, edition));
        }
        if self.bench {
            targets.push(Target::bench_target("bench", none.clone(), None, edition));
        }
        if self.example {
            let crate_types = vec![CrateType::Bin];
            targets.push(Target::example_target(
                "example",
                crate_types,
                none,
                None,
                edition,
            ));
        }
        targets
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cargo_util::Sha256;

    /// Upstream code a copy above follows: from the line starting with
    /// `start` to the brace closing the first one opened after it.
    struct Followed {
        file: &'static str,
        start: &'static str,
        copy: &'static str,
        sha256: &'static str,
    }

    const FOLLOWED: &[Followed] = &[
        Followed {
            file: "compiler/mod.rs",
            start: "    fn add_native_deps(",
            copy: "apply_native_deps",
            sha256: "6ddacfd80fc3c5a5b37aeef085dfa24cb854c3619ab4a51f37c98dedd0b49883",
        },
        Followed {
            file: "compiler/mod.rs",
            start: "fn add_plugin_deps(",
            copy: "apply_plugin_deps",
            sha256: "8bd879700fb368964de7fa680fee4a2391158c63b4cd06e285b28095fff2cb1d",
        },
        Followed {
            file: "compiler/mod.rs",
            start: "fn add_custom_flags(",
            copy: "apply_custom_flags",
            sha256: "93e2f323c66ef7327c214aa0d5f646e51168d3074d3b14652b2b65f4890a603f",
        },
        Followed {
            file: "compiler/mod.rs",
            start: "fn link_targets(",
            copy: "ArtifactInfo",
            sha256: "1d913b7fa7147097f2d881dfc7d46ac774dafb9be92f8517c8c5c409e71bb602",
        },
        Followed {
            file: "custom_build.rs",
            start: "fn emit_build_output(",
            copy: "build_output_message",
            sha256: "d3fee649362a48be08469efabbf6975175c4b72253734244e5f29fd3fd2829db",
        },
        Followed {
            file: "custom_build.rs",
            start: "    pub fn applies_to(",
            copy: "LinkConsumer::accepts",
            sha256: "adf838a3f78cc02febc031b114a7be5a354e2e087e869dae35ab10c367b29bc2",
        },
        Followed {
            file: "custom_build.rs",
            start: "            for (name, links, dep_id, dep_metadata) in lib_deps {",
            copy: "apply_dep_metadata_env",
            sha256: "18671b47ae1df8fcab60fc8e0e52188d5b684e5868b23f38ce9b88a918c9706c",
        },
    ];

    /// `source` from the line starting with `start` to the brace closing the
    /// first one opened after it.
    fn region<'a>(source: &'a str, start: &str) -> Option<&'a str> {
        let at = source
            .match_indices(start)
            .find(|(i, _)| *i == 0 || source.as_bytes()[i - 1] == b'\n')?
            .0;
        let open = at + source[at..].find('{')?;
        let mut depth = 0;
        for (i, c) in source[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&source[at..=open + i]);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// The sha256 of `text` with LF line endings, as upstream has them.
    fn digest(text: &str) -> String {
        let text = text.replace("\r\n", "\n");
        Sha256::new().update(text.as_bytes()).finish_hex()
    }

    #[test]
    fn tripwire() {
        let sources = [
            ("compiler/mod.rs", include_str!("../mod.rs")),
            ("custom_build.rs", include_str!("../custom_build.rs")),
        ];
        let mut stale = Vec::new();
        for Followed {
            file,
            start,
            copy,
            sha256: expected,
        } in FOLLOWED
        {
            let source = sources.iter().find(|(f, _)| f == file).unwrap().1;
            let Some(text) = region(source, start) else {
                stale.push(format!(
                    "`{start}` is gone from src/{file}: re-sync `{copy}`"
                ));
                continue;
            };
            let hash = digest(text);
            if hash != *expected {
                stale.push(format!(
                    "upstream changed `{}` in src/{file}\n  \
                     re-sync `{copy}` in src/compiler/buck/upstream.rs, then set its hash to\n  \
                     \"{hash}\"",
                    start.trim()
                ));
            }
        }
        assert!(stale.is_empty(), "\n{}\n", stale.join("\n"));
    }

    #[test]
    fn checkout_line_endings_do_not_change_the_hash() {
        // A Windows checkout may turn LF into CRLF.
        let lf = "fn f() {\n    g();\n}\n";
        let crlf = lf.replace('\n', "\r\n");
        let hash = |s: &str| digest(region(s, "fn f(").unwrap());
        assert_eq!(hash(lf), hash(&crlf));
    }

    #[test]
    fn stand_in_targets_have_the_kinds_parse_checks() {
        let kinds = ScriptTargets {
            bins: vec!["a".into(), "b".into()],
            cdylib: true,
            test: true,
            bench: true,
            example: true,
        };
        assert_eq!(ScriptTargets::from(&kinds.targets()[..]), kinds);
        let none = ScriptTargets::default();
        assert!(none.targets().is_empty());
    }
}
