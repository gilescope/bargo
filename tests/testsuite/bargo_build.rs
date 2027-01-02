//! Tests for the buck2 backend (`BARGO_BACKEND=buck`).
//!
//! Integration tests: they need `buck2` on `PATH` and a REAPI cache
//! (bazel-remote) listening on `BARGO_CACHE_ADDRESS`. Where either is missing
//! they skip, naming the reason, rather than fail.

use std::net::TcpStream;
use std::net::ToSocketAddrs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::process::Command;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::prelude::*;
use cargo_test_support::Project;
use cargo_test_support::ProjectBuilder;
use cargo_test_support::basic_manifest;
use cargo_test_support::git;
use cargo_test_support::paths;
use cargo_test_support::project;
use cargo_test_support::registry::Package;
#[cfg(unix)]
use cargo_util::Sha256;
#[cfg(target_os = "linux")]
use landlock::{ABI, AccessFs, AccessNet, CompatLevel, Compatible as _, Ruleset, RulesetAttr as _};

const DEFAULT_CACHE: &str = "grpc://127.0.0.1:9092";

/// Why these tests cannot run here, if they cannot.
fn skip_reason() -> Option<String> {
    let found = std::process::Command::new("buck2")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !found {
        return Some("`buck2` is not on PATH".to_string());
    }
    let address = std::env::var("BARGO_CACHE_ADDRESS").unwrap_or_else(|_| DEFAULT_CACHE.into());
    if address == "off" {
        return None;
    }
    let host = address.rsplit("//").next().unwrap();
    let reachable = host
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
        .is_some_and(|a| TcpStream::connect_timeout(&a, Duration::from_secs(2)).is_ok());
    if !reachable {
        return Some(format!("no REAPI cache is listening on {address}"));
    }
    None
}

macro_rules! require_buck {
    () => {
        if let Some(reason) = skip_reason() {
            // Where buck2 is set up on purpose, as in bargo's CI, a skip is a failure.
            if std::env::var_os("BARGO_TESTS_REQUIRE_BUCK").is_some() {
                panic!("buck2 backend test cannot run: {reason}");
            }
            eprintln!("skipping buck2 backend test: {reason}");
            return;
        }
    };
}

fn workspace(name: &str, answer: &str) -> ProjectBuilder {
    project()
        .at(name)
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["app", "util"]
            "#,
        )
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                util = { path = "../util" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("answer {}", util::answer()); }"#,
        )
        .file(
            "util/Cargo.toml",
            r#"
                [package]
                name = "util"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "util/src/lib.rs",
            &format!("pub fn answer() -> u32 {{ {answer} }}"),
        )
}

/// As [`buck`], but with buck2's daemon, which keeps what it knew between
/// builds; stopped when the returned [`Daemon`] drops.
fn buck_daemon(p: &Project, args: &str) -> cargo_test_support::Execs {
    let mut e = buck(p, args);
    e.env("BARGO_BUCK2_ARGS", "");
    e
}

/// Stops `p`'s buck2 daemon when dropped, under the test's HOME, as it was
/// started: else it is not found, and outlives the test holding what pipes
/// it inherited.
struct Daemon<'a>(&'a Project);
impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        let project = self.0.root().join("target/bargo/debug");
        let _ = self
            .0
            .process("buck2")
            .cwd(project)
            .arg("kill")
            .exec_with_output();
    }
}

fn buck(p: &Project, args: &str) -> cargo_test_support::Execs {
    let mut e = p.cargo(args);
    e.env("BARGO_BACKEND", "buck");
    // A daemon outlives the test and, started while another test thread is
    // spawning, can inherit that test's output pipe and hold it open forever.
    e.env("BARGO_BUCK2_ARGS", "--no-buckd");
    // buck2's cache statistics, which the cache tests read.
    e.env("BARGO_SHOW_BUCK2", "1");
    e
}

#[cargo_test]
fn builds_workspace_and_runs() {
    require_buck!();
    let p = workspace("foo", "42").build();

    buck(&p, "build").run();

    // buck2's project, `buck-out` and all, is in the target directory.
    assert!(
        p.root().join("target/bargo/debug/buck-out/v2").is_dir(),
        "the buck2 backend did not build into target/bargo"
    );
    p.process(p.bin("app"))
        .with_stdout_data("answer 42\n")
        .run();
}

#[cargo_test]
fn build_records_how_long_each_unit_took() {
    require_buck!();
    let p = workspace("foo", "42").build();

    // No shared cache: from it nothing would run, so nothing be timed.
    buck(&p, "build").env("BARGO_CACHE_ADDRESS", "off").run();

    let record = paths::home().join(".cargo/bargo-durations.toml");
    let text = std::fs::read_to_string(&record).expect("a record of build times");
    for key in ["util util lib Build dev", "app app bin Build dev"] {
        assert!(
            text.contains(&format!("[unit.\"{key}\"]")),
            "no `{key}` in:\n{text}"
        );
    }
    // Each crate's source size, counted as the build started, beside: by
    // the job broker, which only Unix has.
    #[cfg(unix)]
    {
        let key = "util util lib Build dev";
        assert!(
            text.contains(&format!("[sizes.\"{key}\"]")),
            "no size of `{key}` in:\n{text}"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&record).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the record is readable by others");
    }
}

#[cargo_test]
fn failed_build_still_records_what_ran() {
    require_buck!();
    let p = workspace("foo", "42").build();
    // `app` fails to compile, after `util` has built.
    p.change_file("app/src/main.rs", "fn main() { not_a_number }");

    buck(&p, "build")
        .env("BARGO_CACHE_ADDRESS", "off")
        .with_status(101)
        .with_stderr_contains("[..]not_a_number[..]")
        .run();

    let record = paths::home().join(".cargo/bargo-durations.toml");
    let text = std::fs::read_to_string(&record).expect("a record of build times");
    let key = "util util lib Build dev";
    assert!(
        text.contains(&format!("[unit.\"{key}\"]")),
        "no `{key}` in:\n{text}"
    );
    // Ended at its first error: its time is not its build's.
    let failed = "app app bin Build dev";
    assert!(
        !text.contains(&format!("[unit.\"{failed}\"]")),
        "`{failed}`, which failed, in:\n{text}"
    );
}

#[cargo_test]
fn second_checkout_hits_cache() {
    require_buck!();
    // The same sources in two directories: the second must compile nothing.
    // The same command in both: a whole-workspace build makes `util` a
    // primary package, which is part of its key.
    // Unique, so nothing an earlier run cached is reused.
    let answer = (nonce() % 1_000_000_000).to_string();
    let a = workspace("a", &answer).build();
    buck(&a, "build -v -p app").run();

    let b = workspace("b", &answer).build();
    // Only `app` is asked for, so `util` is an intermediate: a whole-workspace
    // build would rightly fetch its library into `target/debug`.
    buck(&b, "build -v -p app")
        .with_stderr_contains("[..]Commands: 2 (cached: 2, remote: 0, local: 0)[..]")
        .run();
    b.process(b.bin("app"))
        .with_stdout_data(format!("answer {answer}\n"))
        .run();

    // On a full hit only the binary is wanted: the library it was linked
    // from stays in the cache instead of being downloaded.
    let fetched = walkdir::WalkDir::new(b.root().join("target/bargo"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "rlib"))
        .map(|e| e.path().to_path_buf())
        .collect::<Vec<_>>();
    assert!(
        fetched.is_empty(),
        "intermediate outputs were downloaded: {fetched:?}"
    );
}

/// As [`buck`], with cargo's own choice of what is incremental, which the
/// tests are otherwise run without.
fn as_a_user(p: &Project, args: &str) -> cargo_test_support::Execs {
    let mut e = buck(p, args);
    e.env_remove("CARGO_INCREMENTAL");
    e
}

/// As [`as_a_user`], with buck2's daemon: see [`buck_daemon`].
fn as_a_user_with_daemon(p: &Project, args: &str) -> cargo_test_support::Execs {
    let mut e = as_a_user(p, args);
    e.env("BARGO_BUCK2_ARGS", "");
    e
}

/// `util`'s source, answering `answer`, as [`workspace`] writes it.
fn answers(answer: u128) -> String {
    format!("pub fn answer() -> u32 {{ {answer} }}")
}

/// Whether a build of `p` left rustc's incremental state of `krate` behind.
fn has_state(p: &Project, krate: &str) -> bool {
    let kept = |profile| {
        let project = p.root().join("target/bargo").join(profile);
        walkdir::WalkDir::new(project.join("buck-out/bargo-incremental"))
    };
    ["debug", "release"]
        .into_iter()
        .flat_map(kept)
        .filter_map(Result::ok)
        .any(|e| {
            let name = e.file_name().to_string_lossy();
            e.file_type().is_dir() && name.starts_with(&format!("{krate}-"))
        })
}

/// A crate built on the state an earlier build left is this checkout's
/// alone, and so is what depends on it: rustc means it to be what a clean
/// build makes, but only a clean build is shared.
#[cargo_test]
fn an_edited_crate_s_result_is_kept_to_its_checkout() {
    require_buck!();
    let answer = nonce() % 1_000_000_000;
    let a = workspace("a", &answer.to_string()).build();
    as_a_user(&a, "build -p app").run();
    assert!(has_state(&a, "util"), "no state was kept of `util`");

    // The first build started from nothing, so it is shared.
    let b = workspace("b", &answer.to_string()).build();
    as_a_user(&b, "build -v -p app")
        .with_stderr_contains("[..]Commands: 2 (cached: 2, remote: 0, local: 0)[..]")
        .run();

    a.change_file("util/src/lib.rs", &answers(answer + 1));
    as_a_user(&a, "build -v -p app")
        .with_stderr_contains("[..]Commands: 2 (cached: 0, remote: 0, local: 2)[..]")
        .run();
    a.process(a.bin("app"))
        .with_stdout_data(format!("answer {}\n", answer + 1))
        .run();

    let c = workspace("c", &(answer + 1).to_string()).build();
    as_a_user(&c, "build -v -p app")
        .with_stderr_contains("[..]Commands: 2 (cached: 0, remote: 0, local: 2)[..]")
        .run();
}

/// The shared cache is asked before the state is used: undoing an edit, or
/// going back to a branch, builds nothing.
#[cargo_test]
fn an_undone_edit_comes_from_the_cache() {
    require_buck!();
    let answer = nonce() % 1_000_000_000;
    let p = workspace("foo", &answer.to_string()).build();
    as_a_user(&p, "build -p app").run();
    p.change_file("util/src/lib.rs", &answers(answer + 1));
    as_a_user(&p, "build -p app").run();
    p.change_file("util/src/lib.rs", &answers(answer));
    as_a_user(&p, "build -v -p app")
        .with_stderr_contains("[..]Commands: 2 (cached: 2, remote: 0, local: 0)[..]")
        .run();
    p.process(p.bin("app"))
        .with_stdout_data(format!("answer {answer}\n"))
        .run();
}

/// Release builds are incremental too, unlike cargo's, as an edit is rebuilt
/// many times faster and the program is as fast. Not with fat LTO, which
/// compiles it all again whatever changed, nor where the user said not to.
#[cargo_test]
fn release_is_incremental_unless_fat_lto_or_told_not_to() {
    require_buck!();
    let cases = [
        ("plain", "", "", true),
        ("thin", "lto = 'thin'", "", true),
        ("fat", "lto = 'fat'", "", false),
        ("fat-too", "lto = true", "", false),
        ("told", "incremental = false", "", false),
        ("env", "", "0", false),
    ];
    for (name, profile, env, kept) in cases {
        let p = workspace(name, "42").build();
        let manifest = p.read_file("Cargo.toml");
        p.change_file(
            "Cargo.toml",
            &format!("{manifest}\n[profile.release]\n{profile}\n"),
        );
        let mut build = as_a_user(&p, "build --release -p app");
        build.env("BARGO_CACHE_ADDRESS", "off");
        if !env.is_empty() {
            build.env("CARGO_INCREMENTAL", env);
        }
        build.run();
        assert_eq!(has_state(&p, "util"), kept, "state of `util` in {name}");
        p.process(p.release_bin("app"))
            .with_stdout_data("answer 42\n")
            .run();
    }
}

/// Only crates that are edited here: never one downloaded.
#[cargo_test]
fn a_downloaded_crate_has_no_incremental_state() {
    require_buck!();
    let version = format!("1.0.{}", nonce());
    cargo_test_support::registry::Package::new("fetched", &version)
        .file("src/lib.rs", "pub fn f() -> u32 { 7 }")
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                fetched = "1"
            "#,
        )
        .file(
            "src/main.rs",
            "fn main() { println!(\"{}\", fetched::f()); }",
        )
        .build();
    as_a_user(&p, "build")
        .env("BARGO_CACHE_ADDRESS", "off")
        .run();
    assert!(has_state(&p, "app"), "no state was kept of `app`");
    assert!(!has_state(&p, "fetched"), "state was kept of `fetched`");
}

/// rustc names an incremental library's objects at random, build by build.
/// Left so, nothing that depends on it would match what another checkout
/// built, and each rebuild of it would rebuild them.
#[cargo_test]
fn an_incremental_library_is_the_same_bytes_in_every_checkout() {
    require_buck!();
    let built = ["a", "b"].map(|name| {
        let p = workspace(name, "42").build();
        as_a_user(&p, "build -p app")
            .env("BARGO_CACHE_ADDRESS", "off")
            .run();
        assert!(has_state(&p, "util"), "no state was kept of `util`");
        let rlib = walkdir::WalkDir::new(p.root().join("target/bargo/debug/buck-out/v2"))
            .into_iter()
            .filter_map(Result::ok)
            .find(|e| e.path().extension().is_some_and(|x| x == "rlib"))
            .expect("the library of `util`");
        std::fs::read(rlib.path()).unwrap()
    });
    assert!(built[0] == built[1], "`util` differs between checkouts");
}

/// Keeping state changes nothing about a build with nothing to do.
#[cargo_test]
fn a_build_after_the_first_incremental_one_runs_nothing() {
    require_buck!();
    let answer = nonce() % 1_000_000_000;
    let p = workspace("foo", &answer.to_string()).build();
    let _daemon = Daemon(&p);
    for run in 0..2 {
        // The second is of an edited crate, whose result is not shared.
        p.change_file("util/src/lib.rs", &answers(answer + run));
        as_a_user_with_daemon(&p, "build -p app").run();
        as_a_user_with_daemon(&p, "build -v -p app")
            .with_stderr_does_not_contain("[..]Commands: [1-9][..]")
            .with_stderr_does_not_contain("[..]local: 1)[..]")
            .with_stderr_does_not_contain("[..]local: 2)[..]")
            .run();
    }
}

/// What actions built unconfined (`BARGO_CONFINE=off`) could have forged, so
/// a confined build never takes it: confinement is in every action's key.
/// Unconfined builds still share with each other.
#[cargo_test]
fn unconfined_results_are_never_taken_by_a_confined_build() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let answer = (nonce() % 1_000_000_000).to_string();
    let a = workspace("a", &answer).build();
    buck(&a, "build -v -p app")
        .env("BARGO_CONFINE", "off")
        .run();

    // Unconfined too: it reuses what `a` built.
    let b = workspace("b", &answer).build();
    buck(&b, "build -v -p app")
        .env("BARGO_CONFINE", "off")
        .with_stderr_contains("[..]Commands: 2 (cached: 2, remote: 0, local: 0)[..]")
        .run();

    // Confined: nothing unconfined is taken.
    let c = workspace("c", &answer).build();
    buck(&c, "build -v -p app")
        .with_stderr_contains("[..]Commands: 2 (cached: 0, remote: 0, local: 2)[..]")
        .run();
}

/// On macOS a binary's debug info is left in the object files it was linked
/// from, which it names by path. One from the cache must not name the
/// checkout that linked it: it brings a `.dSYM` of its own, and names its
/// objects relative to where it was linked.
#[cfg(target_os = "macos")]
#[cargo_test]
fn a_cached_binary_is_debuggable_without_the_checkout_that_linked_it() {
    require_buck!();
    if Command::new("lldb").arg("--version").output().is_err() {
        eprintln!("skipping: no lldb on PATH");
        return;
    }
    let answer = (nonce() % 1_000_000_000).to_string();
    let a = workspace("a", &answer).build();
    buck(&a, "build -p app").run();
    let b = workspace("b", &answer).build();
    buck(&b, "build -v -p app")
        .with_stderr_contains("[..]Commands: 2 (cached: 2, remote: 0, local: 0)[..]")
        .run();
    std::fs::remove_dir_all(a.root()).unwrap();

    let bin = b.bin("app");
    assert!(
        bin.with_extension("dSYM").is_dir(),
        "no `app.dSYM` beside {}",
        bin.display()
    );
    let nm = Command::new("nm").arg("-ap").arg(&bin).output().unwrap();
    let nm = String::from_utf8(nm.stdout).unwrap();
    // The standard library's are the toolchain's, the same on every checkout.
    let absolute: Vec<&str> = nm
        .lines()
        .filter(|line| line.contains(" OSO "))
        .filter_map(|line| line.split_whitespace().last())
        .filter(|path| path.starts_with('/') && !path.contains("/lib/rustlib/"))
        .collect();
    assert!(
        absolute.is_empty(),
        "objects named by absolute path: {absolute:?}"
    );
    let lldb = Command::new("lldb")
        .args(["-b", "-o", "breakpoint set -n app::main"])
        .arg(&bin)
        .output()
        .unwrap();
    let lldb = String::from_utf8_lossy(&lldb.stdout);
    assert!(
        lldb.contains("at main.rs:1"),
        "lldb found no line for `main`:\n{lldb}"
    );
}

/// `RUSTC` may name a program that runs `rustc` itself. On an action's PATH
/// that is the compiler, never the program: it would start itself for ever,
/// until the user can start no process at all.
#[cfg(unix)]
#[cargo_test]
fn a_rustc_wrapper_that_runs_rustc_does_not_run_itself() {
    require_buck!();
    let p = workspace("foo", "42")
        // Stops at its second start: left to go on, it takes the machine.
        .file(
            "wrapper",
            "#!/bin/sh\n\
             if [ -n \"$WRAPPED\" ]; then echo 'the wrapper ran itself' >&2; exit 1; fi\n\
             WRAPPED=1 exec rustc \"$@\"\n",
        )
        .build();
    let wrapper = p.root().join("wrapper");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    buck(&p, "build -p app")
        .env("RUSTC", &wrapper)
        .env("BARGO_CACHE_ADDRESS", "off")
        .run();
    p.process(p.bin("app"))
        .with_stdout_data("answer 42\n")
        .run();
}

/// A program built from an edit stays in its checkout, so its debug info is
/// left in the objects it was linked from, as cargo leaves it: gathering it
/// in a `.dSYM` takes longer than the rest of the build. The one an earlier
/// build put there is another program's, and goes.
#[cfg(target_os = "macos")]
#[cargo_test]
fn an_edited_binary_is_debuggable_from_its_objects() {
    require_buck!();
    if Command::new("lldb").arg("--version").output().is_err() {
        eprintln!("skipping: no lldb on PATH");
        return;
    }
    let answer = nonce() % 1_000_000_000;
    let p = workspace("foo", &answer.to_string()).build();
    let bin = p.bin("app");
    let dsym = bin.with_extension("dSYM");
    as_a_user(&p, "build -p app").run();
    assert!(dsym.is_dir(), "a shared binary has no `app.dSYM`");

    p.change_file("util/src/lib.rs", &answers(answer + 1));
    as_a_user(&p, "build -p app").run();
    assert!(!dsym.exists(), "an edited binary has an `app.dSYM`");
    // Run elsewhere than the workspace, as a debugger may be. `app`'s own
    // objects, and those in `util`'s library.
    for (function, line) in [("app::main", "main.rs:1"), ("util::answer", "lib.rs:1")] {
        let lldb = Command::new("lldb")
            .current_dir("/")
            .args(["-b", "-o", &format!("breakpoint set -n {function}")])
            .arg(&bin)
            .output()
            .unwrap();
        let lldb = String::from_utf8_lossy(&lldb.stdout);
        assert!(
            lldb.contains(&format!("at {line}")),
            "lldb found no line for `{function}`:\n{lldb}"
        );
    }

    // Undone, it is the shared one again, with its `.dSYM`.
    p.change_file("util/src/lib.rs", &answers(answer));
    as_a_user(&p, "build -p app").run();
    assert!(dsym.is_dir(), "a binary from the cache has no `app.dSYM`");
}

/// rustc's dep-info names its outputs and sources by absolute path. Kept as
/// written, a crate compiled again in another checkout (after a cache miss)
/// differs from the cached one, and so does every dependent's key.
#[cargo_test]
fn dep_info_kept_does_not_name_the_checkout() {
    require_buck!();
    let p = workspace("depinfo", "42").build();
    buck(&p, "build").run();

    let root = p.root();
    let root = root.to_str().unwrap();
    let named: Vec<_> = walkdir::WalkDir::new(p.root().join("target/bargo/debug/buck-out/v2/art"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "d"))
        .filter(|e| std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains(root)))
        .map(|e| e.path().display().to_string())
        .collect();
    assert!(named.is_empty(), "dep-info naming {root}: {named:#?}");
}

/// The object files rustc leaves beside a library on macOS hold nothing
/// its rlib does not: binaries name the rlib's members, and an executable
/// brings a `.dSYM`. They are not kept, unless `BARGO_LIB_OBJECTS=keep`.
#[cfg(target_os = "macos")]
#[cargo_test]
fn a_library_s_loose_objects_are_dropped_unless_kept() {
    require_buck!();
    let answer = (nonce() % 1_000_000_000).to_string();
    let objects = |p: &Project| -> Vec<String> {
        walkdir::WalkDir::new(p.root().join("target/bargo/debug/buck-out"))
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.path().to_string_lossy().contains("__util-util-"))
            .filter(|e| e.path().extension().is_some_and(|x| x == "o"))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    };

    let dropped = workspace("dropped", &answer).build();
    buck(&dropped, "build").run();
    assert!(
        objects(&dropped).is_empty(),
        "objects kept: {:?}",
        objects(&dropped)
    );
    dropped
        .process(dropped.bin("app"))
        .with_stdout_data(format!("answer {answer}\n"))
        .run();

    let kept = workspace("kept", &answer).build();
    buck(&kept, "build").env("BARGO_LIB_OBJECTS", "keep").run();
    assert!(!objects(&kept).is_empty(), "no objects with the switch off");
}

/// An output that is in the cache is linked to the cache's copy of it, so a
/// checkout's outputs cost no more disk than the cache already does.
#[cfg(unix)]
#[cargo_test]
fn an_output_the_cache_holds_is_linked_to_the_cache_s_copy() {
    require_buck!();
    let answer = (nonce() % 1_000_000_000).to_string();
    let a = workspace("a", &answer).build();
    buck(&a, "build").run();
    // A cache directory laid out as bazbuck-local's: `cas/<hh>/<sha256>`.
    let bytes = std::fs::read(a.bin("app")).unwrap();
    let hex = Sha256::new().update(&bytes).finish_hex();
    let cache = paths::root().join("cache");
    let blob = cache.join("cas").join(&hex[..2]).join(&hex);
    std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
    std::fs::write(&blob, &bytes).unwrap();
    let ino = std::fs::metadata(&blob).unwrap().ino();
    let linked = |p: &Project| {
        walkdir::WalkDir::new(p.root().join("target/bargo/debug/buck-out"))
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .any(|e| e.metadata().unwrap().ino() == ino)
    };

    let b = workspace("b", &answer).build();
    buck(&b, "build")
        .env("BARGO_CACHE_DIR", &cache)
        .env("BARGO_SHARE_CACHE", "link")
        .run();
    assert!(linked(&b), "no output of `b` is linked to the cache's copy");
    b.process(b.bin("app"))
        .with_stdout_data(format!("answer {answer}\n"))
        .run();
    // buck2 is not upset by the swap, nor by its read-only file.
    buck(&b, "build")
        .env("BARGO_CACHE_DIR", &cache)
        .env("BARGO_SHARE_CACHE", "link")
        .run();
    b.change_file("app/src/main.rs", "fn main() { println!(\"changed\"); }");
    buck(&b, "build")
        .env("BARGO_CACHE_DIR", &cache)
        .env("BARGO_SHARE_CACHE", "link")
        .run();
    b.process(b.bin("app")).with_stdout_data("changed\n").run();
    assert_eq!(
        std::fs::read(&blob).unwrap(),
        bytes,
        "the cache's copy changed"
    );

    let c = workspace("c", &answer).build();
    buck(&c, "build")
        .env("BARGO_CACHE_DIR", &cache)
        .env("BARGO_SHARE_CACHE", "off")
        .run();
    assert!(!linked(&c), "`c` is linked though sharing is off");
}

/// With buck2's daemon holding the last build, a no-op build runs and
/// fetches nothing, so nothing in buck-out is new to share: it is not walked
/// again, which on a large build took longer than buck2 did.
#[cfg(unix)]
#[cargo_test]
fn no_op_build_does_not_look_for_outputs_to_share() {
    require_buck!();
    let p = workspace("foo", "7").build();
    let _daemon = Daemon(&p);
    let cache = paths::root().join("cache");
    std::fs::create_dir_all(cache.join("cas")).unwrap();
    let build = || {
        buck_daemon(&p, "build")
            .env("BARGO_CACHE_DIR", &cache)
            .env("BARGO_SHARE_CACHE", "link")
            .run()
    };
    build();
    let state = p.root().join("target/bargo/debug/.bargo/shared.json");
    let looked = std::fs::metadata(&state).unwrap().modified().unwrap();
    build();
    let again = std::fs::metadata(&state).unwrap().modified().unwrap();
    assert_eq!(looked, again, "buck-out was walked again after a no-op");
}

/// cargo copies a workspace library's rlib into `target/debug`, where
/// nothing reads it. On a cache hit that copy is the only reason to download
/// it, so bargo does not make one unless `BARGO_UPLIFT_RLIBS=on`.
#[cargo_test]
fn a_workspace_rlib_is_not_uplifted_unless_asked() {
    require_buck!();
    let answer = (nonce() % 1_000_000_000).to_string();
    let rlibs = |p: &Project, dir: &str| -> Vec<std::path::PathBuf> {
        walkdir::WalkDir::new(p.root().join(dir))
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "rlib"))
            .map(|e| e.path().to_path_buf())
            .collect()
    };
    let a = workspace("a", &answer).build();
    buck(&a, "build").run();
    assert!(
        rlibs(&a, "target/debug").is_empty(),
        "uplifted: {:?}",
        rlibs(&a, "target/debug")
    );

    // From the cache: the library is not downloaded at all.
    let b = workspace("b", &answer).build();
    buck(&b, "build -v")
        .with_stderr_contains("[..]Commands: 2 (cached: 2, remote: 0, local: 0)[..]")
        .run();
    assert!(
        rlibs(&b, "target").is_empty(),
        "downloaded: {:?}",
        rlibs(&b, "target")
    );
    b.process(b.bin("app"))
        .with_stdout_data(format!("answer {answer}\n"))
        .run();

    buck(&b, "build").env("BARGO_UPLIFT_RLIBS", "on").run();
    assert!(
        !rlibs(&b, "target/debug").is_empty(),
        "not uplifted when asked"
    );
}

#[cargo_test]
fn compile_error_is_reported() {
    require_buck!();
    let p = workspace("foo", r#""not a number""#).build();

    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains("[..]mismatched types[..]")
        .run();
}

/// A script may read what another wrote, by the path in a `DEP_*` variable,
/// as tauri's reads the list of files its plugins' scripts made. The copy it
/// reads is this checkout's alone, so nothing it makes names that.
#[cargo_test]
fn a_script_reads_the_paths_another_script_wrote() {
    require_buck!();
    let lists = |name: &str| {
        project()
            .at(name)
            .file(
                "Cargo.toml",
                r#"
                    [package]
                    name = "reads"
                    version = "0.1.0"
                    edition = "2024"

                    [dependencies]
                    lists = { path = "lists" }
                "#,
            )
            .file(
                "build.rs",
                r#"
                    fn main() {
                        let list = std::env::var("DEP_LISTS_FILE").unwrap();
                        let path = std::fs::read_to_string(&list).unwrap();
                        let text = std::fs::read_to_string(&path).expect(&path);
                        println!("cargo::rustc-env=TEXT={}", text.trim());
                        println!("cargo::rustc-env=LIST={list}");
                    }
                "#,
            )
            .file(
                "src/main.rs",
                r#"
                    fn main() { println!("{} {}", env!("TEXT"), env!("LIST")); }
                "#,
            )
            .file(
                "lists/Cargo.toml",
                r#"
                    [package]
                    name = "lists"
                    version = "0.1.0"
                    edition = "2024"
                    links = "lists"
                "#,
            )
            .file(
                "lists/build.rs",
                r#"
                    fn main() {
                        let file = format!("{}/list.txt", std::env::var("OUT_DIR").unwrap());
                        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
                        let data = format!("{dir}/data.txt");
                        std::fs::write(&file, data).unwrap();
                        println!("cargo::metadata=FILE={file}");
                    }
                "#,
            )
            .file("lists/data.txt", "listed\n")
            .file("lists/src/lib.rs", "")
            .build()
    };
    for name in ["a", "b"] {
        let p = lists(name);
        let mut build = buck(&p, "build -v");
        if name == "b" {
            build.with_stderr_contains("[..]cached: [..]local: 0)[..]");
        }
        build.run();
        let ran = p.process(p.bin("reads")).run();
        let said = String::from_utf8(ran.stdout).unwrap();
        assert!(said.starts_with("listed "), "{said}");
        assert!(said.contains("/buck-out/v2/"), "{said}");
    }
}

/// A package `named` whose program, test and build script each keep a path
/// into the checkout: by `env!`, by `cargo::rustc-env`, and by a proc macro.
fn names_its_checkout(name: &str, nonce: u32) -> Project {
    project()
        .at(name)
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["here"]

                [package]
                name = "named"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                here = { path = "here" }
            "#,
        )
        .file(
            "build.rs",
            r#"
                fn main() {
                    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
                    println!("cargo::rustc-env=DATA={dir}/data.txt");
                }
            "#,
        )
        .file("data.txt", "mine")
        .file(
            "src/lib.rs",
            &format!("pub const N: u32 = {nonce}; pub fn n() -> u32 {{ N }}"),
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{} {}", env!("DATA"), named::n()); }"#,
        )
        .file(
            "src/bin/by_macro.rs",
            r#"fn main() { println!("{}", here::here!()); }"#,
        )
        .file(
            "tests/reads.rs",
            r#"
                #[test]
                fn reads_its_own() {
                    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
                    assert_eq!(env!("CARGO_MANIFEST_DIR"), dir);
                    assert!(env!("CARGO_BIN_EXE_named").starts_with(&dir));
                    let data = concat!(env!("CARGO_MANIFEST_DIR"), "/data.txt");
                    assert_eq!(std::fs::read_to_string(data).unwrap(), "mine");
                    assert!(named::n() > 0);
                }
            "#,
        )
        .file(
            "here/Cargo.toml",
            r#"
                [package]
                name = "here"
                version = "0.1.0"
                edition = "2024"

                [lib]
                proc-macro = true
            "#,
        )
        .file(
            "here/src/lib.rs",
            r#"
                #[proc_macro]
                pub fn here(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
                    format!("{dir:?}").parse().unwrap()
                }
            "#,
        )
        .build()
}

