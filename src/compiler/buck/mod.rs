//! buck2 backend: builds cargo's unit graph with buck2 instead of the job queue.
//!
//! cargo still decides *what* to run. Every unit's command comes from the
//! code the job queue uses ([`prepare_rustc`](super::prepare_rustc),
//! [`script_command`](super::custom_build::script_command)), unchanged; this
//! module only rewrites the paths in it so that the command is the same in
//! every checkout of a workspace, which is what lets a shared REAPI cache
//! serve them all:
//!
//! - a unit's output directory becomes a buck2 artifact, under
//!   [`action::PROJECT`],
//! - the workspace root becomes [`action::ROOT`], resolved when the action runs.
//!
//! The buck2 project is in the target directory, so that a build leaves no
//! files in the workspace. buck2 then tracks none of the
//! workspace's files: a digest of each package's directory ([`tree`]) is in
//! the command of its units instead.
//!
//! # Build scripts
//!
//! What a build script prints decides the flags of the units that use it,
//! which cargo adds just before running them. So does bargo, in the action:
//! each unit's command carries an [`apply::Plan`] and the scripts' output
//! directories, and the wrapper applies their output with cargo's own
//! functions. The whole graph is therefore known up front and a build is one
//! buck2 invocation. It is followed by another only when a script turns out
//! to depend on something its command did not name - a variable, or a path
//! the [witness](seal) saw it look at - and must run again with it.

pub mod action;
mod apply;
mod checkout;
mod doc;
mod durations;
#[cfg(unix)]
mod handoff;
mod incremental;
mod learned;
#[cfg(unix)]
mod machine;
#[cfg(unix)]
mod priority;
mod report;
#[cfg(any(windows, test))]
mod restricted;
mod seal;
mod secret_env;
#[cfg(unix)]
mod share;
mod timing;
mod tree;
mod unconfined;
mod upstream;
mod verify;
#[cfg(target_os = "macos")]
mod xcrun;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::net::TcpStream;
use std::net::ToSocketAddrs as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use anyhow::Context as _;
use anyhow::bail;
use anyhow::ensure;
use cargo_util::ProcessBuilder;
use cargo_util::Sha256;
use cargo_util::paths;
use cargo_util_schemas::manifest::TomlDebugInfo;
use itertools::Itertools as _;
use serde_json::Value;
use serde_json::json;

use self::apply::Plan;
use self::learned::Learned;
use super::BuildContext;
use super::BuildOutput;
use super::CompileKind;
use super::Unit;
use super::build_runner::BuildRunner;
use super::build_runner::UnitHash;
use super::custom_build;
use super::trim_paths;
use crate::compiler::Compilation;
use crate::compiler::FileFlavor;
use crate::context::GlobalContext;
use crate::diagnostics::GlobalDiagnosticStats;
use crate::diagnostics::rules::unused_dependencies;
use crate::ops::lockfile::LOCKFILE_NAME;
use crate::util;
use crate::util::cache_lock::CacheLockMode;
use crate::util::diagnostic_server;
use crate::util::diagnostic_server::DiagnosticPrinter;
use crate::util::errors::AlreadyPrintedError;
use crate::util::errors::CargoResult;
use crate::util::interning::InternedString;
use crate::util::machine_message;
use crate::util::machine_message::Message as _;
use crate::workspace::Package;
use crate::workspace::PackageId;
use crate::workspace::TargetKind;
use crate::workspace::Workspace;
use upstream::ArtifactInfo;
use upstream::LinkConsumer;
use upstream::ScriptTargets;

/// Why `cargo doc` goes to the job queue by default, and fails on buck2.
const NO_DOC: &str =
    "the buck2 backend does not build documentation with scraped examples or as JSON yet";

/// Selects the backend: `buck`, or `cargo` for the original job queue.
/// Unset, buck2 builds where it and a cache are available, and cargo's job
/// queue builds otherwise, with a warning.
pub(super) const BACKEND_ENV: &str = "BARGO_BACKEND";
/// Name of the generated buildfiles. Hidden, as the root one once sat among
/// the workspace's own files: `BARGO` collided with a `bargo` directory on
/// macOS, whose file systems ignore case.
const BUILDFILE: &str = ".bargo.buck";
/// In the target directory: each profile's buck2 project, and what builds of
/// any of them share.
const PROJECTS: &str = "bargo";
/// Set in the command of a unit `cargo fix` runs its rustc proxy for.
const FIX_PROXY_MARK: &str = "__CARGO_FIX_PLZ";
/// The addresses of `cargo fix`'s servers, which its rustc proxy reports to.
const FIX_SERVER_ENV: [&str; 2] = [FIX_PROXY_MARK, "__CARGO_FIX_DIAGNOSTICS_SERVER"];
/// What `cargo fix`'s proxy reads from cargo's own environment.
const FIX_PROXY_ENV: &[&str] = &[
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_FIX_MAX_RETRIES",
    "__CARGO_FIX_YOLO",
];
/// Set to `1` to show buck2's own output: its progress, cache statistics and
/// errors. Hidden otherwise, so that bargo prints what cargo prints.
const SHOW_BUCK2_ENV: &str = "BARGO_SHOW_BUCK2";
/// Extra arguments for `buck2` itself, before `build`; whitespace-separated.
const BUCK2_ARGS_ENV: &str = "BARGO_BUCK2_ARGS";
/// How build scripts are watched. Unset, the paths a script looks at are
/// learned and join its cache key. `strict` denies it what was not learned,
/// and learns nothing. `off` does neither.
const SEAL_ENV: &str = "BARGO_SEAL";
/// `off` runs actions unconfined: `seal::confinement` on macOS, Landlock
/// (`action::landlock`) on Linux. Read from the process's environment only,
/// never from configuration a repository could carry, `[env]` included.
const CONFINE_ENV: &str = "BARGO_CONFINE";
/// `inherit` gives actions the shell's PATH, keyed. Otherwise an action's PATH
/// is the system's directories and links to the tools it was learned to use
/// (`action::TOOL`), keyed by what those are. Read from the process's
/// environment only. Always `inherit` on Windows.
const ACTION_PATH_ENV: &str = "BARGO_ACTION_PATH";
/// Tools, separated by commas, given to every unit that links, besides its
/// linker, or that uses a proc macro: what a linker finds on PATH unseen, as
/// `-fuse-ld=mold`'s, or a proc macro runs.
const ACTION_TOOLS_ENV: &str = "BARGO_ACTION_TOOLS";

/// Whether actions get the shell's PATH: see [`ACTION_PATH_ENV`].
fn inherits_path(gctx: &GlobalContext) -> CargoResult<bool> {
    match gctx.get_env(ACTION_PATH_ENV) {
        Ok("inherit") => Ok(true),
        Ok("") | Err(_) => Ok(cfg!(windows)),
        Ok(other) => bail!(
            "{ACTION_PATH_ENV}={other} is not a setting\n\
             help: unset it to give actions only the tools they use, or `inherit` \
             to give them your PATH"
        ),
    }
}

/// The shell's PATH, a directory named relative to where bargo runs made
/// whole: the shell finds tools from there, and actions run elsewhere.
fn shell_path(gctx: &GlobalContext) -> std::ffi::OsString {
    let path = gctx.get_env_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&path).map(|dir| match dir.is_relative() {
        true => gctx.cwd().join(dir),
        false => dir,
    });
    std::env::join_paths(dirs).unwrap_or_else(|_| path.to_owned())
}

/// The key of the tool `name` that the shell's PATH finds: what it is,
/// wherever it is. Found again when the action runs: one changed between
/// the two is cached under what it was, as any input changed mid-build is.
fn tool_identity(
    gctx: &GlobalContext,
    found: &mut BTreeMap<String, String>,
    name: &str,
) -> CargoResult<String> {
    if let Some(at) = found.get(name) {
        return Ok(at.clone());
    }
    let at = match action::find_tool(name, &shell_path(gctx)) {
        Some(tool) => identity(&tool)?,
        None => "absent".to_owned(),
    };
    found.insert(name.to_owned(), at.clone());
    Ok(at)
}

/// The library that watches what a build script looks at; empty where there
/// is none. Built by `build.rs` from `witness.c`, or `witness_linux.c`.
const WITNESS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libbargo_witness"));
/// Part of every action's command, so of its cache key: retires what earlier
/// versions of bargo put in the cache.
///
/// Bump it when a defect may have written wrong entries, or when what an
/// action does changes without its command changing. Such entries cannot be
/// told apart by looking, so the generation is retired: one cold build.
///
/// 1. Build scripts are watched by the witness. Before, a script's result was
///    cached without the paths it looked at in its key.
/// 2. A script's `OUT_DIR` moved under `build/`, its output drops cache
///    directories, and text naming the checkout is saved with the
///    placeholder. Before, a cached result could name another checkout.
/// 3. rustc's stdout is saved with its diagnostics. Before, it was lost.
/// 4. The wrapper's `--remap-path-prefix` flags go before cargo's, which
///    then win, as `trim-paths` needs. Before, they went last.
/// 5. A script's stdout is saved with its `OUT_DIR` as the placeholder.
///    Before, `DEP_*_ROOT` could name buck2's scratch directory for the run.
/// 6. A path spelled as a string literal (each `\` doubled, on Windows) is
///    saved with a placeholder too. Before, it kept the scratch directory.
/// 7. A script's `OUT_DIR`, with this checkout's paths put back, is at one
///    path for every action. Before, each action had its own, so a pipelined
///    library's two actions could disagree on its crate hash.
/// 8. A pipelined library's two actions share one rustc (`--handoff`).
///    Before, the metadata action ran its own with `-Zno-codegen`.
/// 9. An executable's `.dSYM` is made by the wrapper, with `dsymutil`'s
///    parallel linker. Before, rustc made it (`packed`).
/// 10. rustc's dep-info names the checkout by placeholder. Before, by path.
/// 11. A script is given another's `OUT_DIR` with this checkout's paths put
///    back in its files. Before, it read the placeholders there.
/// 12. A crate that names its checkout is keyed by it. Before, another
///    checkout was given it, and read this one's files.
/// 13. A script's `OUT_DIR` with paths put back is at the same path in every
///    checkout. Before, a library made in one did not go with the metadata
///    of it another had cached.
/// 14. On macOS a proc macro's install name is its crate's. Before, the path
///    it was linked at, so one made again in another checkout was another file.
/// 15. The variables a crate read and was not given are saved with its
///    diagnostics. Before, `option_env!` of one that was set gave `None`.
/// 16. A project is a directory further down, which on macOS a linked file's
///    names for its objects say (`target/bargo/debug`).
/// 17. One git listing per workspace serves per-package tree digests; nested-package
///    files stay in the listing (reads unobserved without a witness).
const EPOCH: u32 = 17;
/// Starts the name of the target that identifies a unit graph.
/// `on`, the default, compiles a library's dependents before its code
/// generation ends, as cargo does (see [`handoff`]); `off` waits for it.
/// Unix only.
const PIPELINE_ENV: &str = "BARGO_PIPELINE";
/// How many jobs all the builds on this machine have between them (see
/// [`machine`]), or `off` for no limit but each one's own. By default half as
/// many again as there are cores. A build alone has its `-j`. Unix only.
const MACHINE_JOBS_ENV: &str = "BARGO_MACHINE_JOBS";
/// In cargo's home: a file for each build that is running.
const MACHINE_DIR: &str = "bargo-builds";
/// Set to `keep` to keep the object files rustc leaves beside a library on
/// macOS. Dropped by default: nothing reads them (see [`AppleDebugInfo`]).
const LIB_OBJECTS_ENV: &str = "BARGO_LIB_OBJECTS";
/// Set to `on` to copy a workspace library's rlib to cargo's build directory,
/// as cargo does. Off by default: nothing reads that copy, and on a cache hit
/// it is the only reason to download the library (6 GB for one crate seen).
const UPLIFT_RLIBS_ENV: &str = "BARGO_UPLIFT_RLIBS";
/// Suffix of the name of a library's metadata-only action.
const META: &str = "-meta";
const GENERATION: &str = "generation-";
/// Address of the REAPI cache (bazel-remote).
const CACHE_ENV: &str = "BARGO_CACHE_ADDRESS";
const DEFAULT_CACHE: &str = "grpc://127.0.0.1:9092";
/// [`CACHE_ENV`] value for no remote cache: buck2's local one only, so
/// nothing is shared between checkouts or kept between buck2 daemons.
const CACHE_OFF: &str = "off";
/// How an output the local cache holds shares its disk with the cache's copy:
/// `clone` (the default on macOS), `link` (a read-only hard link; the link
/// count says how many share it) or `off` (the default elsewhere).
const SHARE_ENV: &str = "BARGO_SHARE_CACHE";
/// Directory of the local cache whose blobs outputs share (`cas/<hh>/<sha256>`,
/// uncompressed, as bazbuck-local keeps them). Defaults to bazbuck-local's.
const CACHE_DIR_ENV: &str = "BARGO_CACHE_DIR";
/// In the cargo home: that bargo said actions here are only partly confined.
const PARTLY_SAID: &str = "bargo-partly-confined";
/// Allows a cache on another host to be used without TLS.
const CACHE_INSECURE_ENV: &str = "BARGO_CACHE_INSECURE";
/// A PEM file of the CAs that a `grpcs://` cache's certificate is checked
/// against, for one that is not signed by a public CA: EarthBuild's `WITH RE`
/// mints its own (`/run/earthbuild/ca.pem`).
const CACHE_CA_ENV: &str = "BARGO_CACHE_CA";

const GENERATED: &str = "# Generated by bargo. Do not edit.\n";
const RULES: &str = include_str!("rules.bzl");
const PLATFORM: &str = include_str!("platform.bzl");
const BUILD_FILE: &str = "# Generated by bargo. Do not edit.\n\
load(\"//.bargo:rules.bzl\", \"bargo_units\")\n\
load(\"//.bargo:units.json\", graph = \"value\")\n\
\n\
bargo_units(graph)\n";
const PLATFORM_BUILD_FILE: &str = "# Generated by bargo. Do not edit.\n\
load(\":defs.bzl\", \"cache_platform\")\n\
\n\
cache_platform(\n    \
    name = \"cache\",\n    \
    cache = read_root_config(\"bargo\", \"cache\", \"true\") == \"true\",\n    \
    visibility = [\"PUBLIC\"],\n\
)\n";

/// Environment a `RUSTC_WRAPPER` or `RUSTC_WORKSPACE_WRAPPER` reads, which
/// cargo's own rustc inherits from the shell and an action does not. Forwarded
/// to rustc units when a wrapper is set; a name ending in `*` is a prefix.
/// Each value is part of the cache key, rightly: it changes what the wrapper does.
const WRAPPER_ENV: &[&str] = &[
    // `cargo auditable build`, which embeds the dependency list in binaries.
    "CARGO_AUDITABLE_*",
    "AUDITABLE_*",
];

/// More [`WRAPPER_ENV`] names, comma-separated, for wrappers bargo does not know.
const WRAPPER_ENV_ENV: &str = "BARGO_WRAPPER_ENV";

/// Environment forwarded from the invoking shell into every action.
///
/// Each value is part of the action's cache key, so this stays a short list of
/// what a compiler and linker need rather than the whole environment.
const FORWARDED_ENV: &[&str] = &[
    "CARGO_HOME",
    "DEVELOPER_DIR",
    "HOME",
    "LANG",
    "LC_ALL",
    "LIBRARY_PATH",
    "MACOSX_DEPLOYMENT_TARGET",
    "PATH",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "SDKROOT",
    "USER",
];

/// The workspace's files, listed while cargo resolves the build, unless
/// buck2 cannot build it; for [`compile`].
pub(crate) fn early_listing(ws: &Workspace<'_>) -> Option<tree::Trees> {
    let off = ws.gctx().get_env(BACKEND_ENV).is_ok_and(|v| v == "cargo");
    if action::runner().is_none() || off {
        return None;
    }
    let ws_root = ws.root();
    let target = ws.target_dir().as_path_unlocked().to_owned();
    let build = ws.build_dir().as_path_unlocked().to_owned();
    // Not one that holds source of a member rooted outside it, or lies among
    // that member's source: an edit there must be seen.
    let holds_source = |dir: &Path| {
        ws.members()
            .filter(|m| !m.root().starts_with(dir))
            .any(|m| {
                let mut paths = m.targets().iter().filter_map(|t| t.src_path().path());
                paths.any(|path| {
                    let among = path.parent().filter(|parent| *parent != m.root());
                    path.starts_with(dir) || among.is_some_and(|among| dir.starts_with(among))
                })
            })
    };
    // Whatever `target` holds, no source is in what is bargo's own there.
    let mut excluded = vec![target.join(PROJECTS)];
    excluded.extend([target, build].into_iter().filter(|dir| !holds_source(dir)));
    excluded.retain(|dir| dir.starts_with(ws_root) && dir != ws_root);
    Some(tree::Trees::listing(ws.root(), excluded))
}

/// Whether this invocation builds with buck2.
pub(crate) fn enabled(bcx: &BuildContext<'_, '_>) -> CargoResult<bool> {
    let gctx = bcx.gctx;
    if action::runner().is_none() {
        // cargo used as a library: no bargo binary to run buck2's actions.
        return Ok(false);
    }
    let asked = match gctx.get_env(BACKEND_ENV) {
        Ok("cargo") => return Ok(false),
        Ok("buck") => true,
        Err(_) => false,
        Ok(other) => bail!("{BACKEND_ENV} is `{other}`; expected `buck` or `cargo`"),
    };
    let missing = match available(gctx) {
        Ok(()) => return Ok(true),
        Err(missing) if asked => return Err(missing),
        Err(missing) => missing,
    };
    // The default: a drop-in for cargo keeps building where buck2 is not set up.
    let why = missing.to_string();
    let why = why.lines().next().unwrap_or_default();
    gctx.shell().warn(format!(
        "{why}; building with cargo's job queue\n\
         note: set {BACKEND_ENV}=cargo to build that way without this warning"
    ))?;
    Ok(false)
}

/// Whether what the buck2 backend needs is here: `buck2`, and a cache.
fn available(gctx: &GlobalContext) -> CargoResult<()> {
    if paths::resolve_executable(Path::new("buck2")).is_err() {
        bail!(
            "`buck2` is not on PATH\n\
             help: install buck2, or set {BACKEND_ENV}=cargo to build with cargo's job queue"
        );
    }
    check_cache(gctx, gctx.get_env(CACHE_ENV).unwrap_or(DEFAULT_CACHE))?;
    Ok(())
}

