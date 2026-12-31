# Releasing bargo

bargo releases track Rust releases: one release every six weeks, versioned
`v1.N.0` for cargo `1.N.0`. Each release cycle:

- **v1.N.0-rc.1** - pre-release candidate, never shown as the latest release.
  Try it on real projects for a week or so. If a critical bug turns up, ship
  `-rc.2`; otherwise proceed to the final.
- **v1.N.0** - the final release.

## Checklist (do this on the branch `rust-1.N.0`)

### One-time setup (new branch)

```sh
git switch -c rust-1.N.0 origin/master
```

The branch name matches the Rust release that this bargo wraps. All release
commits go here; never release from `master`.

### For each release (rc or final)

1. **Update the version.** The cargo library crate in `Cargo.toml` is at
   version `0.(N+1).0`; bargo's binary reports `cargo 1.N.0` from that. No
   code change needed if the version already matches.

2. **Write `.github/release-notes.md`.** Keep it short: what bargo adds over
   vanilla cargo, the known limits, how to check the download. See the
   existing file for the template. For an rc, the notes can be brief.

3. **Set `RUST_VERSION` in `.github/workflows/release-bargo.yml`** to the
   Rust toolchain used to compile this release (not bargo's own version;
   pick a stable release ≥ bargo's MSRV and ≤ the version being released).

4. **Push the tag.** The workflow triggers on `v1.*` tags:

   ```sh
   # For a release candidate:
   git tag v1.N.0-rc.1
   # For the final release:
   git tag v1.N.0
   ```

   Tags are pushed by the coordinator (not by bargo agents). The workflow:
   - builds bargo for all five platforms,
   - runs it on a small project (`bargo new`, `bargo add`, `bargo run`),
   - packs the archives and their `SHA256SUMS`,
   - creates a **draft** GitHub release (never published automatically).

5. **Check the draft release.** Go to
   [Releases](https://github.com/gilescope/bargo/releases) and find the
   draft. Verify the platforms look right, the release notes read well, and
   the checksums file is attached.

6. **Publish the release.** Click "Publish release" in the GitHub UI.
   - For an rc: it is marked as a pre-release; it is never shown as latest.
   - For the final: uncheck "pre-release" if it is checked, then publish.

7. **Announce** (optional): a short post or tweet pointing at the release
   notes.

### For the NEXT release (six weeks later: v1.(N+1).0)

Repeat from "One-time setup" with `rust-1.(N+1).0`.

## Current release: v1.102.0 (from branch `rust-1.102.0`)

- Cargo library version in `Cargo.toml`: `0.103.0`
- `RUST_VERSION` in the workflow: the Rust toolchain used to build (see the
  workflow file for the pinned version).

## Platforms

| Platform                     | Runner                 | Archive              |
| ---------------------------- | ---------------------- | -------------------- |
| Linux x86\_64 (glibc 2.35+) | ubuntu-22.04           | `.tar.gz`            |
| Linux aarch64 (glibc 2.35+) | ubuntu-22.04-arm       | `.tar.gz`            |
| macOS aarch64                | macos-15               | `.tar.gz`            |
| Windows x86\_64              | windows-latest         | `.zip`               |
| Windows aarch64              | windows-11-arm         | `.zip`               |

## Verifying a build (for contributors)

The workflow produces byte-for-byte identical archives across re-runs on
GitHub Actions (same checkout path, same user). Users rebuilding from source
will get binaries that differ in embedded OpenSSL engine/module paths
(`ENGINESDIR`, `MODULESDIR` in the binary's string table) because
`openssl-sys` embeds the absolute build directory. This is cosmetic: the
binary works correctly from any path.

To verify that GitHub built what is claimed:

```sh
gh attestation verify bargo-<target>.tar.gz -R gilescope/bargo
```

## Troubleshooting

**Version check fails in CI**: The binary's `--version` output must start with
`cargo 1.N.0 ` (note the space). Make sure the `Cargo.toml` at the workspace
root has `version = "0.(N+1).0"`.

**Draft release already exists**: The workflow deletes a draft and starts over.
A published release stops it; never re-run the workflow against a published
tag without deleting the release first.

**An rc tag is shown as latest**: Only tags without a hyphen (`v1.N.0`) become
the latest release. Tags with a hyphen (`v1.N.0-rc.M`) are pre-releases.
