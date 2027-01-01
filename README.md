# bargo

A drop-in `cargo` that builds with [buck2] and a shared, content-addressed
cache: same subcommands, same flags, same output.

It aims for a trifecta over vanilla `cargo`:

* **Performance:** what was built once, anywhere, is not built again.
* **Disk efficiency:** checkouts share one copy of each output, not a
  `target/` each.
* **Security:** build scripts and proc macros run confined, more than
  under `cargo`, where they run as you with no limits at all. Not yet
  fully: see [What is confined](#what-is-confined) before relying on it.

## Install

bargo uses the Rust toolchain you have: [rustup]'s, with a default set
(`rustup default stable`), or any `rustc` on your PATH.

bargo needs three more programs. Without the last two it still works, but builds
as `cargo` does, and says so.

1. **bargo.** Download the archive for your platform from [Releases], check it,
   and put `bargo` on your PATH, in `~/.cargo/bin` for one:

   ```sh
   sha256sum --check --ignore-missing SHA256SUMS # macOS: shasum -a 256
   # optional: gh attestation verify bargo-*.tar.gz -R gilescope/bargo
   ```

   On macOS, extract the archive with `tar -xzf bargo-*.tar.gz` in Terminal:
   that strips any quarantine attribute. Unpacking with Finder or Archive Utility
   may leave the binary quarantined; if macOS refuses to run it,
   `xattr -d com.apple.quarantine bargo`.

2. **buck2,** also on your PATH, from [buck2's releases]. bargo is tested with
   `2026-12-01`: buck2 promises no compatibility between its releases, so take
   that one. Its archives are `.zst`-compressed; you need `zstd` to unpack them
   (`brew install zstd`, `apt install zstd`).
3. **A cache server** on this machine, which all your builds share:
   [bazbuck-local], left running. `BARGO_CACHE_ADDRESS` names another
   ([bazel-remote], or any REAPI server), and `off` does without: then builds
   share nothing.

Then use `bargo` where you would use `cargo`: `bargo build`, `bargo test`. It
builds with the Rust toolchain that `cargo` would, rustup's `rust-toolchain.toml`
included. For another, `rustup run nightly bargo build`.

| Platform | Archive                     | Tested by CI                 |
| -------- | --------------------------- | ---------------------------- |
| Linux    | `x86_64`, `aarch64` (glibc) | yes                          |
| Windows  | `x86_64`, `aarch64`         | yes                          |
| macOS    | `aarch64`                   | only that it builds and runs |

On NixOS it is tried by hand, not by CI, and needs `programs.nix-ld.enable`, as
other programs built elsewhere do.

[Releases]: https://github.com/gilescope/bargo/releases
[rustup]: https://rustup.rs
[buck2's releases]: https://github.com/facebook/buck2/releases/tag/2026-12-01
[bazbuck-local]: https://github.com/gilescope/bazbuck-local
[bazel-remote]: https://github.com/buchgr/bazel-remote

## Versions

bargo 1.N is cargo 1.N, from the same sources, with bargo's changes: the same
flags, and the same features stable. One is released with each Rust release,
every six weeks. It builds with older toolchains, as `cargo` does.

## What is confined

A build script or proc macro from a repository you build runs as you.
bargo narrows what it can do; it is not yet a sandbox you can trust with
a hostile repository.

| It can...                              | macOS | Linux  | Windows | WSL2   |
| -------------------------------------- | ----- | ------ | ------- | ------ |
| read your files (`~/.ssh`, tokens)     | yes   | yes    | yes     | yes    |
| read variables other scripts named [4] | no    | yes    | yes     | yes    |
| make TCP connections                   | no    | no [1] | yes     | no [1] |
| send UDP, use Unix sockets             | no    | yes    | yes     | yes    |
| write outside the build                | no    | no [2] | no [3]  | no [2] |
| overwrite other crates' build outputs  | yes   | yes    | yes     | yes    |
| start programs outside its confinement | maybe | yes    | maybe   | yes    |
| run unconfined from the repo's config  | yes   | yes    | yes     | yes    |

[1] Linux 6.7 or later; bargo warns where the kernel cannot.
[2] Not itself; but through a Unix socket it can ask a service to, such as
`systemd --user` or Docker, which also start programs for it.
[3] Except a file both labelled Low integrity and granting Everyone or
your logon session, which few are.
[4] A variable a script names that is not build configuration (a token,
say) is kept, for that script, in `target/bargo/.sealed-env` while a build
runs: owner-only on Unix, the target directory's permissions on Windows. A
build that is killed leaves it there until the next.

The last row: a repository's `.cargo/config.toml` can name a program, such
as `build.rustc-wrapper`, that bargo itself runs before any confinement, as
cargo does.

So today a script can still read a secret and, on Linux and Windows, send
it out. Each `yes` above is planned work; this table changes as it lands.

### Letting a package out

A build script or proc macro that fails when confined says so, and prints
the lines that let its package out. For one build, name packages as `-p`
does:

```sh
BARGO_UNCONFINED=v8,foo@1.2 bargo build
```

For every build on this machine, list them in `~/.cargo/config.toml`:

```toml
[bargo]
unconfined = ["v8", "path+file:///home/me/zed/crates/gpui#gpui"]
```

* A bare name there is the crate on crates.io, and no other: any repository
  can call a package of its own `v8`. Name your own packages by path.
* It is read from your own configuration alone. In a repository's
  `.cargo/config.toml` it is ignored, with a warning.
* Where a repository changes where crates come from (`[source]`, as
  vendoring does), a crate you listed stays confined, with a warning.
* Git packages cannot be listed: the repository picks the commit.

`BARGO_CONFINE=off` turns confinement off for all. Both variables are read
from the environment alone, never from a repository's `[env]`. A package let
out is trusted as cargo trusts every package: while it runs it can write
anywhere you can, the shared cache included.

## Checking the cache

`BARGO_VERIFY=on bargo build` builds everything, builds it all again without
the cache, and compares what each crate and build script made. It fails if a
cached result is not what a fresh build makes, and warns of a crate that no two
builds make alike. It costs a full build, so it is for CI and for finding bugs.
Compiler messages and `.pdb` files are not compared. On Windows link with
`/Brepro`: a program otherwise holds the time it was linked, and gets the warning.

## What an edit rebuilds

The crates you edit are built incrementally, as `cargo` does, and what you
build stays yours:

* The shared cache is asked first. Undoing an edit, or going back to a
  branch, builds nothing.
* A crate built from nothing is shared. Once it is built on the state an
  earlier build left, it and all that is built from it stay in the checkout:
  a bug in `rustc`'s incremental state cannot reach another.
* Release builds are incremental too, unlike `cargo`'s, for the crates of
  your workspace and its path dependencies. They keep a release build's 16
  codegen units, so the program is about as fast. Not with fat LTO.
* `incremental` in a profile, `build.incremental` and `CARGO_INCREMENTAL`
  mean what they do to `cargo`. In CI (`CI` set), nothing is incremental.
* On macOS a program kept in its checkout has no `.dSYM`: a debugger reads
  its objects in `target/bargo`, as it does with `cargo`.

## Exactly as cargo

`BARGO_BACKEND=cargo` builds with cargo's own job queue: no buck2, no
shared cache, no confinement, and the same files in the same places. Use
it to tell whether a problem is bargo's.

On the buck2 backend, bargo differs from cargo on purpose in these, and
each can be set back. Even all of them together are not the cargo backend:
build scripts still run from buck2's output directory.

| bargo | As cargo does | Set |
| ----- | ------------- | --- |
| Build scripts and proc macros run confined | They run as you, with full file-system access | `BARGO_CONFINE=off` |
| Your crates are incremental in release builds too | Only in dev builds | `CARGO_PROFILE_RELEASE_INCREMENTAL=false` |
| Your libraries' `.rlib` files stay in buck2's output | Copied to `target/debug/deps/` | `BARGO_UPLIFT_RLIBS=on` |
| Actions get a narrowed PATH | They get your shell's PATH | `BARGO_ACTION_PATH=inherit` |
| All your builds share the machine's cores | Each takes its own `-j` | `BARGO_MACHINE_JOBS=off` |
| Results come from a cache all your checkouts share | Each `target` builds its own | `BARGO_CACHE_ADDRESS=off` |

The `.rlib` files stay in buck2's output by default to save time.
With the copies turned on, a second checkout fetches every library from
the shared cache even though nothing reads them from there. Cargo's
nightly has stopped making the copies too
([rust-lang/cargo#17278](https://github.com/rust-lang/cargo/issues/17278)).

`BARGO_UPLIFT_RLIBS=on` copies the `.rlib` to `target/debug/deps/`, where
linkers and `-L target/debug/deps` find it. On cargo up to 1.101 the copy
also landed at `target/debug/libfoo.rlib`; bargo does not create that
path.

## Several builds at once

A build alone has a job per core, or its `-j`. All your builds that run at
once have half as many jobs again as there are cores between them: each has an
equal share, and what one has no use for goes to the others. A build always has
one job, so none waits for another to end.

In one checkout, as with `cargo`, builds of the same profile take turns, and a
dev and a release build do not.

`BARGO_MACHINE_JOBS=12` sets how many they have between them, and `off` leaves
each its own `-j`. The tests that `bargo test` runs do not count. Builds with
another `CARGO_HOME` do not see each other. Not on Windows yet.

## Why

bargo is a protest vote. "Rust compiles slowly" has prompted rewrite after
rewrite of the compiler and its backends, each chasing a faster `rustc`.
That is the wrong target: most of the time a build takes is spent
recompiling code that has already been compiled, in another checkout, on
another branch, by another agent or on another machine. The fastest compile
is the one that never runs.

So bargo leaves `rustc` alone and fixes the build instead:

* Every action is keyed on the content of its inputs, not on mtimes or
  paths, so five agents in five checkouts of one project share one cache.
* An action does not get your shell's PATH, which would put every
  directory on it in the key. It gets the system's directories and links
  to the tools it uses, keyed by what they are: rustc, its linker, and what
  a build script was learned to run. A build script bargo cannot watch
  still gets your PATH. `BARGO_ACTION_TOOLS=mold,ld.mold` adds
  tools a linker finds unseen, or a proc macro runs; `BARGO_ACTION_PATH=inherit` gives actions
  your PATH, keyed, as before. Windows actions always get your PATH.
  Your HOME is given but not keyed; what a script reads there is.
* Results are reused across checkouts, branches and machines through a
  remote cache (bazel-remote, or any REAPI server).
* Nothing is written into the workspace: what build scripts were learned
  to read is kept in the target directory, and shared between checkouts
  on this machine by each package's source.
* A file a build script only checks for (`stat`, as `cargo metadata` does
  for every member's targets) is keyed by whether it is there, not by what
  it holds: editing one crate does not rerun another's build script.

## Alternatives

Other projects speed up Rust builds too, and several are easier to set up:
bargo needs buck2 and a cache server. All but `cargo` and `sccache` are new, as
bargo is. This is how we read them in December 2026; corrections are welcome.

| Project | What it is | Consider it if |
| ------- | ---------- | -------------- |
| `cargo` | One `target` directory, by default a checkout's own. | One checkout is all you use, or you want no surprises. |
| [sccache] | A compiler wrapper with a shared cache, for C and C++ too. Programs, and by default incremental crates, are not cached. | You want something established, or a cache in S3, Redis or GitHub Actions. |
| [mr boxington] | A compiler wrapper with a shared cache. `cargo` still plans the build. | You want to keep your own `cargo`, with no daemon and no server. |
| [huacnlee/cargo] | A `cargo` fork. Checkouts share one build directory, which stays under a size limit. | You want sharing with nothing to configure. |
| [pveierland/cargo] | A `cargo` fork with a local cache of compiled crates, and reports on why a crate was built again. | You use Nix on Linux, or want those reports. |
| [Subrosa] | A build system of its own, which can try a `cargo` workspace as it is. It reuses passing test results too. | Your tests take longer than your builds. |
| [rustc-brr] | A patched `rustc` and `cargo` for development builds. It skips crates that an edit cannot affect, and generates code with Cranelift. | You can live with research code for one nightly, and want the fastest rebuild after an edit. |

Why bargo, then:

* **A dependency's code is confined.** Build scripts and proc macros may write
  only to the build, and on macOS and Linux make no TCP connection. In the
  others we found that only in Subrosa, for what some of them write. It is no
  sandbox to rely on yet: see [What is confined](#what-is-confined).
* **The cache is a standard one.** Any REAPI server will do, on this machine or
  shared by a team, and programs and proc macros are cached as well as
  libraries.
* **It is `cargo`.** The same commands, flags and `Cargo.toml`, released with
  each `cargo`, and tested with `cargo`'s own test suite.
* **Your compiler is not touched.** What bargo builds, your `rustc` built.

rustc-brr takes the other road: it makes the compiler do less, where bargo runs
it less often. Its author measured rebuilds after an edit at 3 to 18 times
`cargo`'s speed, on one Arm Linux machine, with programs that run slower. bargo
skips less. An edited comment that moves no line, or a file that only has a new
time, rebuilds none of the crates above; an edit in a function rebuilds them
all, as with `cargo`.

[sccache]: https://github.com/mozilla/sccache
[mr boxington]: https://github.com/jdx/mr-boxington
[huacnlee/cargo]: https://github.com/huacnlee/cargo
[pveierland/cargo]: https://github.com/pveierland/cargo
[Subrosa]: https://github.com/rebasedinc/subrosa
[rustc-brr]: https://github.com/eisbaw/rustc-brr

[buck2]: https://buck2.build/

---

## Cargo, upstream

Cargo downloads your Rust project’s dependencies and compiles your project.

**To start using Cargo**, learn more at [The Cargo Book].

**To start developing Cargo itself**, read the [Cargo Contributor Guide].

[The Cargo Book]: https://doc.rust-lang.org/cargo/
[Cargo Contributor Guide]: https://rust-lang.github.io/cargo/contrib/

> The Cargo binary distributed through with Rust is maintained by the Cargo
> team for use by the wider ecosystem.
> For all other uses of this crate (as a binary or library) this is maintained
> by the Cargo team, primarily for use by Cargo and not intended for external
> use (except as a transitive dependency). This crate may make major changes to
> its APIs.

## Compiling from Source

### Requirements

Cargo requires the following tools and packages to build:

* `cargo` and `rustc`
* A C compiler [for your platform](https://github.com/rust-lang/cc-rs#compile-time-requirements)
* `git` (to clone this repository)

**Other requirements:**

The following are optional based on your platform and needs.

* `pkg-config` — This is used to help locate system packages, such as `libssl` headers/libraries. This may not be required in all cases, such as using vendored OpenSSL, or on Windows.
* OpenSSL — Only needed on Unix-like systems and only if the `vendored-openssl` Cargo feature is not used.

  This requires the development headers, which can be obtained from the `libssl-dev` package on Ubuntu or `openssl-devel` with apk or yum or the `openssl` package from Homebrew on macOS.

  If using the `vendored-openssl` Cargo feature, then a static copy of OpenSSL will be built from source instead of using the system OpenSSL.
  This may require additional tools such as `perl` and `make`.

  On macOS, common installation directories from Homebrew, MacPorts, or pkgsrc will be checked. Otherwise it will fall back to `pkg-config`.

  On Windows, the system-provided Schannel will be used instead.

  LibreSSL is also supported.

**Optional system libraries:**

The build will automatically use vendored versions of the following libraries. However, if they are provided by the system and can be found with `pkg-config`, then the system libraries will be used instead:

* [`libcurl`](https://curl.se/libcurl/) — Used for network transfers.
* [`libgit2`](https://libgit2.org/) — Used for fetching git dependencies.
* [`libssh2`](https://www.libssh2.org/) — Used for SSH access to git repositories.
* [`libz`](https://zlib.net/) (AKA zlib) — Used by the above C libraries for data compression. (Rust code uses [`zlib-rs`](https://github.com/trifectatechfoundation/zlib-rs) instead.)

It is recommended to use the vendored versions as they are the versions that are tested to work with Cargo.

### Compiling

First, you'll want to check out this repository

```
git clone https://github.com/gilescope/bargo.git
cd bargo
```

With `cargo` already installed, you can simply run:

```
cargo build --release --bin bargo
```

## Adding new subcommands to Cargo

Cargo is designed to be extensible with new subcommands without having to modify
Cargo itself. See [the Wiki page][third-party-subcommands] for more details and
a list of known community-developed subcommands.

[third-party-subcommands]: https://github.com/rust-lang/cargo/wiki/Third-party-cargo-subcommands


## Cargo's releases

Cargo releases coincide with Rust releases.
High level release notes are available as part of [Rust's release notes][rel].
Detailed release notes are available in the [changelog].

[rel]: https://github.com/rust-lang/rust/blob/master/RELEASES.md
[changelog]: https://doc.rust-lang.org/nightly/cargo/CHANGELOG.html

## Reporting issues

Found a bug? We'd love to know about it!

Please report it on [bargo's issue tracker][issues], not cargo's, unless `cargo`
does the same.

[issues]: https://github.com/gilescope/bargo/issues

## Contributing

See the **[Cargo Contributor Guide]** for a complete introduction
to contributing to Cargo.

Code documentation: <https://doc.rust-lang.org/nightly/nightly-rustc/cargo/>

## License

Cargo is primarily distributed under the terms of both the MIT license
and the Apache License (Version 2.0).

See [LICENSE-APACHE](LICENSE-APACHE) and [LICENSE-MIT](LICENSE-MIT) for details.

### Third party software

This product includes software developed by the OpenSSL Project
for use in the OpenSSL Toolkit (https://www.openssl.org/).

In binary form, this product includes software that is licensed under the
terms of the GNU General Public License, version 2, with a linking exception,
which can be obtained from the [upstream repository][1].

See [LICENSE-THIRD-PARTY](LICENSE-THIRD-PARTY) for details.

[1]: https://github.com/libgit2/libgit2