/// Like [`BuildRunner::compile`], but the units are built by buck2.
///
/// The root units' outputs are put where the rest of cargo expects them.
#[tracing::instrument(skip_all)]
pub(crate) fn compile<'gctx>(
    mut runner: BuildRunner<'_, 'gctx>,
    listed: Option<tree::Trees>,
) -> CargoResult<Compilation<'gctx>> {
    let gctx = runner.bcx.gctx;
    let _lock = gctx.acquire_package_cache_lock(CacheLockMode::Shared)?;
    runner.lto = super::lto::generate(runner.bcx)?;
    runner.prepare_units()?;
    runner.prepare()?;
    custom_build::build_map(&mut runner)?;
    runner.check_collisions()?;
    runner.compute_metadata_for_doc_units();
    if runner.bcx.build_config.intent.is_doc() {
        // As the job queue does: documentation from another rustdoc goes.
        super::RustdocFingerprint::check_rustdoc_fingerprint(&runner)?;
    }
    // `cargo fix`'s rustc proxies report to this server, and wait on it:
    // unstarted, forever. The job queue starts it too.
    let (fixes, fixed) = std::sync::mpsc::channel();
    let server = runner.bcx.build_config.rustfix_diagnostic_server.take();
    let _server = server
        .map(|server| server.start(move |msg| drop(fixes.send(msg))))
        .transpose()?;
    // Check for links before the lock: a link at `target/bargo` or at the
    // lock file itself (from a checkout) would send writes elsewhere or cause
    // a deadlock. One place does this check; `build` no longer calls it.
    refuse_links(&project_dir(&runner))?;
    // One build at a time may use a project. cargo's own lock on the profile's
    // directory sees to that, but is shared under `-Zfine-grain-locking`.
    // Beside the project, not in it, where buck2 reads every file: Windows
    // lets no other program read one that is locked.
    let lock = format!("{}.lock", runner.bcx.profiles.get_dir_name());
    let projects = runner.bcx.ws.target_dir().join(PROJECTS);
    let _project = projects.open_rw_exclusive_create(lock, gctx, "build directory")?;
    let built = build(&runner, &fixed, listed.unwrap_or_default());
    // What a failed build's proxies reported.
    print_fixes(&runner, &fixed)?;
    let built = built.and_then(|unused| {
        // As the job queue does, once every unit is built.
        for (unit, names) in unused {
            runner
                .unused_dep_state
                .record_unused_externs_for_unit(&unit, names);
        }
        let mut stats = GlobalDiagnosticStats::new();
        unused_dependencies::lint_build_results(&runner, &mut stats)?;
        runner.compilation.lint_warning_count += stats.lint_warning_count();
        if 0 < stats.error_count() {
            // Already printed.
            return Err(AlreadyPrintedError::new(anyhow::format_err!("1 job failed")).into());
        }
        finished(&runner);
        Ok(())
    });
    if runner.bcx.build_config.emit_json() {
        let success = built.is_ok();
        let msg = machine_message::BuildFinished { success }.to_json_string();
        writeln!(gctx.shell().out(), "{msg}")?;
    }
    built?;
    runner.finish(false)
}

/// The names of the graph's metadata-only actions.
fn metadata_units(graph: &Value) -> impl Iterator<Item = String> {
    let units = graph["units"].as_array().into_iter().flatten();
    units
        .filter_map(|unit| unit["name"].as_str())
        .filter(|name| name.ends_with(META))
        .map(str::to_owned)
}

/// Builds every unit again without the cache, and fails if one is not what
/// `outputs` holds: see [`verify`].
fn verify_build(
    runner: &BuildRunner<'_, '_>,
    project: &Path,
    graph: &Arc<Value>,
    units: &BTreeMap<String, &Unit>,
    targets: &[&str],
    outputs: &BTreeMap<String, Outputs>,
    sizes: &Arc<Mutex<BTreeMap<String, u64>>>,
) -> CargoResult<()> {
    let gctx = runner.bcx.gctx;
    let named = |name: &str| {
        let unit = units.get(name.strip_suffix(META).unwrap_or(name));
        unit.map_or_else(
            || name.to_owned(),
            |unit| match unit.mode.is_run_custom_build() {
                true => format!("the build script of `{}`", unit.pkg.package_id()),
                false => format!("{} of `{}`", crate_key(unit), unit.pkg.package_id()),
            },
        )
    };
    let user = gctx.get_env(BUCK2_ARGS_ENV).unwrap_or_default();
    let build = || -> CargoResult<BTreeMap<String, Outputs>> {
        let all = |_: &str| true;
        let round = run_buck2(runner, project, graph, units, targets, all, sizes, false);
        // Its directory is moved next.
        kill_daemon(user, project);
        match round? {
            Round::Built(outputs) => Ok(outputs),
            Round::Failed(_) => {
                let failures = report::failures(project)?;
                let (name, failure) = failures.first_key_value().context("no unit failed")?;
                gctx.shell().err().write_all(&failure.stderr)?;
                let name = named(name);
                bail!("{name} builds with the cache and fails without it: its output is above")
            }
            Round::Denied(denied) => {
                let (name, paths) = denied.first_key_value().context("nothing was read")?;
                let paths = paths.iter().take(3);
                let paths = paths.map(|path| seal::checked(path).unwrap_or(path));
                bail!(
                    "{} reads what its result in the cache is not keyed by: `{}`\n\
                     help: change a file of its package and build, and bargo learns of it",
                    named(name),
                    paths.format("`, `")
                )
            }
        }
    };
    kill_daemon(user, project);
    let space = verify::Space::new(project, outputs)?;
    gctx.shell()
        .status("Verifying", "the build: again, without the cache")?;
    let again = build()?;
    let differing = space.from_given(outputs, &again)?;
    let same = targets.len() - differing.len();
    let same = format!("{same} units: built again without the cache, the same");
    if differing.is_empty() {
        space.restore()?;
        return gctx.shell().status("Verified", same);
    }
    // One that is different each time is no fault of the cache's.
    space.next()?;
    let unsteady = space.from_again(&again, &build()?)?;
    space.restore()?;
    let listed = graph["units"].as_array().into_iter().flatten();
    let listed: BTreeMap<&str, &Value> = listed
        .filter_map(|unit| Some((unit["name"].as_str()?, &unit["deps"])))
        .collect();
    let deps = |name: &str| -> Vec<String> {
        let deps = listed.get(name).and_then(|deps| deps.as_array());
        let deps = deps.into_iter().flatten().filter_map(Value::as_str);
        deps.map(str::to_owned).collect()
    };
    let changed = |name: &str| {
        let file = differing[name].replace('\\', "/");
        format!("{}: `{file}`", named(name))
    };
    let causes = verify::causes(&differing, deps);
    let (unsteady, wrong): (Vec<&str>, Vec<&str>) = causes
        .iter()
        .partition(|name| unsteady.contains_key(**name));
    for name in unsteady {
        gctx.shell().warn(format!(
            "different each time it is built, {}",
            changed(name)
        ))?;
    }
    let built_from = differing.len() - causes.len();
    if 0 < built_from {
        gctx.shell().note(format!(
            "{built_from} more differ, as what is built from those does: not compared further"
        ))?;
    }
    if wrong.is_empty() {
        return gctx.shell().status("Verified", same);
    }
    let list: String = wrong
        .iter()
        .map(|n| format!("\n  {}", changed(n)))
        .collect();
    let differ = match wrong.len() {
        1 => "1 unit differs".to_owned(),
        count => format!("{count} units differ"),
    };
    bail!(
        "built again without the cache, {differ} from what this build was given:{list}\n\
         note: something that shapes it is not in its key, which is a bug in bargo unless \
         {SEAL_ENV}=off\n\
         help: `{CACHE_ENV}={CACHE_OFF}` and a new target directory build without the \
         cached result"
    )
}

/// Returns each unit's unused dependencies.
fn build(
    runner: &BuildRunner<'_, '_>,
    fixed: &Receiver<diagnostic_server::Message>,
    mut trees: tree::Trees,
) -> CargoResult<Vec<(Unit, BTreeSet<InternedString>)>> {
    let gctx = runner.bcx.gctx;
    let root = runner.bcx.ws.root();
    let project = project_dir(runner);
    let project = project.as_path();
    let roots = action::Roots {
        project: utf8(project)?.to_owned(),
        workspace: utf8(root)?.to_owned(),
    };
    let units = named_units(runner)?;
    let cache = check_cache(gctx, gctx.get_env(CACHE_ENV).unwrap_or(DEFAULT_CACHE))?;
    #[cfg(unix)]
    let sharing = sharing(gctx, cache.as_ref())?;
    paths::create_dir_all(project)?;
    action::settle_out_dirs(&roots)?;
    // Held until no action that reads a sealed value can run.
    let values = secret_env::Values::hold(action::projects(project))?;
    // Digests of the packages' directories: the workspace is listed once.
    // Listed while cargo resolved, which writes the lockfile.
    let lockfile = runner.bcx.ws.lock_root();
    trees.reread(&lockfile.as_path_unlocked().join(LOCKFILE_NAME))?;
    trees.identity(root)?;
    let mut lock = Learned::load(gctx, project, &git_head(root))?;
    let mut sources = BTreeMap::new();
    for unit in units.values() {
        let id = unit.pkg.package_id();
        if !sources.contains_key(&id) {
            sources.insert(id, source(gctx, &mut trees, &unit.pkg)?);
        }
    }
    lock.seed(sources);

    // Scripts replaced by a `links` override never run: their output is already known.
    let overridden: BTreeSet<&str> = units
        .iter()
        .filter(|(_, unit)| unit.mode.is_run_custom_build() && script_known(runner, unit))
        .map(|(name, _)| name.as_str())
        .collect();
    // Every unit buck2 builds: all of them, in one invocation.
    let all: BTreeSet<&str> = units
        .keys()
        .map(String::as_str)
        .filter(|name| !overridden.contains(name))
        .collect();
    let docs = doc::Plan::new(runner, &units, &all)?;
    // Merge actions are no unit of cargo's: requested, but not reported on.
    let merges: Vec<String> = match docs.mode {
        doc::Mode::Merged(_) => docs.finals().into_values().collect(),
        doc::Mode::Chained => Vec::new(),
    };
    let targets: Vec<&str> = all
        .iter()
        .copied()
        .chain(merges.iter().map(String::as_str))
        .collect();
    // Units whose outputs are copied to cargo's paths: the roots, and every
    // library a doctest links, as rustdoc runs after the build with
    // `--extern` and `-L dependency=` naming those paths.
    let doctest_deps = doctest_libraries(runner);
    let json = runner.bcx.build_config.emit_json();
    let uplift_rlibs = gctx.get_env(UPLIFT_RLIBS_ENV).is_ok_and(|v| v == "on");
    let mut uplifted: BTreeSet<&str> = BTreeSet::new();
    for name in all.iter().copied() {
        let unit = units[name];
        // cargo copies a binary or dylib into the target directory whatever
        // asked for it, such as an integration test that runs the binary.
        let copied = runner.outputs(unit)?.iter().any(|o| o.hardlink.is_some());
        // A library that is an rlib alone is read only by the units that
        // depend on it, which take it from buck2.
        let rlib = unit.target.is_lib()
            && !unit.target.kind().requires_upstream_objects()
            && !unit.mode.is_any_test()
            && !unit.mode.is_check();
        let root = runner.bcx.roots.contains(unit) && (uplift_rlibs || !rlib);
        // JSON readers load proc-macros from the files they are told of,
        // as rust-analyzer does.
        let loaded = json && unit.target.proc_macro();
        let doctest = doctest_deps.contains(&unit);
        // Documentation goes to cargo's paths by `doc::uplift`.
        let doc = unit.mode.is_doc();
        if !unit.mode.is_run_custom_build() && !doc && (root || copied || loaded || doctest) {
            uplifted.insert(name);
        }
    }
    // Output directories of the uplifted units, which with the scripts are
    // all that is fetched in full.
    let mut root_outputs: BTreeMap<&str, PathBuf> = BTreeMap::new();
    // Scripts already run a second time with newly learned variables.
    let mut rerun = BTreeSet::new();
    // How many times each unit looked at paths not listed for it.
    let mut unsettled: BTreeMap<String, usize> = BTreeMap::new();
    let verifying = verify::wanted(gctx)?;
    let recorder = timing::Recorder::start(runner, project)?;
    let unconfined = unconfined::packages(gctx, units.values().map(|u| u.pkg.package_id()))?;
    // Units that were fresh: up to date before this build.
    let reported;
    loop {
        let graph = export(
            runner,
            &units,
            &all,
            &overridden,
            &lock,
            &mut trees,
            &docs,
            &unconfined,
        )?;
        // Shared with the thread finding priorities, not copied for it.
        let graph = Arc::new(graph);
        write_project(runner, project, cache.as_ref(), &graph)?;
        recorder.ready()?;
        let failed = project.join(action::FAILED);
        if failed.exists() {
            paths::remove_dir_all(&failed)?;
        }
        // Only scripts and uplifted units are fetched in full. For the rest
        // the saved stderr is enough, so on a cache hit their libraries stay
        // in the cache unless an action that runs here needs them.
        let full = |name: &str| {
            units.get(name).is_none_or(|u| {
                // Build script execution and doc units need full output.
                // Build script compilation (build_script_build) also needs
                // the full output so the main process can read its dep-info
                // and narrow the action key to the specific files it used.
                u.mode.is_run_custom_build() || u.mode.is_doc() || u.target.is_custom_build()
            }) || uplifted.contains(name)
                || verifying
        };
        // The units that failed, by name.
        let mut failures = BTreeMap::new();
        let sizes = &recorder.sizes;
        // What dependents compile against is a result of its own in the cache.
        let metadata: Vec<String> = match verifying {
            true => metadata_units(&graph).collect(),
            false => Vec::new(),
        };
        let metadata = metadata.iter().map(String::as_str);
        let targets: Vec<&str> = targets.iter().copied().chain(metadata).collect();
        let round = run_buck2(runner, project, &graph, &units, &targets, full, sizes, true)?;
        let outputs = match round {
            Round::Built(outputs) => outputs,
            Round::Failed(outputs) => {
                failures = report::failures(project)?;
                for (name, failure) in &mut failures {
                    if let Some(unit) = units.get(name.as_str()) {
                        unconfined::explain(gctx, unit.pkg.package_id(), failure);
                    }
                }
                outputs
            }
            Round::Denied(denied) => {
                for (name, paths) in &denied {
                    let rounds = unsettled.entry(name.clone()).or_insert(0);
                    *rounds += 1;
                    if *rounds == MAX_ROUNDS {
                        return Err(never_settles(units[name], paths));
                    }
                }
                learn_reads(gctx, &units, &mut lock, denied)?;
                // Again, with the new paths in the scripts' cache keys.
                continue;
            }
        };
        let ran = report::what_ran(project, &gctx.get_env(BUCK2_ARGS_ENV).unwrap_or_default())?;
        let out_of = |name: &str| {
            let output = outputs.get(name);
            output.with_context(|| format!("buck2 reported no output for unit `{name}`"))
        };

        // Set, and not given to the script this round, as every one
        // `given_unnamed` is, and every one each action is given.
        let given = |var: &str| secret_env::given_unnamed(var) || FORWARDED_ENV.contains(&var);
        let withheld = |var: &str| gctx.get_env(var).is_ok() && !given(var);
        // What every script printed, as cargo parses it.
        let mut scripts = Vec::new();
        let mut again = false;
        for name in all
            .iter()
            .copied()
            .filter(|name| units[*name].mode.is_run_custom_build())
        {
            let unit = units[name];
            if !failures.is_empty() && outputs.get(name).is_none_or(|o| o.out.is_none()) {
                // Failed, or never ran because something it needs failed.
                // One that failed may have named a variable it reads first,
                // and failed for want of it: cargo would have given it.
                // Output it could not finish may not parse: its own failure
                // is the one to report, not that.
                let out_dir = runner.files().out_dir(unit);
                let parsed = failures.get(name).and_then(|failure| {
                    let stdout = action::load_stdout(&failure.stdout, &out_dir, &roots).ok()?;
                    parse_script_output(runner, unit, &stdout, &out_dir).ok()
                });
                if let Some(parsed) = parsed {
                    let learned =
                        lock.learn_env(unit.pkg.package_id(), &parsed.rerun_if_env_changed);
                    if learned.iter().any(|var| withheld(var)) && rerun.insert(name) {
                        again = true;
                    }
                }
                continue;
            }
            let out = out_of(name)?.out.as_ref();
            let out = out.with_context(|| format!("buck2 reported no output for unit `{name}`"))?;
            // Paths in `OUT_DIR` go to cargo's copy of it, any other path to
            // this checkout.
            let out_dir = runner.files().out_dir(unit);
            let stdout = paths::read_bytes(&project.join(out).join(action::SCRIPT_STDOUT))?;
            let stdout = action::load_stdout(&stdout, &out_dir, &roots)?;
            let parsed = parse_script_output(runner, unit, &stdout, &out_dir)?;
            // A variable the script reads but was not given changes its result:
            // run it again now that the variable is part of its command.
            let learned = lock.learn_env(unit.pkg.package_id(), &parsed.rerun_if_env_changed);
            if learned.iter().any(|var| withheld(var)) && rerun.insert(name) {
                again = true;
            }
            // Store rerun-if-changed files for digest-based execution key (unsealed
            // only: sealed execution is keyed by observed reads, not declared ones).
            // Skip when we submitted the stored key: the action was a cache hit.
            if !parsed.rerun_if_changed.is_empty() {
                let pkg_id = unit.pkg.package_id();
                let pkg_root = unit.pkg.root();
                let ws_root = runner.bcx.ws.root();
                let run_srcs: Vec<String> =
                    lock.exec_srcs(pkg_id).map(|s| s.to_owned()).collect();
                let used_stored_exec_key = if !run_srcs.is_empty() {
                    let d = srcs_digest(&run_srcs, ws_root, &mut trees);
                    lock.exec_key(pkg_id, &d).is_some()
                } else {
                    false
                };
                if !used_stored_exec_key {
                    let exec_srcs: BTreeSet<String> = parsed
                        .rerun_if_changed
                        .iter()
                        .filter_map(|p| {
                            let abs =
                                if p.is_relative() { pkg_root.join(p) } else { p.clone() };
                            let abs = paths::normalize_path(&abs);
                            abs.strip_prefix(ws_root)
                                .ok()
                                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                        })
                        .collect();
                    // Only use the digest approach when ALL declared files are inside
                    // the workspace; outside-workspace ones use whole-package key.
                    if exec_srcs.len() == parsed.rerun_if_changed.len() {
                        let exec_srcs_vec: Vec<String> = exec_srcs.iter().cloned().collect();
                        let digest = srcs_digest(&exec_srcs_vec, ws_root, &mut trees);
                        let identity = trees.identity(pkg_root)?;
                        // No again=true: stored identity is used on the NEXT build,
                        // not the current one; triggering another round is wasted work.
                        lock.learn_bsr(pkg_id, exec_srcs, digest, identity);
                    }
                }
            }
            scripts.push((name, unit, project.join(out), parsed));
        }
        // A crate that read a variable without being given it: see `EPOCH` 15.
        for name in all.iter().copied() {
            let unit = units[name];
            if unit.mode.is_run_custom_build() || unit.mode.is_doc() {
                continue;
            }
            let read = match (failures.get(name), outputs.get(name)) {
                (Some(failure), _) => report::env_read(&failure.stderr),
                (
                    None,
                    Some(Outputs {
                        stderr: Some(saved),
                        ..
                    }),
                ) => report::env_read(&paths::read_bytes(&project.join(saved))?),
                _ => continue,
            };
            let learned = lock.learn_compile_env(unit.pkg.package_id(), read);
            again |= learned
                .iter()
                .any(|var| gctx.get_env(var).is_ok() && !FORWARDED_ENV.contains(&var.as_str()));
        }
        // For build_script_build units: after each actual compile (not a cache
        // hit), read dep-info, compute the digest of the files it names, and
        // store that digest alongside the whole-package identity used.  On the
        // next build, if the digest matches the stored one the old identity is
        // reused as the action key → guaranteed cache hit, no recompile.
        let ws_root = runner.bcx.ws.root();
        for name in all.iter().copied() {
            let unit = units[name];
            if unit.mode.is_run_custom_build() || !unit.target.is_custom_build() {
                continue;
            }
            let pkg_id = unit.pkg.package_id();
            let pkg_root = unit.pkg.root();
            // Skip when we submitted the stored key: the action was a cache hit
            // and the stored data is still correct.  Disk-cache hits appear in
            // `ran` (CacheQuery ExecutorStage), so we cannot use ran.contains_key
            // to distinguish cache hits from real compiles.
            let compile_srcs: Vec<String> =
                lock.build_script_srcs(pkg_id).map(|s| s.to_owned()).collect();
            let used_stored_key = if !compile_srcs.is_empty() {
                let d = srcs_digest(&compile_srcs, ws_root, &mut trees);
                lock.build_script_compile_key(pkg_id, &d).is_some()
            } else {
                false
            };
            if used_stored_key {
                continue;
            }
            let Some(Outputs {
                out: Some(out_rel), ..
            }) = outputs.get(name)
            else {
                continue;
            };
            let out_dir = project.join(out_rel);
            let srcs = build_script_srcs(&out_dir, ws_root, pkg_root)?;
            let srcs_vec: Vec<String> = srcs.iter().cloned().collect();
            let digest = srcs_digest(&srcs_vec, ws_root, &mut trees);
            let identity = trees.identity(pkg_root)?;
            // No again=true: stored identity is used on the NEXT build,
            // not the current one; triggering another round is wasted work.
            lock.learn_bss(pkg_id, srcs, digest, identity);
        }
        // A failed script given a variable it lacked is run again; a failure
        // that is not about the environment fails again, as it would have.
        if again {
            continue;
        }
        if verifying && failures.is_empty() {
            verify_build(runner, project, &graph, &units, &targets, &outputs, sizes)?;
        }
        // Before anything is copied out of buck-out, so that the copies share too.
        // Nothing ran or was fetched, as when the daemon held the last
        // build: buck-out holds nothing new, and is not walked again.
        #[cfg(unix)]
        if let Some((dir, mode)) = sharing
            .as_ref()
            .filter(|_| !ran.is_empty() && failures.is_empty())
        {
            let art = project.join("buck-out/v2/art");
            // Units marked `unshared` by incremental::settle have local
            // rustc incremental state baked into their outputs; those outputs
            // are not uploaded to the REAPI cache and sharing them gains
            // nothing.  Non-incremental path-package units are cacheable and
            // must NOT be skipped: five checkouts of one workspace sharing
            // their outputs is a goal of bargo.
            let unshared_names: BTreeSet<&str> = graph["units"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|u| u["unshared"] == true)
                .filter_map(|u| u["name"].as_str())
                .collect();
            let skip: BTreeSet<PathBuf> = all
                .iter()
                .copied()
                .filter(|name| unshared_names.contains(*name))
                .filter_map(|name| outputs.get(name)?.out.as_deref())
                .map(|out| project.join(out))
                .collect();
            let shared = share::share(project, &art, dir, *mode, &skip)?;
            tracing::debug!("{shared} bytes of outputs now share the cache's");
        }

        for name in all.iter().copied().filter(|_| failures.is_empty()) {
            if uplifted.contains(name) {
                let out = out_of(name)?.out.as_ref();
                let out = out.with_context(|| format!("buck2 reported no output for `{name}`"))?;
                root_outputs.insert(name, project.join(out));
            }
        }
        for (_, unit, out, parsed) in scripts {
            if json {
                let out_dir = runner.files().out_dir(unit);
                let package_id = unit.pkg.package_id();
                let msg = upstream::build_output_message(&parsed, &out_dir, package_id);
                writeln!(gctx.shell().out(), "{msg}")?;
            }
            record_script_output(runner, unit, parsed);
            link_out_dir(runner, unit, &out.join(action::SCRIPT_OUT_DIR))?;
        }
        if let Some((name, failure)) = failures.iter().find(|(n, _)| !units.contains_key(*n)) {
            // A merge action, which no unit of cargo's stands for.
            gctx.shell().err().write_all(&failure.stderr)?;
            bail!("could not merge the documentation (`{name}`)");
        }
        if failures.is_empty() && !docs.order.is_empty() {
            let out_of = |name: &str| -> CargoResult<String> {
                let out = out_of(name)?.out.clone();
                out.with_context(|| format!("buck2 reported no output for `{name}`"))
            };
            // Two concurrent `bargo doc` builds (e.g. debug and release) have
            // separate profile locks, so both can reach this point at once.
            // Serialise the publish step with a dotted-name lock (can never be
            // a profile name) so they don't corrupt each other's `target/doc`.
            let _doc_lock = runner
                .bcx
                .ws
                .target_dir()
                .join(PROJECTS)
                .open_rw_exclusive_create(".doc.lock", gctx, "doc directory")?;
            doc::uplift(runner, &units, &docs, project, &out_of)?;
        }
        recorder.record(runner, &units, &failures)?;
        let built = report::Built {
            units: &units,
            all: &all,
            outputs: &outputs,
            ran: &ran,
            failed: &failures,
        };
        reported = match report::report(runner, project, &built) {
            Ok(reported) => reported,
            Err(err) => {
                // Not relearned next build, as every round would be again.
                if let Err(kept) = lock.keep(&buck2_version()) {
                    gctx.shell()
                        .warn(format!("what was learned is lost: {kept:#}"))?;
                }
                return Err(err);
            }
        };
        break;
    }
    values.clear()?;

    lock.save(gctx, &buck2_version())?;
    for (name, out) in &root_outputs {
        uplift(runner, units[*name], out)?;
    }
    if json {
        for (name, unit) in units.iter().filter(|(_, u)| !u.mode.is_run_custom_build()) {
            // As the job queue does: the files that are there, at the paths
            // they were copied to.
            let outputs = runner.outputs(unit)?;
            let there = outputs.iter().filter(|o| o.path.exists());
            let files = there.map(|o| o.hardlink.as_ref().unwrap_or(&o.path).clone());
            let fresh = reported.fresh.contains(name);
            let msg = ArtifactInfo::new(runner, unit)?.message(files.collect(), fresh);
            writeln!(gctx.shell().out(), "{msg}")?;
        }
    }
    recorder.finish(runner, &units)?;
    print_fixes(runner, fixed)?;
    Ok(reported.unused)
}