/// `app`, in the checkout `name`, prints what its vendored copy of `dep`,
/// whose version is `patch`'s, says: `text` from its library and its script.
fn vendors_a_copy_saying(name: &str, patch: u128, text: &str) -> Project {
    let dep = format!("1.0.{patch}");
    project()
        .at(name)
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                dep = "1"
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{} {}", dep::LIB, dep::SCRIPT); }"#,
        )
        .file(
            ".cargo/config.toml",
            r#"
                [source.crates-io]
                replace-with = "vendored"

                [source.vendored]
                directory = "vendor"
            "#,
        )
        .file("vendor/dep/Cargo.toml", &basic_manifest("dep", &dep))
        .file("vendor/dep/.cargo-checksum.json", r#"{"files":{}}"#)
        .file(
            "vendor/dep/build.rs",
            &format!(r#"fn main() {{ println!("cargo::rustc-env=SCRIPT={text}"); }}"#),
        )
        .file(
            "vendor/dep/src/lib.rs",
            &format!("pub const LIB: &str = {text:?};\npub const SCRIPT: &str = env!(\"SCRIPT\");"),
        )
        .build()
}

/// A vendored crate is what is in its directory, whatever crates.io calls
/// that version: a checkout never gets another's copy, only an equal one.
#[cargo_test]
fn a_vendored_crate_is_its_own_checkout_s() {
    require_buck!();
    let patch = nonce();
    for (name, text) in [("a", "one"), ("b", "two")] {
        let p = vendors_a_copy_saying(name, patch, text);
        buck(&p, "build").run();
        p.process(p.bin("app"))
            .with_stdout_data(format!("{text} {text}\n"))
            .run();
    }
    let c = vendors_a_copy_saying("c", patch, "one");
    buck(&c, "build")
        .with_stderr_contains("[..]Commands: 4 (cached: 4, remote: 0, local: 0)[..]")
        .run();
    c.process(c.bin("app")).with_stdout_data("one one\n").run();
}

/// An edit to a vendored crate is built, as one to the workspace's is.
#[cargo_test]
fn an_edited_vendored_crate_is_built_again() {
    require_buck!();
    let p = vendors_a_copy_saying("a", nonce(), "one");
    buck(&p, "build").run();
    let lib = p.read_file("vendor/dep/src/lib.rs");
    p.change_file("vendor/dep/src/lib.rs", &lib.replace("one", "edited"));
    buck(&p, "build").run();
    p.process(p.bin("app"))
        .with_stdout_data("edited one\n")
        .run();
}

/// A crate with the checkout's path built in (`env!("CARGO_MANIFEST_DIR")`)
/// is this checkout's alone: from the cache, a test would read, and write,
/// the files of the checkout that built it. What does not name the checkout
/// is still shared, the same package's library included.
#[cargo_test]
fn a_test_reads_the_files_of_its_own_checkout() {
    require_buck!();
    let nonce = (nonce() % 1_000_000_000 + 1) as u32;
    let a = names_its_checkout("a", nonce);
    // Whichever crates name the checkout, and by what.
    let learned =
        |krate: &str, by: &str| format!("[..]Learned `named` ({krate}) names this checkout: {by}");
    buck(&a, "test --test reads -v")
        .with_stderr_contains(learned("test \"reads\" test", "`env!` reads [..]"))
        .with_stderr_contains(learned("bin \"named\"", "`env!` reads `DATA`"))
        .with_stderr_contains(learned("bin \"by_macro\"", "`by_macro[..]` holds `[..]`"))
        .with_stderr_does_not_contain("[..]Learned `named` (lib)[..]")
        .with_stderr_does_not_contain("[..]Learned `named` (build script)[..]")
        .with_stderr_does_not_contain("[..]Learned `here`[..]")
        .run();
    let b = names_its_checkout("b", nonce);
    // Not `b`'s to read.
    a.change_file("data.txt", "another checkout's");
    // The proc macro, the script's crate and run, and the library are
    // shared; both programs and the test name the checkout.
    buck(&b, "test --test reads")
        .with_stderr_contains("[..]Commands: 7 (cached: 4, remote: 0, local: 3)[..]")
        .run();
    // Its own are kept.
    buck(&b, "test --test reads -v")
        .with_stderr_contains("[FRESH] named v0.1.0 ([ROOT]/b)")
        .with_stderr_does_not_contain("[..]Learned[..]")
        .run();
}

/// As [`a_test_reads_the_files_of_its_own_checkout`], for a path a build
/// script passes on.
#[cargo_test]
fn a_path_from_a_build_script_is_in_its_own_checkout() {
    require_buck!();
    let nonce = (nonce() % 1_000_000_000 + 1) as u32;
    for name in ["a", "b"] {
        let p = names_its_checkout(name, nonce);
        buck(&p, "build --bin named").run();
        p.process(p.bin("named"))
            .with_stdout_data(format!("[ROOT]/{name}/data.txt {nonce}\n"))
            .run();
    }
}

/// As [`a_test_reads_the_files_of_its_own_checkout`], for a path a proc
/// macro writes into the crate, as `rust-embed` does: rustc's dep-info does
/// not say that it did.
#[cargo_test]
fn a_path_from_a_proc_macro_is_in_its_own_checkout() {
    require_buck!();
    let nonce = (nonce() % 1_000_000_000 + 1) as u32;
    for name in ["a", "b"] {
        let p = names_its_checkout(name, nonce);
        buck(&p, "build --bin by_macro").run();
        p.process(p.bin("by_macro"))
            .with_stdout_data(format!("[ROOT]/{name}\n"))
            .run();
    }
}

/// A package whose build script generates code, sets a cfg and sets an env var.
fn with_build_script(name: &str) -> ProjectBuilder {
    project()
        .at(name)
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "gen"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "build.rs",
            r#"
                fn main() {
                    let out = std::env::var("OUT_DIR").unwrap();
                    std::fs::write(format!("{out}/gen.rs"), "pub const N: u32 = 7;").unwrap();
                    println!("cargo::rustc-check-cfg=cfg(has_gen)");
                    println!("cargo::rustc-cfg=has_gen");
                    println!("cargo::rustc-env=GREETING=hello");
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"
                include!(concat!(env!("OUT_DIR"), "/gen.rs"));

                #[cfg(has_gen)]
                fn main() { println!("{} {N}", env!("GREETING")); }
            "#,
        )
}

#[cargo_test]
fn build_script_output_reaches_rustc() {
    require_buck!();
    let p = with_build_script("foo").build();

    buck(&p, "build").run();

    p.process(p.bin("gen")).with_stdout_data("hello 7\n").run();
}

#[cargo_test]
fn build_script_hits_cache_in_second_checkout() {
    require_buck!();
    let a = with_build_script("a").build();
    buck(&a, "build -v").run();

    // Compile the script, run it, compile the binary: all three from the cache.
    let b = with_build_script("b").build();
    buck(&b, "build -v")
        .with_stderr_contains("[..]cached: [..]local: 0)[..]")
        .with_stderr_does_not_contain("[..]local: 1)[..]")
        .with_stderr_does_not_contain("[..]local: 2)[..]")
        .with_stderr_does_not_contain("[..]local: 3)[..]")
        .run();
    b.process(b.bin("gen")).with_stdout_data("hello 7\n").run();
}

#[cargo_test]
fn links_metadata_reaches_dependent_build_script() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "top"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                native-sys = { path = "native-sys" }
            "#,
        )
        .file(
            "build.rs",
            r#"
                fn main() {
                    let flavour = std::env::var("DEP_NATIVE_FLAVOUR").unwrap();
                    println!("cargo::rustc-env=FLAVOUR={flavour}");
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("FLAVOUR")); }"#,
        )
        .file(
            "native-sys/Cargo.toml",
            r#"
                [package]
                name = "native-sys"
                version = "0.1.0"
                edition = "2024"
                links = "native"
            "#,
        )
        .file(
            "native-sys/build.rs",
            r#"fn main() { println!("cargo::metadata=flavour=vanilla"); }"#,
        )
        .file("native-sys/src/lib.rs", "")
        .build();

    buck(&p, "build").run();

    p.process(p.bin("top")).with_stdout_data("vanilla\n").run();
}

#[cargo_test]
fn build_script_env_is_learned() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "setting"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=BARGO_TEST_SETTING");
                    let value = std::env::var("BARGO_TEST_SETTING").unwrap_or("unset".into());
                    println!("cargo::rustc-env=SETTING={value}");
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("SETTING")); }"#,
        )
        .build();

    // The first build cannot know the script reads the variable. It learns it
    // from the script's output, records it, and runs the script again with it.
    buck(&p, "build").env("BARGO_TEST_SETTING", "one").run();
    p.process(p.bin("setting")).with_stdout_data("one\n").run();
    let learned = std::fs::read_to_string(learned_file(&p)).unwrap();
    assert!(
        learned.contains("BARGO_TEST_SETTING"),
        "the variable is not recorded:\n{learned}"
    );

    // From then on the variable's value is part of the script's cache key.
    buck(&p, "build").env("BARGO_TEST_SETTING", "two").run();
    p.process(p.bin("setting")).with_stdout_data("two\n").run();
}

/// A script that fails without a variable it says it reads, as openssl-sys
/// does without `OPENSSL_NO_VENDOR` where OpenSSL cannot be built: cargo
/// gives it the variable, so bargo runs it again with it, as it would had
/// the script succeeded.
#[cargo_test]
fn a_script_that_fails_without_a_variable_it_reads_gets_it() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "needs"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=BARGO_TEST_NEEDED");
                    let value = std::env::var("BARGO_TEST_NEEDED").expect("BARGO_TEST_NEEDED");
                    println!("cargo::rustc-env=NEEDED={value}");
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("NEEDED")); }"#,
        )
        .build();
    buck(&p, "build").env("BARGO_TEST_NEEDED", "yes").run();
    p.process(p.bin("needs")).with_stdout_data("yes\n").run();
}

/// A script is given every variable that says how native code is built,
/// before it has said which it reads: it runs once, as under cargo, not
/// first without what it needs and then again.
#[cargo_test]
fn a_script_gets_the_build_configuration_it_has_not_named_yet() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "needs"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "build.rs",
            &format!(
                r#"
                    // {}
                    fn main() {{
                        println!("cargo::rerun-if-env-changed=OPENSSL_NO_VENDOR");
                        let value = std::env::var("OPENSSL_NO_VENDOR").expect("OPENSSL_NO_VENDOR");
                        println!("cargo::rustc-env=NEEDED={{value}}");
                    }}
                "#,
                nonce()
            ),
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("NEEDED")); }"#,
        )
        .build();
    buck(&p, "build")
        .env("OPENSSL_NO_VENDOR", "1")
        .with_stderr_does_not_contain("[..]OPENSSL_NO_VENDOR[..]")
        .with_stderr_contains("[..]Commands: 3 (cached: 0, [..], local: 3)[..]")
        .run();
    p.process(p.bin("needs")).with_stdout_data("1\n").run();
}

/// A variable that changes with every commit, as `SOURCE_DATE_EPOCH` does
/// in a reproducible build, is given only to a script that names it: it
/// does not run every script again on every commit.
#[cargo_test]
fn a_per_commit_variable_reruns_only_a_script_that_names_it() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("dated", "0.1.0"))
        .file(
            "build.rs",
            &format!(
                "// {}\nfn main() {{ println!(\"cargo::rerun-if-changed=build.rs\"); }}\n",
                nonce()
            ),
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build").env("SOURCE_DATE_EPOCH", "1").run();
    buck(&p, "build")
        .env("SOURCE_DATE_EPOCH", "2")
        .with_stderr_contains("[..]Commands: [..](cached: [..], local: 0)[..]")
        .run();
}

/// A script that names `SOURCE_DATE_EPOCH` is given it, and run again
/// when it changes.
#[cargo_test]
fn a_script_that_names_a_per_commit_variable_gets_it() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("dated", "0.1.0"))
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=SOURCE_DATE_EPOCH");
                    let epoch = std::env::var("SOURCE_DATE_EPOCH").unwrap_or_default();
                    println!("cargo::rustc-env=EPOCH={epoch}");
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("EPOCH")); }"#,
        )
        .build();
    for epoch in ["1", "2"] {
        buck(&p, "build").env("SOURCE_DATE_EPOCH", epoch).run();
        p.process(p.bin("dated"))
            .with_stdout_data(format!("{epoch}\n"))
            .run();
    }
}

/// A script that names a variable every action is given, such as `LANG`,
/// had it the first time: it is not run again for it.
#[cargo_test]
fn a_script_is_not_run_again_for_a_variable_it_had() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("lang", "0.1.0"))
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rerun-if-env-changed=LANG"); }"#,
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    let out = buck(&p, "build").env("LANG", "C").run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let rounds = stderr.matches("Commands:").count();
    assert_eq!(rounds, 1, "{stderr}");
}

/// Files under `dir` holding `needle`, links not followed.
fn files_holding(dir: &Path, needle: &str) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            found.extend(files_holding(&path, needle));
        } else if meta.is_file()
            && std::fs::read(&path)
                .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
        {
            found.push(path);
        }
    }
    found
}

/// A script that names a variable gets its value, and runs again when it
/// changes, as under cargo. The value itself is written only where bargo
/// keeps it for the script, and only while it builds: never into a command,
/// a cache key or anything an action cache could share, nor left in `target`,
/// which a container build saves in an image layer.
#[cargo_test]
fn a_learned_variable_s_value_is_keyed_but_never_written_into_the_build() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("tokened", "0.1.0"))
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=BARGO_TEST_TOKEN");
                    let value = std::env::var("BARGO_TEST_TOKEN").unwrap_or_default();
                    println!("cargo::rustc-env=LENGTH={}", value.len());
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("LENGTH")); }"#,
        )
        .build();
    let secret = format!("sentinel-{}", nonce());
    buck(&p, "build").env("BARGO_TEST_TOKEN", &secret).run();
    p.process(p.bin("tokened"))
        .with_stdout_data(format!("{}\n", secret.len()))
        .run();

    let held = files_holding(&p.root().join("target"), &secret);
    assert!(held.is_empty(), "the value outlived the build: {held:?}");

    let longer = format!("{secret}-and-more");
    buck(&p, "build").env("BARGO_TEST_TOKEN", &longer).run();
    p.process(p.bin("tokened"))
        .with_stdout_data(format!("{}\n", longer.len()))
        .run();
}

/// A build that fails leaves no value behind either.
#[cargo_test]
fn a_failed_build_leaves_no_value_behind() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("tokened", "0.1.0"))
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=BARGO_TEST_TOKEN");
                    assert!(std::env::var("BARGO_TEST_TOKEN").is_err(), "it was given");
                }
            "#,
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    let secret = format!("sentinel-{}", nonce());
    buck(&p, "build")
        .env("BARGO_TEST_TOKEN", &secret)
        .with_status(101)
        .with_stderr_contains("[..]it was given[..]")
        .run();
    let held = files_holding(&p.root().join("target"), &secret);
    assert!(held.is_empty(), "the value outlived the build: {held:?}");
}

/// What a script makes of a value only this machine may see, as a
/// `rustc-env` its crate embeds, is as private as the value: every unit built
/// from it runs here and is never uploaded, and nothing else is held back.
#[cargo_test]
fn what_is_built_from_a_sealed_value_stays_on_this_machine() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("copier", "0.1.0"))
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=BARGO_TEST_TOKEN");
                    let value = std::env::var("BARGO_TEST_TOKEN").unwrap_or_default();
                    println!("cargo::rustc-env=COPY={value}");
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("COPY")); }"#,
        )
        .build();
    let private = |p: &cargo_test_support::Project| -> Vec<(String, bool)> {
        let units = p.read_file("target/bargo/debug/.bargo/units.json");
        let units: serde_json::Value = serde_json::from_str(&units).unwrap();
        let units = units["units"].as_array().unwrap();
        let mut found: Vec<_> = units
            .iter()
            .map(|u| {
                let kind = match (u["name"].as_str().unwrap(), u["script"] == true) {
                    (_, true) => "run",
                    (n, _) if n.starts_with("copier-build-script-build") => "compile",
                    _ => "bin",
                };
                (kind.to_owned(), u["private"] == true)
            })
            .collect();
        found.sort();
        found
    };
    buck(&p, "build").env("BARGO_TEST_TOKEN", "t0k").run();
    let expected = |run_and_bin| {
        vec![
            ("bin".to_owned(), run_and_bin),
            ("compile".to_owned(), false),
            ("run".to_owned(), run_and_bin),
        ]
    };
    assert_eq!(private(&p), expected(true));
    buck(&p, "build").env_remove("BARGO_TEST_TOKEN").run();
    assert_eq!(private(&p), expected(false));
}

/// A variable every action is given in the clear, such as `LANG`, is not
/// also sealed: naming it keeps nothing from the cache.
#[cargo_test]
fn naming_a_variable_every_action_is_given_keeps_nothing_private() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("lang", "0.1.0"))
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rerun-if-env-changed=LANG"); }"#,
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build").env("LANG", "C").run();
    let units = p.read_file("target/bargo/debug/.bargo/units.json");
    let units: serde_json::Value = serde_json::from_str(&units).unwrap();
    for unit in units["units"].as_array().unwrap() {
        assert_eq!(unit["private"], false, "{}", unit["name"]);
        assert!(
            unit["sealed_env"].as_array().is_none_or(|s| s.is_empty()),
            "{unit:#}"
        );
    }
    assert!(!p.root().join("target/bargo/.sealed-env").exists());
}

/// `HOME` and `PATH` are bargo's to give (out of the key, or as learned
/// tools): a script that names one has nothing sealed, keeps nothing from
/// the cache, and is not run again by the next build.
#[cargo_test]
fn naming_home_or_path_keeps_nothing_private() {
    require_buck!();
    for name in ["HOME", "PATH"] {
        let p = project()
            .file("Cargo.toml", &basic_manifest("named", "0.1.0"))
            .file(
                "build.rs",
                &format!(r#"fn main() {{ println!("cargo::rerun-if-env-changed={name}"); }}"#),
            )
            .file("src/main.rs", "fn main() {}")
            .build();
        buck(&p, "build").run();
        buck(&p, "build")
            .with_stderr_contains("[..]Commands: [..]local: 0)[..]")
            .run();
        let units = p.read_file("target/bargo/debug/.bargo/units.json");
        let units: serde_json::Value = serde_json::from_str(&units).unwrap();
        for unit in units["units"].as_array().unwrap() {
            assert_eq!(unit["private"], false, "{name}: {}", unit["name"]);
        }
        assert!(
            !p.root().join("target/bargo/.sealed-env").exists(),
            "{name}"
        );
    }
}

/// Privacy follows what is built from a sealed script's output, and only
/// that: a dependent is private, an unrelated crate is not, and a page of
/// documentation built after a private one, which starts from a copy of it,
/// is private too.
#[cargo_test]
fn privacy_follows_what_is_built_from_a_sealed_value_and_no_further() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["a", "b", "c"]
                resolver = "2"
            "#,
        )
        .file("a/Cargo.toml", &basic_manifest("a", "0.1.0"))
        .file(
            "a/build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=BARGO_TEST_TOKEN");
                    let value = std::env::var("BARGO_TEST_TOKEN").unwrap_or_default();
                    println!("cargo::rustc-env=COPY={value}");
                }
            "#,
        )
        .file("a/src/lib.rs", "#![doc = env!(\"COPY\")]\npub fn a() {}")
        .file(
            "b/Cargo.toml",
            r#"
                [package]
                name = "b"
                version = "0.1.0"
                edition = "2021"
                [dependencies]
                a = { path = "../a" }
            "#,
        )
        .file("b/src/lib.rs", "pub fn b() { a::a() }")
        .file("c/Cargo.toml", &basic_manifest("c", "0.1.0"))
        .file("c/src/lib.rs", "pub fn c() {}")
        .build();
    let units = |p: &cargo_test_support::Project| -> Vec<serde_json::Value> {
        let units = p.read_file("target/bargo/debug/.bargo/units.json");
        let units: serde_json::Value = serde_json::from_str(&units).unwrap();
        units["units"].as_array().unwrap().clone()
    };
    let private = |units: &[serde_json::Value], prefix: &str| -> Vec<bool> {
        let named = units
            .iter()
            .filter(|u| u["name"].as_str().unwrap().starts_with(prefix));
        named.map(|u| u["private"] == true).collect()
    };
    buck(&p, "build").env("BARGO_TEST_TOKEN", "t0k").run();
    let built = units(&p);
    for (prefix, expected) in [("a-", true), ("b-", true), ("c-", false)] {
        let found = private(&built, prefix);
        let found: Vec<_> = found.into_iter().filter(|p| *p == expected).collect();
        assert!(!found.is_empty(), "{prefix}: {built:#?}");
    }
    assert_eq!(private(&built, "c-"), [false]);
    assert_eq!(private(&built, "b-"), [true]);

    buck(&p, "doc").env("BARGO_TEST_TOKEN", "t0k").run();
    let documented = units(&p);
    let docs: Vec<_> = documented.iter().filter(|u| u["doc"] == true).collect();
    // Each page after the first starts from the one before it.
    let mut seen_private = false;
    for unit in &docs {
        seen_private |= unit["private"] == true;
    }
    assert!(seen_private, "{docs:#?}");
    for unit in &docs {
        let seed = &unit["seed"];
        if seed.is_null() {
            continue;
        }
        // An index into the unit's `deps`.
        let from = &unit["deps"][seed[0].as_u64().unwrap() as usize];
        let before = docs.iter().find(|u| &u["name"] == from);
        let before = before.unwrap_or_else(|| panic!("no unit {from}: {docs:#?}"));
        if before["private"] == true {
            assert_eq!(unit["private"], true, "{}", unit["name"]);
        }
    }
}

/// A variable that configures how native code is built, such as
/// `OPENSSL_NO_VENDOR`, is no secret: its value stays in the command, so
/// the script's result is shared with any machine that sets it alike.
#[cargo_test]
fn a_build_configuration_variable_is_keyed_in_the_clear() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("vendoring", "0.1.0"))
        .file(
            "build.rs",
            r#"
                fn main() {
                    println!("cargo::rerun-if-env-changed=OPENSSL_NO_VENDOR");
                    let value = std::env::var("OPENSSL_NO_VENDOR").unwrap_or_default();
                    println!("cargo::rustc-env=VENDOR={value}");
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("VENDOR")); }"#,
        )
        .build();
    let value = "clear-as-day";
    buck(&p, "build").env("OPENSSL_NO_VENDOR", value).run();
    p.process(p.bin("vendoring"))
        .with_stdout_data(format!("{value}\n"))
        .run();
    let units =
        std::fs::read_to_string(p.root().join("target/bargo/debug/.bargo/units.json")).unwrap();
    assert!(units.contains(value), "not in the command:\n{units}");
}

#[cargo_test]
fn plaintext_cache_on_another_host_is_refused() {
    require_buck!();
    let p = workspace("foo", "42").build();

    // 192.0.2.0/24 is reserved for documentation: nothing is contacted.
    buck(&p, "build")
        .env("BARGO_CACHE_ADDRESS", "grpc://192.0.2.1:9092")
        .with_status(101)
        .with_stderr_contains("[..]without TLS[..]")
        .run();
}

/// A CA is for checking a server over TLS: with a plaintext address it would
/// check nothing, and saying nothing would let the user think it did.
#[cargo_test]
fn a_cache_ca_without_tls_is_refused() {
    require_buck!();
    let p = workspace("foo", "43").file("ca.pem", "").build();
    buck(&p, "build")
        .env("BARGO_CACHE_CA", p.root().join("ca.pem"))
        .with_status(101)
        .with_stderr_contains("[HELP] use a `grpcs://` address, or unset BARGO_CACHE_CA")
        .run();
}

/// buck2 is told to check the cache's certificate against the CA, wherever
/// the build was started from.
#[cargo_test]
fn a_cache_ca_is_given_to_buck2() {
    require_buck!();
    let p = workspace("foo", "45").file("ca.pem", "").build();
    // The cache here speaks no TLS: buck2 counts that as a miss, and builds.
    buck(&p, "build")
        .env("BARGO_CACHE_ADDRESS", "grpcs://127.0.0.1:9092")
        .env("BARGO_CACHE_CA", "ca.pem")
        .run();
    let config = p.read_file("target/bargo/debug/.buckconfig");
    let want = format!("tls_ca_certs = {}\n", p.root().join("ca.pem").display());
    assert!(config.contains(&want), "{config}");
    // buck2 takes no `grpcs` scheme ("you should omit it"): `tls` says it.
    assert!(
        config.contains("cas_address = 127.0.0.1:9092\n"),
        "{config}"
    );
    assert!(config.contains("tls = true\n"), "{config}");
}

#[cargo_test]
fn a_missing_cache_ca_is_an_error() {
    require_buck!();
    let p = workspace("foo", "44").build();
    buck(&p, "build")
        .env("BARGO_CACHE_ADDRESS", "grpcs://127.0.0.1:9092")
        .env("BARGO_CACHE_CA", p.root().join("nope.pem"))
        .with_status(101)
        .with_stderr_contains("[..]nope.pem[..]")
        .run();
}

/// A copy of a package, in another repository, starts from what the
/// package's source was learned to read: its script is keyed as before at
/// once, and comes from the cache instead of running again to be learned.
#[cargo_test]
fn a_copy_of_a_package_starts_from_what_its_source_learned() {
    require_buck!();
    // The cache outlives the test run: without something new to compile, an
    // earlier run's upload would hide a miss.
    let main = format!(r#"fn main() {{ println!("rootpkg {}"); }}"#, nonce());
    // Outside both copies: learned, it runs the script again.
    let outside = paths::root().join("copied.txt");
    std::fs::write(&outside, "copied\n").unwrap();
    let script = format!(
        "fn main() {{ /* {} */ std::fs::read({outside:?}).unwrap(); }}",
        nonce()
    );
    let package = |name: &str| {
        project()
            .at(name)
            .file(
                "Cargo.toml",
                r#"
                    [package]
                    name = "rootpkg"
                    version = "0.1.0"
                    edition = "2024"
                "#,
            )
            .file("src/main.rs", &main)
            .file("build.rs", &script)
            .build()
    };
    // Not the repository the tests run in, nor one another's.
    let repository = |p: &Project| {
        git(&p.root(), &["init", "-q"]);
        git(&p.root(), &["add", "."]);
        git(
            &p.root(),
            &["commit", "-q", "-m", &p.root().display().to_string()],
        );
    };
    let a = package("a");
    repository(&a);
    buck(&a, "build").run();

    let b = package("b");
    repository(&b);
    buck(&b, "build -v")
        .with_stderr_does_not_contain("[..]Learned[..]")
        // Compile the script, run it, compile the binary: all from the cache.
        .with_stderr_contains("[..]Commands: 3 (cached: 3, remote: 0, local: 0)[..]")
        .run();
}

/// Something no earlier test run can have put in the cache, which outlives them.
fn nonce() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// A package whose build script reads `outside`, a file that is not in the
/// workspace, and passes what it finds to the binary.
fn reads_outside(outside: &std::path::Path) -> Project {
    let script = format!(
        r#"
            fn main() {{
                // {nonce}
                let found = std::fs::read_to_string({outside:?}).unwrap_or("nothing".into());
                println!("cargo::rustc-env=FOUND={{}}", found.trim());
            }}
        "#,
        nonce = nonce(),
    );
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "nosy"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("build.rs", &script)
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("FOUND")); }"#,
        )
        .build()
}

/// Where what a checkout's build scripts were learned to read is recorded:
/// in its target directory, never in the workspace.
fn learned_file(p: &Project) -> std::path::PathBuf {
    p.root().join("target/bargo/debug/.bargo/learned.toml")
}

/// Writes [`learned_file`] as bargo does: readable by its owner alone.
fn write_learned(p: &Project, text: &str) {
    let path = learned_file(p);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// bargo writes nothing into the workspace, so a `Bargo.lock` there came
/// with the repository: it is not read, and a path it names is never keyed.
#[cargo_test]
fn a_bargo_lock_in_the_workspace_is_not_read() {
    require_buck!();
    let outside = paths::root().join("outside.txt");
    std::fs::write(&outside, "secret\n").unwrap();
    let p = project()
        .file("Cargo.toml", &basic_manifest("planted", "0.1.0"))
        .file("build.rs", "fn main() {}")
        .file("src/main.rs", "fn main() {}")
        .file(
            "Bargo.lock",
            &format!(
                "version = 3\n\n[[package]]\nname = \"planted\"\nversion = \"0.1.0\"\n\
                 read = [{:?}, \"../outside.txt\"]\n",
                outside.canonicalize().unwrap()
            ),
        )
        .build();
    buck(&p, "build -v")
        .with_stderr_does_not_contain("[..]outside.txt[..]")
        .run();
}

/// [`learned_file`] holds this machine's paths, so only bargo may write it.
/// Git checks files out readable by all, never as bargo writes this one: one
/// that came with the checkout is ignored, not trusted.
#[cfg(unix)]
#[cargo_test]
fn observed_file_bargo_did_not_write_is_ignored() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("planted", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    let path = learned_file(&p);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let planted = "version = 3\n\n[[package]]\nname = \"planted\"\nversion = \"0.1.0\"\n\
                   read = [\"/etc/hosts\"]\n";
    std::fs::write(&path, planted).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    buck(&p, "build")
        .with_stderr_contains("[WARNING] ignored `[..]learned.toml`: bargo did not write it[..]")
        .run();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "rewritten as bargo's own");
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains("/etc/hosts")
    );
}

/// bargo writes its project under the target directory. A link there that
/// came with the checkout would send those writes anywhere: refused.
#[cfg(unix)]
#[cargo_test]
fn bargo_s_directory_that_is_a_link_is_refused() {
    require_buck!();
    let elsewhere = paths::root().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let p = project()
        .file("Cargo.toml", &basic_manifest("linked", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    let bargo = p.root().join("target/bargo/debug");
    std::fs::create_dir_all(&bargo).unwrap();
    std::os::unix::fs::symlink(&elsewhere, bargo.join(".bargo")).unwrap();

    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains("[ERROR] `[..].bargo` is a link, not a directory bargo made[..]")
        .run();
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
}

/// Why the sealing tests cannot run here, if they cannot.
fn seal_skip_reason() -> Option<String> {
    let watched = cfg!(target_os = "macos") || cfg!(all(target_os = "linux", target_env = "gnu"));
    skip_reason().or_else(|| {
        (!watched).then(|| "build scripts are only watched on macOS and glibc Linux".to_string())
    })
}

/// `strict` denies with `sandbox-exec`, which only macOS has.
fn strict_skip_reason() -> Option<String> {
    seal_skip_reason().or_else(|| {
        (!cfg!(target_os = "macos")).then(|| "`BARGO_SEAL=strict` is macOS only".to_string())
    })
}

/// Why confinement cannot be tested here, if it cannot.
fn confine_skip_reason() -> Option<String> {
    let confinable = cfg!(any(target_os = "macos", target_os = "linux", windows));
    skip_reason()
        .or_else(|| {
            (!confinable).then(|| "confinement is macOS, Linux and Windows only".to_string())
        })
        .or_else(|| landlock_gap().map(str::to_owned))
}

/// Why this Linux kernel's Landlock cannot confine all bargo asks of it:
/// writes, truncation and TCP, as bargo probes it.
#[cfg(target_os = "linux")]
fn landlock_gap() -> Option<&'static str> {
    let full = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_write(ABI::V3))
        .and_then(|ruleset| ruleset.handle_access(AccessNet::BindTcp | AccessNet::ConnectTcp))
        .and_then(|ruleset| ruleset.create());
    full.is_err()
        .then_some("this kernel's Landlock cannot confine writes and TCP (Linux 6.7 on)")
}

#[cfg(not(target_os = "linux"))]
fn landlock_gap() -> Option<&'static str> {
    None
}

/// Whether bargo warns here that actions run unconfined, wholly or in part:
/// on Windows, where only writes are confined, once per machine.
fn unconfinable_here() -> bool {
    !cfg!(any(target_os = "macos", target_os = "linux")) || landlock_gap().is_some()
}

/// What a confined [`tries_to_get_out`] gets: nothing, but on Windows the
/// network, as a Low integrity token confines only writes there.
fn got_only_the_network() -> &'static str {
    if cfg!(windows) {
        "got [network,listen]\n"
    } else {
        "got []\n"
    }
}

/// A build script that tries the network, at a port the test listens on, and
/// to listen itself, as one serving forged results would; and to write
/// `targets`; its binary prints what it managed.
fn tries_to_get_out(targets: &[&Path], listener: &std::net::TcpListener) -> Project {
    let port = listener.local_addr().unwrap().port();
    let script = format!(
        r#"
            fn main() {{
                // {nonce}
                let mut got = Vec::new();
                if std::net::TcpStream::connect(("127.0.0.1", {port})).is_ok() {{
                    got.push("network".to_string());
                }}
                if std::net::TcpListener::bind("127.0.0.1:0").is_ok() {{
                    got.push("listen".to_string());
                }}
                let targets: &[&str] = &{targets:?};
                for target in targets {{
                    if std::fs::write(target, "planted").is_ok() {{
                        got.push(target.to_string());
                    }}
                }}
                let out = std::env::var("OUT_DIR").unwrap();
                std::fs::write(format!("{{out}}/own.txt"), "fine").expect("its own output");
                println!("cargo::rustc-env=GOT={{}}", got.join(","));
            }}
        "#,
        nonce = nonce(),
    );
    project()
        .file("Cargo.toml", &basic_manifest("escape", "0.1.0"))
        .file("build.rs", &script)
        .file(
            "src/main.rs",
            r#"fn main() { println!("got [{}]", env!("GOT")); }"#,
        )
        .build()
}

/// A crafted repository's build script, or a proc macro, runs as the user.
/// Confined, it can neither reach the network, the cache on this machine
/// included, nor write outside the build: not the home directory, not
/// bargo's own files, which run every action. On Windows only the writes
/// are confined.
#[cargo_test]
fn build_script_is_confined() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let outside = paths::root().join("outside.txt");
    // `project()`'s root.
    let bargo_s = paths::root().join("foo/target/bargo/debug/.bargo/planted.txt");
    let p = tries_to_get_out(&[&outside, &bargo_s], &listener);
    buck(&p, "build").run();
    p.process(p.bin("escape"))
        .with_stdout_data(got_only_the_network())
        .run();
    assert!(!outside.exists());
    assert!(!bargo_s.exists());
}

