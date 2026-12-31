# Releasing bargo

bargo releases track Rust releases: one release every six weeks, versioned
`v1.N.0` for cargo `1.N.0`. Each release cycle:

- **v1.N.0-rc.1** - pre-release, never shown as latest. Try on real projects
  for a week. If a critical bug turns up, ship `-rc.2`; otherwise proceed.
- **v1.N.0** - the final release.

The next release is **v1.102.0**, around 4 February 2027.

## Branch setup (new release: `rust-1.N.0`)

The release branch is cut from the last commit on cargo's `rust-1.N.0` branch,
not from bargo's `master`. Find that commit by looking for `version = "0.(N+1).0"`
in `Cargo.toml` history:

```sh
# In this repo, the commit where Cargo.toml first has version = "0.(N+1).0":
git log --oneline --follow -- Cargo.toml \
  | while read sha msg; do
      v=$(git show "$sha:Cargo.toml" | grep -m1 "^version")
      echo "$sha $v $msg"
    done | grep '"0.(N+1).0"'
```

For bargo 1.101 that commit is `6b5fa4792` (cargo version `0.102.0`).
bargo's own changes are then rebased or cherry-picked on top.

```sh
git switch -c rust-1.N.0 6b5fa4792  # replace with the right commit
# bring in bargo's changes from master as needed
```

All release commits go on this branch; never release from `master`.

## Checklist for each release (rc or final)

1. **Check the version.** `Cargo.toml` at the workspace root has
   `version = "0.(N+1).0"`; bargo reports `cargo 1.N.0` from that.

2. **Write `.github/release-notes.md`.** Short: what bargo adds, known limits,
   how to check the download. For an rc, brief notes are fine.

3. **Set `RUST_VERSION`** in `.github/workflows/release-bargo.yml` to the
   Rust toolchain used to compile this release (stable, ≥ MSRV and ≤ this
   version).

4. **Rehearse** (dry run, no tag, no release):

   ```sh
   export GH_TOKEN="$(gh auth token --user gilescope)"
   perl -e 'alarm 50; exec @ARGV' \
     gh workflow run release-bargo.yml --ref rust-1.N.0
   ```

   Check that all five platform builds pass and the `try` job succeeds.

5. **Tag and push.** The workflow triggers on `v1.*` tags:

   ```sh
   git tag v1.N.0-rc.1   # or v1.N.0 for the final
   # push: coordinator only
   ```

   The workflow builds, runs `try`, packs archives with `SHA256SUMS`, and
   creates a draft GitHub release.

6. **Check the draft.** Platforms, release notes, and checksums.

7. **Publish** ("Publish release" in the GitHub UI).
   - rc: marked as pre-release; never shown as latest.
   - final: uncheck "pre-release" if checked, then publish.

## Platforms

| Platform                     | Build runner           | Try runner             | Archive   |
| ---------------------------- | ---------------------- | ---------------------- | --------- |
| Linux x86\_64 (glibc 2.35+) | ubuntu-22.04           | ubuntu-latest          | `.tar.gz` |
| Linux aarch64 (glibc 2.35+) | ubuntu-22.04-arm       | ubuntu-24.04-arm       | `.tar.gz` |
| macOS aarch64                | macos-26               | macos-26               | `.tar.gz` |
| Windows x86\_64              | windows-latest         | windows-latest         | `.zip`    |
| Windows aarch64              | windows-11-arm         | windows-11-arm         | `.zip`    |

## Verifying a build

Archives produced by the same build from the same source tree and
`SOURCE_DATE_EPOCH` are byte-for-byte identical. Users rebuilding from source
at a different path will see binaries that differ in `ENGINESDIR`/`MODULESDIR`
strings embedded by `openssl-sys`; this is cosmetic and not fixable without
patching that crate.

What was tested: two local builds of the same commit at the same path are
bit-identical. Builds at different paths differ only in those two strings.

To verify that GitHub built what is claimed:

```sh
gh attestation verify bargo-<target>.tar.gz -R gilescope/bargo
```