/// Prints what `cargo fix`'s proxies reported, as the job queue does.
fn print_fixes(
    runner: &BuildRunner<'_, '_>,
    fixed: &Receiver<diagnostic_server::Message>,
) -> CargoResult<()> {
    let wrapper = &runner.bcx.rustc().workspace_wrapper;
    let mut printer = DiagnosticPrinter::new(runner.bcx.gctx, wrapper);
    for msg in fixed.try_iter() {
        printer.print(&msg)?;
    }
    Ok(())
}

/// What cargo and rustup look for in each directory above where they run.
const UPWARD: &[&str] = &[
    ".cargo",
    ".cargo/config",
    ".cargo/config.toml",
    "Cargo.toml",
    "rust-toolchain",
    "rust-toolchain.toml",
];

/// Whether `path` is one of the [`UPWARD`] lookups, as `../`s from the
/// workspace: learned by an older bargo, now given by [`upward_reads`].
fn is_upward(path: &str) -> bool {
    let rest = path.trim_start_matches("../");
    rest.len() != path.len() && UPWARD.contains(&rest)
}

/// Every [`UPWARD`] lookup above `ws` and what is there, for a sealed
/// script's key: any script that runs cargo makes them. Not learned, as how
/// deep a checkout sits is its own. A `.cargo` directory counts only as
/// there or not, as cargo only checks for it: its listing changes as tools
/// write to `~/.cargo`, and the files read in it are keyed themselves.
fn upward_reads(ws: &Path) -> CargoResult<Vec<String>> {
    let mut reads = Vec::new();
    for (up, dir) in ws.ancestors().skip(1).enumerate() {
        let ups = "../".repeat(up + 1);
        for name in UPWARD {
            let path = dir.join(name);
            let at = match *name {
                ".cargo" if path.is_dir() => "dir".to_owned(),
                ".cargo" => "absent".to_owned(),
                _ => identity(&path)?,
            };
            reads.push(format!("{}/{ups}{name}={at}", action::ROOT));
        }
    }
    Ok(reads)
}

/// `path` as `../`s from `ws` when it is one of the [`UPWARD`] lookups in a
/// directory above it: what is there depends on where the checkout is, not
/// on the machine, and absolute it would be in the key of a project elsewhere
/// with packages of the same names.
fn upward(ws: &Path, path: &str) -> Option<String> {
    let path = Path::new(path);
    ws.ancestors().skip(1).enumerate().find_map(|(up, dir)| {
        let rest = path.strip_prefix(dir).ok()?.to_str()?;
        UPWARD
            .contains(&rest)
            .then(|| format!("{}{rest}", "../".repeat(up + 1)))
    })
}

/// How many times one unit may look at paths not listed for it before it is
/// taken never to settle. Each time it ran with all it had looked at before.
const MAX_ROUNDS: usize = 8;

/// The error for a `unit` that looks at new `paths` each time it runs.
fn never_settles(unit: &Unit, paths: &BTreeSet<String>) -> anyhow::Error {
    let name = unit.pkg.name();
    let reader = match unit.mode.is_run_custom_build() {
        true => format!("the build script of `{name}`"),
        false => format!("`{name}`"),
    };
    let some = paths.iter().take(3);
    let some = some.map(|path| format!("\n  `{}`", seal::checked(path).unwrap_or(path)));
    anyhow::format_err!(
        "{reader} reads paths it did not read before each time it runs; \
         stopped after {MAX_ROUNDS} times. The last time, {} such as:{}\n\
         note: bargo runs it again to key its result on them, so it would never end\n\
         help: names made at random or from the time do this; \
         set {SEAL_ENV}=off to build without watching what is read",
        paths.len(),
        some.collect::<String>(),
    )
}

/// Names a crate among its package's, whatever it is built for: a library's
/// unit tests are another crate than the library.
fn crate_key(unit: &Unit) -> String {
    let test = if unit.mode.is_any_test() { " test" } else { "" };
    format!("{}{test}", unit.target.description_named())
}

/// Records the paths build scripts looked at that were not listed for them,
/// and the crates that name their checkout.
fn learn_reads(
    gctx: &GlobalContext,
    units: &BTreeMap<String, &Unit>,
    lock: &mut Learned,
    denied: BTreeMap<String, BTreeSet<String>>,
) -> CargoResult<()> {
    let again = denied.iter().map(|(name, paths)| {
        let paths = paths.iter().join("`, `");
        format!("\n  {name}: `{paths}`")
    });
    let again = again.collect::<String>();
    // Each path at `-v` only: they are all in the learned file, and a script
    // that searches PATH reads one per entry.
    let mut learned = 0;
    let mut readers = BTreeSet::new();
    let mut named = 0;
    for (name, mut paths) in denied {
        let unit = units
            .get(&name)
            .with_context(|| format!("paths reported for unknown unit `{name}`"))?;
        let id = unit.pkg.package_id();
        let script = unit.mode.is_run_custom_build();
        let key = crate_key(unit);
        let how = paths
            .iter()
            .find_map(|p| p.strip_prefix(checkout::CHECKOUT))
            .map(|how| how.replace(action::ROOT, "."));
        paths.retain(|p| !p.starts_with(checkout::CHECKOUT));
        if let Some(how) = how
            && lock.learn_checkout(id, key.clone())
        {
            let names = format!("`{}` ({key}) names this checkout: {how}", id.name());
            gctx.shell()
                .verbose(|shell| shell.status("Learned", &names))?;
            named += 1;
        }
        let new = match script {
            true => lock.learn_reads(id, paths),
            false => lock.learn_compile_reads(id, paths),
        };
        for path in new {
            let reads = match script {
                true => format!("build script of `{}` reads `{path}`", id.name()),
                false => format!("`{}` reads `{path}`", id.name()),
            };
            gctx.shell()
                .verbose(|shell| shell.status("Learned", &reads))?;
            learned += 1;
            readers.insert(id.name());
        }
    }
    let paths = match learned {
        1 => "1 path".to_owned(),
        n => format!("{n} paths"),
    };
    match readers.len() {
        0 => {}
        1 => {
            let name = readers.first().unwrap();
            gctx.shell()
                .status("Learned", format!("{paths} read by `{name}`"))?;
        }
        n => gctx
            .shell()
            .status("Learned", format!("{paths} read by {n} packages"))?,
    }
    match named {
        0 => {}
        1 => gctx
            .shell()
            .status("Learned", "1 crate names this checkout")?,
        n => gctx
            .shell()
            .status("Learned", format!("{n} crates name this checkout"))?,
    }
    if learned + named == 0 {
        bail!(
            "build scripts still report paths already learned for them:{again}\n\
             help: set {SEAL_ENV}=off to build without watching them"
        );
    }
    Ok(())
}

/// Each unit's crate root and package directory, for [`priority::costs`].
#[cfg(unix)]
fn roots(units: &BTreeMap<String, &Unit>) -> Vec<priority::Root> {
    let root = |(name, unit): (&String, &&Unit)| {
        let path = unit.target.src_path().path()?;
        let key = durations::key(unit);
        Some((
            name.clone(),
            path.to_owned(),
            unit.pkg.root().to_owned(),
            key,
        ))
    };
    units.iter().filter_map(root).collect()
}