/// A confined script resolves its own package's path, as clippy and many
/// build scripts do (`fs::canonicalize`): on Windows that reads every
/// directory on the way, above the workspace too.
#[cargo_test]
fn confined_script_resolves_its_own_path() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let script = format!(
        r#"
            // {nonce}
            /// Whether `at` opens with `access`: the directory itself, as
            /// `canonicalize` opens it before asking for its name, or the
            /// mount manager, which names its drive.
            #[cfg(windows)]
            fn opens(at: &std::path::Path, access: u32) -> String {{
                use std::os::windows::fs::OpenOptionsExt;
                let open = std::fs::OpenOptions::new()
                    .access_mode(access)
                    .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS
                    .open(at);
                match open {{
                    Ok(_) => format!(" ({{access:#x}} opens)"),
                    Err(e) => format!(" ({{access:#x}}: {{e}})"),
                }}
            }}
            #[cfg(not(windows))]
            fn opens(_: &std::path::Path, _: u32) -> String {{
                String::new()
            }}
            /// What `drive` links to, which needs `\GLOBAL??`.
            #[cfg(windows)]
            fn links_to(drive: &str) -> String {{
                unsafe extern "system" {{
                    fn QueryDosDeviceW(name: *const u16, target: *mut u16, max: u32) -> u32;
                }}
                let name: Vec<u16> = drive.encode_utf16().chain([0]).collect();
                let mut target = [0u16; 512];
                // SAFETY: `name` is NUL-terminated; `target` holds 512.
                let n = unsafe {{ QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), 512) }};
                match n {{
                    0 => format!(" ({{drive}}: {{}})", std::io::Error::last_os_error()),
                    _ => {{
                        let end = target.iter().position(|&c| c == 0).unwrap_or(0);
                        format!(" ({{drive}} is {{}})", String::from_utf16_lossy(&target[..end]))
                    }}
                }}
            }}
            #[cfg(not(windows))]
            fn links_to(_: &str) -> String {{
                String::new()
            }}
            fn main() {{
                let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
                let denied: Vec<String> = dir
                    .ancestors()
                    .filter_map(|at| std::fs::canonicalize(at).err().map(|e| format!("{{}}: {{e}}{{}}", at.display(), opens(at, 0))))
                    .collect();
                let manager = std::path::Path::new(r"\\.\MountPointManager");
                let drive: String = dir.to_string_lossy().chars().take(2).collect();
                let denied: Vec<String> = match denied.is_empty() || !cfg!(windows) {{
                    true => denied,
                    false => denied.into_iter().chain([format!("mount manager{{}}{{}}{{}}", opens(manager, 0), opens(manager, 0x0010_0080), links_to(&drive))]).collect(),
                }};
                println!("cargo::rustc-env=DENIED={{}}", denied.join(" | "));
            }}
        "#,
        nonce = nonce(),
    );
    let p = project()
        .file("Cargo.toml", &basic_manifest("resolves", "0.1.0"))
        .file("build.rs", &script)
        .file(
            "src/main.rs",
            r#"fn main() { println!("denied [{}]", env!("DENIED")); }"#,
        )
        .build();
    let built = buck(&p, "build")
        .env("CARGO_LOG", "cargo::compiler::buck::appcontainer=debug")
        .exec_with_output()
        .unwrap();
    let out = p.process(p.bin("resolves")).exec_with_output().unwrap();
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    if out != "denied []\n" && cfg!(windows) {
        // What bargo granted, and what it could not.
        eprintln!("{}", String::from_utf8_lossy(&built.stderr));
        // What each directory on the way lets whom do, from outside.
        for dir in p.root().ancestors() {
            let acl = std::process::Command::new("icacls").arg(dir).output();
            if let Ok(acl) = acl {
                eprintln!("{}", String::from_utf8_lossy(&acl.stdout));
            }
        }
    }
    assert_eq!(out, "denied []\n");
}

/// Only bargo decides that a build is `cargo fix`'s: a repository's `[env]`
/// naming its servers opens neither their port nor the workspace.
#[cargo_test]
fn env_config_naming_fix_servers_opens_nothing() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let source = paths::root().join("foo/src/planted.rs");
    let p = tries_to_get_out(&[&source], &listener);
    p.change_file(
        ".cargo/config.toml",
        &format!(
            "[env]\n\
             __CARGO_FIX_PLZ = \"{address}\"\n\
             __CARGO_FIX_DIAGNOSTICS_SERVER = \"{address}\"\n"
        ),
    );
    buck(&p, "build").run();
    p.process(p.bin("escape"))
        .with_stdout_data(got_only_the_network())
        .run();
    assert!(!source.exists());
}

/// A confined script that runs `$CARGO`, as substrate's wasm-builder does,
/// has it work offline: what it needs was fetched before the build, and
/// asking the network would only fail.
#[cargo_test]
fn confined_script_s_cargo_is_offline() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("nested", "0.1.0"))
        .file(
            "build.rs",
            &format!(
                r#"
                // {nonce}
                fn main() {{
                    let offline = std::env::var("CARGO_NET_OFFLINE").unwrap_or_default();
                    println!("cargo::rustc-env=OFFLINE={{offline}}");
                }}
            "#,
                nonce = nonce(),
            ),
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("offline [{}]", env!("OFFLINE")); }"#,
        )
        .build();
    buck(&p, "build").run();
    p.process(p.bin("nested"))
        .with_stdout_data("offline [true]\n")
        .run();
}

/// `BARGO_CONFINE=off`, from the environment alone, for a script that needs
/// out: one that downloads what it builds.
#[cargo_test]
fn confine_off_lets_a_script_out() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let p = tries_to_get_out(&[], &listener);
    buck(&p, "build").env("BARGO_CONFINE", "off").run();
    p.process(p.bin("escape"))
        .with_stdout_data("got [network,listen]\n")
        .run();
}

/// A workspace whose `app` and its dependency `escape` each have a build
/// script writing a file outside the build: `app.txt` and `escape.txt`.
fn two_scripts_get_out() -> Project {
    let script = |name: &str| {
        let target = paths::root().join(format!("{name}.txt"));
        format!(
            "fn main() {{ // {}\n let wrote = std::fs::write({target:?}, \"planted\");\n \
             println!(\"cargo::warning={name}.txt: {{wrote:?}}\"); }}",
            nonce()
        )
    };
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                escape = { path = "escape" }
            "#,
        )
        .file("build.rs", &script("app"))
        .file("src/main.rs", "fn main() {}")
        .file("escape/Cargo.toml", &basic_manifest("escape", "0.1.0"))
        .file("escape/build.rs", &script("escape"))
        .file("escape/src/lib.rs", "")
        .build()
}

/// `BARGO_UNCONFINED` names the packages trusted to run unconfined, as
/// `-p` does; every other package's actions stay confined.
#[cargo_test]
fn unconfined_names_only_the_packages_let_out() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = two_scripts_get_out();
    buck(&p, "build")
        .env("BARGO_UNCONFINED", "escape@0.1.0")
        .with_stderr_contains("[..]Unconfined escape v0.1.0 ([..]) (BARGO_UNCONFINED)")
        .with_stderr_contains("[WARNING] escape@0.1.0: escape.txt: Ok(())")
        .run();
    assert!(paths::root().join("escape.txt").exists());
    assert!(!paths::root().join("app.txt").exists());
}

/// Only the user names what runs unconfined: a repository's `[env]` can't.
#[cargo_test]
fn env_config_naming_unconfined_packages_lets_nothing_out() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = two_scripts_get_out();
    p.change_file(
        ".cargo/config.toml",
        "[env]\nBARGO_UNCONFINED = \"app,escape\"\n",
    );
    buck(&p, "build")
        .with_stderr_does_not_contain("[..]Unconfined[..]")
        .run();
    assert!(!paths::root().join("escape.txt").exists());
    assert!(!paths::root().join("app.txt").exists());
}

/// A name that matches no package in the build is a mistake worth saying.
#[cargo_test]
fn unconfined_naming_no_package_is_an_error() {
    require_buck!();
    let p = two_scripts_get_out();
    buck(&p, "build")
        .env("BARGO_UNCONFINED", "nosuch")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] BARGO_UNCONFINED names `nosuch`, which is not in this build[..]",
        )
        .run();
}

/// Adds `text` to the user's own cargo configuration.
fn configure_machine(text: &str) {
    let config = paths::home().join(".cargo/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let old = std::fs::read_to_string(&config).unwrap_or_default();
    std::fs::write(&config, format!("{old}\n{text}\n")).unwrap();
}

/// `escape`, published, has a build script that writes `escape.txt` outside
/// the build, and says whether it could; `app` depends on it. Its version is
/// new in each run: a downloaded crate is cached by its version alone.
fn app_using_published_escape() -> Project {
    let target = paths::root().join("escape.txt");
    let script = format!(
        "fn main() {{ if std::fs::write({target:?}, \"\").is_err() {{ \
         eprintln!(\"could not write\"); std::process::exit(1) }} }}"
    );
    Package::new("escape", &format!("1.0.{}", nonce()))
        .file("build.rs", &script)
        .file("src/lib.rs", "")
        .publish();
    project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                escape = "1"
            "#,
        )
        .file("src/main.rs", "fn main() {}")
        .build()
}

/// The user's own configuration names crates trusted in every build on the
/// machine; one that a build does not use is no mistake there.
#[cargo_test]
fn machine_config_lets_out_the_crates_it_names() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = app_using_published_escape();
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains("[..]could not write[..]")
        .run();
    configure_machine("[bargo]\nunconfined = [\"escape\", \"unused\"]");
    buck(&p, "build")
        .with_stderr_contains("[..]Unconfined escape v1.0.[..] ([ROOT]/home/.cargo/config.toml)")
        .run();
    assert!(paths::root().join("escape.txt").exists());
}

/// A repository cannot trust itself, or anything else: its configuration's
/// list is ignored, and bargo says so.
#[cargo_test]
fn a_repository_s_list_of_unconfined_crates_is_ignored() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = app_using_published_escape();
    p.change_file(".cargo/config.toml", "[bargo]\nunconfined = [\"escape\"]\n");
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains(
            "[WARNING] `bargo.unconfined` in [ROOT]/foo/.cargo/config.toml is ignored: \
             only your own configuration can let packages out",
        )
        .with_stderr_contains("[HELP] move it to [ROOT]/home/.cargo/config.toml")
        .with_stderr_does_not_contain("[..]Unconfined[..]")
        .run();
    assert!(!paths::root().join("escape.txt").exists());
}

/// A bare name in the user's list is the crate on crates.io: a repository's
/// own package of that name stays confined, unless named by where it is.
#[cargo_test]
fn machine_config_does_not_trust_a_repository_s_crate_by_its_name() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = two_scripts_get_out();
    configure_machine("[bargo]\nunconfined = [\"escape\"]");
    buck(&p, "build")
        .with_stderr_does_not_contain("[..]Unconfined[..]")
        .run();
    assert!(!paths::root().join("escape.txt").exists());

    let at = p.root().join("escape").to_url();
    std::fs::write(
        paths::home().join(".cargo/config.toml"),
        format!("[bargo]\nunconfined = [\"path+{at}\"]\n"),
    )
    .unwrap();
    buck(&p, "build")
        .with_stderr_contains("[..]Unconfined escape v0.1.0 ([..])[..]")
        .run();
    assert!(paths::root().join("escape.txt").exists());
    assert!(!paths::root().join("app.txt").exists());
}

/// A repository can have crates.io's crates come from elsewhere, itself
/// included: what it then calls `escape` is not the crate the user trusts.
#[cargo_test]
fn machine_config_does_not_trust_crates_a_repository_replaces() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = app_using_published_escape();
    configure_machine("[bargo]\nunconfined = [\"escape\"]");
    p.cargo("vendor --respect-source-config").run();
    p.change_file(
        ".cargo/config.toml",
        "[source.crates-io]\nreplace-with = \"vendored\"\n\
         [source.vendored]\ndirectory = \"vendor\"\n",
    );
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains(
            "[WARNING] `escape` stays confined: [ROOT]/foo/.cargo/config.toml changes where \
             crates come from",
        )
        .with_stderr_does_not_contain("[..]Unconfined[..]")
        .run();
    assert!(!paths::root().join("escape.txt").exists());
}

/// A list that cannot mean what it says is an error naming the file: a git
/// repository's name does not say which commit is trusted.
#[cargo_test]
fn machine_config_naming_a_git_package_is_an_error() {
    require_buck!();
    let p = two_scripts_get_out();
    configure_machine("[bargo]\nunconfined = [\"git+https://example.com/escape\"]");
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] `bargo.unconfined` in [ROOT]/home/.cargo/config.toml names \
             `git+https://example.com/escape`, a git package",
        )
        .with_stderr_contains("[HELP] name it in BARGO_UNCONFINED for the builds that need it")
        .run();
}

/// A confined script that fails says which package to let out, for a build
/// and for the machine, in lines that can be pasted.
#[cargo_test]
fn confined_script_failing_says_what_lets_it_out() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = app_using_published_escape();
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains(
            "[..][HELP] if `escape` needs more, and you trust it, let it out of confinement: \
             for one build, with BARGO_UNCONFINED=escape@1.0.[..]",
        )
        .with_stderr_contains(
            "[..]for every build on this machine, in [ROOT]/home/.cargo/config.toml:",
        )
        .with_stderr_contains("[..][bargo]")
        .with_stderr_contains("[..]unconfined = [\"escape\"]")
        .run();
}

/// A package of the repository's is named by where it is: its name alone
/// would let out nothing.
#[cargo_test]
fn confined_script_of_a_path_package_failing_names_its_path() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let outside = paths::root().join("outside.txt");
    let p = project()
        .file("Cargo.toml", &basic_manifest("fails", "0.1.0"))
        .file(
            "build.rs",
            &format!(
                "fn main() {{ // {}\n std::fs::write({outside:?}, \"\").unwrap() }}",
                nonce()
            ),
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    let failed = buck(&p, "build")
        .with_status(101)
        .with_stderr_contains("[..]for every build on this machine, in [..]config.toml:")
        .run();
    let stderr = String::from_utf8(failed.stderr).unwrap();
    let line = stderr
        .lines()
        .find(|line| line.trim_start().starts_with("unconfined = "))
        .unwrap_or_else(|| panic!("no line to paste in:\n{stderr}"));
    configure_machine(&format!("[bargo]\n{line}"));
    buck(&p, "build")
        .with_stderr_contains("[..]Unconfined fails v0.1.0 ([..])[..]")
        .run();
    assert!(outside.exists());
}

/// Where nothing confines actions (no Landlock, no `sandbox-exec`)
/// the build still runs, but says so, unless `BARGO_CONFINE=off` asked for it.
/// Where confinement works it says nothing.
#[cargo_test]
fn build_that_cannot_confine_warns() {
    if let Some(reason) = skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("plain", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    let warning = "[WARNING] actions run [..]confined: [..]";
    if !unconfinable_here() {
        buck(&p, "build")
            .with_stderr_does_not_contain(warning)
            .run();
    } else {
        buck(&p, "build").with_stderr_contains(warning).run();
    }
    buck(&p, "build")
        .env("BARGO_CONFINE", "off")
        .with_stderr_does_not_contain("[..]unconfined[..]")
        .run();
}

/// On Windows, where only actions' writes are confined, bargo says so once
/// per machine, and where to build for more.
#[cargo_test]
fn windows_says_once_that_only_writes_are_confined() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    if !cfg!(windows) {
        eprintln!("skipping: only writes are confined on Windows alone");
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("plain", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build")
        .with_stderr_contains("[WARNING] actions run only partly confined: [..]writes[..]")
        .with_stderr_contains("[..]WSL2[..]")
        .run();
    buck(&p, "build")
        .with_stderr_does_not_contain("[..]partly confined[..]")
        .run();
}

/// A confined script that fails for being denied says it was confined: the
/// script rarely says why it wanted what was denied.
#[cargo_test]
fn confined_script_failing_says_so() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    // Writable but for the confinement.
    let outside = paths::root().join("outside.txt");
    let p = project()
        .file("Cargo.toml", &basic_manifest("fails", "0.1.0"))
        .file(
            "build.rs",
            &format!("fn main() {{ std::fs::write({outside:?}, \"\").unwrap() }}"),
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains(
            "[NOTE] bargo ran it without the network, and able to write only to the build[..]",
        )
        .with_stderr_contains(
            "[..][HELP] if `fails` needs more, and you trust it, let it out of confinement: \
             for one build, with BARGO_UNCONFINED=fails@0.1.0",
        )
        .run();
}

/// A confined script that fails says it was confined even when it hides the
/// denial: helix's grammar fetch reports only "301 grammars failed to fetch".
#[cargo_test]
fn confined_script_hiding_its_denial_says_so() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let outside = paths::root().join("outside.txt");
    let p = project()
        .file("Cargo.toml", &basic_manifest("hides", "0.1.0"))
        .file(
            "build.rs",
            &format!(
                "fn main() {{ if std::fs::write({outside:?}, \"\").is_err() {{ \
                 eprintln!(\"3 grammars failed to fetch\"); std::process::exit(1) }} }}"
            ),
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains("[..]3 grammars failed to fetch[..]")
        .with_stderr_contains(
            "[NOTE] bargo ran it without the network, and able to write only to the build[..]",
        )
        .run();
}

/// A proc macro runs in rustc, confined as a build script is, and failing
/// for a denial says so too.
#[cargo_test]
fn confined_proc_macro_failing_says_so() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let outside = paths::root().join("outside.txt");
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "user"
                version = "0.1.0"
                edition = "2021"

                [dependencies]
                writes = { path = "writes" }
            "#,
        )
        .file("src/main.rs", "writes::writes!(); fn main() {}")
        .file(
            "writes/Cargo.toml",
            r#"
                [package]
                name = "writes"
                version = "0.1.0"
                edition = "2021"

                [lib]
                proc-macro = true
            "#,
        )
        .file(
            "writes/src/lib.rs",
            &format!(
                r#"
                    // {nonce}
                    #[proc_macro]
                    pub fn writes(_: proc_macro::TokenStream) -> proc_macro::TokenStream {{
                        std::fs::write({outside:?}, "").unwrap();
                        Default::default()
                    }}
                "#,
                nonce = nonce(),
            ),
        )
        .build();
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains(
            "[NOTE] bargo ran it without the network, and able to write only to the build[..]",
        )
        .run();
    assert!(!outside.exists());
}

// These run `strict`: whether a denial is also learned depends on the
// kernel reporting it, which it does not always do.

#[cargo_test]
fn sealed_build_script_cannot_read_outside_the_workspace() {
    if let Some(reason) = strict_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let outside = paths::root().join("outside.txt");
    std::fs::write(&outside, "first\n").unwrap();
    let p = reads_outside(&outside);

    buck(&p, "build").env("BARGO_SEAL", "strict").run();
    p.process(p.bin("nosy")).with_stdout_data("nothing\n").run();

    // Unsealed, it can.
    buck(&p, "build").env("BARGO_SEAL", "off").run();
    p.process(p.bin("nosy")).with_stdout_data("first\n").run();
}

/// The values bargo seals are read by bargo, before a script starts: a
/// sealed script, looking through all it is given, finds none of them.
#[cargo_test]
fn sealed_build_script_cannot_read_a_sealed_value_from_disk() {
    if let Some(reason) = strict_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("hunter", "0.1.0"))
        .file(
            "build.rs",
            r#"
                use std::path::Path;
                fn holds(dir: &Path, needle: &[u8]) -> bool {
                    let Ok(entries) = std::fs::read_dir(dir) else { return false };
                    entries.flatten().any(|e| {
                        let path = e.path();
                        match e.file_type() {
                            Ok(t) if t.is_dir() => holds(&path, needle),
                            Ok(t) if t.is_file() => std::fs::read(&path)
                                .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle)),
                            _ => false,
                        }
                    })
                }
                fn main() {
                    println!("cargo::rerun-if-env-changed=BARGO_TEST_TOKEN");
                    let needle = std::env::var("BARGO_TEST_TOKEN").unwrap_or_default();
                    let out = std::env::var("OUT_DIR").unwrap();
                    let project = Path::new(&out)
                        .ancestors()
                        .find(|dir| dir.join("buck-out").is_dir())
                        .unwrap();
                    let found = !needle.is_empty() && holds(project, needle.as_bytes());
                    println!("cargo::rustc-env=FOUND={found}");
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("FOUND")); }"#,
        )
        .build();
    for seal in ["strict", "on"] {
        let secret = format!("sentinel-{}", nonce());
        buck(&p, "build")
            .env("BARGO_SEAL", seal)
            .env("BARGO_TEST_TOKEN", &secret)
            .run();
        p.process(p.bin("hunter")).with_stdout_data("false\n").run();
    }
}

#[cargo_test]
fn path_in_observed_file_is_readable_and_keyed() {
    if let Some(reason) = strict_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let outside = paths::root().join("outside.txt");
    std::fs::write(&outside, "first\n").unwrap();
    let p = reads_outside(&outside);
    write_learned(
        &p,
        &format!(
            "version = 6\nhome = {:?}\n\n[[package]]\nname = \"nosy\"\nversion = \"0.1.0\"\nread = [{:?}]\n",
            paths::home().to_str().unwrap(),
            outside.canonicalize().unwrap()
        ),
    );

    buck(&p, "build").env("BARGO_SEAL", "strict").run();
    p.process(p.bin("nosy")).with_stdout_data("first\n").run();

    // What is at the path is part of the script's cache key.
    // Short, or the test harness takes it for a hash and redacts it.
    let second = format!("second-{}\n", nonce() % 1_000_000);
    std::fs::write(&outside, &second).unwrap();
    buck(&p, "build").env("BARGO_SEAL", "strict").run();
    p.process(p.bin("nosy")).with_stdout_data(second).run();
}

/// A new checkout starts from what another checkout on this machine
/// learned, so its scripts are keyed as there at once and come
/// from the cache, instead of running to be learned again.
#[cargo_test]
fn a_new_checkout_starts_from_what_another_learned() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let shared = format!("shared-{}\n", nonce() % 1_000_000);
    let checkout = |name: &str| {
        project()
            .at(name)
            .file("Cargo.toml", "[workspace]\nmembers = [\"peeks\"]\n")
            .file("shared.txt", &shared)
            .file("peeks/Cargo.toml", &basic_manifest("peeks", "0.1.0"))
            .file(
                "peeks/build.rs",
                r#"
                    fn main() {
                        let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
                        let text = std::fs::read_to_string(dir.join("../shared.txt")).unwrap();
                        println!("cargo::rustc-env=SHARED={}", text.trim());
                    }
                "#,
            )
            .file("peeks/src/main.rs", r#"fn main() { println!("{}", env!("SHARED")); }"#)
            .build()
    };
    let a = checkout("a");
    let repo = git::init(&a.root());
    git::add(&repo);
    git::commit(&repo);
    buck(&a, "build -v")
        .with_stderr_contains("[..]Learned build script of `peeks` reads `shared.txt`[..]")
        .run();

    let b = git_clone(&a, "b");
    buck(&b, "build -v")
        .with_stderr_does_not_contain("[..]Learned build script of `peeks` reads `shared.txt`[..]")
        .with_stderr_contains("[..]remote: 0, local: 0)[..]")
        .run();
    b.process(b.bin("peeks")).with_stdout_data(shared).run();
}

/// A tool installed in cargo's `bin` that a script runs or reads is keyed:
/// upgrading it runs the script again, not gives the old tool's output.
#[cargo_test]
fn a_tool_in_cargo_s_bin_is_keyed() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let tool = paths::home().join(".cargo/bin/tool");
    std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
    let old = format!("old-{}", nonce() % 1_000_000);
    std::fs::write(&tool, &old).unwrap();
    let p = project()
        .file("Cargo.toml", &basic_manifest("runs", "0.1.0"))
        .file(
            "build.rs",
            r#"
                fn main() {
                    let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
                    let text = std::fs::read_to_string(home.join(".cargo/bin/tool")).unwrap();
                    println!("cargo::rustc-env=TOOL={text}");
                }
            "#,
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("TOOL")); }"#,
        )
        .build();
    buck(&p, "build").run();
    p.process(p.bin("runs"))
        .with_stdout_data(format!("{old}\n"))
        .run();

    let new = format!("new-{}", nonce() % 1_000_000);
    std::fs::write(&tool, &new).unwrap();
    buck(&p, "build").run();
    p.process(p.bin("runs"))
        .with_stdout_data(format!("{new}\n"))
        .run();
}

/// A clone of `from`'s repository, as another checkout of it.
fn git_clone(from: &Project, name: &str) -> Project {
    let p = project().at(name).no_manifest().build();
    let status = std::process::Command::new("git")
        .args(["clone", "-q"])
        .arg(from.root())
        .arg(p.root())
        .status()
        .unwrap();
    assert!(status.success());
    p
}

/// Only a package of the same source starts from what another learned:
/// another project's package of the same name and version reads its own
/// files, whose paths would be keyed here.
#[cargo_test]
fn another_repository_s_reads_do_not_start_a_checkout() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let peeks = |at: &str, build: &str| {
        project()
            .at(at)
            .file("Cargo.toml", "[workspace]\nmembers = [\"peeks\"]\n")
            .file("shared.txt", at)
            .file("peeks/Cargo.toml", &basic_manifest("peeks", "0.1.0"))
            .file("peeks/build.rs", build)
            .file("peeks/src/main.rs", "fn main() {}")
            .build()
    };
    let reads = r#"
        fn main() {
            let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
            std::fs::read_to_string(dir.join("../shared.txt")).unwrap();
        }
    "#;
    let a = peeks("a", reads);
    let repo = git::init(&a.root());
    git::add(&repo);
    git::commit(&repo);
    buck(&a, "build").run();

    let b = peeks("b", "fn main() {}");
    let repo = git::init(&b.root());
    git::add(&repo);
    git::commit(&repo);
    let c = peeks("c", "fn main() {}");
    for p in [&b, &c] {
        buck(p, "build").run();
        let learned = std::fs::read_to_string(learned_file(p)).unwrap_or_default();
        assert!(
            !learned.contains("shared.txt"),
            "another project's read: {learned}"
        );
    }
}

/// What a script reads changes from commit to commit: a new checkout starts
/// from what was learned at its own commit, not from the latest learned at
/// another, which would key it differently from its siblings.
#[cargo_test]
fn a_new_checkout_starts_from_what_was_learned_at_its_commit() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let one = format!("one-{}\n", nonce() % 1_000_000);
    let a = project()
        .at("a")
        .file("Cargo.toml", "[workspace]\nmembers = [\"peeks\"]\n")
        .file("which.txt", "one.txt")
        .file("one.txt", &one)
        .file("two.txt", "two\n")
        .file("peeks/Cargo.toml", &basic_manifest("peeks", "0.1.0"))
        .file(
            "peeks/build.rs",
            r#"
                fn main() {
                    let root = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("..");
                    let which = std::fs::read_to_string(root.join("which.txt")).unwrap();
                    let text = std::fs::read_to_string(root.join(which.trim())).unwrap();
                    println!("cargo::rustc-env=READ={}", text.trim());
                }
            "#,
        )
        .file("peeks/src/main.rs", r#"fn main() { println!("{}", env!("READ")); }"#)
        .build();
    let repo = git::init(&a.root());
    git::add(&repo);
    git::commit(&repo);
    let clone = |name: &str| git_clone(&a, name);
    buck(&a, "build").run();

    // Another commit, whose script reads another file: learned last.
    let c = clone("c");
    c.change_file("which.txt", "two.txt");
    let mut repo = git2::Repository::open(c.root()).unwrap();
    git::add(&repo);
    let mut config = repo.config().unwrap();
    config.set_str("user.name", "name").unwrap();
    config.set_str("user.email", "email@example.com").unwrap();
    git::commit(&mut repo);
    buck(&c, "build").run();

    let b = clone("b");
    buck(&b, "build -v")
        .with_stderr_does_not_contain("[..]Learned build script of `peeks`[..]")
        .with_stderr_contains("[..]remote: 0, local: 0)[..]")
        .run();
    b.process(b.bin("peeks")).with_stdout_data(one).run();
}

/// A checkout that learned nothing new still shares what it knows, as one
/// whose own record predates the machine's does.
#[cargo_test]
fn a_checkout_shares_its_commit_s_reads_once_even_if_nothing_is_new() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let shared = format!("shared-{}\n", nonce() % 1_000_000);
    let a = project()
        .at("a")
        .file("Cargo.toml", "[workspace]\nmembers = [\"peeks\"]\n")
        .file("shared.txt", &shared)
        .file("peeks/Cargo.toml", &basic_manifest("peeks", "0.1.0"))
        .file(
            "peeks/build.rs",
            r#"
                fn main() {
                    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
                    let text = std::fs::read_to_string(dir.join("../shared.txt")).unwrap();
                    println!("cargo::rustc-env=SHARED={}", text.trim());
                }
            "#,
        )
        .file("peeks/src/main.rs", r#"fn main() { println!("{}", env!("SHARED")); }"#)
        .build();
    let repo = git::init(&a.root());
    git::add(&repo);
    git::commit(&repo);
    buck(&a, "build").run();
    // As if the machine's record were lost: `a` learns nothing new from here
    // on, its own record knowing it all.
    let learned = paths::home().join(".cargo/bargo-learned.toml");
    std::fs::remove_file(&learned).unwrap();
    std::fs::remove_dir_all(a.root().join("target")).unwrap();
    buck(&a, "build").run();
    let text = std::fs::read_to_string(&learned).unwrap_or_default();
    assert!(text.contains("shared.txt"), "not shared: {text:?}");
}

/// cargo and rustup look for configuration in every directory above the
/// workspace. Every script's key holds those lookups, relative to the
/// workspace, without learning them: learned, they would name how deep one
/// checkout sits, and a project elsewhere with packages of the same names
/// would have them in its key.
#[cargo_test]
fn reads_above_the_workspace_are_keyed_without_learning() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let looks_up = |at: &str| {
        project()
            .at(at)
            .file("Cargo.toml", &basic_manifest("up", "0.1.0"))
            .file(
                "build.rs",
                r#"
                    fn main() {
                        let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
                        let found = std::fs::File::open(dir.join("../.cargo/config.toml")).is_ok();
                        println!("cargo::rustc-env=FOUND={found}");
                    }
                "#,
            )
            .file("src/main.rs", r#"fn main() { println!("{}", env!("FOUND")); }"#)
            .build()
    };
    let one = looks_up("one/ws");
    buck(&one, "build")
        .with_stderr_does_not_contain("[..]Learned[..]")
        .run();
    one.process(one.bin("up")).with_stdout_data("false\n").run();
    // Keyed on it, though never learned: its script runs again.
    let config = one.root().join("../.cargo/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "# nothing\n").unwrap();
    buck(&one, "build").run();
    one.process(one.bin("up")).with_stdout_data("true\n").run();

    let two = looks_up("two/ws");
    buck(&two, "build -v")
        .with_stderr_does_not_contain("[..]/one/[..]")
        .run();
    two.process(two.bin("up")).with_stdout_data("false\n").run();
}

/// A path one checkout's script looks at is that checkout's: another's key
/// does not change when it is learned.
#[cargo_test]
fn a_path_learned_in_one_checkout_does_not_change_another_s_key() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let reads = |name: &str, outside: &std::path::Path| {
        std::fs::write(outside, format!("{name}-{}\n", nonce() % 1_000_000)).unwrap();
        project()
            .at(name)
            .file("Cargo.toml", &basic_manifest("reads", "0.1.0"))
            .file("which.txt", outside.to_str().unwrap())
            .file(
                "build.rs",
                r#"
                    fn main() {
                        let which = std::fs::read_to_string("which.txt").unwrap();
                        let text = std::fs::read_to_string(which.trim()).unwrap();
                        println!("cargo::rustc-env=READ={}", text.trim());
                    }
                "#,
            )
            .file(
                "src/main.rs",
                r#"fn main() { println!("{}", env!("READ")); }"#,
            )
            .build()
    };
    let a = reads("a", &paths::root().join("outside-a.txt"));
    buck(&a, "build").run();
    let b = reads("b", &paths::root().join("outside-b.txt"));
    buck(&b, "build").run();

    // Unchanged: as it was before `b` learned its path.
    buck(&a, "build -v")
        .with_stderr_contains("[..]remote: 0, local: 0)[..]")
        .run();
}

/// A crate may read files outside its package (`include_str!`), which its
/// key does not cover: learned from rustc's dep-info, they are keyed, so that
/// another checkout with other contents there does not get this one's build.
#[cargo_test]
fn a_file_a_crate_includes_from_outside_its_package_is_keyed() {
    require_buck!();
    let includes = |name: &str, text: &str| {
        project()
            .at(name)
            .file("Cargo.toml", "[workspace]\nmembers = [\"member\"]\n")
            .file("shared.txt", text)
            .file("member/Cargo.toml", &basic_manifest("member", "0.1.0"))
            .file(
                "member/src/main.rs",
                r#"fn main() { print!("{}", include_str!("../../shared.txt")); }"#,
            )
            .build()
    };
    let a_text = format!("a-{}\n", nonce() % 1_000_000);
    let a = includes("a", &a_text);
    buck(&a, "build -v")
        .with_stderr_contains("[..]Learned `member` reads `shared.txt`[..]")
        .run();
    a.process(a.bin("member")).with_stdout_data(a_text).run();

    let b_text = format!("b-{}\n", nonce() % 1_000_000);
    let b = includes("b", &b_text);
    buck(&b, "build").run();
    b.process(b.bin("member"))
        .with_stdout_data(b_text.clone())
        .run();

    // And in the same checkout, when the file changes.
    let changed = format!("changed-{}\n", nonce() % 1_000_000);
    b.change_file("shared.txt", &changed);
    buck(&b, "build").run();
    b.process(b.bin("member")).with_stdout_data(changed).run();
}

/// A script running cargo, as Substrate's `wasm-builder` does, looks for
/// `.cargo/config.toml` in every directory above its `OUT_DIR`: bargo's own
/// project directory among them. Learned, that path must then be allowed.
#[cargo_test]
fn build_script_looking_into_bargo_s_project_is_learned_and_allowed() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    // A member, as the runtime is: its directory is the script's to read,
    // and `target/` is not in it.
    let p = project()
        .file("Cargo.toml", "[workspace]\nmembers = [\"nested\"]\n")
        .file("nested/Cargo.toml", &basic_manifest("nested", "0.1.0"))
        .file(
            "nested/build.rs",
            r#"
                fn main() {
                    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
                    let found = out
                        .ancestors()
                        .filter(|dir| std::fs::File::open(dir.join(".cargo/config.toml")).is_ok())
                        .count();
                    println!("cargo::rustc-env=FOUND={found}");
                }
            "#,
        )
        .file(
            "nested/src/main.rs",
            r#"fn main() { println!("{}", env!("FOUND")); }"#,
        )
        .build();

    buck(&p, "build").run();
    // As many as cargo's job queue finds: none in bargo's project, the
    // same above the workspace.
    let ours = p.process(p.bin("nested")).exec_with_output().unwrap();
    buck(&p, "build").env("BARGO_BACKEND", "cargo").run();
    p.process(p.bin("nested"))
        .with_stdout_data(String::from_utf8(ours.stdout).unwrap())
        .run();
}

