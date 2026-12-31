The first release of bargo: cargo 1.101, building with [buck2] and a cache that all your checkouts share.

- What was built once on this machine is not built again in another checkout or branch.
- Build scripts and proc macros run confined. This is not yet a sandbox to trust with a hostile repository: the README says what they can still do on each system.
- Release builds of your own crates are incremental. cargo's are not, unless you ask.

To install, see [the README]. You need buck2 `2026-12-01` and a cache server too.

## Known limits

- CI does not test NixOS. There, set `programs.nix-ld.enable = true`, which lets it run programs built elsewhere.
- Some crates' build scripts need more than confinement allows. bargo names the package that failed, and prints the setting that lets it out.
- A proc macro does not see your shell's variables through `std::env::var`. If one needs `DATABASE_URL`, say, add `[env] DATABASE_URL = ""` to `.cargo/config.toml`.
- A proc macro that runs a program finds only the system's. Name any other: `BARGO_ACTION_TOOLS=rustup`, say.
- There is no `bargo +nightly`: use `rustup run nightly bargo`. As with a stable cargo, `-Z` flags are refused.
- CI tests Linux and Windows. On macOS it only builds bargo and tries it on a small project.
- The limit on jobs shared by all your builds is not on Windows yet.

## Checking a download

`SHA256SUMS` lists each archive's hash, and `gh attestation verify <archive> -R gilescope/bargo` shows that this repository's workflow built it.

[buck2]: https://buck2.build/
[the README]: https://github.com/gilescope/bargo#install