/// Runs `buck2 build` for `targets` and returns each one's output directory,
/// relative to buck2's project, `root`.
#[cfg_attr(not(unix), allow(unused_variables))]
fn run_buck2(
    runner: &BuildRunner<'_, '_>,
    root: &Path,
    graph: &Arc<Value>,
    units: &BTreeMap<String, &Unit>,
    targets: &[&str],
    full: impl Fn(&str) -> bool,
    sizes: &Arc<Mutex<BTreeMap<String, u64>>>,
    // Without it, every action runs: see `verify`.
    cached: bool,
) -> CargoResult<Round> {
    let gctx = runner.bcx.gctx;
    let report = root.join(".bargo/report.json");
    // One per line in an argfile: thousands of targets overflow Windows'
    // 32 KiB command line (os error 206).
    let generation = graph["generation"].as_str().unwrap_or_default();
    let mut wanted = vec![format!("root//:{GENERATION}{generation}")];
    wanted.extend(targets.iter().map(|name| format!("root//:{name}[stderr]")));
    wanted.extend(
        targets
            .iter()
            .filter(|name| full(name))
            .map(|name| format!("root//:{name}")),
    );
    let argfile = root.join(".bargo/targets.args");
    paths::write(&argfile, (wanted.join("\n") + "\n").as_bytes())?;
    let buck2_args = gctx.get_env(BUCK2_ARGS_ENV).unwrap_or_default();
    let jobs = runner.bcx.jobs();
    let shared = machine_jobs(gctx.get_env(MACHINE_JOBS_ENV).ok())?;
    let builds = gctx.cargo_home().join(MACHINE_DIR);
    let shared = shared.map(|budget| (builds.as_path_unlocked(), budget));
    let jobserver = Jobserver::new(root, jobs, shared)?;
    #[cfg(unix)]
    let _broker = match &jobserver {
        Some(jobserver) => {
            // Found on a thread of their own while buck2 starts: some 0.4 s
            // of reading directories for midnight-node's 1427 crates when no
            // size is recorded; the broker serves who comes first meanwhile.
            let (graph, roots, sizes) = (Arc::clone(graph), roots(units), Arc::clone(sizes));
            let record = gctx.cargo_home().as_path_unlocked().join(durations::FILE);
            let priorities = move || {
                let (times, recorded) = durations::read(&record, durations::now());
                let (costs, sized) = priority::costs(&roots, &times, &recorded);
                sizes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend(sized);
                priority::priorities(&graph, &costs)
            };
            let owed = jobserver.owed();
            Some(priority::Broker::start(
                root,
                &jobserver.path,
                owed,
                priorities,
            )?)
        }
        None => None,
    };
    // With a jobserver buck2 starts many more actions than there are jobs,
    // as a rule all it has ready, and those waiting for a token run in
    // bargo's order, not buck2's (see `priority`). A waiting action is a
    // sleeping process of about 3.5 MB, hence the cap. On midnight-node with
    // 16 jobs: 435 s with 16 slots, 422 s with 256, 405 s with 1024.
    let threads = if jobserver.is_some() {
        jobs.saturating_mul(64).clamp(jobs, 1024)
    } else {
        jobs
    };
    let mut buck2 = Command::new("buck2");
    buck2
        .args(buck2_args.split_whitespace())
        // All the scripts that are denied something report it in one go.
        .args(["build", "--console", "simple", "--keep-going"])
        .arg("--build-report")
        .arg(&report)
        .arg("--event-log")
        .arg(report::EVENT_LOG)
        .arg(format!("--num-threads={threads}"))
        .args((!cached).then_some("--config=bargo.cache=false"))
        .arg("@.bargo/targets.args")
        .current_dir(root);
    // A running daemon learns of the graph bargo just wrote from the file
    // system's change notifications, which can arrive after the build
    // starts. It then has the previous graph, without this generation.
    // buck2 names one missing target, not necessarily the generation's.
    let stale = "Unknown target `";
    // The Linux file watcher fails the next build when a symbolic link loop
    // turns up under the project, ignored parts included (cargo's testsuite
    // makes one in `target/`), and is fine again after.
    let looped = [
        "symbolic link loop about",
        "Too many levels of symbolic links",
    ];
    #[cfg(unix)]
    let _handoffs = handoff::Build::start(root)?;
    let mut tries = 0;
    let mut retried_expired = false;
    let output = loop {
        // buck2 appends to an event log; `what-ran` reads only one build's.
        let events = root.join(report::EVENT_LOG);
        if events.exists() {
            paths::remove_file(&events)?;
        }
        let output = buck2
            .output()
            .context("failed to run `buck2`; is it installed and on PATH?")?;
        tries += 1;
        let text = String::from_utf8_lossy(&output.stderr);
        let watcher = tries == 1 && looped.iter().any(|l| text.contains(l));
        // A new daemon asks the cache again, which no longer lists the
        // result; the action runs.
        let expired = !retried_expired && outlived_the_cache(&text);
        if tries == 50 || !(text.contains(stale) || watcher || expired) {
            break output;
        }
        if expired {
            retried_expired = true;
            kill_daemon(&buck2_args, root);
            continue;
        }
        if tries == 20 {
            // Still the old graph after 2 s: the daemon's watcher has lost
            // events (seen in CI after a test run's churn under `target/`).
            // A new daemon reads the files afresh.
            kill_daemon(&buck2_args, root);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let show = gctx.get_env(SHOW_BUCK2_ENV).is_ok_and(|v| v == "1");
    if show {
        gctx.shell().err().write_all(stderr.as_bytes())?;
    } else {
        warn_cache_uploads(gctx, &stderr)?;
    }
    if !output.status.success() {
        let mut denied: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for line in stderr.lines() {
            let fields = line.split_once(seal::UNLISTED).map(|(_, rest)| rest);
            let fields = fields.and_then(|rest| rest.strip_prefix('\t'));
            if let Some((unit, path)) = fields.and_then(|rest| rest.split_once('\t')) {
                let (mark, path) = match seal::checked(path) {
                    Some(path) => (seal::CHECKED.to_string(), path),
                    None => (String::new(), path),
                };
                // In the workspace: recorded relative to its root.
                let inside = path.strip_prefix(action::ROOT);
                // Recorded with `/` on every system.
                let inside = inside.map(|p| match cfg!(windows) {
                    true => p.trim_start_matches(['/', '\\']).replace('\\', "/"),
                    false => p.trim_start_matches('/').to_owned(),
                });
                let ws = runner.bcx.ws.root();
                let path = inside
                    .or_else(|| upward(ws, path))
                    .unwrap_or(path.to_owned());
                denied
                    .entry(unit.to_owned())
                    .or_default()
                    .insert(format!("{mark}{path}"));
            }
        }
        if !denied.is_empty() {
            return Ok(Round::Denied(denied));
        }
        if root.join(action::FAILED).is_dir() {
            // Units failed: reported as cargo reports them.
            return Ok(Round::Failed(read_report(&report).unwrap_or_default()));
        }
        if !show {
            gctx.shell().err().write_all(stderr.as_bytes())?;
        }
        bail!(
            "buck2 failed, and no unit did: its output is above\n\
             note: bargo ran `buck2 {} build ...` in `{}`\n\
             help: `buck2 log what-failed {}` there shows the failed step",
            buck2_args.trim(),
            root.display(),
            report::EVENT_LOG,
        );
    }
    Ok(Round::Built(read_report(&report)?))
}

/// Whether buck2 failed for a result its daemon knew of, but the cache has
/// since evicted: a cache capped in size drops what is least used, and the
/// daemon, which takes a result to live hours, cannot fetch it back.
fn outlived_the_cache(stderr: &str) -> bool {
    stderr.contains("expired in the RE CAS")
}

/// Stops the project's buck2 daemon; the next build starts a new one.
fn kill_daemon(buck2_args: &str, root: &Path) {
    let _ = Command::new("buck2")
        .args(buck2_args.split_whitespace())
        .arg("kill")
        .current_dir(root)
        .output();
}

/// Warns, once, when buck2 could not store results in the cache: the build
/// still succeeds, so without this a broken cache only shows as slow builds.
fn warn_cache_uploads(gctx: &GlobalContext, stderr: &str) -> CargoResult<()> {
    let Some((failed, reason)) = failed_uploads(stderr) else {
        return Ok(());
    };
    let address = gctx.get_env(CACHE_ENV).unwrap_or(DEFAULT_CACHE);
    gctx.shell().warn(format!(
        "{failed} result(s) could not be stored in the cache at {address}: {reason}\n\
         note: the build is fine, but other checkouts will not reuse these results\n\
         help: check the cache server's log; set {SHOW_BUCK2_ENV}=1 to see buck2's output"
    ))
}

/// How many cache uploads buck2 reports failing, and why the first did.
fn failed_uploads(stderr: &str) -> Option<(usize, &str)> {
    let mut failures = stderr.lines().filter(|l| l.contains("Cache upload for"));
    let first = failures.next()?;
    let reason = first.split_once(" failed: ").map_or(first, |(_, why)| why);
    Some((1 + failures.count(), reason))
}

/// The build's jobserver, for as long as buck2 runs: see [`action::JOBSERVER`].
struct Jobserver {
    path: PathBuf,
    /// Holds the pipe open: a pipe no process has open loses its contents.
    _pipe: std::fs::File,
    /// Keeps this build to its share of the machine, if it has one.
    #[cfg(unix)]
    machine: Option<machine::Machine>,
}

impl Jobserver {
    /// A jobserver with `jobs` tokens, or none where named pipes are not to
    /// hand. With fewer while other builds in `shared`'s directory run, to
    /// keep to the jobs it says they all have.
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn new(
        project: &Path,
        jobs: u32,
        shared: Option<(&Path, u32)>,
    ) -> CargoResult<Option<Jobserver>> {
        if !cfg!(unix) {
            return Ok(None);
        }
        let path = project.join(action::JOBSERVER);
        // Left by a build that was killed, with however many tokens it had.
        let _ = std::fs::remove_file(&path);
        let made = Command::new("mkfifo").arg(&path).status();
        if !made.is_ok_and(|s| s.success()) {
            return Ok(None);
        }
        let mut pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open the jobserver `{}`", path.display()))?;
        let jobs = jobs.max(1);
        #[cfg(unix)]
        let machine = shared.and_then(|(dir, budget)| {
            machine::Machine::join(dir, budget, jobs, &path)
                // As in a build that an action runs, which may not write there.
                .inspect_err(|e| tracing::debug!("not sharing the machine's jobs: {e:#}"))
                .ok()
        });
        #[cfg(unix)]
        let filled = machine.is_some();
        #[cfg(not(unix))]
        let filled = false;
        if !filled {
            let tokens = vec![b'|'; usize::try_from(jobs).unwrap_or(1)];
            std::io::Write::write_all(&mut pipe, &tokens)?;
        }
        Ok(Some(Jobserver {
            path,
            _pipe: pipe,
            #[cfg(unix)]
            machine,
        }))
    }

    /// The tokens the broker is to keep rather than give out.
    #[cfg(unix)]
    fn owed(&self) -> Arc<machine::Owed> {
        self.machine
            .as_ref()
            .map_or_else(Arc::default, machine::Machine::owed)
    }
}

impl Drop for Jobserver {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// What [`MACHINE_JOBS_ENV`], set to `value`, gives all builds, if it limits them.
fn machine_jobs(value: Option<&str>) -> CargoResult<Option<u32>> {
    match value {
        Some("off") => Ok(None),
        Some(value) => match value.parse() {
            Ok(jobs) if jobs > 0 => Ok(Some(jobs)),
            _ => bail!(
                "`{MACHINE_JOBS_ENV}` is `{value}`, which is neither a number of jobs nor `off`\n\
                 help: leave it out for half as many again as there are cores"
            ),
        },
        None => Ok(std::thread::available_parallelism().ok().map(|cores| {
            let cores = u32::try_from(cores.get()).unwrap_or(u32::MAX);
            cores.saturating_add(cores / 2)
        })),
    }
}

/// How a round of building ended, if it did not fail outright.
enum Round {
    /// Some units failed; the outputs of those that built.
    Failed(BTreeMap<String, Outputs>),
    /// Each unit's outputs.
    Built(BTreeMap<String, Outputs>),
    /// Build scripts, by unit name, and the paths they looked at that are
    /// not listed for them.
    Denied(BTreeMap<String, BTreeSet<String>>),
}

/// What is at `path`, for a build script's cache key.
fn identity(path: &Path) -> CargoResult<String> {
    let Ok(metadata) = std::fs::metadata(path) else {
        return Ok("absent".to_owned());
    };
    let mut hash = Sha256::new();
    if metadata.is_dir() {
        // Reading a directory gives its entries' names, not their contents.
        let entries = std::fs::read_dir(path)
            .with_context(|| format!("failed to read `{}`", path.display()))?;
        let names: BTreeSet<_> = entries.filter_map(|e| Some(e.ok()?.file_name())).collect();
        for name in names {
            hash.update(name.as_encoded_bytes()).update(b"\0");
        }
        return Ok(format!("dir-{}", hash.finish_hex()));
    }
    hash.update_path(path)?;
    Ok(hash.finish_hex())
}

/// What kind of thing is at `path`, for a build script that only checked
/// it: whether it is there, a directory or a file, and if a file whether it
/// may be run. Never what it holds: `stat` does not read that.
fn kind(path: &Path) -> String {
    let Ok(metadata) = std::fs::metadata(path) else {
        return "absent".to_owned();
    };
    #[cfg(unix)]
    let runnable = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let runnable = false;
    match (metadata.is_dir(), runnable) {
        (true, _) => "kind-dir",
        (false, true) => "kind-runnable",
        (false, false) => "kind-file",
    }
    .to_owned()
}

/// The commit checked out in the repository at `root`, which is what a
/// script that read the repository learned. A clone of the same commit reads
/// other files, packed otherwise. Uncommitted changes are not seen, as in
/// the version stamps such scripts make.
fn git_head(root: &Path) -> String {
    static HEAD: OnceLock<String> = OnceLock::new();
    HEAD.get_or_init(|| {
        let output = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(root)
            .output();
        match output {
            Ok(out) if out.status.success() => {
                format!("commit-{}", String::from_utf8_lossy(&out.stdout).trim())
            }
            _ => "absent".to_owned(),
        }
    })
    .clone()
}

/// Whether cargo downloaded `pkg` to where it keeps such packages, so that
/// its version or commit names what is in it. Any other is whatever is in its
/// directory: the workspace's, and a vendored one, which its id still says is
/// from crates.io.
fn downloaded(gctx: &GlobalContext, pkg: &Package) -> bool {
    let kept = [gctx.registry_source_path(), gctx.git_checkouts_path()];
    !pkg.package_id().source_id().is_path()
        && kept
            .iter()
            .any(|kept| pkg.root().starts_with(kept.as_path_unlocked()))
}

/// The source files inside `pkg_root` that the build_script_build action in
/// `out_dir` compiled, from rustc's dep-info.  Paths are relative to
/// `ws_root`. Empty if no dep-info is found or none of the deps are inside
/// `pkg_root`.
///
/// After `action::unroot_dep_info` the dep-info uses the `action::ROOT`
/// placeholder instead of the actual workspace root; this function restores
/// it before comparing paths.
fn build_script_srcs(
    out_dir: &Path,
    ws_root: &Path,
    pkg_root: &Path,
) -> CargoResult<std::collections::BTreeSet<String>> {
    let ws_str = ws_root.to_string_lossy();
    let mut found = std::collections::BTreeSet::new();
    let entries = match std::fs::read_dir(out_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "d") || !path.is_file() {
            continue;
        }
        let text = paths::read(&path)?;
        // Replace the placeholder with the actual workspace root.
        let text = text.replace(action::ROOT, &*ws_str);
        // Format: `target: dep1 dep2 ...`, spaces in paths escaped as `\ `.
        let Some((_, deps)) = text.lines().next().and_then(|l| l.split_once(": ")) else {
            continue;
        };
        let deps = deps.replace("\\ ", "\0");
        for dep in deps.split(' ').filter(|d| !d.is_empty()) {
            let dep_str = dep.replace('\0', " ");
            let dep_path = Path::new(&dep_str);
            let dep = if dep_path.is_relative() {
                paths::normalize_path(&pkg_root.join(dep_path))
            } else {
                paths::normalize_path(dep_path)
            };
            if !dep.starts_with(pkg_root) {
                continue;
            }
            let rel = dep
                .strip_prefix(ws_root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| dep.to_string_lossy().replace('\\', "/"));
            found.insert(rel);
        }
    }
    Ok(found)
}

/// Computes a digest of the given workspace-relative source files' current
/// identities.  Returns an empty string if any file is missing or unreadable,
/// which causes the caller to fall back to the whole-package key.
fn srcs_digest(srcs: &[String], ws_root: &Path, trees: &mut tree::Trees) -> String {
    let mut hash = Sha256::new();
    for src in srcs {
        match trees.file_identity(&ws_root.join(src)) {
            Ok(id) => {
                hash.update(src.as_bytes())
                    .update(b"=")
                    .update(id.as_bytes())
                    .update(b"\n");
            }
            Err(_) => return String::new(),
        }
    }
    hash.finish_hex()
}

/// What `pkg` is learned of: see [`downloaded`].
fn source(gctx: &GlobalContext, trees: &mut tree::Trees, pkg: &Package) -> CargoResult<String> {
    match downloaded(gctx, pkg) {
        true => Ok(pkg.package_id().source_id().as_encoded_url().to_string()),
        false => trees.identity(pkg.root()),
    }
}

fn buck2_version() -> String {
    let output = Command::new("buck2").arg("--version").output();
    let version = output.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
    version.unwrap_or_default()
}

/// Parses what `unit`'s build script printed, as it was saved to `stdout`.
///
/// `generated_out_dir` is the `OUT_DIR` the script saw; paths under it are
/// reported relative to the unit's own `OUT_DIR` instead.
fn parse_script_output(
    runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    stdout: &[u8],
    generated_out_dir: &Path,
) -> CargoResult<BuildOutput> {
    BuildOutput::parse(
        stdout,
        unit.pkg.library().map(|t| t.crate_name()),
        &unit.pkg.to_string(),
        generated_out_dir,
        &runner.files().out_dir(unit),
        runner.bcx.gctx.nightly_features_allowed,
        unit.pkg.targets(),
        &unit.pkg.rust_version().cloned(),
    )
}

/// Makes a build script's parsed output available to the units that use it.
fn record_script_output(runner: &BuildRunner<'_, '_>, unit: &Unit, output: BuildOutput) {
    let metadata = runner.get_run_build_script_metadata(unit);
    let mut outputs = runner.build_script_outputs.lock().unwrap();
    outputs.insert(unit.pkg.package_id(), metadata, output);
}

/// Whether `unit`, a build script run, already has its output.
fn script_known(runner: &BuildRunner<'_, '_>, unit: &Unit) -> bool {
    let hash = runner.get_run_build_script_metadata(unit);
    runner
        .build_script_outputs
        .lock()
        .unwrap()
        .get(hash)
        .is_some()
}

/// The libraries that doctests link, directly or through other libraries.
fn doctest_libraries<'a>(runner: &'a BuildRunner<'_, '_>) -> Vec<&'a Unit> {
    let mut found: Vec<&Unit> = Vec::new();
    let mut todo: Vec<&Unit> = runner
        .bcx
        .roots
        .iter()
        .filter(|root| root.mode.is_doc_test())
        .collect();
    while let Some(unit) = todo.pop() {
        for dep in runner.unit_deps(unit) {
            let dep = &dep.unit;
            if dep.target.is_lib() && !dep.mode.is_run_custom_build() && !found.contains(&dep) {
                found.push(dep);
                todo.push(dep);
            }
        }
    }
    found
}

/// Whether a unit is compiled for the CPU of the machine it is compiled on,
/// by rustc or by the C compiler its script runs.
fn asks_native(unit: &str) -> bool {
    [
        "target-cpu=native",
        "-mcpu=native",
        "-march=native",
        "-mtune=native",
    ]
    .iter()
    .any(|flag| unit.contains(flag))
}

/// What `native` is here: the CPU's name and what it can do, which a virtual
/// machine may have less of than others of that name.
fn native_cpu(runner: &BuildRunner<'_, '_>) -> CargoResult<String> {
    let mut rustc = runner.bcx.rustc().process_no_wrapper();
    rustc.args(&["--print=target-cpus", "--print=cfg", "-Ctarget-cpu=native"]);
    let printed = String::from_utf8_lossy(&rustc.exec_with_output()?.stdout).into_owned();
    let mut hash = Sha256::new();
    for line in printed.lines().map(str::trim) {
        if line.starts_with("native ") || line.starts_with("target_feature") {
            hash.update(line.as_bytes()).update(b"\n");
        }
    }
    Ok(hash.finish_hex())
}

/// The variables `id`'s build script is given, and keyed by: every one set
/// that says how native code is built (`given_unnamed`), whether or not it
/// names it, and any other it names. A script may read one before it names
/// it, or never name it (cc before 1.0.74): given all, it runs once, as under
/// cargo. Keyed by all, its result is the same in every checkout on a
/// machine, and on every machine built from one image. The cost: changing
/// one, `PKG_CONFIG_PATH` say, runs every script again.
fn script_env(public: &BTreeSet<&str>, lock: &Learned, id: PackageId) -> BTreeSet<String> {
    public
        .iter()
        .copied()
        .chain(lock.env(id))
        .map(str::to_owned)
        .collect()
}