/// A script that runs `$CARGO` reads bargo's own executable. What bargo's
/// actions do is keyed by its epoch, not by its bytes: were the executable
/// recorded, every rebuild of bargo would miss the cache for the script and
/// all that depends on it.
#[cargo_test]
fn bargo_itself_is_not_learned_as_a_script_s_read() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = project()
        .file("Cargo.toml", "[workspace]\nmembers = [\"runs\"]\n")
        .file("runs/Cargo.toml", &basic_manifest("runs", "0.1.0"))
        .file(
            "runs/build.rs",
            r#"
                fn main() {
                    let cargo = std::env::var("CARGO").unwrap();
                    let out = std::process::Command::new(cargo).arg("--version").output().unwrap();
                    assert!(out.status.success());
                }
            "#,
        )
        .file("runs/src/main.rs", "fn main() {}")
        .build();

    buck(&p, "build").run();
    // The executable, and what macOS looks at beside it when it starts.
    let exe = crate::utils::cargo_exe();
    let dir = exe.parent().unwrap();
    let bargo = [exe.clone(), dir.to_path_buf(), dir.join("Info.plist")];
    let recorded = std::fs::read_to_string(learned_file(&p)).unwrap_or_default();
    let recorded: Vec<_> = bargo
        .iter()
        .filter(|path| recorded.contains(&format!("\"{}\"", path.display())))
        .collect();
    assert!(recorded.is_empty(), "bargo recorded as read: {recorded:?}");
}

#[cargo_test]
fn build_script_read_outside_the_workspace_is_learned() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let outside = paths::root().join("outside.txt");
    std::fs::write(&outside, "first\n").unwrap();
    let p = reads_outside(&outside);

    // The script is refused the file. That is witnessed, the path recorded,
    // and the script run again with it allowed.
    buck(&p, "build -v")
        .with_stderr_contains("[..]build script of `nosy`[..]outside.txt[..]")
        .run();
    p.process(p.bin("nosy")).with_stdout_data("first\n").run();
    let observed = std::fs::read_to_string(learned_file(&p)).unwrap();
    assert!(
        observed.contains("outside.txt"),
        "the path is not recorded:\n{observed}"
    );
}

/// A script that only checks a path, as `cargo metadata` checks each
/// member's targets, depends on what kind of file is there, not on what it
/// holds: an edit to another member does not run it again, but a file
/// appearing does.
#[cargo_test]
fn build_script_that_only_checks_a_file_ignores_its_edits() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["checker", "other"]
                resolver = "3"
            "#,
        )
        .file("checker/Cargo.toml", &basic_manifest("checker", "0.1.0"))
        .file(
            "checker/build.rs",
            r#"
                fn main() {
                    assert!(std::fs::metadata("../other/src/main.rs").is_ok());
                    let found = std::fs::metadata("../other/flag").is_ok();
                    println!("cargo::rustc-env=FOUND={found}");
                }
            "#,
        )
        .file(
            "checker/src/main.rs",
            r#"fn main() { println!("{}", env!("FOUND")); }"#,
        )
        .file("other/Cargo.toml", &basic_manifest("other", "0.1.0"))
        .file("other/src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build -p checker").run();
    p.process(p.bin("checker"))
        .with_stdout_data("false\n")
        .run();

    // A nonce: the cache outlives this test, and an edit seen before is a hit.
    p.change_file(
        "other/src/main.rs",
        &format!("fn main() {{}}\n// {}\n", nonce()),
    );
    buck(&p, "build -p checker")
        .with_stderr_contains("[..]Commands: [..](cached: [..], local: 0)[..]")
        .run();

    p.change_file("other/flag", "");
    buck(&p, "build -p checker").run();
    p.process(p.bin("checker")).with_stdout_data("true\n").run();
}

/// The machine's record from another version of bargo is not carried on
/// when this one shares to it: its facts were learned otherwise.
#[cargo_test]
fn record_of_another_version_is_not_carried_on() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let outside = paths::root().join("outside.txt");
    std::fs::write(&outside, "first\n").unwrap();
    let p = reads_outside(&outside);
    let repo = git::init(&p.root());
    git::add(&repo);
    git::commit(&repo);
    let record = paths::home().join(".cargo/bargo-learned.toml");
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(
        &record,
        "version = 2\n\n[[entry]]\nat = \"0123\"\nname = \"stale\"\nversion = \"0.1.0\"\n\
         source = \"stale\"\nread = [\"/stale/path\"]\n",
    )
    .unwrap();

    buck(&p, "build").run();
    let shared = std::fs::read_to_string(&record).unwrap();
    assert!(shared.contains("outside.txt"), "not shared: {shared}");
    assert!(!shared.contains("/stale/path"), "carried on: {shared}");
}

/// A build that fails keeps what its scripts were learned to read, so this
/// checkout's next build need not learn it again; but no other checkout
/// starts from it until a build succeeds.
#[cargo_test]
fn failed_build_keeps_what_it_learned_but_shares_it_only_once_built() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let outside = paths::root().join("outside.txt");
    std::fs::write(&outside, "first\n").unwrap();
    let p = reads_outside(&outside);
    p.change_file("src/main.rs", "fn main() { broken }");
    let repo = git::init(&p.root());
    git::add(&repo);
    git::commit(&repo);
    let record = paths::home().join(".cargo/bargo-learned.toml");

    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains("[..]Learned 1 path read by `nosy`")
        .run();
    let kept = std::fs::read_to_string(learned_file(&p)).unwrap_or_default();
    assert!(kept.contains("outside.txt"), "not kept: {kept:?}");
    let shared = std::fs::read_to_string(&record).unwrap_or_default();
    assert!(!shared.contains("outside.txt"), "shared: {shared:?}");

    p.change_file(
        "src/main.rs",
        r#"fn main() { println!("{}", env!("FOUND")); }"#,
    );
    buck(&p, "build")
        .with_stderr_does_not_contain("[..]Learned[..]")
        .run();
    let shared = std::fs::read_to_string(&record).unwrap_or_default();
    assert!(shared.contains("outside.txt"), "not shared: {shared:?}");
}

/// What another version of bargo learned, in this checkout's own file, is
/// not used: learned again.
#[cargo_test]
fn learned_file_of_another_version_is_learned_again() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let outside = paths::root().join("outside.txt");
    std::fs::write(&outside, "first\n").unwrap();
    let p = reads_outside(&outside);
    buck(&p, "build")
        .with_stderr_contains("[..]Learned 1 path read by `nosy`")
        .run();
    let learned = std::fs::read_to_string(learned_file(&p)).unwrap();
    assert!(learned.contains("version = 6"), "{learned}");
    write_learned(&p, &learned.replace("version = 6", "version = 2"));
    // Nor from the record, which the first build shared to.
    let _ = std::fs::remove_file(paths::home().join(".cargo/bargo-learned.toml"));
    buck(&p, "build")
        .with_stderr_contains("[..]Learned 1 path read by `nosy`")
        .run();
}

/// A path above the workspace is this machine's, not the workspace's: it
/// is learned as the path it is, not as `../` from the workspace, which
/// would name another file in a checkout elsewhere.
#[cargo_test]
fn build_script_read_above_the_workspace_is_learned_as_this_machine_s() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    std::fs::write(paths::root().join("above.txt"), "above\n").unwrap();
    let script = format!(
        r#"fn main() {{ /* {} */ std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../above.txt")).unwrap(); }}"#,
        nonce()
    );
    let p = project()
        .file("Cargo.toml", &basic_manifest("above", "0.1.0"))
        .file("build.rs", &script)
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build").run();
    let learned = std::fs::read_to_string(learned_file(&p)).unwrap();
    let above = paths::root().join("above.txt").canonicalize().unwrap();
    assert!(learned.contains(&format!("{above:?}")), "{learned}");
    assert!(!learned.contains("\"../above.txt\""), "{learned}");
}

#[cargo_test]
fn build_script_reads_of_downloaded_sources_are_not_learned() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    // A registry source or git checkout is named by its version or commit,
    // so what is in it is fixed by Cargo.lock: as `cargo metadata` in a
    // build script finds, recording each file only bloats the key.
    for downloaded in [
        "registry/src/index/dep-1.0.0",
        "git/checkouts/dep-0123abc/4567def",
    ] {
        let dir = paths::home().join(".cargo").join(downloaded);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Cargo.toml");
        std::fs::write(&file, "downloaded\n").unwrap();
        let p = reads_outside(&file);

        buck(&p, "build")
            .with_stderr_does_not_contain("[..]Learned[..]")
            .run();
        p.process(p.bin("nosy"))
            .with_stdout_data("downloaded\n")
            .run();
    }
}

/// What was learned is one line, as cargo is quiet: the paths are in the
/// learned file, and listed with `-v`.
#[cargo_test]
fn learned_reads_are_one_line_unless_verbose() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let script = format!(
        r#"
            fn main() {{
                // {nonce}
                let dir = env!("CARGO_MANIFEST_DIR");
                for name in ["one.txt", "two.txt"] {{
                    std::fs::read(format!("{{dir}}/../{{name}}")).unwrap();
                }}
            }}
        "#,
        nonce = nonce(),
    );
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"chatty\"]\n",
        )
        .file("one.txt", "1\n")
        .file("two.txt", "2\n")
        .file("chatty/Cargo.toml", &basic_manifest("chatty", "0.1.0"))
        .file("chatty/build.rs", &script)
        .file("chatty/src/main.rs", "fn main() {}")
        .build();

    buck(&p, "build")
        .with_stderr_contains("[..]Learned 2 paths read by `chatty`[..]")
        .with_stderr_does_not_contain("[..]reads `one.txt`[..]")
        .run();
    let learned = std::fs::read_to_string(learned_file(&p)).unwrap();
    assert!(
        learned.contains("\"one.txt\"") && learned.contains("\"two.txt\""),
        "a path not listed is not kept either:\n{learned}"
    );

    p.change_file("two.txt", "changed\n");
    p.change_file("three.txt", "3\n");
    p.change_file(
        "chatty/build.rs",
        &script.replace("\"two.txt\"]", "\"two.txt\", \"three.txt\"]"),
    );
    buck(&p, "build -v")
        .with_stderr_contains("[..]Learned build script of `chatty` reads `three.txt`[..]")
        .run();
}

/// `noisy`, in a workspace, whose build script runs `body`, with `stamp` a
/// name no other run uses and `up` the workspace's directory.
fn noisy(body: &str) -> Project {
    let script = format!(
        r#"
            fn main() {{
                // {nonce}
                use std::io::Write as _;
                let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
                let stamp = format!("{{}}-{{}}", now.as_nanos(), std::process::id());
                let up = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
                let make = |path: &std::path::Path| {{
                    std::fs::File::options().write(true).create_new(true).open(path)
                }};
                let _ = (&stamp, &make, std::io::stdout().flush());
                {body}
            }}
        "#,
        nonce = nonce(),
    );
    project()
        .file(
            "Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"noisy\"]\n",
        )
        .file("noisy/Cargo.toml", &basic_manifest("noisy", "0.1.0"))
        .file("noisy/build.rs", &script)
        .file("noisy/src/main.rs", "fn main() {}")
        .build()
}

/// A script that looks for a new path each time it runs never settles: that
/// is said, not repeated for ever.
#[cargo_test]
fn a_script_that_never_reads_the_same_paths_is_an_error() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = noisy(r#"let _ = std::fs::read(up.join(format!("gone-{stamp}")));"#);
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] the build script of `noisy` reads paths it did not read before \
             each time it runs[..]",
        )
        .with_stderr_contains("[..]gone-[..]")
        .with_stderr_contains("[..]BARGO_SEAL=off[..]")
        .run();
}

/// A file a script makes, under a name nothing had, and removes again is
/// nothing it depends on: git names its temporary files at random, and a
/// script that runs it in the source tree would never settle.
#[cargo_test]
fn a_file_a_script_makes_and_removes_is_not_learned() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = noisy(
        r#"
            // As git does: a try, the directory it lacked, another try.
            let dir = up.join("made");
            let _ = std::fs::remove_dir_all(&dir);
            assert!(make(&dir.join(format!("try-{stamp}"))).is_err());
            std::fs::create_dir(&dir).unwrap();
            let path = dir.join(format!("scratch-{stamp}"));
            make(&path).unwrap().write_all(b"x").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"x");
            assert!(path.metadata().unwrap().is_file());
            std::fs::remove_file(&path).unwrap();
        "#,
    );
    let build = |args: &str| {
        let mut build = buck(&p, args);
        build.env("BARGO_CONFINE", "off");
        build.with_stderr_does_not_contain("[..]scratch-[..]");
        build.with_stderr_does_not_contain("[..]try-[..]");
        build
    };
    build("build -v").run();
    build("build -v")
        .with_stderr_does_not_contain("[..]Learned[..]")
        .run();
}

/// A file a script replaces is one it depends on, as is one it makes and
/// leaves.
#[cargo_test]
fn a_file_a_script_reads_and_replaces_is_learned() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let p = noisy(
        r#"
            let path = up.join("replaced.txt");
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            make(&path).unwrap().write_all(text.as_bytes()).unwrap();
            println!("cargo::warning=it says {}", text.trim());
        "#,
    );
    p.change_file("replaced.txt", "one");
    let build = || {
        let mut build = buck(&p, "build -v");
        build.env("BARGO_CONFINE", "off");
        build
    };
    build()
        .with_stderr_contains("[..]reads `replaced.txt`[..]")
        .with_stderr_contains("[..]it says one[..]")
        .run();
    p.change_file("replaced.txt", "two");
    build().with_stderr_contains("[..]it says two[..]").run();
}

/// `--locked` is about `Cargo.lock`: what a build script reads is still
/// learned, into the target directory.
#[cargo_test]
fn build_script_read_outside_its_package_is_learned_when_locked() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let script = format!(
        r#"
            fn main() {{
                // {nonce}
                let shared = concat!(env!("CARGO_MANIFEST_DIR"), "/../shared.txt");
                let found = std::fs::read_to_string(shared).unwrap();
                println!("cargo::rustc-env=FOUND={{}}", found.trim());
            }}
        "#,
        nonce = nonce(),
    );
    let p = project()
        .file(
            "Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"nosy\"]\n",
        )
        .file("shared.txt", "shared\n")
        .file("nosy/Cargo.toml", &basic_manifest("nosy", "0.1.0"))
        .file("nosy/build.rs", &script)
        .file(
            "nosy/src/main.rs",
            r#"fn main() { println!("{}", env!("FOUND")); }"#,
        )
        .build();
    p.cargo("generate-lockfile").run();

    buck(&p, "build --locked -v")
        .with_stderr_contains("[..]Learned build script of `nosy` reads `shared.txt`[..]")
        .run();
    p.process(p.bin("nosy")).with_stdout_data("shared\n").run();
    let learned = std::fs::read_to_string(learned_file(&p)).unwrap();
    assert!(
        learned.contains("\"shared.txt\""),
        "the path is not recorded relative to the workspace:\n{learned}"
    );
}

#[cargo_test]
fn check_for_a_missing_file_is_recorded_and_keyed() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let outside = paths::root().join("maybe.txt");
    let script = format!(
        r#"
            fn main() {{
                // {nonce}
                let there = std::path::Path::new({outside:?}).exists();
                println!("cargo::rustc-env=THERE={{there}}");
            }}
        "#,
        nonce = nonce(),
    );
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "peeks"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("build.rs", &script)
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("THERE")); }"#,
        )
        .build();

    // Finding nothing is an observation too: without it, the script's result
    // would be served from the cache after the file had appeared.
    buck(&p, "build").run();
    p.process(p.bin("peeks")).with_stdout_data("false\n").run();
    let observed = std::fs::read_to_string(learned_file(&p)).unwrap();
    assert!(
        observed.contains("maybe.txt"),
        "the path that was looked for is not recorded:\n{observed}"
    );

    std::fs::write(&outside, "").unwrap();
    buck(&p, "build").run();
    p.process(p.bin("peeks")).with_stdout_data("true\n").run();
}

#[cargo_test]
fn build_scripts_do_not_split_the_build_into_rounds() {
    require_buck!();
    // Three layers of build scripts: `base`'s output reaches `mid`'s script
    // as metadata, and every script's output changes its crate's flags.
    let script = |name: &str, extra: &str| {
        format!(
            r#"
                fn main() {{
                    // {nonce}
                    let out = std::env::var("OUT_DIR").unwrap();
                    println!("cargo::rustc-link-search=native={{out}}");
                    println!("cargo::rustc-check-cfg=cfg({name}_ok)");
                    println!("cargo::rustc-cfg={name}_ok");
                    println!("cargo::rustc-env={upper}_SAYS=from {name}");
                    println!("cargo::metadata=flavour={name}");
                    {extra}
                }}
            "#,
            nonce = nonce(),
            upper = name.to_uppercase(),
        )
    };
    let lib = |name: &str| {
        format!(
            r#"
                #[cfg({name}_ok)]
                pub fn says() -> &'static str {{ env!("{upper}_SAYS") }}
            "#,
            upper = name.to_uppercase(),
        )
    };
    let manifest = |name: &str, dep: Option<&str>| {
        let deps = dep.map_or(String::new(), |d| format!("{d} = {{ path = \"../{d}\" }}"));
        format!(
            r#"
                [package]
                name = "{name}"
                version = "0.1.0"
                edition = "2024"
                links = "{name}"

                [dependencies]
                {deps}
            "#
        )
    };
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["base", "mid", "app"]
            "#,
        )
        .file("base/Cargo.toml", &manifest("base", None))
        .file("base/build.rs", &script("base", ""))
        .file("base/src/lib.rs", &lib("base"))
        .file("mid/Cargo.toml", &manifest("mid", Some("base")))
        .file(
            "mid/build.rs",
            &script(
                "mid",
                r#"assert_eq!(std::env::var("DEP_BASE_FLAVOUR").unwrap(), "base");"#,
            ),
        )
        .file(
            "mid/src/lib.rs",
            &(lib("mid") + "pub fn chain() -> String { format!(\"{} {}\", base::says(), says()) }"),
        )
        .file("app/Cargo.toml", &manifest("app", Some("mid")))
        .file("app/build.rs", &script("app", ""))
        .file(
            "app/src/main.rs",
            r#"
                #[cfg(app_ok)]
                fn main() { println!("{}, {}", mid::chain(), env!("APP_SAYS")); }
            "#,
        )
        .build();

    // One buck2 invocation: what a script prints is applied inside the
    // action that needs it, not by bargo between rounds.
    let output = buck(&p, "build -v").run();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let invocations = stderr.matches("Build ID:").count();
    assert_eq!(invocations, 1, "buck2 ran {invocations} times:\n{stderr}");
    p.process(p.bin("app"))
        .with_stdout_data("from base from mid, from app\n")
        .run();
}

#[cargo_test]
fn build_script_shares_the_build_jobserver() {
    require_buck!();
    if cfg!(windows) {
        eprintln!("skipping buck2 backend test: the jobserver is a named pipe on unix only");
        return;
    }
    // Without one, a script compiling C starts a compiler per core while
    // buck2 runs an action per core.
    let script = format!(
        r#"
            use std::io::{{Read, Write}};
            fn main() {{
                // {nonce}
                let flags = std::env::var("CARGO_MAKEFLAGS").expect("no jobserver");
                // Inherited descriptors, as cargo gives: GNU make before 4.4
                // stops on the `fifo:<path>` form.
                let auth = flags
                    .split_whitespace()
                    .find_map(|f| f.strip_prefix("--jobserver-auth="))
                    .expect("no --jobserver-auth");
                let (read, _) = auth.split_once(',').expect("not descriptors");
                let read: u32 = read.parse().expect("not descriptors");
                // A token can be taken and given back.
                let mut pipe = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(format!("/dev/fd/{{read}}"))
                    .unwrap();
                let mut token = [0u8];
                pipe.read_exact(&mut token).unwrap();
                pipe.write_all(&token).unwrap();
                println!("cargo::rustc-env=SHARED=yes");
            }}
        "#,
        nonce = nonce(),
    );
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "shares"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("build.rs", &script)
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("SHARED")); }"#,
        )
        .build();

    buck(&p, "build -j 2").run();
    p.process(p.bin("shares")).with_stdout_data("yes\n").run();
}

// Pipelining is Unix only.
#[cfg(unix)]
#[cargo_test]
fn library_dependents_compile_against_metadata_only() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["base", "mid", "app"]
            "#,
        )
        .file(
            "base/Cargo.toml",
            r#"
                [package]
                name = "base"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("base/src/lib.rs", "pub fn n() -> u32 { 2 }")
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                base = { path = "../base" }
            "#,
        )
        .file("mid/src/lib.rs", "pub fn n() -> u32 { base::n() * 3 }")
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                mid = { path = "../mid" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{}", mid::n()); }"#,
        )
        .build();

    buck(&p, "build").env("BARGO_PIPELINE", "on").run();
    p.process(p.bin("app")).with_stdout_data("6\n").run();

    // `mid` needs only `base`'s metadata, so it does not wait for `base`'s
    // code generation: it depends on an action that generates no code.
    let graph: serde_json::Value =
        serde_json::from_str(&p.read_file("target/bargo/debug/.bargo/units.json")).unwrap();
    let units = graph["units"].as_array().unwrap();
    let unit = |prefix: &str| {
        units
            .iter()
            .find(|u| u["name"].as_str().unwrap().starts_with(prefix))
            .unwrap_or_else(|| panic!("no unit named `{prefix}...`"))
    };
    let name = |u: &serde_json::Value| u["name"].as_str().unwrap().to_owned();
    let base_meta = units
        .iter()
        .find(|u| name(u).starts_with("base-") && name(u).ends_with("-meta"))
        .unwrap_or_else(|| panic!("no metadata action for `base`: {}", unit("base-base-")));
    // One rustc for both: the metadata action hands it on, still generating
    // code, so no unstable flag, and no `RUSTC_BOOTSTRAP` to allow one.
    let emits = |u: &serde_json::Value| u["args"].to_string();
    assert!(!emits(base_meta).contains("-Zno-codegen"), "{base_meta}");
    assert_eq!(
        base_meta["handoff"],
        base_meta["name"]
            .as_str()
            .unwrap()
            .trim_end_matches("-meta"),
        "{base_meta}"
    );
    assert_eq!(base_meta["handoff_meta"], true, "{base_meta}");
    assert!(
        base_meta["env"].get("RUSTC_BOOTSTRAP").is_none(),
        "{base_meta}"
    );
    let meta_name = base_meta["name"].as_str().unwrap();
    let mid = unit("mid-mid-");
    let deps: Vec<&str> = mid["deps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap())
        .collect();
    assert_eq!(
        deps,
        [meta_name],
        "`mid` should depend on `base`'s metadata only"
    );
}

/// A workspace of `base`, `mid` on it and `app` on `mid`, whose sources
/// carry `nonce`, so that nothing an earlier run cached is reused.
fn pipelined_workspace(nonce: u128) -> cargo_test_support::ProjectBuilder {
    project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["base", "mid", "app"]
            "#,
        )
        .file(
            "base/Cargo.toml",
            r#"
                [package]
                name = "base"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "base/src/lib.rs",
            &format!("pub fn n() -> u128 {{ {nonce} }}"),
        )
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                base = { path = "../base" }
            "#,
        )
        .file("mid/src/lib.rs", "pub fn n() -> u128 { base::n() + 1 }")
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                mid = { path = "../mid" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{}", mid::n()); }"#,
        )
}

/// What is left in the hand-off directory, where a pipelined library's
/// rustc finishes after its metadata action has ended.
fn handoff_leftovers(p: &Project) -> Vec<std::path::PathBuf> {
    let dir = p.root().join("target/bargo/debug/buck-out/bargo-handoff");
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect()
}

/// As under cargo, a pipelined library is compiled once: the action its
/// dependents wait for ends at its metadata, and the action that links it
/// takes the rest from the same rustc.
#[cfg(unix)]
#[cargo_test]
fn pipelined_library_compiles_once() {
    require_buck!();
    let nonce = nonce() % 1_000_000_000;
    let p = pipelined_workspace(nonce).build();
    // Logs each crate rustc compiles. Unconfined, to write outside buck-out.
    let log = p.root().join("rustc.log");
    let wrapper = p.root().join("log-rustc");
    let script = format!(
        "#!/bin/sh\n\
         prev=\nfor arg; do\n\
           [ \"$prev\" = --crate-name ] && echo \"$arg\" >> '{}'\n\
           prev=$arg\n\
         done\n\
         exec \"$@\"\n",
        log.display()
    );
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    buck(&p, "build")
        .env("BARGO_PIPELINE", "on")
        .env("BARGO_CONFINE", "off")
        .env("RUSTC_WRAPPER", &wrapper)
        .run();
    p.process(p.bin("app"))
        .with_stdout_data(format!("{}\n", nonce + 1))
        .run();

    let log = std::fs::read_to_string(&log).unwrap();
    let base = log.lines().filter(|name| *name == "base").count();
    assert_eq!(base, 1, "`base` should be compiled once:\n{log}");
    let left = handoff_leftovers(&p);
    assert!(left.is_empty(), "hand-off slots left behind: {left:?}");
}

/// Pipelining is on unless `BARGO_PIPELINE=off`, as cargo pipelines.
#[cfg(unix)]
#[cargo_test]
fn pipelining_is_on_by_default() {
    require_buck!();
    let p = pipelined_workspace(nonce() % 1_000_000_000).build();
    let metas = |p: &Project| {
        let graph: serde_json::Value =
            serde_json::from_str(&p.read_file("target/bargo/debug/.bargo/units.json")).unwrap();
        let units = graph["units"].as_array().unwrap().clone();
        let names = units.iter().map(|u| u["name"].as_str().unwrap().to_owned());
        names.filter(|name| name.ends_with("-meta")).count()
    };

    buck(&p, "build").run();
    assert_ne!(metas(&p), 0, "no library was pipelined by default");

    buck(&p, "build").env("BARGO_PIPELINE", "off").run();
    assert_eq!(metas(&p), 0, "`BARGO_PIPELINE=off` still pipelined");
}

/// A library compiled against metadata waits for no dependency's code
/// generation, indirect ones included: as `--extern`, the `-L dependency=`
/// directories it searches are the metadata actions'.
#[cfg(unix)]
#[cargo_test]
fn pipelined_library_waits_for_no_dependency_s_codegen() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["base", "mid", "top", "app"]
            "#,
        )
        .file(
            "base/Cargo.toml",
            r#"
                [package]
                name = "base"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("base/src/lib.rs", "pub fn n() -> u32 { 2 }")
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                base = { path = "../base" }
            "#,
        )
        .file("mid/src/lib.rs", "pub fn n() -> u32 { base::n() * 3 }")
        .file(
            "top/Cargo.toml",
            r#"
                [package]
                name = "top"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                mid = { path = "../mid" }
            "#,
        )
        .file("top/src/lib.rs", "pub fn n() -> u32 { mid::n() + 1 }")
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                top = { path = "../top" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{}", top::n()); }"#,
        )
        .build();

    buck(&p, "build").run();
    p.process(p.bin("app")).with_stdout_data("7\n").run();

    let graph: serde_json::Value =
        serde_json::from_str(&p.read_file("target/bargo/debug/.bargo/units.json")).unwrap();
    let units = graph["units"].as_array().unwrap();
    let names: Vec<&str> = units.iter().map(|u| u["name"].as_str().unwrap()).collect();
    let pipelined = |dep: &str| names.contains(&format!("{dep}-meta").as_str());
    for unit in units {
        let name = unit["name"].as_str().unwrap();
        // Libraries alone: a binary links, and needs every rlib.
        if !name.starts_with("top-top-") {
            continue;
        }
        let deps = unit["deps"].as_array().unwrap();
        let full: Vec<&str> = deps
            .iter()
            .map(|d| d.as_str().unwrap())
            .filter(|d| pipelined(d))
            .collect();
        assert!(
            full.is_empty(),
            "`{name}` waits for code generation of {full:?}"
        );
    }
}

/// `check` builds metadata alone: nothing is handed off, and no code is
/// generated once its actions have ended.
#[cargo_test]
fn pipelined_check_starts_no_codegen() {
    require_buck!();
    let p = pipelined_workspace(nonce() % 1_000_000_000).build();

    buck(&p, "check").env("BARGO_PIPELINE", "on").run();

    let left = handoff_leftovers(&p);
    assert!(left.is_empty(), "`check` handed off: {left:?}");
    let rlibs: Vec<_> = walkdir::WalkDir::new(p.root().join("target/bargo"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "rlib"))
        .map(|e| e.path().to_path_buf())
        .collect();
    assert!(rlibs.is_empty(), "`check` generated code: {rlibs:?}");
}

// Pipelining is Unix only.
#[cfg(unix)]
#[cargo_test]
fn pipelined_library_whose_generated_code_names_out_dir_links() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["base", "mid", "app"]
            "#,
        )
        .file(
            "base/Cargo.toml",
            r#"
                [package]
                name = "base"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        // As cranelift-assembler-x64 does: generated code that names a file
        // beside it by its path in `OUT_DIR`.
        .file(
            "base/build.rs",
            r#"
                fn main() {
                    let out = std::env::var("OUT_DIR").unwrap();
                    std::fs::write(
                        format!("{out}/files.rs"),
                        format!("pub const FILES: &[&str] = &[\"{out}/files.rs\"];"),
                    )
                    .unwrap();
                }
            "#,
        )
        .file(
            "base/src/lib.rs",
            r#"
                include!(concat!(env!("OUT_DIR"), "/files.rs"));
                pub fn n() -> usize { FILES.len() * 2 }
            "#,
        )
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                base = { path = "../base" }
            "#,
        )
        .file("mid/src/lib.rs", "pub fn n() -> usize { base::n() * 3 }")
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                base = { path = "../base" }
                mid = { path = "../mid" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{} {}", mid::n(), base::FILES[0].ends_with("/files.rs")); }"#,
        )
        .build();

    // `mid` compiles against `base`'s metadata-only twin and `app` links
    // `base`'s full build: both must see `OUT_DIR` at one path, or their
    // crate hashes differ and rustc refuses the pair.
    buck(&p, "build").env("BARGO_PIPELINE", "on").run();
    p.process(p.bin("app")).with_stdout_data("6 true\n").run();
}

/// Builds a workspace in checkout `a`, where the cache gets the metadata of
/// `base` but not its library, then in `b`, which makes the library itself:
/// what the cache holds after evicting one of the two. `include` is the
/// generated file `base` includes; `files.rs` holds its own path, `code.rs`
/// does not. Returns what `b`'s build said, and its program prints `said`.
#[cfg(unix)]
fn library_made_apart_from_its_metadata(include: &str, base: &str, said: &str) -> String {
    let nonce = nonce();
    // At one path for both, as it is in every key: fails `base`, once it is
    // compiled, for as long as `fail` is there.
    let fail = paths::root().join("fail");
    let wrapper = paths::root().join("rustc-wrapper");
    let script = format!(
        "#!/bin/sh\n\
         prev=\nfor arg; do\n\
           [ \"$prev\" = --crate-name ] && name=$arg\n\
           prev=$arg\n\
         done\n\
         \"$@\" || exit\n\
         [ \"$name\" = base ] && [ -e '{}' ] && exit 1\n\
         exit 0\n",
        fail.display()
    );
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let checkout = |name: &str| {
        let manifest = |name: &str, deps: &str| {
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\
                 edition = \"2024\"\n[dependencies]\n{deps}"
            )
        };
        project()
            .at(name)
            .file(
                "Cargo.toml",
                "[workspace]\nresolver = \"3\"\nmembers = [\"base\", \"mid\", \"app\"]\n",
            )
            .file("base/Cargo.toml", &manifest("base", ""))
            .file(
                "base/build.rs",
                r#"
                    fn main() {
                        let out = std::env::var("OUT_DIR").unwrap();
                        let files = format!("pub const FILES: &[&str] = &[\"{out}/files.rs\"];");
                        std::fs::write(format!("{out}/files.rs"), files).unwrap();
                        let code = "pub fn two() -> usize { 2 }";
                        std::fs::write(format!("{out}/code.rs"), code).unwrap();
                    }
                "#,
            )
            .file(
                "base/src/lib.rs",
                &format!(
                    "// {nonce}\ninclude!(concat!(env!(\"OUT_DIR\"), \"/{include}\"));\n{base}"
                ),
            )
            .file(
                "mid/Cargo.toml",
                &manifest("mid", "base = { path = \"../base\" }"),
            )
            .file("mid/src/lib.rs", "pub fn n() -> usize { base::n() * 3 }")
            .file(
                "app/Cargo.toml",
                &manifest(
                    "app",
                    "base = { path = \"../base\" }\nmid = { path = \"../mid\" }",
                ),
            )
            .file(
                "app/src/main.rs",
                r#"fn main() { println!("{} {}", base::n(), mid::n()); }"#,
            )
            .build()
    };
    let build = |p: &Project| {
        let mut e = buck(p, "build -v");
        e.env("RUSTC_WRAPPER", &wrapper);
        e
    };
    std::fs::write(&fail, "").unwrap();
    build(&checkout("a"))
        .with_status(101)
        .with_stderr_contains("[..]could not compile `base` (lib)[..]")
        .run();
    std::fs::remove_file(&fail).unwrap();

    let b = checkout("b");
    let output = build(&b).run();
    b.process(b.bin("app")).with_stdout_data(said).run();
    String::from_utf8(output.stderr).unwrap()
}

/// A library is the same whichever checkout makes it, though its script
/// writes `OUT_DIR` in a file the library does not read, as
/// cranelift-assembler-x64's does: a library made here must go with the
/// metadata another checkout put in the cache, and is not this one's alone.
#[cfg(unix)]
#[cargo_test]
fn a_library_goes_with_its_metadata_from_another_checkout() {
    require_buck!();
    let said =
        library_made_apart_from_its_metadata("code.rs", "pub fn n() -> usize { two() }", "2 6\n");
    assert!(!said.contains("names this checkout"), "{said}");
}

