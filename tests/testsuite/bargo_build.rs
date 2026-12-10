//! Tests for the buck2 backend (`BARGO_BACKEND=buck`).
//!
//! Integration tests: they need `buck2` on `PATH` and a REAPI cache
//! (bazel-remote) listening on `BARGO_CACHE_ADDRESS`. Where either is missing
//! they skip, naming the reason, rather than fail.

use std::net::TcpStream;
use std::net::ToSocketAddrs;
use std::time::Duration;

use crate::prelude::*;
use cargo_test_support::Project;
use cargo_test_support::ProjectBuilder;
use cargo_test_support::project;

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

fn buck(p: &Project, args: &str) -> cargo_test_support::Execs {
    let mut e = p.cargo(args);
    e.env("BARGO_BACKEND", "buck");
    // A daemon outlives the test and, started while another test thread is
    // spawning, can inherit that test's output pipe and hold it open forever.
    e.env("BARGO_BUCK2_ARGS", "--no-buckd");
    e
}

#[cargo_test]
fn builds_workspace_and_runs() {
    require_buck!();
    let p = workspace("foo", "42").build();

    buck(&p, "build").run();

    assert!(
        p.root().join("buck-out").is_dir(),
        "the buck2 backend did not run: no buck-out/ in the workspace root"
    );
    p.process(p.bin("app"))
        .with_stdout_data("answer 42\n")
        .run();
}

#[cargo_test]
fn second_checkout_hits_cache() {
    require_buck!();
    // The same sources in two directories: the second must compile nothing.
    let a = workspace("a", "4242").build();
    buck(&a, "build -v").run();

    let b = workspace("b", "4242").build();
    buck(&b, "build -v")
        .with_stderr_contains("[..]Commands: 2 (cached: 2, remote: 0, local: 0)[..]")
        .run();
    b.process(b.bin("app"))
        .with_stdout_data("answer 4242\n")
        .run();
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