/// The units that run a script given a sealed value, and every unit built,
/// directly or through others, from what one printed or wrote: each could
/// hold the value, so none is run elsewhere or uploaded. (Documentation
/// chained after one of them is added by the caller.)
fn private_units<'a>(
    runner: &BuildRunner<'_, '_>,
    units: impl Iterator<Item = &'a Unit>,
    seals: impl Fn(&Unit) -> bool,
) -> BTreeSet<Unit> {
    fn walk(
        runner: &BuildRunner<'_, '_>,
        unit: &Unit,
        seals: &dyn Fn(&Unit) -> bool,
        seen: &mut BTreeMap<Unit, bool>,
    ) -> bool {
        if let Some(private) = seen.get(unit) {
            return *private;
        }
        seen.insert(unit.clone(), false);
        let mut private = seals(unit);
        for dep in runner.unit_deps(unit) {
            private |= walk(runner, &dep.unit, seals, seen);
        }
        seen.insert(unit.clone(), private);
        private
    }
    let mut seen = BTreeMap::new();
    for unit in units {
        walk(runner, unit, &seals, &mut seen);
    }
    seen.into_iter()
        .filter(|(_, p)| *p)
        .map(|(u, _)| u)
        .collect()
}

/// Every unit to build, under a name that is the same in every checkout.
fn named_units<'a>(runner: &'a BuildRunner<'_, '_>) -> CargoResult<BTreeMap<String, &'a Unit>> {
    let mut units = BTreeMap::new();
    // Sorted, so that which unsupported package is reported does not vary by run.
    let graph = runner.bcx.unit_graph.keys();
    for unit in graph.sorted_by_key(|u| (u.pkg.package_id(), u.target.name(), u.mode)) {
        let mode = unit.mode;
        if let Some(deps) = unit.pkg.manifest().metabuild()
            && mode.is_run_custom_build()
        {
            // The script cargo generates, into the build directory. What is
            // in it follows from the manifest and the dependencies' names,
            // which the command and the package's digest already hold.
            let deps_of_run = runner.unit_deps(unit).iter();
            let script = deps_of_run
                .map(|dep| &dep.unit)
                .find(|dep| !dep.mode.is_run_custom_build() && dep.target.is_custom_build());
            // None if a `links` override replaces the script: it never builds.
            if let Some(script) = script {
                custom_build::prepare_metabuild(runner, script, deps)?;
            }
        }
        // Nothing to build: cargo only records a doctest unit, for
        // `cargo test` to run rustdoc on once the build is done.
        if mode.is_doc_test() {
            continue;
        }
        let json = runner.bcx.build_config.intent.wants_doc_json_output();
        if mode.is_doc_scrape() || (mode.is_doc() && json) {
            bail!("{NO_DOC}\nhelp: build with {BACKEND_ENV}=cargo");
        }
        let id = runner.files().metadata(unit).unit_id();
        let name: String = format!("{}-{}-{id}", unit.pkg.name(), unit.target.name())
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        units.insert(name, unit);
    }
    Ok(units)
}

/// Describes the `known` units for `rules.bzl`.
fn export(
    runner: &BuildRunner<'_, '_>,
    units: &BTreeMap<String, &Unit>,
    known: &BTreeSet<&str>,
    overridden: &BTreeSet<&str>,
    lock: &Learned,
    trees: &mut tree::Trees,
    docs: &doc::Plan<'_>,
    unconfined: &BTreeSet<PackageId>,
) -> CargoResult<Value> {
    let gctx = runner.bcx.gctx;
    let root = utf8(runner.bcx.ws.root())?;
    let target_dir = runner.bcx.ws.target_dir();
    let target_dir = utf8(target_dir.as_path_unlocked())?;
    // On Windows the search path is PATH, which tools are found on too:
    // rustup puts the toolchain's `dlltool` there. Its entries stay.
    let mut inherited: BTreeSet<PathBuf> = gctx
        .get_env_os(paths::dylib_path_envvar())
        .filter(|_| paths::dylib_path_envvar() != "PATH")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    if cfg!(target_os = "macos") {
        // What cargo adds when nothing is inherited: see `Compilation::fill_env`.
        let home = gctx
            .get_env_os("HOME")
            .map(|h| PathBuf::from(h).join("lib"));
        inherited.extend(
            home.into_iter()
                .chain(["/usr/local/lib".into(), "/usr/lib".into()]),
        );
    }
    // `[env]` names: cargo sets each unless the shell already has it, so it
    // reaches rustc either way, explicitly or inherited.
    let env_table: BTreeSet<String> = gctx
        .get::<crate::context::EnvConfig>(["env"])?
        .into_keys()
        .collect();
    let mut out_dirs = Vec::new();
    // The same for every script: looked at once.
    let above = upward_reads(runner.bcx.ws.root())?;
    for (name, unit) in units {
        if overridden.contains(name.as_str()) {
            continue;
        }
        // A script's `OUT_DIR` sits inside its unit's output, beside what it printed.
        let script = unit.mode.is_run_custom_build();
        out_dirs.push(OutDir {
            path: utf8(&runner.files().out_dir(unit))?.to_owned(),
            unit: name,
            inside: script.then_some(action::SCRIPT_OUT_DIR),
        });
    }
    // Longest first, so a directory nested in another is matched before it.
    out_dirs.sort_by_key(|dir| std::cmp::Reverse(dir.path.len()));
    let prefix = common_prefix(out_dirs.iter().map(|dir| dir.path.as_str()));

    // The toolchain in use, if it is one of rustup's.
    let sysroot = &runner.bcx.target_data.info(CompileKind::Host).sysroot;
    let rustup = sysroot
        .parent()
        .is_some_and(|dir| dir.ends_with("toolchains"));
    let toolchain = sysroot.file_name().filter(|_| rustup);
    let toolchain = toolchain.and_then(|name| name.to_str());

    // The build scripts buck2 runs, by the hash cargo knows their output by.
    let by_hash: BTreeMap<UnitHash, (&str, &Unit)> = units
        .iter()
        .filter(|(name, unit)| {
            unit.mode.is_run_custom_build() && !overridden.contains(name.as_str())
        })
        .map(|(name, unit)| {
            (
                runner.get_run_build_script_metadata(unit),
                (name.as_str(), *unit),
            )
        })
        .collect();

    // Libraries some dependents need only the metadata of, by the name of the
    // action that ends at it. Those dependents need not wait for code
    // generation: cargo's pipelining, one rustc shared by two actions.
    let pipeline = match gctx.get_env(PIPELINE_ENV).ok() {
        None => cfg!(unix),
        Some("off") => false,
        Some("on") if !cfg!(unix) => {
            let warning = format!("{PIPELINE_ENV}=on is ignored: pipelining needs a Unix system");
            gctx.shell().warn(warning)?;
            false
        }
        Some("on") => true,
        Some(other) => bail!(
            "{PIPELINE_ENV}={other} is not a setting\n\
             help: use `on`, the default, or `off` to compile a library's dependents \
             only once its code is generated"
        ),
    };
    let drop_lib_objects = !gctx.get_env(LIB_OBJECTS_ENV).is_ok_and(|v| v == "keep");
    let metas: BTreeMap<&str, String> = known
        .iter()
        .filter(|name| pipeline && runner.rmeta_required(units[**name]))
        .map(|name| (*name, format!("{name}{META}")))
        .collect();

    let rustc = runner.bcx.rustc();
    let wrapped = rustc.wrapper.is_some() || rustc.workspace_wrapper.is_some();
    let extra = gctx.get_env(WRAPPER_ENV_ENV).unwrap_or_default();
    let wrapper_reads = |key: &str| {
        let names = WRAPPER_ENV
            .iter()
            .copied()
            .chain(extra.split(',').map(str::trim));
        names
            .filter(|name| !name.is_empty())
            .any(|name| match name.strip_suffix('*') {
                Some(prefix) => key.starts_with(prefix),
                None => key == name,
            })
    };

    // What every action gets: forwarded from the shell, and the toolchain.
    let mut base_env = BTreeMap::new();
    for key in FORWARDED_ENV {
        if let Ok(value) = gctx.get_env(key) {
            base_env.insert((*key).to_owned(), json!([value]));
        }
    }
    // Only scripts that are not watched, which could not learn their tools,
    // get the shell's PATH unless every action does.
    let inherit = inherits_path(gctx)?;
    let shell_path = base_env.get("PATH").cloned();
    if !inherit {
        base_env.remove("PATH");
    }
    // Where this user's files are, not what they hold, which is learned and
    // keyed as any read is: given out of the key (`action::HOME_FILE`), but
    // to scripts not watched, which could not learn what they read there.
    let home = base_env.remove("HOME");
    let mut extra_tools = Vec::new();
    for name in gctx
        .get_env(ACTION_TOOLS_ENV)
        .unwrap_or_default()
        .split(',')
    {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        ensure!(
            action::plain_name(name),
            "{ACTION_TOOLS_ENV} names `{name}`, which is not a tool's name\n\
             help: name a program as a shell finds it on PATH, as `mold`"
        );
        extra_tools.push(name.to_owned());
    }
    // `rustc` is the build's (`action::RUSTC_FILE`), keyed as the rest of
    // the build keys it: rustup's proxy changes with rustup.
    let rustc_identity = Sha256::new()
        .update(runner.bcx.rustc().verbose_version.as_bytes())
        .finish_hex();
    let mut tools_found = BTreeMap::from([("rustc".to_owned(), rustc_identity.clone())]);
    // Made only once a script reads a variable that is not public.
    let project = project_dir(runner);
    let mut sealer: Option<secret_env::Sealer> = None;
    // Named, rustup does not go looking for a `rust-toolchain` file in
    // every directory above the one a tool runs in.
    if let Some(toolchain) = toolchain {
        base_env.insert("RUSTUP_TOOLCHAIN".to_owned(), json!([toolchain]));
    }

    // What every script is given: found once, not once a script.
    let given_unnamed: BTreeSet<&str> = gctx
        .env()
        .map(|(k, _)| k)
        .filter(|k| secret_env::given_unnamed(k))
        .collect();
    // Not public, and not one bargo gives every action itself, as it does
    // `HOME` and `PATH` out of the key: what a script naming it is given
    // from a private file.
    let sealed = |k: &str| !secret_env::is_public(k) && !FORWARDED_ENV.contains(&k);
    let seals = |unit: &Unit| {
        let id = unit.pkg.package_id();
        let seal = |k: &str| gctx.get_env(k).is_ok() && sealed(k);
        match unit.mode.is_run_custom_build() {
            true => lock.env(id).any(seal),
            false => lock.compile_env(id).any(seal),
        }
    };
    let mut private = match units.values().any(|unit| seals(unit)) {
        true => private_units(runner, units.values().copied(), seals),
        false => BTreeSet::new(),
    };
    // A page of documentation starts from a copy of the one before it.
    let chained = docs.mode == doc::Mode::Chained;
    for chain in docs.order.values().filter(|_| chained) {
        let mut after = false;
        for unit in chain.iter().map(|name| units[*name]) {
            after |= private.contains(unit);
            if after {
                private.insert(unit.clone());
            }
        }
    }

    let primary = runner.bcx.build_config.primary_unit_rustc.as_ref();
    let fix_ports = primary.map(fix_ports).unwrap_or_default();
    let unset = runner.bcx.profiles.incremental_is_unset();
    let mut exported = Vec::new();
    for name in known {
        let unit = units[*name];
        let script = unit.mode.is_run_custom_build();
        let (cmd, plan, plan_scripts) = command(runner, unit, &by_hash)?;
        let mut paths = Rewriter {
            root,
            out_dirs: &out_dirs,
            prefix,
            own: name,
            metas: &metas,
            metadata_only: !unit.requires_upstream_objects(),
            deps: Vec::new(),
        };

        let doc = unit.mode.is_doc();
        let debug_info = apple_debug_info(runner, unit, script);
        // Only a library that is an rlib alone: a dylib's debug map names them.
        let objects_dropped = drop_lib_objects
            && !script
            && !doc
            && !unit.mode.is_check()
            && !unit.mode.is_rustc_test()
            && !unit.target.kind().requires_upstream_objects()
            && runner
                .bcx
                .target_data
                .short_name(&unit.kind)
                .contains("-apple-");
        let mut args = Vec::new();
        // Cargo's default, with debug info, which leaves it in the objects.
        let mut unpacked = false;
        // rustc's default on Unix hosts, found on PATH; a path is not looked for.
        let mut linker = Some("cc".to_owned());
        // One named by its path, which rustc runs wherever PATH points.
        let mut linker_at = None;
        // cargo's choice, for a development build, or the user's.
        let mut state = false;
        let mut counted = false;
        let mut cmd_args = cmd.get_args().map(|a| a.to_str());
        while let Some(arg) = cmd_args.next() {
            let arg = arg.context("argument is not UTF-8")?;
            if arg == "-o" && doc {
                // cargo's documentation directory, which every crate shares:
                // this unit writes its own, for `doc::uplift` to put there.
                cmd_args.next();
                args.extend([json!(["-o"]), json!([-1, format!("/{}", action::DOC_HTML)])]);
                continue;
            }
            // rustc takes `-C opt` and `--codegen opt` as `-Copt`: `RUSTFLAGS` is passed as written.
            let joined = arg.strip_prefix("-C").filter(|v| !v.is_empty());
            let joined = joined.or_else(|| arg.strip_prefix("--codegen="));
            if (arg == "-C" || arg == "--codegen" || joined.is_some()) && !script {
                let value = match joined {
                    Some(value) => value,
                    None => cmd_args.next().flatten().context("`-C` without a value")?,
                };
                // Kept in bargo's project, and used by its own rules.
                if value.starts_with("incremental=") {
                    state = true;
                    continue;
                }
                unpacked |= value == "split-debuginfo=unpacked";
                counted |= value.starts_with("codegen-units=");
                if let Some(named) = value.strip_prefix("linker=") {
                    linker = (!named.contains(['/', '\\'])).then(|| named.to_owned());
                    linker_at = Path::new(named).is_absolute().then(|| named.to_owned());
                }
                args.extend([json!(["-C"]), paths.rewrite(value)]);
                continue;
            }
            // Follows the terminal, and only changes how diagnostics are wrapped.
            if arg.starts_with("--diagnostic-width=") && !script {
                continue;
            }
            // A script runs in its package's directory, not the workspace root.
            args.push(paths.rewrite(arg));
        }

        let compiled = !script && !doc;
        let local = unit.pkg.package_id().source_id().is_path();
        if compiled && !state && incremental::by_default(runner.bcx.ws, unset, local, &unit.profile)
        {
            state = true;
            if !counted {
                let units = format!("codegen-units={}", incremental::RELEASE_UNITS);
                args.extend([json!(["-C"]), json!([units])]);
            }
        }

        let mut env = base_env.clone();
        if !script && unit.pkg.name() == "const-random-macro" {
            env.insert(
                CONST_RANDOM_SEED.to_owned(),
                json!([const_random_seed(gctx)?]),
            );
        }
        // A value is in the command only if it is no secret: any other is
        // keyed by its HMAC, and read by the action from a private file.
        let mut sealed_env = BTreeMap::new();
        let names = if script {
            script_env(&given_unnamed, lock, unit.pkg.package_id())
        } else {
            let read = lock.compile_env(unit.pkg.package_id());
            read.map(str::to_owned).collect()
        };
        for key in &names {
            let key = key.as_str();
            if let Ok(value) = gctx.get_env(key) {
                if secret_env::is_public(key) {
                    env.insert(key.to_owned(), json!([value]));
                } else if sealed(key) {
                    // One bargo gives every action is in the clear already.
                    let sealer = match &mut sealer {
                        Some(sealer) => sealer,
                        None => sealer
                            .insert(secret_env::Sealer::new(gctx, action::projects(&project))?),
                    };
                    sealed_env.insert(key.to_owned(), sealer.seal(key, value)?);
                }
            }
        }
        // Units `cargo fix` runs its rustc proxy for: decided here, not by
        // the unit's environment, which a repository's `[env]` adds to.
        let fixing = !fix_ports.is_empty() && !script && !doc && runner.is_primary_package(unit);
        // `cargo fix`'s rustc proxy reads these from the environment cargo
        // runs in, which an action does not inherit.
        for key in FIX_PROXY_ENV.iter().filter(|_| fixing) {
            if let Ok(value) = gctx.get_env(key) {
                env.insert((*key).to_owned(), json!([value]));
            }
        }
        if !script && wrapped {
            for (key, value) in gctx.env().filter(|(key, _)| wrapper_reads(key)) {
                env.insert(key.to_owned(), json!([value]));
            }
        }
        for (key, value) in cmd.get_envs() {
            if !fixing && FIX_SERVER_ENV.contains(&key.as_str()) {
                continue;
            }
            let Some(value) = value else {
                env.remove(key);
                continue;
            };
            let value = value
                .to_str()
                .with_context(|| format!("`{key}` is not UTF-8"))?;
            let value = if key == "CARGO" {
                // Where bargo is installed differs between machines.
                json!([format!("{}/{WRAPPER}", action::PROJECT)])
            } else if key == paths::dylib_path_envvar() {
                // Build-directory entries would name cargo's layout, which is
                // not built. Inherited entries are the caller's, as a program
                // calling `cargo run` passes its own on, and on macOS cargo
                // adds dyld's defaults only when nothing was inherited: cargo
                // fingerprints none of them, and rustc needs none.
                let mut kept: Vec<PathBuf> = std::env::split_paths(value)
                    .filter(|p| !p.starts_with(target_dir) && !inherited.contains(p))
                    .collect();
                if kept.is_empty() {
                    // Never empty: a crate may read it with `env!`, and cargo's has entries.
                    let info = runner.bcx.target_data.info(unit.kind);
                    kept.push(info.sysroot_target_libdir.clone());
                }
                paths.rewrite(utf8(Path::new(&std::env::join_paths(kept)?))?)
            } else {
                // `OUT_DIR` is read by `include!`, which resolves a relative
                // path against the source file rather than the working directory.
                paths.rewrite(value)
            };
            env.insert(key.clone(), value);
        }
        // What cargo sets itself, as `[env]`'s `force` has it do, wins.
        sealed_env.retain(|key, _| !env.contains_key(key));
        // An action inherits nothing, and its key must not depend on which way
        // an `[env]` value came: a program calling `cargo run` passes it on.
        for key in &env_table {
            if !env.contains_key(key)
                && !sealed_env.contains_key(key)
                && let Ok(value) = gctx.get_env(key)
            {
                env.insert(key.clone(), paths.rewrite(value));
            }
        }

        if doc {
            args.extend(docs.mode.crate_args());
        }
        if debug_info != AppleDebugInfo::None {
            // `.` is where the action runs, which `dsymutil` reads from too.
            // A downloaded crate's is its own directory, and a target
            // directory may be anywhere: then both use the project's.
            let at = cmd.get_cwd().unwrap_or(runner.bcx.ws.root());
            // `CARGO_TARGET_DIR=../x` is `<cwd>/../x` here, not below it.
            let project = paths::normalize_path(&project_dir(runner));
            let prefix = match project.starts_with(at) {
                true => ".".to_owned(),
                false => format!("{}/", action::PROJECT),
            };
            let prefix = format!("{OBJECT_PREFIX}{prefix}");
            args.extend([json!(["-C"]), json!([prefix])]);
            if unit.target.proc_macro() && !unit.mode.is_any_test() {
                // Else its own path, which names this checkout and changes
                // the key of all that uses it. rustc loads it by path.
                let name = format!("{}.dylib", unit.target.crate_name());
                let name = format!("link-arg=-Wl,-install_name,@rpath/{name}");
                args.extend([json!(["-C"]), json!([name])]);
            }
        }
        // cargo's `trim-paths` remaps its `OUT_DIR`; the one the action
        // reads is in `buck-out`, so it is mapped to the same place.
        let out_dir = cmd.get_env("OUT_DIR").filter(|_| !script);
        let out_dir = out_dir.as_deref().and_then(|dir| dir.to_str());
        if let Some(to) = out_dir.and_then(|dir| cargo_remapped(&cmd, dir)) {
            let dir = out_dir.expect("remapped only if set");
            args.push(paths.rewrite(&format!("--remap-path-prefix={dir}={to}")));
        }
        let seed = docs
            .previous(name, unit.kind)
            .filter(|_| doc && docs.mode == doc::Mode::Chained)
            .map(|previous| json!([paths.reference(previous), format!("/{}", action::DOC_HTML)]));

        let script_outputs: Vec<Value> = plan_scripts
            .iter()
            .map(|name| json!([paths.reference(name)]))
            .collect();

        let program = Path::new(cmd.get_program());
        let program = if script {
            paths.rewrite(utf8(program)?)
        } else {
            json!([utf8(&paths::resolve_executable(program)?)?])
        };
        // Where cargo runs it: a build script in its package, rustc where
        // the source paths it is given are relative to (`-Zroot-dir`).
        let cwd = cmd.get_cwd().map(utf8).transpose()?;
        let cwd = cwd.map(|cwd| paths.rewrite(cwd));
        if script && cwd.is_none() {
            bail!("build script `{name}` has no working directory");
        }
        let seal = gctx.get_env(SEAL_ENV).unwrap_or_default();
        if seal == "strict" && !cfg!(target_os = "macos") {
            bail!(
                "{SEAL_ENV}=strict denies with macOS's sandbox-exec, which this system lacks\n\
                 help: unset it to watch build scripts instead, or set it to `off`"
            );
        }
        // Watched where there is a witness; denied (`strict`) on macOS.
        let can = !WITNESS.is_empty() || seal == "strict";
        let sealed = script && can && seal != "off";
        let mut reads = Vec::new();
        let downloaded = downloaded(gctx, &unit.pkg);
        if !downloaded {
            let dir = unit.pkg.root();
            let ws_root = runner.bcx.ws.root();
            let pkg_id = unit.pkg.package_id();
            let compile_build_script = !script && !doc && unit.target.is_custom_build();
            let at = trees.identity(dir)?;
            let rel_path = match dir.strip_prefix(ws_root) {
                Ok(rel) if rel.as_os_str().is_empty() => action::ROOT.to_owned(),
                Ok(rel) => format!("{}/{}", action::ROOT, utf8(rel)?.replace('\\', "/")),
                Err(_) => utf8(dir)?.to_owned(),
            };
            // For build_script_build and unsealed build_script execution, use a
            // stored whole-package identity when the relevant files' digest matches.
            // This avoids unnecessary cache misses when unrelated files change:
            // the action is re-submitted with the OLD identity → guaranteed cache hit.
            let key_at = if compile_build_script {
                let compile_srcs: Vec<String> =
                    lock.build_script_srcs(pkg_id).map(|s| s.to_owned()).collect();
                if !compile_srcs.is_empty() {
                    let digest = srcs_digest(&compile_srcs, ws_root, &mut *trees);
                    eprintln!("bss: pkg={} srcs={:?} digest={} stored={:?}", pkg_id, compile_srcs, digest, lock.build_script_compile_key(pkg_id, &digest));
                    match lock.build_script_compile_key(pkg_id, &digest) {
                        Some(stored) => stored.to_owned(),
                        None => at,
                    }
                } else {
                    eprintln!("bss: pkg={} no compile_srcs yet", pkg_id);
                    at
                }
            } else if script {
                // For both sealed and unsealed: use stored exec identity when
                // the rerun-if-changed files' digest matches.  The individual
                // observed reads (lock.reads, sealed only) already narrow the
                // key to specific files; the whole-package part is redundant
                // once we can substitute a stable stored identity.
                let run_srcs: Vec<String> =
                    lock.exec_srcs(pkg_id).map(|s| s.to_owned()).collect();
                if !run_srcs.is_empty() {
                    let digest = srcs_digest(&run_srcs, ws_root, &mut *trees);
                    match lock.exec_key(pkg_id, &digest) {
                        Some(stored) => stored.to_owned(),
                        None => at,
                    }
                } else {
                    at
                }
            } else {
                at
            };
            reads.push(format!("{rel_path}={key_at}"));
        }
        if sealed {
            reads.extend(above.iter().cloned());
        }
        if !inherit {
            let links = !script
                && !doc
                && !unit.mode.is_check()
                && (unit.target.kind().requires_upstream_objects() || unit.mode.is_rustc_test());
            let linker = linker.iter().filter(|_| links);
            let deps = runner.unit_deps(unit);
            let extra = links || deps.iter().any(|dep| dep.unit.target.proc_macro());
            let extra = extra_tools.iter().filter(|_| extra);
            // By name: a script's `$RUSTC`, and the rustc a wrapper runs.
            let rustc = std::iter::once("rustc");
            for name in linker.chain(extra).map(String::as_str).chain(rustc) {
                let at = tool_identity(gctx, &mut tools_found, name)?;
                reads.push(format!("{}/{name}={at}", action::TOOL));
            }
            if let Some(path) = linker_at.as_ref().filter(|_| links) {
                reads.push(format!("{path}={}", identity(Path::new(path))?));
            }
            if script && !sealed {
                env.extend(
                    shell_path
                        .iter()
                        .map(|path| ("PATH".to_owned(), path.clone())),
                );
            }
        }
        if script && !sealed {
            env.extend(home.iter().map(|home| ("HOME".to_owned(), home.clone())));
        }
        for path in lock.reads(unit.pkg.package_id()).filter(|_| sealed) {
            let (mark, path) = match seal::checked(&path) {
                Some(bare) => (seal::CHECKED.to_string(), bare.to_owned()),
                None => (String::new(), path.into_owned()),
            };
            let path = path.as_str();
            // Only checked: keyed by what kind of thing is there, not what
            // it holds.
            let value = |at: &Path| match mark.is_empty() {
                true => identity(at),
                false => Ok(kind(at)),
            };
            if let Some(name) = action::tool_name(path) {
                if !inherit {
                    let at = tool_identity(gctx, &mut tools_found, name)?;
                    reads.push(format!("{path}={at}"));
                }
                continue;
            }
            if is_upward(path) {
                // Given above, for this checkout's depth.
                continue;
            }
            let name = Path::new(path).file_name().and_then(|name| name.to_str());
            // Recorded before they were given.
            if name.is_some_and(|name| seal::CARGO_CACHES.contains(&name))
                || seal::is_bargo(Path::new(path))
            {
                continue;
            }
            // In bargo's own project, as when a script runs cargo, which looks
            // for its configuration in every directory above where it runs.
            let in_project = path
                .strip_prefix(action::PROJECT)
                .map(|rest| rest.trim_start_matches('/'));
            let at = if path == learned::GIT_DIR {
                git_head(runner.bcx.ws.root())
            } else if let Some(rest) = in_project {
                value(&project_dir(runner).join(rest))?
            } else {
                value(&runner.bcx.ws.root().join(path))?
            };
            let path = if Path::new(path).is_absolute() || in_project.is_some() {
                path.to_owned()
            } else {
                format!("{}/{path}", action::ROOT)
            };
            reads.push(format!("{mark}{path}={at}"));
        }
        // A crate in the workspace: what it reads outside its package.
        let ws_root = runner.bcx.ws.root();
        let package_dir = unit.pkg.root().strip_prefix(ws_root).ok();
        let package_dir = package_dir.filter(|_| !script && !doc && !downloaded);
        if package_dir.is_some() {
            for path in lock.compile_reads(unit.pkg.package_id()) {
                let at = identity(&ws_root.join(path))?;
                reads.push(format!("{}/{path}={at}", action::ROOT));
            }
        }
        // The checkout itself, for a crate with its path built in.
        let names_checkout = lock.names_checkout(unit.pkg.package_id(), &crate_key(unit))
            || package_dir.is_some() && checkout::too_short(ws_root);
        if names_checkout && !script {
            reads.push(checkout::read(ws_root));
        }
        let package_dir = package_dir
            .map(|dir| {
                utf8(dir).map(|dir| {
                    format!("{}/{dir}", action::ROOT)
                        .trim_end_matches('/')
                        .to_owned()
                })
            })
            .transpose()?;
        let full = json!({
            "name": name,
            "seal": sealed.then_some(name),
            "strict": sealed && seal == "strict",
            "reads": reads,
            "script": script,
            "program": program,
            "cwd": cwd,
            "args": args,
            "env": env,
            "sealed_env": sealed_env,
            "deps": paths.deps,
            "apply": (!plan.is_empty()).then(|| serde_json::to_string(&plan)).transpose()?,
            "script_outputs": script_outputs,
            "doc": doc,
            "pages": doc.then(|| unit.target.crate_name()),
            "drop_objects": objects_dropped,
            "dsym": unpacked && debug_info == AppleDebugInfo::Packed,
            "fix_ports": if fixing { fix_ports.as_slice() } else { &[] },
            "package": package_dir,
            "seed": seed,
            "linked": docs.linked.get(*name),
            "unconfined": unconfined.contains(&unit.pkg.package_id()),
            "private": private.contains(unit),
            "incremental": (compiled && state).then_some(name),
        });
        let mut full = full;
        if let Some(meta) = metas.get(name) {
            full["handoff"] = json!(name);
            exported.push(metadata_only(&full, meta));
            // An input, so that a library is never taken from the cache
            // with metadata it does not go with, and one made here is
            // checked against it.
            let deps = full["deps"].as_array_mut().expect("a list of units");
            deps.push(json!(meta));
            full["made_for"] = json!([deps.len() - 1]);
        }
        exported.push(full);
    }
    exported.extend(docs.merge_units(runner, units, &base_env, &private)?);
    incremental::settle(&project, &mut exported)?;
    let rustc_identity = match exported.iter().any(|unit| asks_native(&unit.to_string())) {
        true => format!("{rustc_identity}-{}", native_cpu(runner)?),
        false => rustc_identity,
    };
    let mut graph = json!({
        "bargo": WRAPPER,
        "epoch": EPOCH.to_string(),
        // In every action's key: nightlies share a path and `-C metadata`
        // (cargo rebuilds on its fingerprint instead), and on Windows, where
        // actions get the shell's PATH, no `@PATH@/rustc` read names it.
        "rustc": rustc_identity,
        // In every action's key: what an unconfined action made it could
        // have forged, so a confined build must never take it.
        "unconfined": runner.bcx.gctx.get_env(CONFINE_ENV).is_ok_and(|v| v == "off"),
        "units": exported,
    });
    let generation = Sha256::new()
        .update(graph.to_string().as_bytes())
        .finish_hex();
    graph["generation"] = json!(generation[..16]);
    Ok(graph)
}