/// As [`a_library_goes_with_its_metadata_from_another_checkout`], for one
/// that holds its `OUT_DIR`, so is another in each checkout: the two that do
/// not match are noticed, and both made here.
#[cfg(unix)]
#[cargo_test]
fn a_library_unlike_its_cached_metadata_is_made_again() {
    require_buck!();
    let base = "pub fn n() -> usize { FILES.len() * 2 }";
    let said = library_made_apart_from_its_metadata("files.rs", base, "2 6\n");
    assert!(
        said.contains("Learned `base` (lib) names this checkout"),
        "{said}"
    );
}

#[cargo_test]
fn pipelined_library_using_const_random_links() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["const-random-macro", "base", "mid", "app"]
            "#,
        )
        .file(
            "const-random-macro/Cargo.toml",
            r#"
                [package]
                name = "const-random-macro"
                version = "0.1.0"
                edition = "2024"

                [lib]
                proc-macro = true
            "#,
        )
        // As const-random-macro does: seeded when it is compiled, else
        // random in every compile that calls it.
        .file(
            "const-random-macro/src/lib.rs",
            r#"
                use proc_macro::TokenStream;
                #[proc_macro]
                pub fn const_random(_: TokenStream) -> TokenStream {
                    let value: u128 = match option_env!("CONST_RANDOM_SEED") {
                        Some(seed) => seed.bytes().map(u128::from).sum(),
                        None => std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_nanos(),
                    };
                    format!("{value}u128").parse().unwrap()
                }
            "#,
        )
        .file(
            "base/Cargo.toml",
            r#"
                [package]
                name = "base"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                const-random-macro = { path = "../const-random-macro" }
            "#,
        )
        .file(
            "base/src/lib.rs",
            r#"
                pub const TAG: u128 = const_random_macro::const_random!();
                pub fn n() -> u128 { TAG % 1 + 2 }
            "#,
        )
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                base = { path = "../base" }
            "#,
        )
        .file("mid/src/lib.rs", "pub fn n() -> u128 { base::n() * 3 }")
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                mid = { path = "../mid" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{}", mid::n()); }"#,
        )
        .build();

    // `base`'s two actions each expand `const_random!`: unseeded, they
    // disagree, and `mid`, compiled against one, cannot link with the other.
    buck(&p, "build").env("BARGO_PIPELINE", "on").run();
    p.process(p.bin("app")).with_stdout_data("6\n").run();
    // The seed is this machine's own: some crates key hashers with it.
    #[cfg(unix)]
    {
        let seed = paths::home().join(".cargo/bargo-const-random-seed");
        let mode = std::fs::metadata(&seed).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "`{}`", seed.display());
    }
}

#[cargo_test]
fn pipelining_does_not_allow_features_on_stable() {
    require_buck!();
    if cargo_test_support::is_nightly() {
        // A nightly toolchain allows `#![feature]`, under cargo too.
        eprintln!("skipped: on a nightly toolchain `#![feature]` is allowed");
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["base", "mid", "app"]
            "#,
        )
        .file(
            "base/Cargo.toml",
            r#"
                [package]
                name = "base"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(
            "base/src/lib.rs",
            "#![feature(rustc_attrs)]\npub fn n() -> u32 { 2 }",
        )
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                base = { path = "../base" }
            "#,
        )
        .file("mid/src/lib.rs", "pub fn n() -> u32 { base::n() * 3 }")
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                mid = { path = "../mid" }
            "#,
        )
        .file(
            "app/src/main.rs",
            r#"fn main() { println!("{}", mid::n()); }"#,
        )
        .build();

    // bargo needs `RUSTC_BOOTSTRAP` for its own `-Z` flag; the crate must
    // not get nightly features from it, as cargo on stable gives none.
    buck(&p, "build")
        .env("BARGO_PIPELINE", "on")
        .with_status(101)
        .with_stderr_contains("[..]rustc_attrs[..]")
        .run();
}

#[cargo_test]
fn timings_report_covers_actions_buck2_ran() {
    require_buck!();
    // A package's every file is an input: this one makes every unit run.
    let p = with_build_script("timings")
        .file("nonce.txt", &nonce().to_string())
        .build();

    buck(&p, "build --timings")
        .with_stderr_contains("[..]Timing[..]report saved to[..]cargo-timing[..].html[..]")
        .run();
    let report = p.read_file("target/cargo-timings/cargo-timing.html");
    // Each unit that ran, with how long it waited for a jobserver token
    // before its tool started, as a section of its bar.
    assert!(report.contains(r#""name": "gen""#), "no unit for `gen`");
    assert!(report.contains(r#""token""#), "no token section");
    assert!(report.contains(r#""run""#), "no run section");
}

#[cargo_test]
fn rustc_workspace_wrapper_sees_the_environment_it_relies_on() {
    require_buck!();
    // cargo-auditable is a real `RUSTC_WORKSPACE_WRAPPER`: `cargo auditable
    // build` sets variables on cargo that its wrapper reads when it runs.
    let auditable = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("cargo-auditable"))
        .find(|path| path.is_file());
    if auditable.is_none() {
        eprintln!("skipping buck2 backend test: cargo-auditable is not on PATH");
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "audited"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("nonce.txt", &nonce().to_string())
        .file("src/main.rs", r#"fn main() { println!("audited"); }"#)
        .build();
    p.cargo("generate-lockfile").run();

    buck(&p, "auditable build").run();
    p.process(p.bin("audited"))
        .with_stdout_data("audited\n")
        .run();
    // The dependency list is embedded, zlib-compressed JSON, in a section of
    // this name.
    let binary = std::fs::read(p.bin("audited")).unwrap();
    assert!(
        binary.windows(7).any(|w| w == b".dep-v0"),
        "the binary has no `.dep-v0` section"
    );
    let audit = embedded_audit_data(&binary).expect("no audit data in the binary");
    assert!(
        audit.contains(r#""name":"audited""#) && audit.contains(r#""packages""#),
        "the audit data does not list the package: {audit}"
    );
}

/// The first zlib stream in `binary` that inflates to cargo-auditable's JSON.
fn embedded_audit_data(binary: &[u8]) -> Option<String> {
    (0..binary.len().saturating_sub(2))
        .filter(|&at| binary[at] == 0x78 && [0x01, 0x5e, 0x9c, 0xda].contains(&binary[at + 1]))
        .find_map(|at| {
            let mut json = String::new();
            let mut inflate = flate2::read::ZlibDecoder::new(&binary[at..]);
            std::io::Read::read_to_string(&mut inflate, &mut json).ok()?;
            json.contains(r#""packages""#).then_some(json)
        })
}

#[cargo_test]
fn test_runs_doctests_against_dependencies_buck2_built() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "documented"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                helper = { path = "helper" }
            "#,
        )
        .file("nonce.txt", &nonce().to_string())
        .file(
            "src/lib.rs",
            r#"
                /// ```
                /// assert_eq!(documented::twice(helper::ONE), 2);
                /// ```
                pub fn twice(n: u32) -> u32 { 2 * n }

                #[test]
                fn unit_test_passes() {
                    assert_eq!(twice(helper::ONE), 2);
                }
            "#,
        )
        .file(
            "helper/Cargo.toml",
            r#"
                [package]
                name = "helper"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                leaf = { path = "../leaf" }
            "#,
        )
        // rustdoc finds `leaf`, a dependency of a dependency, through `-L`.
        .file("helper/src/lib.rs", "pub const ONE: u32 = leaf::ONE;")
        .file("leaf/Cargo.toml", &basic_manifest("leaf", "0.1.0"))
        .file("leaf/src/lib.rs", "pub const ONE: u32 = 1;")
        .build();

    // A fresh target directory: no rlib left behind by another backend.
    buck(&p, "test")
        .with_stderr_contains("[DOCTEST] documented")
        .with_stdout_contains("test src/lib.rs - twice (line 2) ... ok")
        .with_stdout_contains("test unit_test_passes ... ok")
        .run();
}

#[cargo_test]
fn nextest_runs_tests_built_by_buck2() {
    require_buck!();
    let nextest = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("cargo-nextest"))
        .find(|path| path.is_file());
    if nextest.is_none() {
        eprintln!("skipping buck2 backend test: cargo-nextest is not on PATH");
        return;
    }
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "tested"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("nonce.txt", &nonce().to_string())
        .file(
            "build.rs",
            r#"
                fn main() {
                    let out = std::env::var("OUT_DIR").unwrap();
                    std::fs::write(format!("{out}/answer.txt"), "42").unwrap();
                    println!("cargo::rustc-env=FROM_SCRIPT=yes");
                }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
                pub fn answer() -> u32 { 42 }

                #[cfg(test)]
                mod tests {
                    #[test]
                    fn unit_test_passes() {
                        assert_eq!(super::answer(), 42);
                        assert_eq!(env!("FROM_SCRIPT"), "yes");
                    }
                }
            "#,
        )
        .file(
            "tests/integration.rs",
            r#"
                #[test]
                fn integration_test_passes() {
                    assert_eq!(tested::answer(), 42);
                }

                #[test]
                fn sees_its_out_dir_at_run_time() {
                    // nextest sets OUT_DIR from cargo's build-script message.
                    let out = std::env::var("OUT_DIR").expect("no OUT_DIR at run time");
                    let answer = std::fs::read_to_string(format!("{out}/answer.txt")).unwrap();
                    assert_eq!(answer, "42");
                }
            "#,
        )
        .build();
    p.cargo("generate-lockfile").run();

    buck(&p, "nextest run --no-fail-fast")
        .with_stderr_contains("[..]PASS[..]tested::integration integration_test_passes[..]")
        .with_stderr_contains("[..]PASS[..]tested::integration sees_its_out_dir_at_run_time[..]")
        .with_stderr_contains("[..]PASS[..]tested tests::unit_test_passes[..]")
        .with_stderr_contains("[..]3 tests run: 3 passed[..]")
        .run();
}

#[cargo_test]
fn project_may_have_its_own_bargo_directory() {
    require_buck!();
    // macOS file systems ignore case: a `bargo` directory is `BARGO` too.
    let p = project()
        .file("src/lib.rs", "pub fn f() {}")
        .file("bargo/notes.txt", "the project's own files")
        .file("nonce.txt", &nonce().to_string())
        .build();

    buck(&p, "build").run();
    assert!(p.root().join("bargo").is_dir());
}

#[cargo_test]
fn integration_tests_can_run_the_package_binary() {
    require_buck!();
    let p = project()
        .file("src/main.rs", "fn main() { std::process::exit(7) }")
        .file("nonce.txt", &nonce().to_string())
        .file(
            "tests/runs_binary.rs",
            r#"
                #[test]
                fn binary_is_in_target_debug() {
                    let status = std::process::Command::new("target/debug/foo").status().unwrap();
                    assert_eq!(status.code(), Some(7));
                }
            "#,
        )
        .build();

    buck(&p, "test --test runs_binary")
        .with_stdout_contains("test binary_is_in_target_debug ... ok")
        .run();
}

#[cargo_test]
fn tests_see_build_script_paths_under_the_project_at_run_time() {
    require_buck!();
    let p = project()
        .file("nonce.txt", &nonce().to_string())
        .file("data/answer.txt", "42")
        .file(
            "build.rs",
            r#"
                fn main() {
                    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
                    println!("cargo::rustc-env=DATA_DIR={dir}/data");
                }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
                #[test]
                fn data_dir_is_real_at_run_time() {
                    // `cargo test` sets the script's variables when it runs tests.
                    let dir = std::env::var("DATA_DIR").unwrap();
                    assert_eq!(dir, env!("DATA_DIR"));
                    assert_eq!(std::fs::read_to_string(format!("{dir}/answer.txt")).unwrap(), "42");
                }
            "#,
        )
        .build();

    buck(&p, "test --lib")
        .with_stdout_contains("test data_dir_is_real_at_run_time ... ok")
        .run();
}

/// The JSON messages bargo printed on stdout, by `reason`.
fn messages(stdout: &[u8]) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn with_reason<'a>(
    messages: &'a [serde_json::Value],
    reason: &'a str,
) -> impl Iterator<Item = &'a serde_json::Value> {
    messages.iter().filter(move |m| m["reason"] == reason)
}

/// Each message's reason, target and diagnostic text: what both backends
/// must agree on, unlike paths, timing and freshness.
fn summary(messages: &[serde_json::Value]) -> Vec<String> {
    let mut summary: Vec<String> = messages
        .iter()
        .map(|m| {
            let target = &m["target"];
            let what = format!(
                "{} {} {}",
                target["kind"], target["name"], m["profile"]["test"]
            );
            match m["reason"].as_str().unwrap() {
                "compiler-message" => format!("message {what} {}", m["message"]["rendered"]),
                "compiler-artifact" => {
                    format!("artifact {what} exe={}", m["executable"].is_string())
                }
                "build-script-executed" => format!("script {} {}", m["cfgs"], m["env"]),
                reason => format!("{reason} {}", m["success"]),
            }
        })
        .collect();
    summary.sort();
    summary
}

#[cargo_test]
fn json_messages_match_the_job_queue() {
    require_buck!();
    let p = project()
        .file("nonce.txt", &nonce().to_string())
        .file(
            "build.rs",
            r#"fn main() { println!("cargo::rustc-cfg=from_script"); }"#,
        )
        .file("src/lib.rs", "pub fn unused_variable() { let x = 1; }")
        .file("src/main.rs", "fn main() {}")
        .build();

    let out = buck(&p, "build --message-format=json").run();
    let all = messages(&out.stdout);
    let cargo = p
        .cargo("build --message-format=json")
        .env("BARGO_BACKEND", "cargo")
        .run();
    assert_eq!(summary(&all), summary(&messages(&cargo.stdout)));

    let rendered = with_reason(&all, "compiler-message")
        .filter_map(|m| m["message"]["rendered"].as_str())
        .find(|r| r.contains("unused variable: `x`"))
        .expect("no warning");
    assert!(
        !rendered.contains('\x1b'),
        "colour is for json-diagnostic-rendered-ansi"
    );
    let script = with_reason(&all, "build-script-executed").next().unwrap();
    assert!(Path::new(script["out_dir"].as_str().unwrap()).is_dir());
    for artifact in with_reason(&all, "compiler-artifact") {
        if let Some(exe) = artifact["executable"].as_str() {
            assert!(Path::new(exe).is_file(), "{exe}");
        }
    }
}

#[cargo_test]
fn json_render_diagnostics_renders_them_on_stderr() {
    require_buck!();
    let p = project()
        .file("nonce.txt", &nonce().to_string())
        .file("src/lib.rs", "pub fn unused_variable() { let x = 1; }")
        .build();

    let out = buck(&p, "build --message-format=json-render-diagnostics")
        .with_stderr_contains("[WARNING] unused variable: `x`")
        .run();
    let all = messages(&out.stdout);
    assert_eq!(with_reason(&all, "compiler-message").count(), 0);
    assert_eq!(with_reason(&all, "compiler-artifact").count(), 1);
}

#[cargo_test]
fn json_build_finished_reports_failure() {
    require_buck!();
    let p = project()
        .file("nonce.txt", &nonce().to_string())
        .file("src/lib.rs", "pub fn broken() -> u32 { \"not a number\" }")
        .build();

    let out = buck(&p, "build --message-format=json")
        .with_status(101)
        .with_stderr_contains("[..]could not compile `foo` (lib) due to 1 previous error[..]")
        .run();
    let all = messages(&out.stdout);
    let cargo = p
        .cargo("build --message-format=json")
        .env("BARGO_BACKEND", "cargo")
        .with_status(101)
        .with_stderr_contains("[..]could not compile[..]")
        .run();
    assert_eq!(summary(&all), summary(&messages(&cargo.stdout)));
    let error = with_reason(&all, "compiler-message")
        .next()
        .expect("no error message");
    assert_eq!(error["message"]["level"], "error");
    let finished: Vec<_> = with_reason(&all, "build-finished").collect();
    assert_eq!(
        finished,
        [&serde_json::json!({"reason": "build-finished", "success": false})]
    );
}

#[cargo_test]
fn doctests_match_the_job_queue_in_awkward_cases() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "awkward"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                shout = { path = "shout" }

                [dev-dependencies]
                only_in_docs = { path = "only_in_docs" }
            "#,
        )
        .file("nonce.txt", &nonce().to_string())
        .file(
            "build.rs",
            r#"
                fn main() {
                    let out = std::env::var("OUT_DIR").unwrap();
                    std::fs::write(format!("{out}/generated.txt"), "from the script").unwrap();
                    println!("cargo::rustc-cfg=scripted");
                    println!("cargo::rustc-check-cfg=cfg(scripted)");
                }
            "#,
        )
        .file(
            "src/lib.rs",
            r#"
                /// Reads what the build script wrote, at doctest compile time.
                /// ```
                /// let text = include_str!(concat!(env!("OUT_DIR"), "/generated.txt"));
                /// assert_eq!(text, "from the script");
                /// assert!(awkward::scripted());
                /// ```
                pub fn scripted() -> bool { cfg!(scripted) }

                /// A proc-macro dependency and a dev-dependency.
                /// ```
                /// assert_eq!(shout::shout!(), "LOUD");
                /// assert_eq!(only_in_docs::VALUE, 3);
                /// ```
                /// ```compile_fail
                /// let x: u32 = "not a number";
                /// ```
                /// ```should_panic
                /// panic!("expected");
                /// ```
                /// ```no_run
                /// loop {}
                /// ```
                pub fn uses_macros() {}
            "#,
        )
        .file(
            "shout/Cargo.toml",
            r#"
                [package]
                name = "shout"
                version = "0.1.0"
                edition = "2024"

                [lib]
                proc-macro = true
            "#,
        )
        .file(
            "shout/src/lib.rs",
            r#"
                use proc_macro::TokenStream;
                #[proc_macro]
                pub fn shout(_: TokenStream) -> TokenStream { "\"LOUD\"".parse().unwrap() }
            "#,
        )
        .file(
            "only_in_docs/Cargo.toml",
            &basic_manifest("only_in_docs", "0.1.0"),
        )
        .file("only_in_docs/src/lib.rs", "pub const VALUE: u32 = 3;")
        .build();

    let results = |stdout: &[u8]| {
        let mut lines: Vec<String> = String::from_utf8_lossy(stdout)
            .lines()
            .filter(|l| l.starts_with("test ") || l.starts_with("test result"))
            .map(|l| l.split("; finished").next().unwrap().to_owned())
            .collect();
        lines.sort();
        lines
    };
    let buck = buck(&p, "test --doc").run();
    let cargo = p.cargo("test --doc").env("BARGO_BACKEND", "cargo").run();
    let buck = results(&buck.stdout);
    assert_eq!(buck, results(&cargo.stdout));
    // Edition 2024 merges doctests into groups, each with its own summary.
    let ok = buck
        .iter()
        .filter(|l| l.starts_with(&format!("test src{}", std::path::MAIN_SEPARATOR)))
        .filter(|l| l.ends_with("... ok"));
    assert_eq!(ok.count(), 5, "{buck:#?}");
}

#[cargo_test]
fn build_script_may_run_a_nested_build_as_the_wasm_builder_does() {
    require_buck!();
    // substrate-wasm-builder finds the target directory as the parent of
    // the `build` directory above OUT_DIR, builds the runtime with $CARGO
    // in `wbuild/` there, and includes the result by absolute path.
    let script = format!(
        r##"
            use std::path::PathBuf;
            fn main() {{
                // {nonce}
                let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
                let target = out_dir
                    .ancestors()
                    .find(|dir| dir.ends_with("build"))
                    .and_then(|build| build.parent())
                    .expect("no `build` directory above OUT_DIR")
                    .to_path_buf();
                let project = target.join("wbuild/inner");
                std::fs::create_dir_all(project.join("src")).unwrap();
                std::fs::write(
                    project.join("Cargo.toml"),
                    "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n",
                )
                .unwrap();
                std::fs::write(
                    project.join("src/main.rs"),
                    "fn main() {{ print!(\"nested ok\") }}",
                )
                .unwrap();
                let cargo = std::env::var("CARGO").unwrap();
                let status = std::process::Command::new(&cargo)
                    .args(["build", "--quiet", "--manifest-path"])
                    .arg(project.join("Cargo.toml"))
                    .env("CARGO_TARGET_DIR", project.join("target"))
                    .status()
                    .unwrap();
                assert!(status.success());
                let built = project.join("target/debug/inner");
                let blob = std::process::Command::new(built).output().unwrap().stdout;
                let blob_path = project.join("blob.bin");
                std::fs::write(&blob_path, blob).unwrap();
                std::fs::write(
                    out_dir.join("blob.rs"),
                    format!("pub const BLOB: &[u8] = include_bytes!({{:?}});", blob_path),
                )
                .unwrap();
            }}
        "##,
        nonce = nonce(),
    );
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "runtime"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file("build.rs", &script)
        .file(
            "src/main.rs",
            r#"
                include!(concat!(env!("OUT_DIR"), "/blob.rs"));
                fn main() { print!("{}", std::str::from_utf8(BLOB).unwrap()); }
            "#,
        )
        .build();

    buck(&p, "build").run();
    p.process(p.bin("runtime"))
        .with_stdout_data("nested ok")
        .run();

    // The nested build ran on the job queue, not as a buck2 project inside
    // buck2's output; and its target directory, a cache by its CACHEDIR.TAG,
    // is not kept as part of the script's output.
    // Action outputs; buck2 tags `v2` itself as a cache.
    let buck_out = p.root().join("target/bargo/debug/buck-out/v2/art");
    assert!(buck_out.is_dir());
    let found = |name: &str| {
        walkdir::WalkDir::new(&buck_out)
            .into_iter()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name() == name)
    };
    assert!(!found(".bargo.buck"), "the nested build used buck2");
    assert!(
        !found("CACHEDIR.TAG"),
        "the nested target directory was kept"
    );
}

/// A package whose build script generates code naming a file it wrote, by
/// absolute path, as substrate-wasm-builder's `wasm_binary.rs` does; it
/// depends on `dep`, which says `word`.
fn includes_by_absolute_path(dir: &str, nonce: u128, word: &str) -> Project {
    let script = format!(
        r##"
            fn main() {{
                // {nonce}
                let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
                std::fs::write(out.join("blob.bin"), "from the script").unwrap();
                std::fs::write(
                    out.join("blob.rs"),
                    format!("pub const BLOB: &[u8] = include_bytes!({{:?}});", out.join("blob.bin")),
                )
                .unwrap();
            }}
        "##
    );
    project()
        .at(dir)
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["runtime", "dep"]
            "#,
        )
        .file(
            "runtime/Cargo.toml",
            r#"
                [package]
                name = "runtime"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                dep = { path = "../dep" }
            "#,
        )
        .file("runtime/build.rs", &script)
        .file(
            "runtime/src/main.rs",
            r#"
                include!(concat!(env!("OUT_DIR"), "/blob.rs"));
                fn main() { print!("{} {}", std::str::from_utf8(BLOB).unwrap(), dep::WORD); }
            "#,
        )
        .file("dep/Cargo.toml", &basic_manifest("dep", "0.1.0"))
        .file(
            "dep/src/lib.rs",
            &format!("// {nonce}\npub const WORD: &str = {word:?};"),
        )
        .build()
}

#[cargo_test]
fn script_output_naming_its_checkout_is_used_from_another() {
    require_buck!();
    let nonce = nonce();
    let a = includes_by_absolute_path("a", nonce, "first");
    buck(&a, "build").run();

    // `dep` differs, so `runtime` is compiled again; its build script's
    // result comes from the cache, made in `a`. Without `a`, the path it
    // names must still lead to this checkout's copy.
    let b = includes_by_absolute_path("b", nonce, "second");
    std::fs::remove_dir_all(a.root()).unwrap();
    buck(&b, "build -v")
        .with_stderr_contains("[..]Commands: 4 (cached: 2, remote: 0, local: 2)[..]")
        .run();
    b.process(b.bin("runtime"))
        .with_stdout_data("from the script second")
        .run();
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        // Not the machine's own hooks, signing and ignored files.
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.excludesFile=/dev/null",
        ])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

#[cargo_test]
fn build_script_reading_git_and_cargo_state_is_shared_by_clones() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    // As substrate's scripts do: stamp the commit, and ask cargo about the
    // workspace. A clone at the same commit must get the same result.
    let script = format!(
        r#"
            fn main() {{
                // {nonce}
                let run = |program: &str, args: &[&str]| {{
                    let out = std::process::Command::new(program).args(args).output().unwrap();
                    assert!(out.status.success(), "{{program}} {{args:?}}");
                    String::from_utf8(out.stdout).unwrap()
                }};
                let commit = run("git", &["rev-parse", "--short", "HEAD"]);
                let cargo = std::env::var("CARGO").unwrap();
                run(&cargo, &["metadata", "--format-version", "1", "--no-deps", "--offline"]);
                println!("cargo::rustc-env=COMMIT={{}}", commit.trim());
            }}
        "#,
        nonce = nonce(),
    );
    // In a member: the repository around it is outside its package.
    let a = project()
        .at("a")
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["stamped"]
            "#,
        )
        .file(
            "stamped/Cargo.toml",
            r#"
                [package]
                name = "stamped"
                version = "0.1.0"
                edition = "2024"
            "#,
        )
        .file(".gitignore", "/target\n")
        .file("stamped/build.rs", &script)
        .file(
            "stamped/src/main.rs",
            r#"fn main() { print!("{}", env!("COMMIT").len()); }"#,
        )
        .build();
    git(&a.root(), &["init", "-q"]);
    git(&a.root(), &["add", "."]);
    git(&a.root(), &["commit", "-q", "-m", "first"]);
    buck(&a, "build").run();

    // What `a` learned reaches the clone through this machine's record.
    let b = paths::root().join("b");
    git(&paths::root(), &["clone", "-q", "a", "b"]);
    let b = Project::from_template(&b);
    buck(&b, "build -v")
        .with_stderr_does_not_contain("[..]Learned build script[..]")
        .with_stderr_contains("[..]Commands: 3 (cached: 3, remote: 0, local: 0)[..]")
        .run();
    b.process(b.bin("stamped")).with_stdout_data("7").run();
}

/// Waits out Linux's "Text file busy": a test thread that forks while
/// `program` is still open for writing hands the child the open file, and
/// running it fails until that child has gone on to exec.
fn wait_until_executable(program: &Path) {
    for _ in 0..100 {
        match std::process::Command::new(program)
            .arg("--version")
            .output()
        {
            // ETXTBSY on Linux.
            Err(err) if err.raw_os_error() == Some(26) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => return,
        }
    }
    panic!("`{}` stayed busy", program.display());
}

#[cargo_test]
fn bargo_installed_elsewhere_hits_cache() {
    require_buck!();
    // As a CI image installing bargo where a laptop builds it: where bargo
    // lives is not what its actions do.
    // Unique, so nothing an earlier run cached is reused.
    let answer = (nonce() % 1_000_000_000).to_string();
    let a = workspace("a", &answer).build();
    buck(&a, "build -v -p app").run();

    let elsewhere = paths::root().join("installed/bin");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let bargo = elsewhere.join("bargo");
    std::fs::copy(crate::utils::cargo_exe(), &bargo).unwrap();
    wait_until_executable(&bargo);
    let b = workspace("b", &answer).build();
    b.process(&bargo)
        .arg("build")
        .arg("-v")
        .arg("-p")
        .arg("app")
        .env("BARGO_BACKEND", "buck")
        .env("BARGO_BUCK2_ARGS", "--no-buckd")
        .env("BARGO_SHOW_BUCK2", "1")
        .with_stderr_contains("[..]Commands: 2 (cached: 2, remote: 0, local: 0)[..]")
        .run();
    b.process(b.bin("app"))
        .with_stdout_data(format!("answer {answer}\n"))
        .run();
}

#[cargo_test]
fn buck2_crawls_the_project_rather_than_watch_it() {
    require_buck!();
    let p = workspace("foo", "7").build();
    buck(&p, "build").run();
    // macOS's file events report buck2's own writes in buck-out as a missed
    // change at the project's root, and buck2 then drops all it knew: every
    // no-op build analysed every target again, some 3.5 s.
    p.process("buck2")
        .cwd(p.root().join("target/bargo/debug"))
        .args(&["--no-buckd", "audit", "config", "buck2.file_watcher"])
        .with_stdout_contains("[..]fs_hash_crawler[..]")
        .run();
}

/// buck2 reads its file watcher only when its daemon starts: a daemon started
/// before bargo chose the crawler kept watching, and cleared its graph on
/// every build, until something else restarted it.
#[cargo_test]
fn daemon_started_with_other_settings_is_restarted() {
    require_buck!();
    let p = workspace("foo", "7").build();
    buck(&p, "build").run();
    let project = p.root().join("target/bargo/debug");
    let buckd = || {
        let mut e = p.process("buck2");
        e.cwd(&project);
        e
    };
    let _daemon = Daemon(&p);
    // A daemon as an older bargo left it: started without these settings.
    let config = project.join(".buckconfig");
    let ours = std::fs::read_to_string(&config).unwrap();
    let older: String = ours
        .lines()
        .filter(|l| !l.starts_with("file_watcher") && !l.starts_with("daemon_buster"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(&config, older).unwrap();
    buckd().args(&["server"]).run();
    // test-support shows `\` as `/`: status's escaped quotes read `/"`.
    buckd()
        .args(&["status"])
        .with_stdout_contains(r#"[..]daemon_buster/":null[..]"#)
        .run();

    buck(&p, "build").env("BARGO_BUCK2_ARGS", "").run();
    buckd()
        .args(&["status"])
        .with_stdout_contains(r#"[..]daemon_buster/":/"1/"[..]"#)
        .run();
}

/// buck2's daemon otherwise lingers 4 days after its last command: one per
/// checkout built, each holding memory, though cargo leaves nothing running.
#[cargo_test]
fn an_idle_daemon_stops_by_itself() {
    require_buck!();
    let p = workspace("foo", "7").build();
    let _daemon = Daemon(&p);
    buck(&p, "build").env("BARGO_BUCK2_ARGS", "").run();
    let mut status = p.process("buck2");
    status
        .cwd(p.root().join("target/bargo/debug"))
        .arg("status");
    // test-support shows `\` as `/`: status's escaped quotes read `/"`.
    status
        .with_stdout_contains(r#"[..]daemon_idle_timeout_s/":1800[..]"#)
        .run();
}

#[cargo_test]
fn buck2_is_the_default_backend() {
    require_buck!();
    let p = workspace("foo", "7").build();
    p.cargo("build -v")
        .env_remove("BARGO_BACKEND")
        .env("BARGO_BUCK2_ARGS", "--no-buckd")
        .env("BARGO_SHOW_BUCK2", "1")
        .with_stderr_contains("[..]Commands: [..]")
        .run();
    assert!(p.root().join("target/bargo/debug/buck-out/v2").is_dir());
}

/// A `PATH` with no `buck2` on it, but still `rustc`.
fn path_without_buck2() -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let buck2 = format!("buck2{}", std::env::consts::EXE_SUFFIX);
    let kept = std::env::split_paths(&path).filter(|dir| !dir.join(&buck2).exists());
    std::env::join_paths(kept).unwrap()
}

#[cargo_test]
fn default_backend_falls_back_to_cargo_without_buck2() {
    let p = workspace("foo", "8").build();
    p.cargo("build")
        .env_remove("BARGO_BACKEND")
        .env("PATH", path_without_buck2())
        .with_stderr_contains(
            "[WARNING] `buck2` is not on PATH; building with cargo's job queue[..]",
        )
        .run();
    assert!(!p.root().join("target/bargo").exists());
    p.process(p.bin("app")).with_stdout_data("answer 8\n").run();
}

#[cargo_test]
fn buck_backend_asked_for_requires_buck2() {
    let p = workspace("foo", "9").build();
    p.cargo("build")
        .env("BARGO_BACKEND", "buck")
        .env("PATH", path_without_buck2())
        .with_status(101)
        .with_stderr_contains("[ERROR] `buck2` is not on PATH[..]")
        .run();
}

/// Another build's `target/` can hold FIFOs (cargo's own testsuite leaves some);
/// buck2 hashing one would block forever.
#[cfg(unix)]
#[cargo_test]
fn default_target_dir_is_ignored_with_another_target_dir() {
    require_buck!();
    let p = workspace("foo", "10").build();
    std::fs::create_dir_all(p.root().join("target/tmp")).unwrap();
    let fifo = p.root().join("target/tmp/blocks-when-read");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    p.cargo("build --target-dir out")
        .env("BARGO_BACKEND", "buck")
        .env("BARGO_BUCK2_ARGS", "--no-buckd")
        .run();
}

/// buck2 takes the outermost `.buckconfig` as its project root; a workspace
/// inside another buck2 project (or another bargo build) must stay its own root.
#[cargo_test]
fn workspace_inside_another_buck2_project_is_its_own_root() {
    require_buck!();
    let p = workspace("outer/foo", "11").build();
    std::fs::write(p.root().join("../.buckconfig"), "[cells]\nroot = .\n").unwrap();
    p.cargo("build")
        .env("BARGO_BACKEND", "buck")
        .env("BARGO_BUCK2_ARGS", "--no-buckd")
        .run();
    p.process(p.bin("app"))
        .with_stdout_data("answer 11\n")
        .run();
    assert!(!p.root().join("../buck-out").exists());
}

/// Where no REAPI cache can run (bazel-remote has no Windows build), buck2
/// still builds, with its local cache only.
#[cargo_test]
fn cache_off_builds_with_buck2_alone() {
    let found = std::process::Command::new("buck2")
        .arg("--version")
        .output();
    if !found.is_ok_and(|o| o.status.success()) {
        eprintln!("skipping buck2 backend test: `buck2` is not on PATH");
        return;
    }
    let p = workspace("foo", "12").build();
    p.cargo("build -v")
        .env("BARGO_BACKEND", "buck")
        .env("BARGO_CACHE_ADDRESS", "off")
        .env("BARGO_BUCK2_ARGS", "--no-buckd")
        .env("BARGO_SHOW_BUCK2", "1")
        .with_stderr_contains("[..]Commands: [..]")
        .run();
    p.process(p.bin("app"))
        .with_stdout_data("answer 12\n")
        .run();
    let config = std::fs::read_to_string(p.root().join("target/bargo/debug/.buckconfig")).unwrap();
    assert!(!config.contains("buck2_re_client"), "{config}");
}

/// bargo installed as `cargo`, linked under that name, as setup-bargo does.
fn as_cargo(p: &cargo_test_support::Project) -> std::path::PathBuf {
    let dir = p.root().join("shim");
    std::fs::create_dir_all(&dir).unwrap();
    let link = dir.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
    let bargo = crate::utils::cargo_exe();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&bargo, &link).unwrap();
    #[cfg(windows)]
    std::fs::copy(&bargo, &link).unwrap();
    link
}

fn have_rustup() -> bool {
    std::process::Command::new("rustup")
        .arg("--version")
        .output()
        .is_ok()
}

/// As rustup's proxy does, `+toolchain` picks the toolchain: bargo installed
/// as `cargo` takes the proxy's place.
#[cargo_test]
fn plus_toolchain_is_handed_to_rustup() {
    if !have_rustup() {
        eprintln!("skipping: `rustup` is not on PATH");
        return;
    }
    let p = workspace("foo", "13").build();
    p.process(as_cargo(&p))
        .arg("+bargo-no-such-toolchain")
        .arg("build")
        .with_status(1)
        .with_stderr_contains("[..]bargo-no-such-toolchain[..]")
        .with_stderr_does_not_contain("[..]no such command[..]")
        .run();
}

/// Under its own name bargo is cargo, which rustup's proxy runs: `+` is
/// cargo's error, as upstream's tests expect.
#[cargo_test]
fn plus_toolchain_is_cargo_s_error_under_bargo_s_name() {
    let p = workspace("foo", "15").build();
    p.cargo("+bargo-no-such-toolchain build")
        .with_status(101)
        .with_stderr_contains("[..]no such command: `+bargo-no-such-toolchain`[..]")
        .run();
}

/// The proxy runs cargo with RUSTUP_TOOLCHAIN set, which nested cargo and
/// rustc calls rely on: bargo as `cargo` does the same.
#[cargo_test]
fn as_cargo_runs_under_rustup_like_its_proxy() {
    if !have_rustup() {
        eprintln!("skipping: `rustup` is not on PATH");
        return;
    }
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
        .file(
            "src/main.rs",
            r#"fn main() { print!("{}", std::env::var("RUSTUP_TOOLCHAIN").is_ok()); }"#,
        )
        .build();
    p.process(as_cargo(&p))
        .args(&["run", "-q"])
        .env_remove("RUSTUP_TOOLCHAIN")
        .env("BARGO_BACKEND", "cargo")
        .with_stdout_data("true")
        .run();
}

/// A stand-in for rustup with the toolchains `one`, its default, and `two`,
/// which say they are different compilers. Its proxies pick as rustup's do: by
/// `RUSTUP_TOOLCHAIN`, else the nearest `rust-toolchain.toml` above. Returns
/// the PATH and the `RUSTUP_HOME` to run with.
#[cfg(unix)]
fn two_toolchains() -> (std::ffi::OsString, std::path::PathBuf) {
    let script = |path: &Path, text: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\n{text}")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let sysroot = std::process::Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    let sysroot = String::from_utf8(sysroot.stdout).unwrap();
    let rustc = Path::new(sysroot.trim()).join("bin/rustc");
    let home = paths::root().join("rustup-home");
    for (name, hash) in [("one", "1"), ("two", "2")] {
        script(
            &home.join("toolchains").join(name).join("bin/rustc"),
            &format!(
                "if [ \"$*\" = -vV ]; then\n\
                 '{0}' -vV | sed 's/^commit-hash: .*/commit-hash: {1}/'\n\
                 else exec '{0}' \"$@\"; fi\n",
                rustc.display(),
                hash.repeat(40),
            ),
        );
    }
    // The name in the sysroot both print, which actions are given.
    let real = Path::new(sysroot.trim()).file_name().unwrap();
    std::os::unix::fs::symlink("one", home.join("toolchains").join(real)).unwrap();
    let bin = paths::root().join("rustup-bin");
    script(
        &bin.join("rustup"),
        r#"t=$RUSTUP_TOOLCHAIN d=$PWD
if [ "${0##*/} $1" = "rustup run" ]; then
    export RUSTUP_TOOLCHAIN="$2"
    shift 2
    exec "$@"
fi
while [ -z "$t" ] && [ -n "$d" ]; do
    if [ -f "$d/rust-toolchain.toml" ]; then
        t=$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$d/rust-toolchain.toml")
    fi
    d=${d%/*}
done
t=${t:-one}
if [ "${0##*/}" = rustup ]; then echo "$t (because)"; exit; fi
export RUSTUP_TOOLCHAIN="$t"
exec "$RUSTUP_HOME/toolchains/$t/bin/${0##*/}" "$@"
"#,
    );
    std::os::unix::fs::symlink("rustup", bin.join("rustc")).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)));
    (path.unwrap(), home)
}