/// What cargo's `--remap-path-prefix` arguments in `cmd` make of `path`, if
/// any applies: as rustc does, the last whose prefix matches.
/// The ports on this machine of `cargo fix`'s servers, from the rustc proxy
/// `cargo fix` itself set up: never from a unit's environment, which a
/// repository's `[env]` adds to.
fn fix_ports(proxy: &ProcessBuilder) -> Vec<u16> {
    let envs = proxy.get_envs();
    let values = FIX_SERVER_ENV
        .iter()
        .filter_map(|key| envs.get(*key)?.as_ref());
    let addresses = values.filter_map(|value| value.to_str()?.parse::<SocketAddr>().ok());
    addresses
        .filter(|address| address.ip().is_loopback())
        .map(|address| address.port())
        .collect()
}

fn cargo_remapped(cmd: &ProcessBuilder, path: &str) -> Option<String> {
    let mut args = cmd.get_args().filter_map(|a| a.to_str());
    let mut remapped = None;
    while let Some(arg) = args.next() {
        let mapping = match arg.strip_prefix("--remap-path-prefix") {
            Some("") => args.next(),
            Some(rest) => rest.strip_prefix('='),
            None => None,
        };
        let Some((from, to)) = mapping.and_then(|m| m.rsplit_once('=')) else {
            continue;
        };
        if let Some(rest) = path.strip_prefix(from)
            && at_path_end(rest)
        {
            remapped = Some(format!("{to}{rest}"));
        }
    }
    remapped
}

/// The twin of a library's action that ends at its `.rmeta`, named `name`,
/// which dependents compile against. It runs the same rustc command and
/// shares that rustc with the full action (see [`handoff`]), so the library
/// is compiled once and both have the one crate hash.
fn metadata_only(full: &Value, name: &str) -> Value {
    let mut meta = full.clone();
    meta["name"] = json!(name);
    meta["handoff_meta"] = json!(true);
    meta
}

/// The command cargo would run for `unit`, and the [`Plan`] for adding what
/// its build scripts print when the action runs, with the names of those
/// scripts' units in the plan's order.
///
/// `by_hash` holds the scripts that buck2 runs. The output of any other - one
/// replaced by a `links` override - is already known, and is added here.
fn command<'a>(
    runner: &BuildRunner<'_, '_>,
    unit: &Unit,
    by_hash: &BTreeMap<UnitHash, (&'a str, &Unit)>,
) -> CargoResult<(ProcessBuilder, Plan, Vec<&'a str>)> {
    let gctx = runner.bcx.gctx;
    let mut plan = Plan::default();
    let mut names: Vec<&'a str> = Vec::new();
    // The index in `plan.scripts` of the script whose unit is `name`.
    let mut at = |plan: &mut Plan, name: &'a str, script: &Unit| {
        names.iter().position(|n| *n == name).unwrap_or_else(|| {
            names.push(name);
            plan.scripts.push(apply::Script {
                library_name: script.pkg.library().map(|t| t.crate_name()),
                // Not the package id, which names the checkout for a path dependency.
                package: format!("{} v{}", script.pkg.name(), script.pkg.version()),
                nightly_features_allowed: gctx.nightly_features_allowed,
                msrv: script.pkg.rust_version().map(ToString::to_string),
                targets: ScriptTargets::from(script.pkg.targets()),
            });
            plan.scripts.len() - 1
        })
    };
    let missing = |hash| format!("no build script output for {hash}");

    if unit.mode.is_run_custom_build() {
        let mut deps = runner.unit_deps(unit).iter();
        let script = deps
            .find(|d| !d.unit.mode.is_run_custom_build() && d.unit.target.is_custom_build())
            .context("running a script not depending on an actual script")?;
        let script_dir = runner.files().build_script_dir(&script.unit);
        let out_dir = runner.files().out_dir(unit);
        let mut cmd = custom_build::script_command(runner, unit, &script_dir, &out_dir)?;
        let outputs = runner.build_script_outputs.lock().unwrap();
        let mut known = Vec::new();
        for dep in runner.unit_deps(unit) {
            if !dep.unit.mode.is_run_custom_build() {
                continue;
            }
            let hash = runner.get_run_build_script_metadata(&dep.unit);
            let links = dep.unit.pkg.manifest().links().map(str::to_owned);
            let name = dep.dep_name.unwrap_or(dep.unit.pkg.name()).to_string();
            match by_hash.get(&hash) {
                Some((script, script_unit)) => {
                    let at = at(&mut plan, script, script_unit);
                    plan.dep_metadata.push((at, links, name));
                }
                None => known.push((
                    outputs.get(hash).with_context(|| missing(hash))?,
                    links,
                    name,
                )),
            }
        }
        let known = known.iter();
        let known = known.map(|(output, links, name)| (*output, links.as_deref(), name.as_str()));
        let any = gctx.cli_unstable().any_build_script_metadata;
        upstream::apply_dep_metadata_env(&mut cmd, known, any);
        plan.any_build_script_metadata = any;
        return Ok((cmd, plan, names));
    }

    let doc = unit.mode.is_doc();
    let mut cmd = if doc {
        super::prepare_rustdoc(runner, unit)?
    } else {
        super::prepare_rustc(runner, unit)?
    };
    let outputs = runner.build_script_outputs.lock().unwrap();
    // rustdoc links nothing: the job queue gives it its scripts' cfgs alone.
    if let Some(scripts) = runner.build_scripts.get(unit).filter(|_| !doc) {
        // A binary in a package that also has a library leaves `-l` to the library.
        let pass_l_flag = unit.target.is_lib() || !unit.pkg.targets().iter().any(|t| t.is_lib());
        let consumer = LinkConsumer::new(&unit.target, unit.mode);
        let id = unit.pkg.package_id();
        let mut known = Vec::new();
        for (pkg, hash) in &scripts.to_link {
            match by_hash.get(hash) {
                Some((script, script_unit)) => {
                    let at = at(&mut plan, script, script_unit);
                    plan.to_link.push((at, *pkg == id));
                }
                None => known.push((
                    outputs.get(*hash).with_context(|| missing(*hash))?,
                    *pkg == id,
                )),
            }
        }
        upstream::apply_native_deps(&mut cmd, &known, pass_l_flag, &consumer);
        plan.pass_l_flag = pass_l_flag;
        plan.consumer = Some(consumer);

        if let Some(host) = runner.files().host_dest() {
            let mut known = Vec::new();
            for (_, hash) in &scripts.plugins {
                match by_hash.get(hash) {
                    Some((script, script_unit)) => {
                        let at = at(&mut plan, script, script_unit);
                        plan.plugins.push(at);
                    }
                    None => known.push(outputs.get(*hash).with_context(|| missing(*hash))?),
                }
            }
            upstream::apply_plugin_deps(&mut cmd, known.into_iter(), host)?;
        }
    }
    let mut known = Vec::new();
    for hash in runner.find_build_script_metadatas(unit).unwrap_or_default() {
        match by_hash.get(&hash) {
            Some((script, script_unit)) => {
                let at = at(&mut plan, script, script_unit);
                plan.custom.push(at);
            }
            None => known.extend(outputs.get(hash)),
        }
    }
    upstream::apply_custom_flags(&mut cmd, known.into_iter());
    Ok((cmd, plan, names))
}

/// Points cargo's `OUT_DIR` for a script at the directory buck2 built, so the
/// path cargo hands to tests and `cargo run` exists.
fn link_out_dir(runner: &BuildRunner<'_, '_>, unit: &Unit, built: &Path) -> CargoResult<()> {
    let nominal = runner.files().out_dir(unit);
    if nominal.is_symlink() {
        paths::remove_file(&nominal)?;
    } else if nominal.exists() {
        paths::remove_dir_all(&nominal)?;
    }
    if let Some(parent) = nominal.parent() {
        paths::create_dir_all(parent)?;
    }
    symlink_dir(built, &nominal).with_context(|| {
        format!(
            "failed to link `{}` to `{}`",
            nominal.display(),
            built.display()
        )
    })
}

/// Where actions find bargo, relative to buck2's project: a link to the
/// running bargo. Its path is in every action's key, so it is the same
/// wherever bargo is installed; what bargo's actions do is keyed by
/// [`EPOCH`].
const WRAPPER: &str = ".bargo/bin/bargo";

/// Points [`WRAPPER`] at `exe`, replacing it in one step: another bargo may
/// be building in this checkout.
fn link_wrapper(root: &Path, exe: &Path) -> CargoResult<()> {
    let link = root.join(WRAPPER);
    if std::fs::read_link(&link).is_ok_and(|to| to == exe) {
        return Ok(());
    }
    let dir = link.parent().expect("WRAPPER is in a directory");
    paths::create_dir_all(dir)?;
    let tmp = dir.join(format!(".bargo.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    symlink_file(exe, &tmp)
        .and_then(|()| std::fs::rename(&tmp, &link))
        .with_context(|| format!("failed to link `{}` to `{}`", link.display(), exe.display()))
}

#[cfg(unix)]
fn symlink_file(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[cfg(windows)]
fn symlink_file(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(original, link)
}

#[cfg(unix)]
fn symlink_dir(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[cfg(windows)]
fn symlink_dir(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(original, link)
}

/// A unit's output directory as cargo lays it out.
struct OutDir<'a> {
    path: String,
    /// Name of the unit, whose buck2 output directory stands in for `path`.
    unit: &'a str,
    /// Set if `path` is a subdirectory of the unit's buck2 output.
    inside: Option<&'static str>,
}

/// Turns the absolute paths in one unit's command into parts for `rules.bzl`.
struct Rewriter<'a> {
    root: &'a str,
    /// Every unit's output directory, longest first.
    out_dirs: &'a [OutDir<'a>],
    /// What every path in `out_dirs` starts with: only where this occurs can
    /// one of them match, which keeps the scan from trying each at each byte.
    prefix: &'a str,
    /// Name of the unit being rewritten.
    own: &'a str,
    /// Libraries with a metadata-only action, and its name.
    metas: &'a BTreeMap<&'a str, String>,
    /// Whether the unit links no upstream objects, so needs its
    /// dependencies' metadata alone: their directories it searches are then
    /// the metadata actions', as are the `.rmeta` files it names.
    metadata_only: bool,
    /// Units whose output directory the command names, in order of first use.
    deps: Vec<&'a str>,
}

impl<'a> Rewriter<'a> {
    /// Splits `s` into literal text and references to output directories.
    ///
    /// rules.bzl makes those absolute, under [`action::PROJECT`].
    fn rewrite(&mut self, s: &str) -> Value {
        let mut parts = Vec::new();
        let mut literal = String::new();
        let mut rest = s;
        'scan: while !rest.is_empty() {
            let Some(at) = rest.find(self.prefix).filter(|_| !self.prefix.is_empty()) else {
                literal.push_str(rest);
                break;
            };
            literal.push_str(&rest[..at]);
            rest = &rest[at..];
            for dir in self.out_dirs {
                if let Some(after) = rest.strip_prefix(dir.path.as_str())
                    && at_path_end(after)
                {
                    literal = self.relative(&literal);
                    if !literal.is_empty() {
                        parts.push(json!(literal));
                    }
                    // A `.rmeta` comes from the metadata-only action, if
                    // the library has one, as does the directory itself
                    // (`-L dependency=`) for a unit that needs only
                    // metadata; anything else from the full one.
                    let file = after.strip_prefix(std::path::is_separator).and_then(|f| {
                        f.split(|c| matches!(c, ',' | ':') || std::path::is_separator(c))
                            .next()
                    });
                    let wanted = match file {
                        Some(file) => file.ends_with(".rmeta"),
                        None => self.metadata_only,
                    };
                    // Never its own: the two actions share one command.
                    let other = dir.unit != self.own;
                    let meta = (wanted && other && dir.inside.is_none()).then_some(());
                    let meta = meta.and_then(|()| self.metas.get(dir.unit));
                    let unit = meta.map_or(dir.unit, String::as_str);
                    parts.push(json!(self.reference(unit)));
                    literal = dir.inside.map(|sub| format!("/{sub}")).unwrap_or_default();
                    rest = after;
                    continue 'scan;
                }
            }
            let next = rest.chars().next().unwrap();
            literal.push(next);
            rest = &rest[next.len_utf8()..];
        }
        if !literal.is_empty() || parts.is_empty() {
            parts.push(json!(self.relative(&literal)));
        }
        Value::Array(parts)
    }

    /// -1 for the unit's own output directory, else an index into `deps`.
    fn reference(&mut self, name: &'a str) -> i64 {
        if name == self.own {
            return -1;
        }
        let index = self
            .deps
            .iter()
            .position(|d| *d == name)
            .unwrap_or_else(|| {
                self.deps.push(name);
                self.deps.len() - 1
            });
        i64::try_from(index).expect("dependency count fits in i64")
    }

    /// Replaces the workspace root in literal text with [`action::ROOT`].
    fn relative(&self, literal: &str) -> String {
        let mut out = String::new();
        let mut rest = literal;
        while let Some(at) = rest.find(self.root) {
            let after = &rest[at + self.root.len()..];
            out.push_str(&rest[..at]);
            out.push_str(if at_path_end(after) {
                action::ROOT
            } else {
                self.root
            });
            rest = after;
        }
        out + rest
    }
}

/// The longest string every one of `paths` starts with.
fn common_prefix<'a>(mut paths: impl Iterator<Item = &'a str>) -> &'a str {
    let Some(mut prefix) = paths.next() else {
        return "";
    };
    for path in paths {
        let same = prefix
            .bytes()
            .zip(path.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        // Both are valid UTF-8 and equal up to `same`, but a multi-byte
        // character may differ part-way through: back up to its start.
        let same = (0..=same)
            .rev()
            .find(|i| prefix.is_char_boundary(*i))
            .unwrap_or(0);
        prefix = &prefix[..same];
    }
    prefix
}

/// Whether a matched directory ends here rather than being a prefix of a longer name.
/// A separator is `/`, and on Windows `\\` too, as cargo's paths use there;
/// `:` and `=` end a path in `-L dependency=PATH:...` and `--remap-path-prefix`.
fn at_path_end(after: &str) -> bool {
    after.is_empty() || after.starts_with(|c| c == ':' || c == '=' || std::path::is_separator(c))
}

#[cfg(test)]
mod tests {
    use super::FIX_SERVER_ENV;
    use super::at_path_end;
    use super::failed_uploads;
    use super::fix_ports;
    use super::outlived_the_cache;
    use cargo_util::ProcessBuilder;

    /// Paths in a command become references to the units whose output
    /// directory they are in: the longest directory that ends where a path
    /// part does, and a dependency's `.rmeta` from its metadata action.
    #[test]
    fn paths_in_a_command_name_the_unit_whose_output_they_are_in() {
        let dir = |path: &str, unit, inside| super::OutDir {
            path: path.to_owned(),
            unit,
            inside,
        };
        let script = Some(super::action::SCRIPT_OUT_DIR);
        let mut out_dirs = vec![
            dir("/t/build/a/H1/out", "a", None),
            dir("/t/build/b/H3", "b", None),
            dir("/t/build/b/H3/sub", "s", script),
        ];
        out_dirs.sort_by_key(|dir| std::cmp::Reverse(dir.path.len()));
        let prefix = super::common_prefix(out_dirs.iter().map(|dir| dir.path.as_str()));
        let metas = std::collections::BTreeMap::from([("a", "a-meta".to_owned())]);
        let rewrite = |s: &str| {
            let mut paths = super::Rewriter {
                root: "/ws",
                out_dirs: &out_dirs,
                prefix: &prefix,
                own: "x",
                metas: &metas,
                metadata_only: false,
                deps: Vec::new(),
            };
            (paths.rewrite(s), paths.deps)
        };
        use serde_json::json;
        assert_eq!(
            rewrite("--extern a=/t/build/a/H1/out/liba.rmeta"),
            (json!(["--extern a=", 0, "/liba.rmeta"]), vec!["a-meta"])
        );
        assert_eq!(
            rewrite("/t/build/a/H1/out:/t/build/b/H3=/ws/src"),
            (
                json!([
                    0,
                    ":",
                    1,
                    "=$ROOT/src".replace("$ROOT", super::action::ROOT)
                ]),
                vec!["a", "b"]
            )
        );
        let sod = super::action::SCRIPT_OUT_DIR;
        assert_eq!(
            rewrite("/t/build/b/H3/sub/x.rs"),
            (json!([0, format!("/{sod}/x.rs")]), vec!["s"])
        );
        assert_eq!(
            rewrite("/t/build/b/H3subx /t/build/c"),
            (json!(["/t/build/b/H3subx /t/build/c"]), vec![])
        );
    }

    #[test]
    fn a_daemon_that_outlived_the_cache_s_copy_is_recognised() {
        let stderr = "Action failed: root//:num-traits-build-script-build-6306 (rustc ...)\n\
            Internal error (stage: materialize_inputs_failed): Your build requires \
            materializing an artifact that has expired in the RE CAS and Buck does not \
            have it. This likely happened because your Buck daemon has been online for \
            a long time.\n";
        assert!(outlived_the_cache(stderr));
        assert!(!outlived_the_cache(
            "Action failed: root//:x\nerror[E0308]\n"
        ));
    }

    #[test]
    fn fix_ports_are_the_proxy_s_on_this_machine_only() {
        let mut proxy = ProcessBuilder::new("cargo");
        proxy.env(FIX_SERVER_ENV[0], "127.0.0.1:4100");
        proxy.env(FIX_SERVER_ENV[1], "192.0.2.1:4101");
        assert_eq!(fix_ports(&proxy), [4100]);
        proxy.env(FIX_SERVER_ENV[1], "[::1]:4102");
        assert_eq!(fix_ports(&proxy), [4100, 4102]);
        proxy.env(FIX_SERVER_ENV[0], "not an address");
        assert_eq!(fix_ports(&proxy), [4102]);
    }

    #[test]
    fn failed_cache_uploads_are_counted_with_the_first_reason() {
        let stderr = "[..] Build ID: x\n\
            2026-12-11T07:23:27Z  WARN buck2_execute::execute::cache_uploader: \
            Cache upload for `5de7:142` failed: Upload for permission check: rpc status code: 13\n\
            2026-12-11T07:23:28Z  WARN buck2_execute::execute::cache_uploader: \
            Cache upload for `9ab1:142` failed: other\n\
            BUILD SUCCEEDED\n";
        assert_eq!(
            failed_uploads(stderr),
            Some((2, "Upload for permission check: rpc status code: 13"))
        );
        assert_eq!(failed_uploads("BUILD SUCCEEDED\n"), None);
    }

    #[test]
    fn a_directory_ends_at_a_separator() {
        assert!(at_path_end(""));
        assert!(at_path_end("/libfoo.rmeta"));
        assert!(at_path_end(":rest"));
        // `--remap-path-prefix=FROM=TO`
        assert!(at_path_end("=/cargo/build-dir"));
        assert!(!at_path_end("-other/libfoo.rmeta"));
        // Windows: cargo's paths there use `\\`.
        assert_eq!(at_path_end("\\libfoo.rmeta"), cfg!(windows));
    }
}

/// The local cache's directory, and how outputs share its blobs: `None` when
/// they do not.
#[cfg(unix)]
fn sharing(
    gctx: &GlobalContext,
    cache: Option<&Cache<'_>>,
) -> CargoResult<Option<(PathBuf, share::Mode)>> {
    let mode = match gctx.get_env(SHARE_ENV).ok().as_deref() {
        Some("off") => return Ok(None),
        Some("clone") => share::Mode::Clone,
        Some("link") => share::Mode::Link,
        None if cfg!(target_os = "macos") => share::Mode::Clone,
        None => return Ok(None),
        Some(other) => {
            bail!("{SHARE_ENV} is `{other}`; expected `clone`, `link` or `off`")
        }
    };
    let dir = match gctx.get_env_os(CACHE_DIR_ENV) {
        Some(dir) => PathBuf::from(dir),
        // Only a cache on this machine can be bazbuck-local's.
        None if cache.is_some_and(|c| c.local) => match home::home_dir() {
            Some(home) => home.join(".cache/bazbuck-local"),
            None => return Ok(None),
        },
        None => return Ok(None),
    };
    Ok(dir.join("cas").is_dir().then_some((dir, mode)))
}

/// What `const-random-macro` seeds its values with when it is compiled.
/// Unseeded, every compile that calls it draws new ones, and a pipelined
/// library's two actions would disagree on its crate hash.
const CONST_RANDOM_SEED: &str = "CONST_RANDOM_SEED";

/// The seed for [`CONST_RANDOM_SEED`]: the user's, else this machine's own,
/// made once, readable by its owner alone. Not a fixed one: some crates key
/// hashers with `const_random!` (ahash's `compile-time-rng`), and a seed
/// every bargo shared would make those keys public.
fn const_random_seed(gctx: &GlobalContext) -> CargoResult<String> {
    if let Ok(seed) = gctx.get_env(CONST_RANDOM_SEED) {
        return Ok(seed.to_owned());
    }
    machine_secret(gctx, "bargo-const-random-seed")
}

/// 32 random bytes as hex, made once for this machine in the cargo home as
/// `file`, readable by its owner alone.
fn machine_secret(gctx: &GlobalContext, file: &str) -> CargoResult<String> {
    secret_env::secret_at(&gctx.cargo_home().as_path_unlocked().join(file))
}

/// Where the cache is and how to reach it.
struct Cache<'a> {
    /// As buck2 takes it.
    address: &'a str,
    tls: bool,
    /// From [`CACHE_CA_ENV`]: absolute, as buck2 reads it from its project.
    ca: Option<PathBuf>,
    /// On this machine, where what limits it is each connection's
    /// throughput, not the network.
    local: bool,
}

/// Checks the cache address: fails early, and helpfully, if nothing is
/// listening there, and refuses to send a build over the network in the clear.
///
/// What comes back from the cache is linked into the build, so an
/// unauthenticated cache on another host is as good as running its code.
fn check_cache<'a>(gctx: &GlobalContext, address: &'a str) -> CargoResult<Option<Cache<'a>>> {
    if address == CACHE_OFF {
        return Ok(None);
    }
    let Some((scheme, host)) = address.split_once("://") else {
        bail!("{CACHE_ENV} is `{address}`; expected `grpc://host:port` or `grpcs://host:port`");
    };
    let tls = match scheme {
        "grpcs" => true,
        "grpc" => false,
        _ => bail!("{CACHE_ENV} is `{address}`; expected a `grpc://` or `grpcs://` address"),
    };
    let addrs: Vec<_> = host
        .to_socket_addrs()
        .map(Iterator::collect)
        .unwrap_or_default();
    let local = !addrs.is_empty() && addrs.iter().all(|a| a.ip().is_loopback());
    if !tls && !local && gctx.get_env(CACHE_INSECURE_ENV).is_err() {
        bail!(
            "refusing to use the build cache at `{address}` without TLS\n\
             note: it is not on this machine, and what it returns is linked into the build\n\
             help: use a `grpcs://` address, or set {CACHE_INSECURE_ENV}=1 to accept the risk"
        );
    }
    let ca = match gctx.get_env_os(CACHE_CA_ENV) {
        None => None,
        Some(_) if !tls => bail!(
            "{CACHE_CA_ENV} is set, but {CACHE_ENV} `{address}` is not TLS\n\
             note: a CA checks a server's certificate, and a `grpc://` server sends none\n\
             help: use a `grpcs://` address, or unset {CACHE_CA_ENV}"
        ),
        Some(ca) => {
            let ca = gctx.cwd().join(ca);
            if !ca.is_file() {
                bail!(
                    "{CACHE_CA_ENV} is `{}`, which is not a file\n\
                     help: point it at a PEM file of the CAs to trust",
                    ca.display()
                );
            }
            Some(ca)
        }
    };
    let timeout = Duration::from_secs(2);
    if !addrs
        .iter()
        .any(|a| TcpStream::connect_timeout(a, timeout).is_ok())
    {
        bail!(
            "no build cache is listening on `{address}`\n\
             note: the buck2 backend expects a REAPI cache such as bazel-remote\n\
             help: start one, or point {CACHE_ENV} at it (for example {DEFAULT_CACHE})"
        );
    }
    // buck2 takes no `grpcs` scheme ("you should omit it"): `tls` says it.
    let address = if tls { host } else { address };
    Ok(Some(Cache {
        address,
        tls,
        ca,
        local,
    }))
}