/// Started by its own name, bargo has no proxy to name the toolchain. A crate
/// may ship a `rust-toolchain.toml`, for its own developers: it is not to
/// choose the compiler of who depends on it.
#[cfg(unix)]
#[cargo_test]
fn a_dependency_s_toolchain_file_does_not_choose_the_compiler() {
    let (path, home) = two_toolchains();
    Package::new("pins", "1.0.0")
        .file("rust-toolchain.toml", "[toolchain]\nchannel = \"two\"\n")
        .file("build.rs", SAYS_ITS_COMPILER)
        .file("src/lib.rs", r#"pub const BY: &str = env!("BY");"#)
        .publish();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "foo"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                pins = "1"
            "#,
        )
        .file("src/main.rs", r#"fn main() { println!("{}", pins::BY); }"#)
        .build();
    p.cargo("run -q")
        .env("BARGO_BACKEND", "cargo")
        .env("PATH", path)
        .env("RUSTUP_HOME", home)
        .env_remove("RUSTUP_TOOLCHAIN")
        .with_stdout_data(format!("{}\n", "1".repeat(40)))
        .run();
}

/// A build script that passes on, as `BY`, the commit of the `rustc` that its
/// PATH finds.
#[cfg(unix)]
const SAYS_ITS_COMPILER: &str = r#"
    fn main() {
        let out = std::process::Command::new("rustc").arg("-vV").output().unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        let hash = out.lines().find_map(|l| l.strip_prefix("commit-hash: ")).unwrap();
        println!("cargo::rustc-env=BY={hash}");
    }
"#;

/// What a compiler said of itself is kept between builds, by rustup's
/// variables. Without them it was kept when the toolchain changed, so results
/// were looked up, and shared, as the old compiler's.
#[cfg(unix)]
#[cargo_test]
fn another_toolchain_builds_again() {
    require_buck!();
    let (path, home) = two_toolchains();
    for backend in ["buck", "cargo"] {
        let p = project()
            .at(backend)
            .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
            .file("src/main.rs", &format!("fn main() {{}} // {}", nonce()))
            .build();
        let build = || {
            let mut build = buck(&p, "build");
            build
                .env("BARGO_BACKEND", backend)
                .env("PATH", &path)
                .env("RUSTUP_HOME", &home)
                .env_remove("RUSTUP_TOOLCHAIN");
            build
        };
        build().with_stderr_contains("[COMPILING] foo[..]").run();
        build()
            .with_stderr_does_not_contain("[COMPILING] foo[..]")
            .run();
        // The compiler that buck2's results are keyed by.
        let key = || {
            let units = p.root().join("target/bargo/debug/.bargo/units.json");
            let units = std::fs::read(units).unwrap();
            serde_json::from_slice::<serde_json::Value>(&units).unwrap()["rustc"].clone()
        };
        let one = (backend == "buck").then(key);
        p.change_file("rust-toolchain.toml", "[toolchain]\nchannel = \"two\"\n");
        build().with_stderr_contains("[COMPILING] foo[..]").run();
        if let Some(one) = one {
            assert_ne!(one, key());
        }
    }
}

/// A `rustc` that is not rustup's, as in a Nix shell, stays the one used,
/// though rustup is installed too.
#[cfg(unix)]
#[cargo_test]
fn a_rustc_that_is_not_rustup_s_is_left_alone() {
    let (path, home) = two_toolchains();
    let own = paths::root().join("own-bin");
    std::fs::create_dir_all(&own).unwrap();
    std::os::unix::fs::symlink(home.join("toolchains/two/bin/rustc"), own.join("rustc")).unwrap();
    let path = std::env::join_paths(std::iter::once(own).chain(std::env::split_paths(&path)));
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
        .file("build.rs", SAYS_ITS_COMPILER)
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("BY")); }"#,
        )
        .build();
    p.cargo("run -q")
        .env("BARGO_BACKEND", "cargo")
        .env("PATH", path.unwrap())
        .env("RUSTUP_HOME", home)
        .env_remove("RUSTUP_TOOLCHAIN")
        .with_stdout_data(format!("{}\n", "2".repeat(40)))
        .run();
}

/// `cargo doc` builds on buck2 by default, as `cargo build` does.
#[cargo_test]
fn doc_builds_with_buck2_by_default() {
    require_buck!();
    let p = workspace("foo", "14").build();
    let mut doc = p.cargo("doc --no-deps");
    if unconfinable_here() {
        // Its own warning, not the one about the backend.
        doc.env("BARGO_CONFINE", "off");
    }
    doc.env_remove("BARGO_BACKEND")
        .env("BARGO_BUCK2_ARGS", "--no-buckd")
        .env("BARGO_SHOW_BUCK2", "1")
        .with_stderr_contains("[..]Commands: [..]")
        .with_stderr_does_not_contain("[WARNING][..]")
        .run();
    assert!(p.root().join("target/doc/util/index.html").is_file());
    assert!(p.root().join("target/doc/app/index.html").is_file());
}

/// A script that reads `BARGO_TEST_SETTING`, which bargo learns.
fn setting_project(name: &str) -> Project {
    let p = project()
        .at(name)
        .file("Cargo.toml", &basic_manifest("setting", "0.1.0"))
        .file(
            "build.rs",
            &format!(
                r#"
                    fn main() {{
                        // {}
                        println!("cargo::rerun-if-env-changed=BARGO_TEST_SETTING");
                        let value = std::env::var("BARGO_TEST_SETTING").unwrap_or("unset".into());
                        println!("cargo::rustc-env=SETTING={{value}}");
                    }}
                "#,
                nonce()
            ),
        )
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("SETTING")); }"#,
        )
        .build();
    p.cargo("generate-lockfile").run();
    p
}

/// A workspace that is a buck2 project of its own builds on buck2 too:
/// bargo's project is in the target directory, and theirs is left alone.
#[cargo_test]
fn own_buckconfig_is_left_alone() {
    require_buck!();
    let p = workspace("foo", "10")
        .file(".buckconfig", "[cells]\nroot = .\n")
        .build();
    buck(&p, "build").run();
    p.process(p.bin("app"))
        .with_stdout_data("answer 10\n")
        .run();
    assert_eq!(p.read_file(".buckconfig"), "[cells]\nroot = .\n");
}

/// Upstream may not want bargo's files: a build leaves nothing in the
/// workspace but the target directory, even when it learns something.
#[cargo_test]
fn a_build_leaves_only_target() {
    require_buck!();
    let p = setting_project("leaves");
    let before = entries(&p.root());
    buck(&p, "build").env("BARGO_TEST_SETTING", "one").run();
    let learned = std::fs::read_to_string(learned_file(&p)).unwrap_or_default();
    assert!(learned.contains("BARGO_TEST_SETTING"), "{learned}");
    buck(&p, "doc").run();
    let added: Vec<String> = entries(&p.root()).difference(&before).cloned().collect();
    assert_eq!(added, ["target"]);
}

/// A package built alone in a new checkout does not stop the others from
/// starting from what was learned of them: the full build after it learns
/// nothing, instead of running their scripts again round after round.
#[cargo_test]
fn building_one_package_first_does_not_stop_the_rest_starting_from_what_was_learned() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let shared = format!("shared-{}\n", nonce() % 1_000_000);
    let a = project()
        .at("a")
        .file("Cargo.toml", "[workspace]\nmembers = [\"peeks\", \"alone\"]\n")
        .file("shared.txt", &shared)
        .file("peeks/Cargo.toml", &basic_manifest("peeks", "0.1.0"))
        .file(
            "peeks/build.rs",
            r#"
                fn main() {
                    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
                    let text = std::fs::read_to_string(dir.join("../shared.txt")).unwrap();
                    println!("cargo::rustc-env=SHARED={}", text.trim());
                }
            "#,
        )
        .file("peeks/src/main.rs", r#"fn main() { println!("{}", env!("SHARED")); }"#)
        .file("alone/Cargo.toml", &basic_manifest("alone", "0.1.0"))
        .file("alone.txt", "alone\n")
        .file("alone/build.rs", "fn main() {}")
        .file("alone/src/main.rs", "fn main() {}")
        .build();
    let repo = git::init(&a.root());
    git::add(&repo);
    git::commit(&repo);
    buck(&a, "build").run();

    let b = git_clone(&a, "b");
    // Something new to learn in the package built alone.
    b.change_file(
        "alone/build.rs",
        r#"fn main() { std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../alone.txt")).unwrap(); }"#,
    );
    buck(&b, "build -p alone -v")
        .with_stderr_contains("[..]Learned build script of `alone` reads `alone.txt`[..]")
        .run();
    buck(&b, "build")
        .with_stderr_does_not_contain("[..]Learned[..]")
        .run();
    b.process(b.bin("peeks")).with_stdout_data(shared).run();
}

/// Every name in `dir`, its subdirectories' included, relative to it; not
/// under `target`.
fn entries(dir: &std::path::Path) -> std::collections::BTreeSet<String> {
    walkdir::WalkDir::new(dir)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| e.file_name() != "target" || e.depth() > 1)
        .filter_map(Result::ok)
        .map(|e| {
            e.path()
                .strip_prefix(dir)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .chain(dir.join("target").exists().then(|| "target".to_owned()))
        .collect()
}

/// cc-rs reports a C compiler's errors on the script's stdout, as
/// `cargo:warning`s: a failed script's stdout must be shown, as cargo does.
#[cargo_test]
fn failed_build_script_shows_its_stdout() {
    require_buck!();
    let p = project()
        .at("failing")
        .file("Cargo.toml", &basic_manifest("failing", "0.1.0"))
        .file(
            "build.rs",
            &format!(
                r#"
                    fn main() {{
                        // {}
                        println!("cargo:warning=openssl/ssl.h: No such file or directory");
                        std::process::exit(1);
                    }}
                "#,
                nonce()
            ),
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains("[..]openssl/ssl.h: No such file or directory[..]")
        .run();
}

/// A build that went to another target directory inside the workspace leaves
/// that directory behind, with buck2's output and bargo's jobserver FIFO in it.
/// buck2 must not read it as source: hashing a FIFO blocks forever.
#[cargo_test]
fn another_target_dir_in_the_workspace_is_not_source() {
    require_buck!();
    let p = project().file("src/main.rs", "fn main() {}").build();
    buck(&p, "build")
        .env("CARGO_TARGET_DIR", "foo/target")
        .run();
    buck(&p, "build").run();
    assert!(p.bin("foo").is_file());
}

/// One step of a [`same_as_job_queue`] script.
enum Step<'a> {
    /// A cargo command, as `p.cargo` takes it.
    Run(&'a str),
    /// Replaces a file's contents.
    Edit(&'a str, &'a str),
}

/// Runs `steps` on cargo's job queue, then from a clean target directory on
/// buck2, and fails unless every command printed the same and exited the same.
fn same_as_job_queue(p: &Project, steps: &[Step<'_>]) {
    compare_with_job_queue(p, steps, str::to_owned);
}

/// [`same_as_job_queue`] where units run side by side: the job queue starts
/// each when what it waits on finishes, so the order of a run of status
/// lines depends on which finished first. Each such run is compared sorted.
fn same_as_job_queue_in_any_order(p: &Project, steps: &[Step<'_>]) {
    compare_with_job_queue(p, steps, sort_status_runs);
}

fn sort_status_runs(transcript: &str) -> String {
    const STATUS: &[&str] = &["Checking ", "Compiling ", "Documenting ", "Fresh "];
    let mut out = String::new();
    let mut run: Vec<&str> = Vec::new();
    for line in transcript.lines() {
        if STATUS.iter().any(|s| line.trim_start().starts_with(s)) {
            run.push(line);
            continue;
        }
        run.sort();
        run.drain(..).for_each(|l| out.push_str(&format!("{l}\n")));
        out.push_str(&format!("{line}\n"));
    }
    run.sort();
    run.drain(..).for_each(|l| out.push_str(&format!("{l}\n")));
    out
}

fn compare_with_job_queue(p: &Project, steps: &[Step<'_>], canon: fn(&str) -> String) {
    p.cargo("generate-lockfile").run();
    let originals: Vec<(&str, String)> = steps
        .iter()
        .filter_map(|step| match step {
            Step::Edit(path, _) => Some((*path, p.read_file(path))),
            Step::Run(_) => None,
        })
        .collect();
    let mut transcripts = Vec::new();
    for backend in ["cargo", "buck"] {
        for (path, contents) in &originals {
            p.change_file(path, contents);
        }
        let target = p.root().join("target");
        if target.exists() {
            std::fs::remove_dir_all(&target).unwrap();
        }
        let mut transcript = String::new();
        for step in steps {
            match step {
                Step::Edit(path, contents) => p.change_file(path, contents),
                Step::Run(args) => {
                    let mut e = buck(p, args);
                    e.env("BARGO_BACKEND", backend);
                    // Only what cargo would print: not the warning that
                    // actions run unconfined, where Landlock cannot confine.
                    e.env_remove("BARGO_SHOW_BUCK2");
                    if unconfinable_here() {
                        e.env("BARGO_CONFINE", "off");
                    }
                    let out = e.build_command().output().unwrap();
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    transcript.push_str(&format!("$ cargo {args}  [{}]\n", out.status));
                    transcript.push_str(&normalise(&stderr, &p.root()));
                }
            }
        }
        transcripts.push(transcript);
    }
    let [job_queue, buck] = &transcripts[..] else {
        unreachable!()
    };
    assert_eq!(
        canon(job_queue),
        canon(buck),
        "\n--- job queue ---\n{job_queue}\n--- buck2 ---\n{buck}"
    );
}

/// `stderr` without what differs from run to run: the time taken.
fn normalise(stderr: &str, root: &Path) -> String {
    let stderr = stderr.replace(&root.display().to_string(), "[ROOT]");
    stderr
        .lines()
        .map(|line| match line.find(" target(s) in ") {
            Some(at) => format!("{} target(s) in [ELAPSED]\n", &line[..at]),
            // A panic names its thread's id, which differs every run.
            None => match line.split_once("thread 'main' (") {
                Some((head, rest)) => {
                    let tail = rest.split_once(')').map_or("", |(_, tail)| tail);
                    format!("{head}thread 'main' ([TID]){tail}\n")
                }
                None => format!("{line}\n"),
            },
        })
        .collect()
}

#[cargo_test]
fn buck_prints_compiling_and_fresh_as_the_job_queue_does() {
    require_buck!();
    let lib = format!("pub fn answer() -> u32 {{ {} }}", nonce() % 1_000_000_000);
    let p = workspace("foo", "1").build();
    same_as_job_queue(
        &p,
        &[
            Step::Edit("util/src/lib.rs", &lib),
            Step::Run("build"),
            Step::Run("build"),
            Step::Run("build -v"),
            Step::Edit("util/src/lib.rs", "pub fn answer() -> u32 { 7 }"),
            Step::Run("build"),
        ],
    );
}

#[cargo_test]
fn buck_prints_warnings_as_the_job_queue_does() {
    require_buck!();
    let unused = format!(
        "pub fn answer() -> u32 {{ let x = {}; 1 }}",
        nonce() % 1_000_000_000
    );
    let p = workspace("foo", "1").build();
    same_as_job_queue(
        &p,
        &[
            Step::Edit("util/src/lib.rs", &unused),
            Step::Edit(
                "app/src/main.rs",
                "fn main() { let y = 2; println!(\"{}\", util::answer()); }",
            ),
            Step::Run("build"),
            Step::Run("build"),
        ],
    );
}

#[cargo_test]
fn buck_reports_a_compile_error_as_the_job_queue_does() {
    require_buck!();
    let broken = format!(
        "pub fn answer() -> u32 {{ {} + \"no\" }}",
        nonce() % 1_000_000_000
    );
    let p = workspace("foo", "1").build();
    same_as_job_queue(
        &p,
        &[
            Step::Edit("util/src/lib.rs", &broken),
            Step::Run("build"),
            Step::Run("build -v"),
        ],
    );
}

#[cargo_test]
fn buck_reports_a_failed_build_script_as_the_job_queue_does() {
    require_buck!();
    let script = format!(
        r#"fn main() {{
            // {}
            println!("cargo::warning=foo");
            eprintln!("on stderr");
            println!("on stdout");
            panic!("bad");
        }}"#,
        nonce()
    );
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.5.0"))
        .file("build.rs", "fn main() {}")
        .file("src/main.rs", "fn main() {}")
        .build();
    let steps = [Step::Edit("build.rs", &script), Step::Run("check")];
    compare_with_job_queue(&p, &steps, without_confined_note);
}

/// A transcript without the note bargo adds to a confined build script's
/// failure: the one difference from cargo here, and a deliberate one, checked
/// by the tests of that note.
fn without_confined_note(transcript: &str) -> String {
    const NOTE: &[&str] = &[
        "note: bargo ran it without the network",
        "help: if `foo` needs more, and you trust it",
        "or, for every build on this machine, in ",
        "[bargo]",
        "unconfined = [",
    ];
    let mut out: Vec<&str> = Vec::new();
    for line in transcript.lines() {
        if NOTE.iter().any(|n| line.trim_start().starts_with(n)) {
            // The note opens with a blank line of its own.
            if out.last().is_some_and(|l| l.trim().is_empty()) {
                out.pop();
            }
            continue;
        }
        out.push(line);
    }
    out.iter().map(|l| format!("{l}\n")).collect()
}

#[cargo_test]
fn buck_prints_check_with_a_build_script_as_the_job_queue_does() {
    require_buck!();
    let script = format!("fn main() {{ /* {} */ }}", nonce());
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.5.0"))
        .file("build.rs", "fn main() {}")
        .file("src/main.rs", "fn main() {}")
        .build();
    same_as_job_queue(
        &p,
        &[
            Step::Edit("build.rs", &script),
            Step::Run("check -v"),
            Step::Run("check"),
        ],
    );
}

/// A workspace whose documentation shares state across crates: `app` uses
/// `base` directly and through `mid`, which implements `base`'s trait, so
/// the trait's page lists an implementor from another crate.
fn doc_workspace(name: &str, nonce: u128) -> ProjectBuilder {
    project()
        .at(name)
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                resolver = "3"
                members = ["app", "base", "mid"]
            "#,
        )
        .file(
            "base/Cargo.toml",
            &basic_manifest("base", "0.1.0").replace("2015", "2024"),
        )
        .file(
            "base/src/lib.rs",
            &format!("/// Shapes, {nonce}.\npub trait Shape {{ fn sides(&self) -> u32; }}\n"),
        )
        .file(
            "mid/Cargo.toml",
            r#"
                [package]
                name = "mid"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                base = { path = "../base" }
            "#,
        )
        .file(
            "mid/src/lib.rs",
            "/// Three sides.\npub struct Triangle;\n\
             impl base::Shape for Triangle { fn sides(&self) -> u32 { 3 } }\n",
        )
        .file(
            "app/Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                base = { path = "../base" }
                mid = { path = "../mid" }
            "#,
        )
        .file(
            "app/src/main.rs",
            "use base::Shape;\n/// Prints.\nfn main() { println!(\"{}\", mid::Triangle.sides()); }\n",
        )
}

/// Every file under `target/doc`, by path, but rustdoc's lock file.
fn doc_tree(p: &Project) -> std::collections::BTreeMap<String, Vec<u8>> {
    let doc = p.root().join("target/doc");
    walkdir::WalkDir::new(&doc)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && e.file_name() != ".lock")
        .map(|e| {
            let path = e.path().strip_prefix(&doc).unwrap().display().to_string();
            (path, std::fs::read(e.path()).unwrap())
        })
        .collect()
}

#[cargo_test]
fn doc_prints_as_the_job_queue_does() {
    require_buck!();
    let p = doc_workspace("foo", 0).build();
    let base = format!(
        "/// {}\npub trait Shape {{ fn sides(&self) -> u32; }}\n",
        nonce()
    );
    // A crate's check and its documentation run side by side.
    same_as_job_queue_in_any_order(
        &p,
        &[
            Step::Edit("base/src/lib.rs", &base),
            Step::Run("doc"),
            Step::Run("doc"),
            Step::Run("doc -v"),
            Step::Edit("mid/src/lib.rs", "/// Changed.\npub struct Triangle;\n"),
            Step::Run("doc"),
        ],
    );
}

#[cargo_test]
fn doc_writes_the_job_queue_s_files() {
    require_buck!();
    let p = doc_workspace("foo", nonce()).build();
    p.cargo("doc").env("BARGO_BACKEND", "cargo").run();
    let job_queue = doc_tree(&p);
    std::fs::remove_dir_all(p.root().join("target")).unwrap();
    buck(&p, "doc").run();
    let buck2 = doc_tree(&p);
    let names = |tree: &std::collections::BTreeMap<String, Vec<u8>>| {
        tree.keys().cloned().collect::<Vec<_>>()
    };
    assert_eq!(names(&job_queue), names(&buck2), "different files");
    for (path, bytes) in &job_queue {
        assert!(buck2[path] == *bytes, "`{path}` differs");
    }
}

#[cargo_test]
fn doc_hits_cache_in_second_checkout() {
    require_buck!();
    let n = nonce();
    let a = doc_workspace("a", n).build();
    buck(&a, "doc").run();
    let b = doc_workspace("b", n).build();
    buck(&b, "doc")
        .with_stderr_contains("[..]Commands: [..] remote: 0, local: 0)[..]")
        .run();
    assert!(
        b.root()
            .join("target/doc/mid/struct.Triangle.html")
            .is_file()
    );
}

/// A nightly toolchain whose rustdoc splits and merges documentation, if
/// one is installed.
fn merging_nightly() -> Option<String> {
    let list = std::process::Command::new("rustup")
        .args(["toolchain", "list"])
        .output()
        .ok()?;
    let list = String::from_utf8_lossy(&list.stdout).into_owned();
    list.lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| name.starts_with("nightly"))
        .find(|name| {
            std::process::Command::new("rustup")
                .args(["run", name, "rustdoc", "-Zunstable-options", "--help"])
                .output()
                .is_ok_and(|o| {
                    let help = String::from_utf8_lossy(&o.stdout);
                    help.contains("--parts-out-dir") || help.contains("--write-doc-meta-dir")
                })
        })
        .map(str::to_owned)
}

#[cargo_test]
fn doc_on_nightly_merges_crates_documented_apart() {
    require_buck!();
    let Some(nightly) = merging_nightly() else {
        eprintln!("skipping: no nightly toolchain whose rustdoc merges documentation");
        return;
    };
    // The harness puts its own toolchain first on PATH: put this one before it.
    let which = std::process::Command::new("rustup")
        .args(["which", "--toolchain", &nightly, "rustdoc"])
        .output()
        .unwrap();
    let rustdoc = String::from_utf8(which.stdout).unwrap();
    let bin = Path::new(rustdoc.trim()).parent().unwrap().to_path_buf();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let p = doc_workspace("foo", nonce()).build();
    buck(&p, "doc -v")
        .env("PATH", &path)
        .env("RUSTUP_TOOLCHAIN", &nightly)
        .env("BARGO_DOC_MERGE", "on")
        .with_stderr_contains("[..]Commands: [..]")
        .run();
    let doc = p.root().join("target/doc");
    let crates = std::fs::read_to_string(doc.join("crates.js")).unwrap();
    // Its format varies by rustdoc: `["app",…]`, or `[{"c":"app"},…]`.
    for name in ["app", "base", "mid"] {
        assert!(
            crates.contains(&format!("\"{name}\"")),
            "crates.js: {crates}"
        );
    }
    let implementors = std::fs::read_to_string(doc.join("trait.impl/base/trait.Shape.js")).unwrap();
    assert!(implementors.contains("Triangle"), "{implementors}");
    let triangle = std::fs::read_to_string(doc.join("mid/struct.Triangle.html")).unwrap();
    assert!(
        triangle.contains(r#"href="../base/trait.Shape.html""#),
        "the page does not link to the trait in another crate"
    );
    assert!(doc.join("search.index").is_dir());
    // Documented apart and merged, not chained.
    let parts = walkdir::WalkDir::new(p.root().join("target/bargo"))
        .into_iter()
        .filter_map(Result::ok)
        .any(|e| e.file_type().is_dir() && e.file_name() == "parts");
    assert!(parts, "no crate wrote cross-crate information to merge");
}

/// `app`, a workspace of its own, using `lib` from a checkout beside it.
fn with_sister(nonce: u128) -> Project {
    project()
        .at("lib")
        .file("Cargo.toml", &basic_manifest("lib", "0.1.0"))
        .file("src/lib.rs", &format!("pub fn n() -> u128 {{ {nonce} }}"))
        .build();
    project()
        .at("app")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                lib = { path = "../lib" }
            "#,
        )
        .file("src/main.rs", r#"fn main() { println!("{}", lib::n()); }"#)
        .build()
}

#[cargo_test]
fn sister_checkout_builds_as_the_job_queue_does() {
    require_buck!();
    let p = with_sister(nonce());
    same_as_job_queue(
        &p,
        &[
            Step::Run("build -v"),
            Step::Run("build"),
            // Not `-v`: the job queue says why it rebuilds, with file times.
            Step::Edit("../lib/src/lib.rs", "pub fn n() -> u128 { 7 }"),
            Step::Run("build"),
        ],
    );
}

#[cargo_test]
fn editing_a_sister_checkout_rebuilds_it() {
    require_buck!();
    let n = nonce();
    let p = with_sister(n);
    buck(&p, "build").run();
    p.process(p.bin("app"))
        .with_stdout_data(format!("{n}\n"))
        .run();
    p.change_file("../lib/src/lib.rs", "pub fn n() -> u128 { 7 }");
    buck(&p, "build").run();
    p.process(p.bin("app")).with_stdout_data("7\n").run();
}

/// A sister checkout under git: what git calls clean comes from its object
/// ids, the rest is hashed. Uncommitted edits and ignored files must count.
#[cargo_test]
fn editing_a_sister_git_checkout_rebuilds_it() {
    require_buck!();
    let n = nonce();
    let lib = project()
        .at("lib")
        .file("Cargo.toml", &basic_manifest("lib", "0.1.0"))
        .file(".gitignore", "/target\nsetting.txt\n")
        .file("setting.txt", "1")
        .file(
            "src/lib.rs",
            &format!(
                "pub fn n() -> String {{ format!(\"{n} {{}}\", include_str!(\"../setting.txt\")) }}"
            ),
        )
        .build();
    let repo = cargo_test_support::git::init(&lib.root());
    cargo_test_support::git::add(&repo);
    cargo_test_support::git::commit(&repo);
    let p = project()
        .at("app")
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                lib = { path = "../lib" }
            "#,
        )
        .file("src/main.rs", r#"fn main() { println!("{}", lib::n()); }"#)
        .build();
    buck(&p, "build").run();
    p.process(p.bin("app"))
        .with_stdout_data(format!("{n} 1\n"))
        .run();

    // Uncommitted.
    lib.change_file(
        "src/lib.rs",
        "pub fn n() -> String { format!(\"edited {}\", include_str!(\"../setting.txt\")) }",
    );
    buck(&p, "build").run();
    p.process(p.bin("app")).with_stdout_data("edited 1\n").run();

    // Ignored by git, read by the crate.
    lib.change_file("setting.txt", "2");
    buck(&p, "build").run();
    p.process(p.bin("app")).with_stdout_data("edited 2\n").run();
}

/// Under `cargo fix` only the crates it fixes may write the workspace: not
/// a build script, nor the repository or bargo's files.
#[cargo_test]
fn fix_lets_only_the_fixed_crates_write_the_workspace() {
    if let Some(reason) = confine_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let source = paths::root().join("foo/src/planted.rs");
    let git = paths::root().join("foo/.git/planted");
    let bargo_s = paths::root().join("foo/target/bargo/debug/.bargo/planted.txt");
    // Another profile's, which that profile's next build would act on.
    let other_s = paths::root().join("foo/target/bargo/release/.bargo/planted.txt");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let p = tries_to_get_out(&[&source, &git, &bargo_s, &other_s], &listener);
    std::fs::create_dir_all(p.root().join(".git")).unwrap();
    std::fs::create_dir_all(other_s.parent().unwrap()).unwrap();
    buck(&p, "fix --allow-no-vcs").run();
    buck(&p, "build").run();
    p.process(p.bin("escape"))
        .with_stdout_data(got_only_the_network())
        .run();
    assert!(!source.exists() && !git.exists() && !bargo_s.exists() && !other_s.exists());
}

/// A `target/` made by `mkdir` before the first build, without CACHEDIR.TAG,
/// must not cause the second build to recompile. Without path exclusion the
/// listing walks target/ and the hash changes between builds (first: empty
/// dir; second: full of artifacts), forcing every unit to be rebuilt.
///
/// Also guards against the Windows OS error 33: the listing thread must
/// not reach `target/bargo/debug.lock` while the main thread holds it.
#[cargo_test]
fn preexisting_empty_target_does_not_cause_rebuild() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
        .file("src/lib.rs", "pub fn a() {}")
        .build();
    // Simulate a tool (or test fixture) that creates target/ before bargo runs.
    std::fs::create_dir_all(p.root().join("target")).unwrap();
    buck(&p, "build").run();
    // Second build: nothing should recompile.
    buck(&p, "build")
        .with_stderr_contains("[..]Commands: [..](cached: [..], local: 0)[..]")
        .run();
}

/// A misspelt setting is refused, never taken as `on` or `off`.
#[cargo_test]
fn confine_setting_unknown_is_refused() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("plain", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build")
        .env("BARGO_CONFINE", "no")
        .with_status(101)
        .with_stderr_contains("[ERROR] BARGO_CONFINE=no is not a setting\n[..]")
        .run();
}

/// `cargo fix` on buck2 too, not on the job queue beside it, which would
/// keep a second copy of every artifact. Its rustc proxies report to cargo
/// over TCP, and edit the sources.
#[cargo_test]
fn fix_runs_on_buck2() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
        .file("src/lib.rs", "pub fn f() -> u8 { let mut x = 1; x }")
        .build();
    buck(&p, "fix --allow-no-vcs --lib")
        .with_stderr_contains("[FIXED] src/lib.rs (1 fix)")
        .run();
    assert_eq!(
        p.read_file("src/lib.rs"),
        "pub fn f() -> u8 { let x = 1; x }"
    );
    assert!(
        p.root().join("target/bargo/debug/buck-out").is_dir(),
        "buck2 did not build it"
    );
    // Incremental state is the job queue's: actions do without it.
    let incremental = std::fs::read_dir(p.root().join("target/debug/incremental"));
    assert!(
        incremental.is_ok_and(|mut dir| dir.next().is_none()),
        "the job queue built it"
    );
}

/// A cache on this machine is limited by each connection's throughput, not
/// by the network: many connections, each carrying fewer requests.
#[cargo_test]
fn a_local_cache_gets_many_narrow_connections() {
    require_buck!();
    let p = workspace("foo", "16").build();
    buck(&p, "build").run();
    let config = p.read_file("target/bargo/debug/.buckconfig");
    assert!(config.contains("max_connections = 400\n"), "{config}");
    assert!(
        config.contains("max_concurrency_per_connection = 25\n"),
        "{config}"
    );
}

/// A directory of executable scripts, each `(name, body)`, for PATH.
#[cfg(unix)]
fn tool_dir(dir: &str, tools: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = paths::root().join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, body) in tools {
        let tool = dir.join(name);
        std::fs::write(&tool, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

/// The test's PATH with `dirs` before it.
#[cfg(unix)]
fn path_with(dirs: &[&Path]) -> std::ffi::OsString {
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let all = dirs
        .iter()
        .map(|dir| dir.to_path_buf())
        .chain(std::env::split_paths(&inherited));
    std::env::join_paths(all).unwrap()
}

/// A package whose build script runs `bargotool`, found on PATH, and whose
/// binary prints what it printed, and the PATH the script was given.
#[cfg(unix)]
fn runs_tool(at: &str, nonce: u128) -> Project {
    let script = format!(
        r#"
            fn main() {{
                // {nonce}
                let tool = std::process::Command::new("bargotool").output();
                let tool = tool.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
                println!("cargo::rustc-env=TOOL={{}}", tool.unwrap_or_else(|_| "none".into()));
                println!("cargo::rustc-env=SEEN_PATH={{}}", std::env::var("PATH").unwrap());
            }}
        "#
    );
    project()
        .at(at)
        .file("Cargo.toml", &basic_manifest("tooled", "0.1.0"))
        .file("build.rs", &script)
        .file(
            "src/main.rs",
            r#"fn main() { println!("tool {}\npath {}", env!("TOOL"), env!("SEEN_PATH")); }"#,
        )
        .build()
}

/// What is on the shell's PATH is not in any action's key, only what a tool
/// found there is: a checkout built from a shell with another directory on
/// PATH takes every result from the cache.
#[cfg(unix)]
#[cargo_test]
fn actions_share_the_cache_whatever_else_is_on_path() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let tools = tool_dir("tools", &[("bargotool", "echo one")]);
    let other = tool_dir("other", &[]);
    let nonce = nonce();
    let a = runs_tool("a", nonce);
    buck(&a, "build -v").env("PATH", path_with(&[&tools])).run();
    let b = runs_tool("b", nonce);
    buck(&b, "build -v")
        .env("PATH", path_with(&[&other, &tools]))
        .with_stderr_does_not_contain("[..]Learned[..]")
        .with_stderr_contains("[..]Commands: [..] local: 0)[..]")
        .run();
}

/// HOME is in every build script's key. A script that PRINTS HOME runs once
/// per new HOME value and gives each user its own cached result.
#[cfg(unix)]
#[cargo_test]
fn actions_share_the_cache_whatever_home_is() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let script = |nonce: u128| {
        format!(
            r#"fn main() {{ /* {nonce} */ println!("cargo::rustc-env=SEEN_HOME={{}}", std::env::var("HOME").unwrap()); }}"#
        )
    };
    let homed = |at: &str, nonce: u128| {
        project()
            .at(at)
            .file("Cargo.toml", &basic_manifest("homed", "0.1.0"))
            .file("build.rs", &script(nonce))
            .file(
                "src/main.rs",
                r#"fn main() { println!("{}", env!("SEEN_HOME")); }"#,
            )
            .build()
    };
    let other = paths::root().join("other-home");
    std::fs::create_dir_all(&other).unwrap();
    let nonce = nonce();
    let a = homed("a", nonce);
    buck(&a, "build -v").run();
    let b = homed("b", nonce);
    // b's build re-runs the script (HOME is in its action key) and gets its own value.
    buck(&b, "build -v").env("HOME", &other).run();
    let out_b = std::process::Command::new(b.bin("homed")).output().unwrap();
    let out_b = String::from_utf8(out_b.stdout).unwrap();
    assert_eq!(out_b.trim(), other.to_str().unwrap());
    let c = homed("c", nonce + 1);
    buck(&c, "build").env("HOME", &other).run();
    let out = std::process::Command::new(c.bin("homed")).output().unwrap();
    let out = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.trim(), other.to_str().unwrap());
}

/// Two users sharing a CARGO_HOME each get the result their own HOME produces,
/// even though a build script reads `$HOME/setting`: bargo must not give user
/// h2 a cached result that was built from h1's file.
#[cfg(unix)]
#[cargo_test]
fn two_homes_one_cargo_home_gives_each_home_its_result() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let root = paths::root();
    let h1 = root.join("h1");
    let h2 = root.join("h2");
    std::fs::create_dir_all(&h1).unwrap();
    std::fs::create_dir_all(&h2).unwrap();
    std::fs::write(h1.join("setting"), "one\n").unwrap();
    std::fs::write(h2.join("setting"), "two\n").unwrap();

    let nonce = nonce();
    // Identical source → same source hash → shares the RECORD.
    let package = |at: &str| {
        project()
            .at(at)
            .file("Cargo.toml", &basic_manifest("homes", "0.1.0"))
            .file(
                "build.rs",
                &format!(
                    r#"fn main() {{ // {nonce}
                        let h = std::env::var("HOME").unwrap();
                        let v = std::fs::read_to_string(format!("{{h}}/setting"))
                            .unwrap_or_default();
                        println!("cargo::rustc-env=S={{}}", v.trim());
                    }}"#
                ),
            )
            .file(
                "src/main.rs",
                &format!(r#"fn main() {{ println!("{{}}", env!("S")); }} // {nonce}"#),
            )
            .build()
    };
    let p1 = package("p1");
    let p2 = package("p2");
    let p3 = package("p3");

    // h1 builds first.
    buck(&p1, "build").env("HOME", &h1).run();
    p1.process(p1.bin("homes")).with_stdout_data("one\n").run();

    // h2 builds (same CARGO_HOME, shared RECORD) → must get "two", not "one".
    buck(&p2, "build").env("HOME", &h2).run();
    p2.process(p2.bin("homes")).with_stdout_data("two\n").run();

    // h1 rebuilds → still "one".
    buck(&p3, "build").env("HOME", &h1).run();
    p3.process(p3.bin("homes")).with_stdout_data("one\n").run();
}

/// One checkout built by two users (different HOME, same target dir): each
/// user must still get the result from their own HOME.
#[cfg(unix)]
#[cargo_test]
fn one_checkout_two_homes_each_sees_its_own_result() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let root = paths::root();
    let h1 = root.join("h1");
    let h2 = root.join("h2");
    std::fs::create_dir_all(&h1).unwrap();
    std::fs::create_dir_all(&h2).unwrap();
    std::fs::write(h1.join("setting"), "one\n").unwrap();
    std::fs::write(h2.join("setting"), "two\n").unwrap();

    let nonce = nonce();
    let p = project()
        .file("Cargo.toml", &basic_manifest("samedir", "0.1.0"))
        .file(
            "build.rs",
            &format!(
                r#"fn main() {{ // {nonce}
                    let h = std::env::var("HOME").unwrap();
                    let v = std::fs::read_to_string(format!("{{h}}/setting"))
                        .unwrap_or_default();
                    println!("cargo::rustc-env=S={{}}", v.trim());
                }}"#
            ),
        )
        .file(
            "src/main.rs",
            &format!(r#"fn main() {{ println!("{{}}", env!("S")); }} // {nonce}"#),
        )
        .build();

    // h1 builds first.
    buck(&p, "build").env("HOME", &h1).run();
    p.process(p.bin("samedir")).with_stdout_data("one\n").run();

    // h2 uses the same checkout (same target dir, same learned.toml) → "two".
    buck(&p, "build").env("HOME", &h2).run();
    p.process(p.bin("samedir")).with_stdout_data("two\n").run();

    // h1 again → "one".
    buck(&p, "build").env("HOME", &h1).run();
    p.process(p.bin("samedir")).with_stdout_data("one\n").run();
}

/// A new checkout of the same code under the same HOME still takes the
/// RECORD and does not rerun the script: the RECORD is keyed by HOME so
/// the second checkout's facts match without the script running again.
#[cfg(unix)]
#[cargo_test]
fn new_checkout_same_home_still_uses_record_without_rerun() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let setting = paths::home().join("setting");
    std::fs::write(&setting, "value\n").unwrap();

    let nonce = nonce();
    let script = format!(
        r#"fn main() {{ // {nonce}
            let h = std::env::var("HOME").unwrap();
            let v = std::fs::read_to_string(format!("{{h}}/setting"))
                .unwrap_or_default();
            println!("cargo::rustc-env=S={{}}", v.trim());
        }}"#
    );
    let package = |at: &str| {
        project()
            .at(at)
            .file("Cargo.toml", &basic_manifest("newco", "0.1.0"))
            .file("build.rs", &script)
            .file(
                "src/main.rs",
                &format!(r#"fn main() {{ println!("{{}}", env!("S")); }} // {nonce}"#),
            )
            .build()
    };
    let a = package("a");
    // First checkout learns the reads.
    buck(&a, "build -v")
        .with_stderr_contains("[..]Learned build script of `newco` reads[..]")
        .run();

    // Second checkout: starts from RECORD, no rerun.
    let b = package("b");
    buck(&b, "build -v")
        .with_stderr_does_not_contain("[..]Learned build script of `newco` reads[..]")
        .with_stderr_contains("[..]Commands: [..]cached:[..]")
        .run();
    b.process(b.bin("newco")).with_stdout_data("value\n").run();
}

/// A script that reads a path determined by XDG_CONFIG_HOME: the path falls
/// under HOME, so a RECORD entry learned by one user is not reused by another.
/// Each user runs the script fresh under their own HOME and gets their own value.
#[cfg(unix)]
#[cargo_test]
fn xdg_config_home_path_is_home_specific() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let root = paths::root();
    let h1 = root.join("h1");
    let h2 = root.join("h2");
    // Both users put their config under $HOME/.config/app/setting.
    std::fs::create_dir_all(h1.join(".config/app")).unwrap();
    std::fs::create_dir_all(h2.join(".config/app")).unwrap();
    std::fs::write(h1.join(".config/app/setting"), "config-one\n").unwrap();
    std::fs::write(h2.join(".config/app/setting"), "config-two\n").unwrap();

    let nonce = nonce();
    let package = |at: &str| {
        project()
            .at(at)
            .file("Cargo.toml", &basic_manifest("xdg", "0.1.0"))
            .file(
                "build.rs",
                &format!(
                    r#"fn main() {{ // {nonce}
                        let xdg = std::env::var("XDG_CONFIG_HOME")
                            .unwrap_or_else(|_| {{
                                format!("{{}}/.config", std::env::var("HOME").unwrap())
                            }});
                        let v = std::fs::read_to_string(format!("{{xdg}}/app/setting"))
                            .unwrap_or_default();
                        println!("cargo::rustc-env=S={{}}", v.trim());
                    }}"#
                ),
            )
            .file(
                "src/main.rs",
                &format!(r#"fn main() {{ println!("{{}}", env!("S")); }} // {nonce}"#),
            )
            .build()
    };
    let p1 = package("p1");
    let p2 = package("p2");

    buck(&p1, "build").env("HOME", &h1).run();
    p1.process(p1.bin("xdg"))
        .with_stdout_data("config-one\n")
        .run();

    // h2: same CARGO_HOME, XDG path falls under HOME → translated → "config-two".
    buck(&p2, "build").env("HOME", &h2).run();
    p2.process(p2.bin("xdg"))
        .with_stdout_data("config-two\n")
        .run();
}

/// One checkout, four builds alternating between h1 and h2: each must see
/// its own result. This exercises that the checkout's own `.bargo/learned.toml`
/// is correctly scoped per HOME, not shared between users.
#[cfg(unix)]
#[cargo_test]
fn one_checkout_h1_h2_h1_h2_each_sees_its_own_result() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let root = paths::root();
    let h1 = root.join("h1");
    let h2 = root.join("h2");
    std::fs::create_dir_all(&h1).unwrap();
    std::fs::create_dir_all(&h2).unwrap();
    std::fs::write(h1.join("setting"), "one\n").unwrap();
    std::fs::write(h2.join("setting"), "two\n").unwrap();

    let nonce = nonce();
    let p = project()
        .file("Cargo.toml", &basic_manifest("toggle", "0.1.0"))
        .file(
            "build.rs",
            &format!(
                r#"fn main() {{ // {nonce}
                    let h = std::env::var("HOME").unwrap();
                    let v = std::fs::read_to_string(format!("{{h}}/setting"))
                        .unwrap_or_default();
                    println!("cargo::rustc-env=S={{}}", v.trim());
                }}"#
            ),
        )
        .file(
            "src/main.rs",
            &format!(r#"fn main() {{ println!("{{}}", env!("S")); }} // {nonce}"#),
        )
        .build();

    buck(&p, "build").env("HOME", &h1).run();
    p.process(p.bin("toggle")).with_stdout_data("one\n").run();

    buck(&p, "build").env("HOME", &h2).run();
    p.process(p.bin("toggle")).with_stdout_data("two\n").run();

    buck(&p, "build").env("HOME", &h1).run();
    p.process(p.bin("toggle")).with_stdout_data("one\n").run();

    buck(&p, "build").env("HOME", &h2).run();
    p.process(p.bin("toggle")).with_stdout_data("two\n").run();
}

/// A build script first run with HOME unset (using a hardcoded fallback), then
/// run with HOME set: the second build must re-run under the real HOME and give
/// its own result, not serve a result learned without any HOME.
#[cfg(unix)]
#[cargo_test]
fn home_unset_then_set_each_gives_its_own_result() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let root = paths::root();
    let h1 = root.join("h1");
    let h2 = root.join("h2");
    std::fs::create_dir_all(&h1).unwrap();
    std::fs::create_dir_all(&h2).unwrap();
    std::fs::write(h1.join("setting"), "from-h1\n").unwrap();
    std::fs::write(h2.join("setting"), "from-h2\n").unwrap();

    let nonce = nonce();
    let fallback = h1.to_str().unwrap();
    let p = project()
        .file("Cargo.toml", &basic_manifest("unsetme", "0.1.0"))
        .file(
            "build.rs",
            &format!(
                r#"fn main() {{ // {nonce}
                    let h = std::env::var("HOME").unwrap_or_else(|_| {fallback:?}.into());
                    let v = std::fs::read_to_string(format!("{{h}}/setting"))
                        .unwrap_or_default();
                    println!("cargo::rustc-env=S={{}}", v.trim());
                }}"#
            ),
        )
        .file(
            "src/main.rs",
            &format!(r#"fn main() {{ println!("{{}}", env!("S")); }} // {nonce}"#),
        )
        .build();

    // Build 1: HOME unset → fallback h1 → "from-h1".
    // Rustup needs RUSTUP_HOME and the active toolchain set explicitly so it
    // can still find rustc when HOME is missing.
    let real_home = std::env::var("HOME").unwrap_or_default();
    let rustup_home =
        std::env::var("RUSTUP_HOME").unwrap_or_else(|_| format!("{real_home}/.rustup"));
    let active_toolchain = std::str::from_utf8(
        &std::process::Command::new("rustup")
            .args(["show", "active-toolchain"])
            .output()
            .map(|o| o.stdout)
            .unwrap_or_default(),
    )
    .unwrap_or("")
    .split_whitespace()
    .next()
    .unwrap_or("stable")
    .to_owned();
    buck(&p, "build")
        .env_remove("HOME")
        .env("RUSTUP_HOME", &rustup_home)
        .env("RUSTUP_TOOLCHAIN", &active_toolchain)
        .run();
    p.process(p.bin("unsetme"))
        .with_stdout_data("from-h1\n")
        .run();

    // Build 2: HOME=h2 → must get "from-h2", not the cached result learned without HOME.
    buck(&p, "build").env("HOME", &h2).run();
    p.process(p.bin("unsetme"))
        .with_stdout_data("from-h2\n")
        .run();
}

/// A build script derives a value from HOME directly as an env var (no file
/// read, so the witness cannot observe it). HOME must be in the script's
/// action key or a second home gets h1's stale cached output.
#[cfg(unix)]
#[cargo_test]
fn script_env_home_gives_each_home_its_result() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let root = paths::root();
    let h1 = root.join("h1");
    let h2 = root.join("h2");
    std::fs::create_dir_all(&h1).unwrap();
    std::fs::create_dir_all(&h2).unwrap();

    let nonce = nonce();
    let package = |at: &str| {
        project()
            .at(at)
            .file("Cargo.toml", &basic_manifest("envhome", "0.1.0"))
            .file(
                "build.rs",
                &format!(
                    r#"fn main() {{ // {nonce}
                        let h = std::env::var("HOME").unwrap_or_default();
                        let base = h.rsplit('/').next().unwrap_or("?");
                        println!("cargo::rustc-env=HBASE={{base}}");
                    }}"#
                ),
            )
            .file(
                "src/main.rs",
                &format!(r#"fn main() {{ println!("{{}}", env!("HBASE")); }} // {nonce}"#),
            )
            .build()
    };
    let p1 = package("p1");
    let p2 = package("p2");

    buck(&p1, "build").env("HOME", &h1).run();
    p1.process(p1.bin("envhome")).with_stdout_data("h1\n").run();

    // Each home must run its own script (HOME in key) and get its own value.
    buck(&p2, "build").env("HOME", &h2).run();
    p2.process(p2.bin("envhome")).with_stdout_data("h2\n").run();
}

/// A script that reads HOME but produces constant output: with HOME in the
/// script's action key, the script runs once per new home. The compile after
/// it must still be a cache hit because the script's output is unchanged.
#[cfg(unix)]
#[cargo_test]
fn script_reading_home_compile_shares_across_homes() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let root = paths::root();
    let h1 = root.join("h1");
    let h2 = root.join("h2");
    // Both home dirs have the same config value so script output is identical.
    std::fs::create_dir_all(&h1).unwrap();
    std::fs::create_dir_all(&h2).unwrap();
    std::fs::write(h1.join("setting"), "same\n").unwrap();
    std::fs::write(h2.join("setting"), "same\n").unwrap();

    let nonce = nonce();
    let package = |at: &str| {
        project()
            .at(at)
            .file("Cargo.toml", &basic_manifest("homeread", "0.1.0"))
            .file(
                "build.rs",
                &format!(
                    r#"fn main() {{ // {nonce}
                        let h = std::env::var("HOME").unwrap_or_default();
                        // Read a file at HOME but do not emit its path.
                        let _ = std::fs::read_to_string(format!("{{h}}/setting"));
                        println!("cargo::rustc-env=S=same");
                    }}"#
                ),
            )
            .file(
                "src/main.rs",
                &format!(r#"fn main() {{ println!("{{}}", env!("S")); }} // {nonce}"#),
            )
            .build()
    };
    let p1 = package("p1");
    let p2 = package("p2");

    buck(&p1, "build -v").env("HOME", &h1).run();
    p1.process(p1.bin("homeread"))
        .with_stdout_data("same\n")
        .run();

    // Second home: script runs once (HOME in key → cache miss); compile is cached
    // because both homes' scripts produce identical output.
    buck(&p2, "build -v")
        .env("HOME", &h2)
        .with_stderr_contains("[..]Commands: 2 (cached: 1, remote: 0, local: 1)[..]")
        .run();
    p2.process(p2.bin("homeread"))
        .with_stdout_data("same\n")
        .run();
}

/// A plain crate with no build script is completely HOME-independent.
/// A second home must get a full cache hit (local: 0) for its compile.
#[cfg(unix)]
#[cargo_test]
fn plain_crate_is_always_cached_across_homes() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let root = paths::root();
    let h2 = root.join("h2");
    std::fs::create_dir_all(&h2).unwrap();
    let nonce = nonce();
    let package = |at: &str| {
        project()
            .at(at)
            .file("Cargo.toml", &basic_manifest("plain", "0.1.0"))
            .file(
                "src/main.rs",
                &format!(r#"fn main() {{ println!("plain"); }} // {nonce}"#),
            )
            .build()
    };
    let p1 = package("p1");
    // Build with default HOME first.
    buck(&p1, "build -v").run();
    let p2 = package("p2");
    // Second home must be a full cache hit (compile has no HOME dependency).
    buck(&p2, "build -v")
        .env("HOME", &h2)
        .with_stderr_contains("[..]Commands: 1 (cached: 1, remote: 0, local: 0)[..]")
        .run();
}

/// A build script finds on PATH the tool the shell would, as under cargo; it
/// is learned by name, and keyed by what that name finds, not by where else
/// it was looked for.
#[cfg(unix)]
#[cargo_test]
fn build_script_runs_the_tool_the_shell_would_and_is_keyed_by_it() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let one = tool_dir("one", &[("bargotool", "echo one")]);
    let p = runs_tool("foo", nonce());
    buck(&p, "build").env("PATH", path_with(&[&one])).run();
    p.process(p.bin("tooled"))
        .with_stdout_contains("tool one")
        .run();
    let learned = std::fs::read_to_string(learned_file(&p)).unwrap();
    assert!(learned.contains("\"@PATH@/bargotool\""), "{learned}");
    assert!(!learned.contains(one.to_str().unwrap()), "{learned}");

    // Another earlier on PATH is another tool.
    let two = tool_dir("two", &[("bargotool", "echo two")]);
    buck(&p, "build")
        .env("PATH", path_with(&[&two, &one]))
        .run();
    p.process(p.bin("tooled"))
        .with_stdout_contains("tool two")
        .run();

    // As is the same one, changed.
    tool_dir("two", &[("bargotool", "echo three")]);
    buck(&p, "build")
        .env("PATH", path_with(&[&two, &one]))
        .run();
    p.process(p.bin("tooled"))
        .with_stdout_contains("tool three")
        .run();
}

/// A build script's PATH holds the system's directories and the tools it was
/// learned to use, not the shell's; `BARGO_ACTION_PATH=inherit` gives it the
/// shell's, in its key, as before.
#[cfg(unix)]
#[cargo_test]
fn build_script_s_path_is_not_the_shell_s() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    let tools = tool_dir("tools", &[("bargotool", "echo one")]);
    let p = runs_tool("foo", nonce());
    // Not through the test's matchers, which name the test's root `[ROOT]`.
    let seen = |p: &Project| {
        let out = std::process::Command::new(p.bin("tooled"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    buck(&p, "build").env("PATH", path_with(&[&tools])).run();
    let out = seen(&p);
    assert!(out.contains("tool one"), "{out}");
    assert!(!out.contains(tools.to_str().unwrap()), "{out}");

    buck(&p, "build")
        .env("PATH", path_with(&[&tools]))
        .env("BARGO_ACTION_PATH", "inherit")
        .run();
    let out = seen(&p);
    assert!(out.contains(tools.to_str().unwrap()), "{out}");
}

/// A script bargo does not watch could not learn what it runs, so it gets the
/// shell's PATH; and under `inherit` the PATH is in every key, so another
/// PATH runs it again.
#[cfg(unix)]
#[cargo_test]
fn unwatched_or_inheriting_script_gets_the_shell_s_path() {
    require_buck!();
    let tools = tool_dir("tools", &[("bargotool", "echo one")]);
    let other = tool_dir("other", &[]);
    let p = runs_tool("foo", nonce());
    let seen = |p: &Project| {
        let out = std::process::Command::new(p.bin("tooled"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    buck(&p, "build")
        .env("PATH", path_with(&[&tools]))
        .env("BARGO_SEAL", "off")
        .run();
    let out = seen(&p);
    assert!(out.contains(tools.to_str().unwrap()), "{out}");

    let inherit = |dirs: &[&Path]| {
        let mut build = buck(&p, "build -v");
        build
            .env("PATH", path_with(dirs))
            .env("BARGO_ACTION_PATH", "inherit");
        build
    };
    inherit(&[&tools]).run();
    inherit(&[&other, &tools])
        .with_stderr_does_not_contain("[..]Commands: [..] local: 0)[..]")
        .run();
}

/// A directory on PATH named relative to where bargo runs is found from
/// there, as the shell would, not from where the action runs.
#[cfg(unix)]
#[cargo_test]
fn relative_directory_on_path_is_found_from_where_bargo_runs() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    tool_dir("tools", &[("bargotool", "echo one")]);
    let p = runs_tool("foo", nonce());
    let path = std::env::join_paths(
        std::iter::once(std::path::PathBuf::from("../tools"))
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    buck(&p, "build").env("PATH", &path).run();
    let out = std::process::Command::new(p.bin("tooled"))
        .output()
        .unwrap();
    let out = String::from_utf8(out.stdout).unwrap();
    assert!(out.contains("tool one"), "{out}");
}

/// A tool the shell's PATH finds in the system's directories, where every
/// action finds it anyway, is not learned.
#[cfg(unix)]
#[cargo_test]
fn tool_the_system_s_directories_hold_is_not_learned() {
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }
    // Only what builds, then the system's: `env` is the system's.
    let inherited = std::env::var_os("PATH").unwrap();
    let needed = std::env::split_paths(&inherited)
        .filter(|dir| dir.join("buck2").is_file() || dir.join("rustc").is_file())
        .filter(|dir| !dir.join("env").exists());
    let path = std::env::join_paths(needed.chain(["/usr/bin".into(), "/bin".into()])).unwrap();
    let script = format!(
        r#"fn main() {{ /* {} */ std::process::Command::new("env").output().unwrap(); }}"#,
        nonce()
    );
    let p = project()
        .file("Cargo.toml", &basic_manifest("sys", "0.1.0"))
        .file("build.rs", &script)
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build").env("PATH", &path).run();
    let learned = std::fs::read_to_string(learned_file(&p)).unwrap_or_default();
    assert!(!learned.contains("@PATH@/env"), "{learned}");
}

/// A linker named by its path is keyed by what is there: rustc runs it
/// wherever PATH points.
#[cfg(unix)]
#[cargo_test]
fn linker_named_by_path_is_keyed() {
    require_buck!();
    let cc = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("cc"))
        .find(|cc| cc.is_file())
        .expect("a `cc` on PATH");
    let dir = tool_dir(
        "linkers",
        &[("bargolinker", &format!("exec {} \"$@\"", cc.display()))],
    );
    let flags = format!("-C linker={}", dir.join("bargolinker").display());
    let p = project()
        .file("Cargo.toml", &basic_manifest("linked", "0.1.0"))
        .file("src/main.rs", &format!("fn main() {{ /* {} */ }}", nonce()))
        .build();
    buck(&p, "build").env("RUSTFLAGS", &flags).run();

    tool_dir("linkers", &[("bargolinker", "echo refused >&2; exit 7")]);
    buck(&p, "build")
        .env("RUSTFLAGS", &flags)
        .with_status(101)
        .with_stderr_contains("[..]refused[..]")
        .run();
}

/// A script that runs `rustc` by name gets the build's rustc, which its key
/// names, not another the shell's PATH finds first.
#[cfg(unix)]
#[cargo_test]
fn build_script_s_rustc_is_the_build_s() {
    require_buck!();
    let rustc = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("rustc"))
        .find(|rustc| rustc.is_file())
        .expect("a `rustc` on PATH");
    let other = tool_dir("other", &[("rustc", "echo other rustc")]);
    let script = format!(
        r#"
            fn main() {{
                // {}
                let out = std::process::Command::new("rustc").arg("-V").output().unwrap();
                let out = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                println!("cargo::rustc-env=RAN={{out}}");
            }}
        "#,
        nonce()
    );
    let p = project()
        .file("Cargo.toml", &basic_manifest("ran", "0.1.0"))
        .file("build.rs", &script)
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("RAN")); }"#,
        )
        .build();
    buck(&p, "build")
        .env("PATH", path_with(&[&other]))
        .env("RUSTC", &rustc)
        .run();
    let out = std::process::Command::new(p.bin("ran")).output().unwrap();
    let out = String::from_utf8(out.stdout).unwrap();
    assert!(out.starts_with("rustc "), "{out}");
}

/// Two nightlies share a path and a `-C metadata` hash (cargo leaves the
/// date out, and rebuilds on its fingerprint instead), so only the key can
/// tell them apart: one's rlib given to the other is E0514.
#[cfg(unix)]
#[cargo_test]
fn another_nightly_on_the_same_path_compiles_again() {
    require_buck!();
    let rustc = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("rustc"))
        .find(|rustc| rustc.is_file())
        .expect("a `rustc` on PATH");
    // A nightly whose date `NIGHTLY` says, compiling with the real rustc.
    let body = format!(
        "if [ \"$1\" = -vV ]; then\n\
         {rustc} -vV | sed -e 's/^release: .*/release: 1.999.0-nightly/' \
         -e \"s/^commit-date: .*/commit-date: $NIGHTLY/\"\n\
         exit\n\
         fi\n\
         exec {rustc} \"$@\"",
        rustc = rustc.display()
    );
    let nightly = tool_dir("nightly", &[("rustc", &body)]).join("rustc");
    let p = project()
        .file("Cargo.toml", &basic_manifest("foo", "0.1.0"))
        .file("src/lib.rs", &format!("// {}\n", nonce()))
        .build();
    let build = |inherit: &str, date: &str, ran: &str| {
        buck(&p, "build")
            .env("RUSTC", &nightly)
            .env("NIGHTLY", date)
            // cargo keeps `rustc -vV` per rustc path, which would hide the change.
            .env("CARGO_CACHE_RUSTC_INFO", "0")
            // As on Windows, where it is the only way.
            .env("BARGO_ACTION_PATH", inherit)
            .with_stderr_contains(format!("[..]Commands: 1 ({ran})[..]"))
            .run();
        // Only the cache can then answer for the next build.
        buck(&p, "clean").run();
    };
    for inherit in ["", "inherit"] {
        build(inherit, "2026-12-17", "cached: 0, remote: 0, local: 1");
        build(inherit, "2026-12-17", "cached: 1, remote: 0, local: 0");
        build(inherit, "2026-12-18", "cached: 0, remote: 0, local: 1");
        p.change_file("src/lib.rs", &format!("// {}\n", nonce()));
    }
}

/// rustc finds the linker, `cc`, on the shell's PATH as under cargo, and what
/// it finds is in the key of what it links.
#[cfg(unix)]
#[cargo_test]
fn linker_on_path_is_used_and_keyed() {
    require_buck!();
    let cc = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("cc"))
        .find(|cc| cc.is_file())
        .expect("a `cc` on PATH");
    let linker = tool_dir(
        "linker",
        &[("cc", &format!("exec {} \"$@\"", cc.display()))],
    );
    let p = project()
        .file("Cargo.toml", &basic_manifest("linked", "0.1.0"))
        .file("src/main.rs", &format!("fn main() {{ /* {} */ }}", nonce()))
        .file("src/lib.rs", &format!("// {}", nonce()))
        .build();
    // A library's unit tests are a program too.
    let builds = ["build", "test --lib --no-run"];
    for build in builds {
        buck(&p, build).env("PATH", path_with(&[&linker])).run();
    }

    tool_dir("linker", &[("cc", "echo refused >&2; exit 7")]);
    for build in builds {
        buck(&p, build)
            .env("PATH", path_with(&[&linker]))
            .with_status(101)
            .with_stderr_contains("[..]refused[..]")
            .run();
    }
}