/// buck2's project: in the target directory, out of the workspace's way. One
/// a profile, as cargo has a directory of its own for each: they build nothing
/// in common, and buck2 runs no two builds at once whose files differ.
fn project_dir(runner: &BuildRunner<'_, '_>) -> PathBuf {
    let target_dir = runner.bcx.ws.target_dir();
    let profile = runner.bcx.profiles.get_dir_name();
    target_dir.as_path_unlocked().join(PROJECTS).join(profile)
}

/// Refuses a link where bargo writes its project: one that came with the
/// checkout would send bargo's and buck2's writes anywhere. bargo's own links
/// are in `.bargo/bin`, which is not looked in.
fn refuse_links(project: &Path) -> CargoResult<()> {
    let refuse = |path: &Path| -> CargoResult<()> {
        let kind = match std::fs::metadata(path).is_ok_and(|m| m.is_dir()) {
            true => "directory",
            false => "file",
        };
        bail!(
            "`{}` is a link, not a {kind} bargo made\n\
             note: bargo writes its project there, so a link sends the writes elsewhere; \
             it may have come with the checkout\n\
             help: remove the link, and bargo makes its own {kind}",
            path.display()
        )
    };
    for dir in [
        action::projects(project).to_owned(),
        project.to_owned(),
        project.join(".bargo"),
        project.join(".bargo/platforms"),
    ] {
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if meta.is_symlink() {
            return refuse(&dir);
        }
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_symlink() {
                return refuse(&entry.path());
            }
        }
    }
    Ok(())
}

/// Lets a confined action on Windows write its outputs and temporary files
/// (see `restricted`), and finds MSVC for it.
#[cfg(windows)]
fn let_actions_reach(runner: &BuildRunner<'_, '_>, project: &Path) -> CargoResult<()> {
    let restriction = restricted::restriction()?;
    for &(device, mask) in restricted::DEVICES {
        if !restricted::grant_device(&restriction, device, mask)? {
            runner.bcx.gctx.shell().warn(format!(
                "bargo could not let its confined actions use `{device}`, which only an \
                 administrator may grant: an action that needs it fails"
            ))?;
        }
    }
    // Held while bargo runs, which is as long as the build's actions do.
    std::mem::forget(restricted::rustc_errors(&restriction)?);
    let temp = restricted::temp_dir();
    paths::create_dir_all(&temp)?;
    for dir in [project.join("buck-out"), temp] {
        restricted::grant(&restriction, &dir)?;
        restricted::label_low(&dir)?;
    }
    write_msvc(runner, project)
}

/// MSVC's environment for each target this build links for, as a developer
/// prompt (`vcvars`) sets it, for [`action::MSVC_FILE`]. Found here, out of
/// the container, as rustc finds it: Visual Studio is found through COM,
/// which a container cannot reach, and rustc then takes any `link.exe` on
/// `PATH`, such as Git's.
#[cfg(windows)]
fn write_msvc(runner: &BuildRunner<'_, '_>, project: &Path) -> CargoResult<()> {
    let data = &runner.bcx.target_data;
    let host = data.short_name(&CompileKind::Host).to_owned();
    let mut file = action::Msvc {
        host,
        ..Default::default()
    };
    for kind in runner.bcx.all_kinds.iter().chain([&CompileKind::Host]) {
        let triple = data.short_name(kind);
        let Some(tool) = find_msvc_tools::find_tool(triple, "link.exe") else {
            continue;
        };
        let ours: Vec<PathBuf> = runner
            .bcx
            .gctx
            .get_env_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        let mut env = BTreeMap::new();
        for (key, value) in tool.env() {
            let (Some(key), Some(value)) = (key.to_str(), value.to_str()) else {
                continue;
            };
            if key.eq_ignore_ascii_case("PATH") {
                // Only what it adds: the action has its own.
                let added = std::env::split_paths(value).filter(|dir| !ours.contains(dir));
                let added = std::env::join_paths(added)?;
                env.insert("PATH".to_owned(), added.to_string_lossy().into_owned());
            } else {
                env.insert(key.to_owned(), value.to_owned());
            }
        }
        // Tells rustc's and `cc`'s search to take the tools on `PATH`.
        let vc = tool.path().ancestors().find(|dir| dir.ends_with("VC"));
        let vc = vc.unwrap_or(tool.path());
        env.insert("VCINSTALLDIR".to_owned(), format!("{}\\", vc.display()));
        file.targets.insert(triple.to_owned(), env);
    }
    let file = toml::to_string(&file).context("failed to serialize MSVC's environment")?;
    paths::write_if_changed(project.join(action::MSVC_FILE), file)?;
    Ok(())
}

/// Writes the buck2 project into `project`.
fn write_project(
    runner: &BuildRunner<'_, '_>,
    project: &Path,
    cache: Option<&Cache<'_>>,
    graph: &Value,
) -> CargoResult<()> {
    let root = runner.bcx.ws.root();
    let buckconfig = project.join(".buckconfig");
    let config = format!(
        "{GENERATED}\
         [cells]\n\
         root = .\n\
         \n\
         [buildfile]\n\
         name = {BUILDFILE}\n\
         \n\
         [buck2]\n\
         # buck2 lowers its daemon to QoS utility on macOS by default, which\n\
         # under load slows each compiler 1.4-1.75x; cargo does not lower them.\n\
         macos_qos_class = skip_lowering\n\
         # buck2's default watcher, on macOS, takes its own writes in\n\
         # buck-out for a missed change at the root, and drops all it knew:\n\
         # every no-op build analysed every target again. Set on every system\n\
         # alike: the project holds only bargo's generated files, the unit\n\
         # graph the largest, quick to hash on each build.\n\
         file_watcher = fs_hash_crawler\n\
         # buck2 reads file_watcher only when its daemon starts, and does not\n\
         # restart one started with another; it does for this. Bump it when\n\
         # file_watcher changes.\n\
         daemon_buster = 1\n\
         # buck2's daemon otherwise lingers 4 days after its last command,\n\
         # one per checkout built. Half an hour spans an edit-build loop;\n\
         # after it the next build starts a daemon, a second or two.\n\
         daemon_idle_timeout_s = 1800\n\
         \n\
         [project]\n\
         ignore = buck-out\n\
         \n\
         [build]\n\
         execution_platforms = root//.bargo/platforms:cache\n\
         \n\
         [bargo]\n\
         cache = {on}\n",
        on = cache.is_some(),
    );
    let config = match cache {
        None => config,
        Some(Cache {
            address,
            tls,
            ca,
            local,
        }) => {
            // buck2's defaults are 100 connections of 100 requests each; a
            // cache on this machine moves more over more, narrower connections.
            let connections = if *local {
                "max_connections = 400\n\
                 max_concurrency_per_connection = 25\n"
            } else {
                ""
            };
            format!(
                "{config}\n\
                 [buck2_re_client]\n\
                 action_cache_address = {address}\n\
                 cas_address = {address}\n\
                 engine_address = {address}\n\
                 tls = {tls}\n\
                 capabilities = false\n\
                 {connections}{ca}",
                ca = match ca {
                    Some(ca) => format!("tls_ca_certs = {}\n", utf8(ca)?),
                    None => String::new(),
                },
            )
        }
    };
    let units = serde_json::to_string_pretty(graph)? + "\n";

    let fresh = !buckconfig.exists();
    paths::create_dir_all(project.join("buck-out"))?;
    let exe = action::runner().context("no bargo binary to run buck2's actions")?;
    link_wrapper(project, exe)?;
    paths::create_dir_all(project.join(".bargo/platforms"))?;
    // Unchanged files are left alone so the buck2 daemon keeps its state.
    paths::write_if_changed(&buckconfig, config)?;
    // buck2 takes the outermost `.buckconfig` as its root; this marker stops
    // the search here, as the workspace may be a buck2 project of its own.
    paths::write_if_changed(project.join(".buckroot"), "")?;
    paths::write_if_changed(project.join(BUILDFILE), BUILD_FILE)?;
    paths::write_if_changed(project.join(".bargo").join(BUILDFILE), GENERATED)?;
    paths::write_if_changed(project.join(".bargo/rules.bzl"), RULES)?;
    let platforms = project.join(".bargo/platforms");
    paths::write_if_changed(platforms.join(BUILDFILE), PLATFORM_BUILD_FILE)?;
    paths::write_if_changed(project.join(".bargo/platforms/defs.bzl"), PLATFORM)?;
    paths::write_if_changed(project.join(".bargo/units.json"), units)?;
    paths::write_if_changed(project.join(action::WORKSPACE_FILE), utf8(root)?)?;
    let shell = shell_path(runner.bcx.gctx);
    paths::write_if_changed(
        project.join(action::PATH_FILE),
        action::path_file_bytes(&shell),
    )?;
    let home = runner.bcx.gctx.get_env_os("HOME").unwrap_or_default();
    paths::write_if_changed(
        project.join(action::HOME_FILE),
        action::path_file_bytes(home),
    )?;
    // The compiler itself: `RUSTC` may name a program that runs `rustc`, which
    // must not find itself. Failing that, a bare name, as cargo runs it, is
    // what the shell's PATH finds.
    let sysroot = &runner.bcx.target_data.info(CompileKind::Host).sysroot;
    let compiler = sysroot.join("bin").join("rustc");
    let rustc = &runner.bcx.rustc().path;
    let rustc = match rustc.parent() {
        _ if action::is_executable(&compiler) => compiler,
        Some(dir) if dir.as_os_str().is_empty() => rustc
            .to_str()
            .and_then(|name| action::find_tool(name, &shell))
            .unwrap_or_else(|| rustc.clone()),
        _ => std::path::absolute(rustc)?,
    };
    let rustc = action::path_file_bytes(rustc.as_os_str());
    paths::write_if_changed(project.join(action::RUSTC_FILE), rustc)?;
    #[cfg(target_os = "macos")]
    xcrun::fill_cache(runner.bcx.gctx, project)?;
    match runner.bcx.gctx.get_env(CONFINE_ENV).unwrap_or_default() {
        "off" => {}
        "" | "on" => {
            let warning = match action::unconfinable() {
                Some(action::Unconfined::Wholly(why)) => Some(format!(
                    "actions run unconfined: {why}\n\
                     note: a build script or proc macro can then use the network, and \
                     write outside the build\n\
                     help: build with {CONFINE_ENV}=off to say that is intended, and \
                     silence this"
                )),
                Some(action::Unconfined::Partly { why, help }) => {
                    let said = runner
                        .bcx
                        .gctx
                        .cargo_home()
                        .as_path_unlocked()
                        .join(PARTLY_SAID);
                    // Windows' is no news after the first build: said once a machine.
                    let once = cfg!(windows);
                    (!once || !said.exists()).then(|| {
                        if once && let Err(err) = paths::write(&said, why.as_bytes()) {
                            // Said again next build, then.
                            tracing::debug!("{err:#}");
                        }
                        format!("actions run only partly confined: {why}\nhelp: {help}")
                    })
                }
                None => None,
            };
            if let Some(warning) = warning {
                runner.bcx.gctx.shell().warn(warning)?;
            }
        }
        other => bail!(
            "{CONFINE_ENV}={other} is not a setting\n\
             help: use `on`, the default, or `off` to let actions use the network \
             and write anywhere"
        ),
    }
    #[cfg(windows)]
    if runner.bcx.gctx.get_env(CONFINE_ENV).unwrap_or_default() != "off" {
        let_actions_reach(runner, project)?;
    }
    if !WITNESS.is_empty() {
        paths::write_if_changed(project.join(seal::WITNESS_LIB), WITNESS)?;
    }
    if fresh {
        // `cargo clean` removed the project from under a buck2 daemon, which
        // then refuses to build: its working directory is gone.
        let _ = Command::new("buck2")
            .arg("kill")
            .current_dir(project)
            .output();
    }
    Ok(())
}

/// What buck2 built for a unit, as paths relative to buck2's project.
#[derive(Default)]
struct Outputs {
    /// The output directory, if it was asked for.
    out: Option<String>,
    /// What the tool wrote to stderr.
    stderr: Option<String>,
}

/// Maps each unit name to its outputs, from buck2's build report.
fn read_report(report: &Path) -> CargoResult<BTreeMap<String, Outputs>> {
    let text = paths::read(report)?;
    let report: Value = serde_json::from_str(&text)
        .with_context(|| format!("failed to parse `{}`", report.display()))?;
    let mut outputs = BTreeMap::new();
    let results = report["results"]
        .as_object()
        .context("build report has no `results`")?;
    for (target, result) in results {
        let name = target.rsplit(':').next().unwrap_or(target);
        let path = |key: &str| result["outputs"][key][0].as_str().map(str::to_owned);
        outputs.insert(
            name.to_owned(),
            Outputs {
                out: path("DEFAULT"),
                stderr: path("stderr"),
            },
        );
    }
    Ok(outputs)
}

/// The `-C` value that has a linked output name its objects from the directory
/// after it. The action takes it, and the `-C` before it, out for one kept here.
const OBJECT_PREFIX: &str = "link-arg=-Wl,-oso_prefix,";

/// How a unit's debug info is kept on an Apple target, where by default
/// (`-C split-debuginfo=unpacked`) it stays in the object files a linked
/// output names by path, rather than being copied in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AppleDebugInfo {
    /// Not linked, or not for an Apple target.
    None,
    /// Linked: its objects are named relative to where the action ran, so no
    /// checkout's path is in an output that is cached.
    Relative,
    /// An executable: as [`Self::Relative`], and with a `.dSYM` of its own,
    /// which the wrapper makes (`--dsym`). One from the cache then needs
    /// neither the checkout that linked it nor its dependencies' objects to
    /// be debugged. Not rustc's `packed`: its `dsymutil` runs single-threaded.
    Packed,
}

fn apple_debug_info(runner: &BuildRunner<'_, '_>, unit: &Unit, script: bool) -> AppleDebugInfo {
    let target = runner.bcx.target_data.short_name(&unit.kind);
    let test = unit.mode.is_rustc_test();
    let links = unit.target.kind().requires_upstream_objects() || test;
    if script || unit.mode.is_doc() || unit.mode.is_check() || !links || !target.contains("-apple-")
    {
        return AppleDebugInfo::None;
    }
    let library = matches!(
        unit.target.kind(),
        TargetKind::Lib(_) | TargetKind::ExampleLib(_)
    );
    if library && !test {
        AppleDebugInfo::Relative
    } else {
        AppleDebugInfo::Packed
    }
}

/// Copies a directory, such as a `.dSYM` bundle, file by file.
fn copy_dir(from: &Path, to: &Path) -> CargoResult<()> {
    if to.exists() {
        paths::remove_dir_all(to)?;
    }
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry?;
        let dst = to.join(entry.path().strip_prefix(from)?);
        if entry.file_type().is_dir() {
            paths::create_dir_all(&dst)?;
        } else {
            paths::copy(entry.path(), &dst)?;
        }
    }
    Ok(())
}

/// Copies a root unit's files from buck2's output to cargo's paths.
///
/// Copies rather than links: buck2 owns its outputs and may replace them.
fn uplift(runner: &BuildRunner<'_, '_>, unit: &Unit, out: &Path) -> CargoResult<()> {
    for output in runner.outputs(unit)?.iter() {
        if output.flavor == FileFlavor::Unremap {
            // Describes how cargo's paths were trimmed: cargo's to write,
            // not rustc's, as the job queue does before running rustc.
            let mut content = Vec::new();
            trim_paths::write_unremap_file(&mut content, runner, unit)?;
            for dst in [Some(&output.path), output.hardlink.as_ref()]
                .into_iter()
                .flatten()
            {
                paths::create_dir_all(dst.parent().expect("an output is in a directory"))?;
                paths::write_atomic(dst, &content)?;
            }
            continue;
        }
        let Some(file_name) = output.path.file_name() else {
            continue;
        };
        let built = out.join(file_name);
        if !built.is_file() {
            continue;
        }
        for dst in [Some(&output.path), output.hardlink.as_ref()]
            .into_iter()
            .flatten()
        {
            if let Some(parent) = dst.parent() {
                paths::create_dir_all(parent)?;
            }
            if dst.exists() {
                paths::remove_file(dst)?;
            }
            paths::copy(&built, dst)?;
            // An executable's debug info, packed for an Apple target:
            // `foo.dSYM` beside `foo`, as cargo puts it.
            let dsym = dsym_of(&built);
            let beside = dsym_of(dst);
            // Of the program that was here before.
            if beside.is_symlink() {
                paths::remove_file(&beside)?;
            } else if beside.is_dir() {
                paths::remove_dir_all(&beside)?;
            }
            if !dsym.is_dir() {
                continue;
            }
            if dst == &output.path {
                copy_dir(&dsym, &beside)?;
            } else {
                // A link, as cargo makes: 1.101 cannot replace a directory.
                paths::link_or_copy(dsym_of(&output.path), &beside)?;
            }
        }
    }
    Ok(())
}

fn dsym_of(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".dSYM");
    PathBuf::from(name)
}

/// Prints cargo's closing status line, worded as the job queue words it.
fn finished(runner: &BuildRunner<'_, '_>) {
    let profile = runner.bcx.profiles.base_profile();
    let opt = if profile.opt_level.as_str() == "0" {
        "unoptimized"
    } else {
        "optimized"
    };
    let debuginfo = match profile.debuginfo.into_inner() {
        TomlDebugInfo::Full => " + full debuginfo",
        TomlDebugInfo::Limited
        | TomlDebugInfo::LineTablesOnly
        | TomlDebugInfo::LineDirectivesOnly => " + partial debuginfo",
        TomlDebugInfo::None => "",
    };
    let elapsed = util::elapsed(runner.bcx.gctx.invocation_instant().elapsed());
    // Linked to the docs where the terminal supports it, as the job queue does.
    let link =
        runner.bcx.gctx.shell().err_hyperlink(
            "https://doc.rust-lang.org/cargo/reference/profiles.html#default-profiles",
        );
    let message = format!(
        "{link}`{}` profile [{opt}{debuginfo}]{link:#} target(s) in {elapsed}",
        runner.bcx.build_config.requested_profile
    );
    // It doesn't really matter if this fails.
    let _ = runner.bcx.gctx.shell().status("Finished", message);
}

fn utf8(path: &Path) -> CargoResult<&str> {
    path.to_str()
        .with_context(|| format!("path `{}` is not UTF-8", path.display()))
}