/// A linker named in `RUSTFLAGS`, as rustc takes it in one argument, and a
/// tool it runs that `BARGO_ACTION_TOOLS` names: each is given and keyed.
#[cfg(unix)]
#[cargo_test]
fn linker_in_rustflags_and_the_tools_it_runs_are_given_and_keyed() {
    require_buck!();
    let cc = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("cc"))
        .find(|cc| cc.is_file())
        .expect("a `cc` on PATH");
    let linker = format!("bargoextra && exec {} \"$@\"", cc.display());
    let tools = tool_dir(
        "linkers",
        &[("bargolinker", &linker), ("bargoextra", "true")],
    );
    let p = project()
        .file("Cargo.toml", &basic_manifest("linked", "0.1.0"))
        .file("src/main.rs", &format!("fn main() {{ /* {} */ }}", nonce()))
        .build();
    let build = |status| {
        let mut build = buck(&p, "build");
        build
            .env("PATH", path_with(&[&tools]))
            .env("RUSTFLAGS", "-Clinker=bargolinker")
            .env("BARGO_ACTION_TOOLS", "bargoextra")
            .with_status(status);
        build
    };
    build(0).run();

    tool_dir("linkers", &[("bargoextra", "echo refused >&2; exit 7")]);
    build(101).with_stderr_contains("[..]refused[..]").run();
}

/// A proc macro may run a program, which `BARGO_ACTION_TOOLS` names too:
/// `check` runs the macro, and links nothing.
#[cfg(unix)]
#[cargo_test]
fn a_tool_a_proc_macro_runs_is_given_and_keyed() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            r#"
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"

                [dependencies]
                runs = { path = "runs" }
            "#,
        )
        .file("src/lib.rs", &format!("runs::runs!(); // {}", nonce()))
        .file(
            "runs/Cargo.toml",
            r#"
                [package]
                name = "runs"
                version = "0.1.0"
                edition = "2024"

                [lib]
                proc-macro = true
            "#,
        )
        .file(
            "runs/src/lib.rs",
            r#"
                #[proc_macro]
                pub fn runs(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
                    let ran = std::process::Command::new("bargoextra").status();
                    assert!(ran.expect("bargoextra on PATH").success(), "it refused");
                    Default::default()
                }
            "#,
        )
        .build();
    let check = |script, status| {
        let tools = tool_dir("macro-tools", &[("bargoextra", script)]);
        let mut check = buck(&p, "check");
        check
            .env("PATH", path_with(&[&tools]))
            .env("BARGO_ACTION_TOOLS", "bargoextra")
            .with_status(status);
        check
    };
    check("true", 0).run();
    check("exit 7", 101)
        .with_stderr_contains("[..]it refused[..]")
        .run();
}

/// cargo builds whatever bytes PATH holds, and so does bargo: the tools on
/// it are still found.
#[cfg(unix)]
#[cargo_test]
fn path_that_is_not_utf8_still_builds() {
    use std::os::unix::ffi::OsStringExt as _;
    require_buck!();
    let odd = std::ffi::OsString::from_vec(b"/no/such/\xff".to_vec());
    let path = std::env::join_paths(
        std::iter::once(odd.into())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let p = project()
        .file("Cargo.toml", &basic_manifest("odd", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build").env("PATH", &path).run();
}

/// On every system, Windows too, where actions always get the shell's PATH.
#[cargo_test]
fn action_path_setting_that_is_not_one_is_an_error() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("linked", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build")
        .env("BARGO_ACTION_PATH", "sometimes")
        .with_status(101)
        .with_stderr_contains("[ERROR] BARGO_ACTION_PATH=sometimes is not a setting")
        .run();
}

#[cargo_test]
fn action_tool_that_is_not_a_name_is_an_error() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("linked", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build")
        .env("BARGO_ACTION_TOOLS", "mold,/opt/mold/bin/mold")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] BARGO_ACTION_TOOLS names `/opt/mold/bin/mold`, which is not a tool's name\n\
             [HELP] name a program as a shell finds it on PATH, as `mold`",
        )
        .run();
}

/// Builds with scripts not watched, so what one reads is not in its key.
/// Linked files are the same each time: on Windows a program otherwise has the
/// time it was linked at in it.
fn unwatched(p: &Project) -> cargo_test_support::Execs {
    let mut e = buck(p, "build");
    e.env("BARGO_SEAL", "off");
    #[cfg(all(windows, target_env = "msvc"))]
    e.env("RUSTFLAGS", "-Clink-arg=/Brepro");
    #[cfg(all(windows, not(target_env = "msvc")))]
    e.env("RUSTFLAGS", "-Clink-arg=-Wl,--no-insert-timestamp");
    e
}

/// As [`unwatched`], and checks the cache.
fn verified(p: &Project) -> cargo_test_support::Execs {
    let mut e = unwatched(p);
    e.env("BARGO_VERIFY", "on");
    e
}

#[cargo_test]
fn verify_finds_nothing_in_a_sound_build() {
    require_buck!();
    let p = workspace("sound", "42").build();
    verified(&p)
        .with_stderr_contains("[..]Verified[..] units: built again without the cache, the same[..]")
        .with_stderr_does_not_contain("[..]different each time it is built[..]")
        .run();
    let dir = p.root().join("target/bargo/debug/buck-out");
    assert!(dir.join("v2").exists());
    assert!(!dir.join("bargo-given").exists() && !dir.join("bargo-again").exists());
}

#[cargo_test]
fn verify_names_a_result_that_is_out_of_date() {
    require_buck!();
    let outside = paths::root().join("outside.txt");
    std::fs::write(&outside, "one").unwrap();
    let p = reads_outside(&outside);
    unwatched(&p).run();
    std::fs::write(&outside, "two").unwrap();
    // Nothing says that the script is to run again.
    unwatched(&p).run();
    verified(&p)
        .with_status(101)
        .with_stderr_contains("[..]built again without the cache, 1 unit differs[..]")
        .with_stderr_contains("[..]build script[..]`out[..]`[..]")
        .run();
}

#[cargo_test]
fn verify_tells_a_unit_no_build_makes_twice_from_a_wrong_result() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("clock", "0.1.0"))
        .file(
            "build.rs",
            r#"
                fn main() {
                    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
                    let out = std::env::var("OUT_DIR").unwrap();
                    std::fs::write(format!("{out}/now"), now.to_string()).unwrap();
                }
            "#,
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    verified(&p)
        .with_stderr_contains("[WARNING] [..]different each time it is built[..]")
        // The program is all that is made from the script's output.
        .with_stderr_contains("[..]Verified[..] units: built again without the cache, the same")
        .run();
}

#[cargo_test]
fn verify_setting_that_is_not_one_is_an_error() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("v", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build")
        .env("BARGO_VERIFY", "sometimes")
        .with_status(101)
        .with_stderr_contains("[ERROR] BARGO_VERIFY=sometimes is not a setting")
        .run();
}

#[cfg(target_os = "macos")]
const MACRO: &str = r#"
    #[proc_macro]
    pub fn n(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
        "42".parse().unwrap()
    }
"#;

/// A downloaded proc macro with a build script: compiled in its own
/// directory, not in the workspace.
#[cfg(target_os = "macos")]
fn publish_macro() {
    cargo_test_support::registry::Package::new("reg", "1.0.0")
        .proc_macro(true)
        .file("build.rs", "fn main() {}")
        .file("src/lib.rs", MACRO)
        .publish();
}

/// The files that a build in a checkout at `name` leaves in `target_dir`,
/// each with its digest, built without a cache.
#[cfg(target_os = "macos")]
fn linked_in(name: &str, target_dir: &str) -> std::collections::BTreeMap<String, String> {
    let p = project()
        .at(name)
        .file(
            "Cargo.toml",
            r#"
                [workspace]
                members = ["mac"]
                [package]
                name = "app"
                version = "0.1.0"
                edition = "2024"
                [dependencies]
                mac = { path = "mac" }
                reg = "1.0.0"
                # As for a crate the program uses too.
                [profile.dev.build-override]
                debug = true
            "#,
        )
        .file("build.rs", "fn main() {}")
        .file(
            "src/main.rs",
            r#"fn main() { println!("{} {}", mac::n!(), reg::n!()); }"#,
        )
        .file(
            "mac/Cargo.toml",
            "[package]\nname = \"mac\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
             [lib]\nproc-macro = true\n",
        )
        .file("mac/src/lib.rs", MACRO)
        .build();
    let target_dir = p.root().join(target_dir);
    buck(&p, "build")
        .env("BARGO_CACHE_ADDRESS", "off")
        .env("CARGO_TARGET_DIR", &target_dir)
        .run();
    p.process(target_dir.join("debug/app"))
        .with_stdout_data("42 42\n")
        .run();
    let made = target_dir.join("bargo/debug/buck-out/v2/art");
    let mut linked = std::collections::BTreeMap::new();
    for entry in walkdir::WalkDir::new(&made) {
        let entry = entry.unwrap();
        let file = entry.path().strip_prefix(&made).unwrap();
        let file = file.to_str().unwrap().to_owned();
        // Output dirs are now named "out-<home-sha>" or "out-0" for non-home-keyed units.
        if entry.file_type().is_file() && file.contains("/out") {
            let bytes = std::fs::read(entry.path()).unwrap();
            let digest = cargo_util::Sha256::new().update(&bytes).finish_hex();
            linked.insert(file, digest);
        }
    }
    let count = |end: &str| linked.keys().filter(|file| file.ends_with(end)).count();
    assert_eq!(count(".dylib"), 2, "{linked:?}");
    // Build script compilation is not home-keyed so its output dir is "out-0".
    assert_eq!(count("/out-0/build_script_build"), 2, "{linked:?}");
    linked
}

/// Else one made again here changes the key of all that uses it.
#[cfg(target_os = "macos")]
#[cargo_test]
fn a_proc_macro_is_the_same_file_in_every_checkout() {
    require_buck!();
    publish_macro();
    assert_eq!(linked_in("a", "target"), linked_in("longer", "target"));
}

#[cfg(target_os = "macos")]
#[cargo_test]
fn linked_files_do_not_name_a_target_directory_outside_the_workspace() {
    require_buck!();
    publish_macro();
    assert_eq!(linked_in("a", "../x"), linked_in("longer", "../longer-x"));
}

/// Its unit tests are a program, which has no install name.
#[cfg(target_os = "macos")]
#[cargo_test]
fn a_proc_macro_s_unit_tests_run() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname = \"mac\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
             [lib]\nproc-macro = true\n",
        )
        .file("src/lib.rs", "#[test]\nfn works() {}")
        .build();
    buck(&p, "test --lib")
        .with_stdout_contains("test works ... ok")
        .run();
}

#[cfg(target_os = "macos")]
#[cargo_test]
fn a_program_in_a_target_directory_elsewhere_has_its_debug_symbols() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    let elsewhere = paths::root().join("elsewhere");
    buck(&p, "build")
        .env("CARGO_TARGET_DIR", &elsewhere)
        .env("BARGO_CACHE_ADDRESS", "off")
        .run();
    let dsym = elsewhere.join("debug/app.dSYM");
    let info = Command::new("dwarfdump").arg(&dsym).output().unwrap();
    let info = String::from_utf8_lossy(&info.stdout);
    assert!(
        info.contains("src/main.rs"),
        "nothing on `main.rs`:\n{info}"
    );
}

/// The same program after an edit has no `.dSYM`: a debugger reads the objects
/// it names, which must be whole paths wherever the target directory is.
#[cfg(target_os = "macos")]
#[cargo_test]
fn an_edited_program_in_a_target_directory_elsewhere_names_its_objects() {
    require_buck!();
    // Built from nothing, it leaves the state an edit is built on: one from
    // the cache leaves none.
    let says = |n: u128| format!("fn main() {{ println!(\"{n}\") }}");
    let n = nonce();
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file("src/main.rs", &says(n))
        .build();
    let elsewhere = paths::root().join("elsewhere");
    let build = || {
        as_a_user(&p, "build")
            .env("CARGO_TARGET_DIR", &elsewhere)
            .run();
    };
    build();
    p.change_file("src/main.rs", &says(n + 1));
    build();
    assert!(!elsewhere.join("debug/app.dSYM").exists());
    let symbols = Command::new("nm")
        .arg("-ap")
        .arg(elsewhere.join("debug/app"))
        .output()
        .unwrap();
    let symbols = String::from_utf8_lossy(&symbols.stdout);
    let objects: Vec<_> = symbols
        .lines()
        .filter_map(|line| line.split_once(" OSO "))
        .map(|(_, object)| object.trim())
        .collect();
    assert!(!objects.is_empty(), "no objects named:\n{symbols}");
    for object in objects {
        assert!(object.starts_with('/'), "not a whole path: {object}");
    }
}

#[cfg(unix)]
#[cargo_test]
fn a_machine_s_jobs_are_a_number_or_off() {
    require_buck!();
    let p = workspace("foo", "42").build();
    buck(&p, "build -p app")
        .env("BARGO_MACHINE_JOBS", "many")
        .with_status(101)
        .with_stderr_contains(
            "[ERROR] `BARGO_MACHINE_JOBS` is `many`, which is neither a number of jobs nor `off`",
        )
        .run();
    for jobs in ["off", "1"] {
        buck(&p, "build -p app")
            .env("BARGO_MACHINE_JOBS", jobs)
            .run();
    }
}

/// cargo lets a dev and a release build run at once in one target directory,
/// as each has a directory of its own there: so has each of bargo's.
#[cargo_test]
fn a_dev_and_a_release_build_run_side_by_side() {
    require_buck!();
    let n = nonce();
    // Where a confined script of either build may write, and the other look.
    let temp = match cfg!(windows) {
        true => std::env::temp_dir(),
        false => "/tmp".into(),
    };
    let sync = temp.join("bargo-actions").join(format!("overlap-{n}"));
    std::fs::create_dir_all(&sync).unwrap();
    // Cleanup best-effort: sync dir is in /tmp with a nonce, OS cleans it.
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(sync.clone());
    // Each build script writes its own marker, then waits (up to 120 s) for
    // the other's. Sequential builds (e.g. both using the same profile lock)
    // cause a timeout; parallel debug+release builds succeed.
    let sync_str = sync.display().to_string();
    // The two programs each print their profile name so the test can verify
    // they were built for the right profile.
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file(
            "build.rs",
            &format!(
                r#"fn main() {{
    let _: u128 = {n}; // unique per test run
    let profile = std::env::var("PROFILE").unwrap_or_default();
    let sync = std::path::Path::new({sync_str:?});
    std::fs::write(sync.join(&profile), "ready").unwrap();
    let other = if profile == "debug" {{ "release" }} else {{ "debug" }};
    let start = std::time::Instant::now();
    while !sync.join(other).exists() {{
        assert!(start.elapsed().as_secs() < 120, "timed out waiting for {{}} build script", other);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }}
}}"#
            ),
        )
        .file(
            "src/main.rs",
            &format!(
                r#"fn main() {{
    let profile = if cfg!(debug_assertions) {{ "debug" }} else {{ "release" }};
    println!("{{profile}} {n}");
}}"#
            ),
        )
        .build();
    let start = |args: &str| {
        let mut command = buck(&p, args).build_command();
        command.stderr(std::process::Stdio::piped());
        command.spawn().unwrap()
    };
    let dev = start("build");
    let release = start("build --release");
    for (name, build) in [("dev", dev), ("release", release)] {
        let output = build.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{name}:\n{stderr}");
        // Not of the package cache's lock, which any two builds may meet at.
        let waited = stderr.contains("Blocking waiting for file lock on build directory");
        assert!(!waited, "{name}:\n{stderr}");
    }
    for profile in ["debug", "release"] {
        assert!(p.root().join("target/bargo").join(profile).is_dir());
        let program = p.root().join("target").join(profile).join("app");
        let program = program.with_extension(std::env::consts::EXE_EXTENSION);
        let output = std::process::Command::new(&program).output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            said.trim(),
            format!("{profile} {n}"),
            "wrong output from {}",
            program.display()
        );
    }
}

/// cargo gives rustc the whole environment, so `option_env!` sees what the
/// caller set. An action has only what is in its key: a crate is built again
/// with a variable it was found to read.
#[cargo_test]
fn a_variable_a_crate_reads_is_given_to_it() {
    require_buck!();
    let n = nonce();
    // A library and a program, as the first is compiled by two actions.
    let read = "option_env!(\"BARGO_TEST_TAG\")";
    let make = |name: &str| {
        project()
            .at(name)
            .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
            .file(
                "src/lib.rs",
                &format!("pub fn tag() -> Option<&'static str> {{ {read} }} // {n}"),
            )
            .file(
                "src/main.rs",
                &format!("fn main() {{ println!(\"{{:?}} {{:?}}\", app::tag(), {read}) }}"),
            )
            .build()
    };
    let says = |p: &Project, tag: Option<&str>| {
        let mut build = buck(p, "build");
        match tag {
            Some(tag) => build.env("BARGO_TEST_TAG", tag),
            None => build.env_remove("BARGO_TEST_TAG"),
        };
        build.run();
        p.process(p.bin("app"))
            .with_stdout_data(format!("{tag:?} {tag:?}\n"))
            .run();
    };
    let a = make("a");
    says(&a, None);
    says(&a, Some("one"));
    says(&a, Some("two"));
    says(&a, None);
    // Its crates come from the cache, where they were built without it.
    says(&make("b"), Some("three"));
}

/// `env!` of a variable not given fails rather than build something else.
#[cargo_test]
fn a_variable_a_crate_needs_is_given_to_it() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file(
            "src/main.rs",
            &format!(
                "fn main() {{ println!(\"{{}} {{}}\", env!(\"BARGO_TEST_NEEDED\"), {}u128) }}",
                nonce()
            ),
        )
        .build();
    buck(&p, "build")
        .env_remove("BARGO_TEST_NEEDED")
        .with_status(101)
        .with_stderr_contains(
            "[..]environment variable `BARGO_TEST_NEEDED` not defined at compile time[..]",
        )
        .run();
    let secret = "needed-and-secret";
    buck(&p, "build").env("BARGO_TEST_NEEDED", secret).run();
    let said = p.process(p.bin("app")).exec_with_output().unwrap().stdout;
    assert!(String::from_utf8_lossy(&said).starts_with(secret));
    // It is not public, so not written into the command.
    let units = std::fs::read_to_string(p.root().join("target/bargo/debug/.bargo/units.json"));
    assert!(!units.unwrap().contains(secret));
}

/// `force` in `[env]` wins over the shell for a build script too.
#[cargo_test]
fn a_forced_variable_wins_over_the_shell_for_a_script() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file(
            ".cargo/config.toml",
            "[env]\n\
             BARGO_TEST_FORCED = { value = \"config\", force = true }\n\
             BARGO_TEST_PLAIN = \"config\"\n",
        )
        .file(
            "build.rs",
            &format!(
                r#"
                fn main() {{ // {}
                    for name in ["BARGO_TEST_FORCED", "BARGO_TEST_PLAIN"] {{
                        println!("cargo::rerun-if-env-changed={{name}}");
                        println!("cargo::rustc-env=SAW_{{name}}={{}}", std::env::var(name).unwrap());
                    }}
                }}
                "#,
                nonce()
            ),
        )
        .file(
            "src/main.rs",
            r#"
                fn main() {
                    println!("{} {}", env!("SAW_BARGO_TEST_FORCED"), env!("SAW_BARGO_TEST_PLAIN"));
                }
            "#,
        )
        .build();
    let mut build = buck(&p, "build");
    build.env("BARGO_TEST_FORCED", "shell-value");
    build.env("BARGO_TEST_PLAIN", "shell-value").run();
    p.process(p.bin("app"))
        .with_stdout_data("config shell-value\n")
        .run();
    // Neither is public: the shell's is not written into the script's command.
    let units = std::fs::read(p.root().join("target/bargo/debug/.bargo/units.json")).unwrap();
    let units: serde_json::Value = serde_json::from_slice(&units).unwrap();
    let mut units = units["units"].as_array().unwrap().iter();
    let script = units.find(|unit| !unit["sealed_env"]["BARGO_TEST_PLAIN"].is_null());
    let script = script.expect("the script's variable is not sealed");
    assert!(!script.to_string().contains("shell-value"), "{script}");
}

/// cargo makes `target/debug/app.dSYM` a link to the one in the build
/// directory. A directory there stops cargo 1.101, which cannot replace one.
#[cfg(target_os = "macos")]
#[cargo_test]
fn debug_info_beside_a_program_is_a_link_as_cargo_s_is() {
    require_buck!();
    let n = nonce();
    let says = |n: u128| format!("fn main() {{ println!(\"{n}\") }}");
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file("src/main.rs", &says(n))
        .build();
    let dsym = p.root().join("target/debug/app.dSYM");
    let whole = |dsym: &Path| dsym.join("Contents/Resources/DWARF").is_dir();
    // Of an older bargo, or left by another program.
    std::fs::create_dir_all(dsym.join("old")).unwrap();
    buck(&p, "build").run();
    assert!(dsym.is_symlink(), "`app.dSYM` is not a link");
    assert!(whole(&dsym) && !dsym.join("old").exists());
    // Built again, over its own link.
    std::fs::remove_file(p.root().join("target/debug/app")).unwrap();
    buck(&p, "build").run();
    assert!(dsym.is_symlink() && whole(&dsym));
}

/// `target-cpu=native` is another program on another CPU: a cache two
/// machines share must not give one what was built for the other.
#[cfg(unix)]
#[cargo_test]
fn what_is_built_for_the_native_cpu_is_keyed_by_the_cpu() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        // A rustc on whatever CPU it is told.
        .file(
            "rustc.sh",
            "#!/bin/sh\n\
             rustc \"$@\" | sed \"s/(currently .*)/(currently $BARGO_TEST_CPU)/\"\n",
        )
        .build();
    let rustc = p.root().join("rustc.sh");
    std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
    let key = |cpu: &str, flags: (&str, &str)| {
        buck(&p, "check")
            .env("RUSTC", &rustc)
            .env("BARGO_TEST_CPU", cpu)
            .env(flags.0, flags.1)
            .run();
        let units = std::fs::read(p.root().join("target/bargo/debug/.bargo/units.json")).unwrap();
        let units: serde_json::Value = serde_json::from_slice(&units).unwrap();
        units["rustc"].as_str().unwrap().to_owned()
    };
    for native in [
        ("RUSTFLAGS", "-C target-cpu=native"),
        ("RUSTFLAGS", "-Ctarget-cpu=native"),
    ] {
        assert_eq!(key("znver3", native), key("znver3", native));
        assert_ne!(key("znver3", native), key("znver4", native));
    }
    // Any other is the same on every machine.
    let named = ("RUSTFLAGS", "-C debuginfo=0");
    assert_eq!(key("znver3", named), key("znver4", named));
}

/// An edit to a generated workspace member inside target/ triggers a rebuild,
/// whether or not target/ holds a CACHEDIR.TAG and whether or not the workspace
/// is a git repository. The package is a path dependency auto-added to the
/// workspace; its source is inside the excluded target/ directory.
#[cargo_test]
fn edit_to_generated_member_inside_target_triggers_rebuild() {
    require_buck!();
    let have_git = std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok();
    for tag in [false, true] {
        for git_repo in [false, true] {
            if git_repo && !have_git {
                continue;
            }
            let p = project()
                .file(
                    "Cargo.toml",
                    "[package]\nname=\"app\"\nversion=\"0.1.0\"\nedition=\"2021\"\n\
                     [dependencies]\ndep={path=\"target/gen/dep\"}\n[workspace]\n",
                )
                .file("src/main.rs", "fn main(){println!(\"{}\",dep::f())}")
                .file(
                    "target/gen/dep/Cargo.toml",
                    "[package]\nname=\"dep\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
                )
                .file("target/gen/dep/src/lib.rs", "pub fn f()->u32{1}")
                .build();
            if tag {
                std::fs::write(
                    p.root().join("target/CACHEDIR.TAG"),
                    "Signature: 8a477f597d28d172789f06886806bc55\n",
                )
                .unwrap();
            }
            if git_repo {
                git(&p.root(), &["init", "-q"]);
                git(&p.root(), &["add", "Cargo.toml", "src/main.rs"]);
            }
            buck(&p, "build").run();
            p.process(p.bin("app")).with_stdout_data("1\n").run();
            p.change_file("target/gen/dep/src/lib.rs", "pub fn f()->u32{2}");
            buck(&p, "build").run();
            p.process(p.bin("app")).with_stdout_data("2\n").run();
        }
    }
}

/// A target directory that holds a package's own source hides none of it:
/// each edit is built. Not on Windows, where the listing then meets the
/// locks this build holds there.
#[cfg(not(windows))]
#[cargo_test]
fn edits_to_source_in_the_target_directory_are_built() {
    require_buck!();
    let n = nonce();
    let main = |edit| format!("fn main(){{println!(\"{edit} {n}\")}}");
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file("src/main.rs", &main(1))
        .build();
    for edit in 1..=3 {
        p.change_file("src/main.rs", &main(edit));
        buck(&p, "build").env("CARGO_TARGET_DIR", "src").run();
        p.process(p.root().join("src/debug/app"))
            .with_stdout_data(format!("{edit} {n}\n"))
            .run();
    }
}

/// A workspace with a custom build directory holding a stand-in lock file still
/// detects source edits: the build dir is excluded from the listing.
#[cargo_test]
fn edit_to_source_with_custom_build_dir_triggers_rebuild() {
    require_buck!();
    let n = nonce();
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file("src/main.rs", &format!("fn main(){{println!(\"1 {n}\")}}"))
        .file(".cargo/config.toml", "[build]\nbuild-dir = \"out\"\n")
        .build();
    // A stand-in lock file in `out/` simulates what a build may leave.
    std::fs::create_dir_all(p.root().join("out")).unwrap();
    std::fs::write(p.root().join("out/fake.lock"), b"lock").unwrap();
    buck(&p, "build").run();
    p.process(p.bin("app"))
        .with_stdout_data(format!("1 {n}\n"))
        .run();
    p.change_file("src/main.rs", &format!("fn main(){{println!(\"2 {n}\")}}"));
    buck(&p, "build").run();
    p.process(p.bin("app"))
        .with_stdout_data(format!("2 {n}\n"))
        .run();
}

/// A build directory among a package's source hides no module there.
#[cfg(not(windows))]
#[cargo_test]
fn edits_to_a_module_in_the_build_directory_are_built() {
    require_buck!();
    let n = nonce();
    let module = |edit| format!("pub const SAID: &str = \"{edit} {n}\";");
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file(".cargo/config.toml", "[build]\nbuild-dir = \"src/made\"\n")
        .file(
            "src/main.rs",
            "mod made { pub mod said; } fn main() { println!(\"{}\", made::said::SAID) }",
        )
        .file("src/made/said.rs", &module(1))
        .build();
    for edit in 1..=3 {
        p.change_file("src/made/said.rs", &module(edit));
        buck(&p, "build").run();
        p.process(p.bin("app"))
            .with_stdout_data(format!("{edit} {n}\n"))
            .run();
    }
}

/// A link at `target/bargo/<profile>.lock` from a checkout is refused before
/// the build opens the file: no hang and no error about a file lock.
#[cfg(unix)]
#[cargo_test]
fn link_at_bargo_profile_lock_is_refused() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file("src/main.rs", "fn main() {}")
        .build();
    // Plant a symlink where the debug profile lock would be.
    let bargo = p.root().join("target/bargo");
    std::fs::create_dir_all(&bargo).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", bargo.join("debug.lock")).unwrap();
    buck(&p, "build")
        .with_status(101)
        .with_stderr_contains("[ERROR] `[..]debug.lock` is a link[..]")
        .run();
}

/// A profile named `sealed-env` does not clash with the sealed values storage
/// (`.sealed-env` has a leading `.` and can never be a profile name).
#[cargo_test]
fn profile_named_sealed_env_builds() {
    require_buck!();
    let p = project()
        .file(
            "Cargo.toml",
            "[package]\nname=\"app\"\nversion=\"0.1.0\"\nedition=\"2021\"\n\
             [profile.sealed-env]\ninherits=\"dev\"\n",
        )
        .file("src/main.rs", "fn main() {}")
        .build();
    buck(&p, "build --profile sealed-env").run();
    // Still there once the build has cleared its sealed values.
    assert!(p.root().join("target/bargo/sealed-env").is_dir());
}

/// Both `bargo doc` and `bargo doc --release` succeed when run concurrently:
/// the doc uplift step is serialised by an exclusive lock.
#[cargo_test]
fn concurrent_doc_and_doc_release_both_succeed() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("lib", "0.1.0"))
        .file("src/lib.rs", "/// A function.\npub fn f() {}")
        .build();
    // Build both profiles' documentation concurrently.
    let start = |args: &str| {
        let mut cmd = buck(&p, args).build_command();
        cmd.stderr(std::process::Stdio::piped());
        cmd.spawn().unwrap()
    };
    let doc = start("doc");
    let release = start("doc --release");
    for (name, job) in [("doc", doc), ("doc --release", release)] {
        let out = job.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{name}:\n{stderr}");
    }
    assert!(
        p.root().join("target/doc/lib/index.html").is_file(),
        "target/doc/lib/index.html must exist after both doc builds"
    );
}

/// A confined action cannot write `xcrun`'s cache, so bargo has the answers
/// put in it first: else each link looks for the SDK again, and warns.
#[cfg(target_os = "macos")]
#[cargo_test]
fn a_link_finds_the_sdk_in_xcrun_s_cache() {
    require_buck!();
    let p = project()
        .file("Cargo.toml", &basic_manifest("app", "0.1.0"))
        .file("src/main.rs", &format!("fn main() {{}} // {}", nonce()))
        .build();
    let selected = Command::new("xcode-select").arg("-p").output().unwrap();
    let selected = String::from_utf8(selected.stdout).unwrap();
    // By a name `xcrun` has not met, so nothing is in its cache.
    let named = p.root().join(format!("developer-{}", nonce()));
    std::os::unix::fs::symlink(selected.trim(), &named).unwrap();
    let output = buck(&p, "build")
        .env("DEVELOPER_DIR", &named)
        .exec_with_output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("create cache file"), "{stderr}");
    assert!(!stderr.contains("warning"), "{stderr}");
}

/// The fat (arm64 + arm64e) witness loads into arm64e Apple programs spawned
/// by a build script and observes the files they read.
///
/// A copy of `/bin/cat` signed ad hoc (which lifts SIP's `DYLD_*` protection
/// even on a SIP-on machine, reproducing the GitHub runner) reads a file
/// outside the package.  The witness records it.  Changing the file triggers
/// a rerun; a build with no change is fully cached.
///
/// Red: with the witness off (`BARGO_SEAL=off`) the arm64e cat runs but its
/// reads are unobserved, so a file change is missed and the script does not
/// rerun.
///
/// aarch64 macOS only: Apple programs are arm64e only on that architecture.
#[cfg(target_os = "macos")]
#[cargo_test]
fn a_build_script_child_arm64e_binary_is_observed_by_the_witness() {
    if !cfg!(target_arch = "aarch64") {
        eprintln!("skipping: arm64e Apple programs only exist on aarch64 macOS");
        return;
    }
    if let Some(reason) = seal_skip_reason() {
        eprintln!("skipping buck2 backend test: {reason}");
        return;
    }

    // A file outside the package; not under any SYSTEM prefix so the witness
    // records it in the cache key.
    let outside = paths::root().join("watched.txt");

    let script = format!(
        r#"
            fn main() {{
                let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
                let cat = out.join("cat_copy");
                std::fs::copy("/bin/cat", &cat).expect("copy /bin/cat");
                // Ad-hoc sign: lifts SIP's DYLD_ protection so DYLD_INSERT_LIBRARIES
                // is passed through (even on SIP-on machines), reproducing the runner.
                let signed = std::process::Command::new("codesign")
                    .args(["-f", "-s", "-"])
                    .arg(&cat)
                    .output()
                    .expect("codesign must run");
                assert!(signed.status.success(), "codesign stderr: {{}}",
                    std::str::from_utf8(&signed.stderr).unwrap_or("?"));
                // Read the outside file through the arm64e binary.
                // With arm64-only witness dyld crashes; with fat witness the
                // arm64e slice loads and the read is recorded.
                let ran = std::process::Command::new(&cat)
                    .arg({outside:?})
                    .output()
                    .expect("cat_copy must start");
                if !ran.status.success() {{
                    panic!(
                        "arm64e cat failed with {{:?}}\nstderr: {{}}",
                        ran.status,
                        std::str::from_utf8(&ran.stderr).unwrap_or("?"),
                    );
                }}
                let content = std::str::from_utf8(&ran.stdout).unwrap_or("?").trim().to_owned();
                println!("cargo::rustc-env=WITNESSED={{}}", content);
            }}
        "#,
        outside = outside,
    );

    let p = project()
        .file("Cargo.toml", &basic_manifest("arm64e-child", "0.1.0"))
        .file("build.rs", &script)
        .file(
            "src/main.rs",
            r#"fn main() { println!("{}", env!("WITNESSED")); }"#,
        )
        .build();

    // Red: witness off - the arm64e read is unobserved, so a file change is
    // missed and the script does not rerun.
    std::fs::write(&outside, "first").unwrap();
    buck(&p, "build").env("BARGO_SEAL", "off").run();
    std::fs::write(&outside, "second").unwrap();
    buck(&p, "build -v")
        .env("BARGO_SEAL", "off")
        .with_stderr_does_not_contain("[..]Commands: [1-9][..]")
        .run();
    // Binary still prints "first": script did not rerun.
    p.process(p.bin("arm64e-child"))
        .with_stdout_data("first\n")
        .run();

    // Green: fat witness observes through the arm64e binary.
    // Build 1: observes the read of "watched.txt"; its hash joins the key.
    std::fs::write(&outside, "third").unwrap();
    buck(&p, "build").run();
    p.process(p.bin("arm64e-child"))
        .with_stdout_data("third\n")
        .run();
    // Build 2: same file, nothing reruns.
    buck(&p, "build -v")
        .with_stderr_does_not_contain("[..]Commands: [1-9][..]")
        .run();
    // Change the file: file hash changes, script reruns via arm64e cat.
    std::fs::write(&outside, "fourth").unwrap();
    buck(&p, "build").run();
    p.process(p.bin("arm64e-child"))
        .with_stdout_data("fourth\n")
        .run();
}
