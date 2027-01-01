# Releasing bargo

bargo releases track Rust releases: one release every six weeks, versioned
`v1.N.0` for cargo `1.N.0`. Each release cycle:

- **v1.N.0-rc.1** - pre-release, never shown as latest. Try on real projects
  for a week. If a critical bug turns up, ship `-rc.2`; otherwise proceed.
- **v1.N.0** - the final release.

The first release is **v1.101.0**; **v1.102.0** follows around 4 February 2027.

## The branch `rust-1.N.0`

It starts from cargo's own branch of that name, so that bargo 1.N is cargo 1.N
and not what `master` has by then, which is a version or more ahead. For a
release candidate and for the final release, take cargo's tip again: fixes
still land there.

```sh
git fetch https://github.com/rust-lang/cargo rust-1.N.0
git switch -c rust-1.N.0 FETCH_HEAD
```

Then bring in what bargo adds: the difference between `master` and the cargo
commit that `master` was last merged with, as one commit, with conflicts
settled in favour of cargo 1.N. All release commits go on this branch.

## Checklist for each release (rc or final)

1. **Check the version.** `Cargo.toml` at the workspace root has
   `version = "0.(N+1).0"`; bargo reports `cargo 1.N.0` from that.

2. **Write `.github/release-notes.md`.** Short: what bargo adds, known limits,
   how to check the download. For an rc, brief notes are fine.

3. **Set `RUST_VERSION`** in `.github/workflows/release-bargo.yml` to the
   stable Rust that compiles this release, no older than bargo's MSRV.

4. **Rehearse** (dry run, no tag, no release):

   ```sh
   gh workflow run release-bargo.yml --ref rust-1.N.0
   ```

   Check that all five platform builds pass and the `try` job succeeds.

5. **Tag and push.** The workflow triggers on `v1.*` tags:

   ```sh
   git tag v1.N.0-rc.1   # or v1.N.0 for the final
   git push origin v1.N.0-rc.1
   ```

   The workflow builds, runs `try`, packs archives with `SHA256SUMS`, and
   creates a draft GitHub release.

6. **Check the draft.** Platforms, release notes, and checksums.

7. **Publish** ("Publish release" in the GitHub UI).
   - rc: marked as pre-release; never shown as latest.
   - final: uncheck "pre-release" if checked, then publish.

## Platforms

`release-bargo.yml` lists them. The Linux programs are built on the oldest
Ubuntu there is a runner for, as they need its glibc (2.35) or a later one: do
not build them by hand on a newer system.

## Verifying a build

Two builds of one commit in the same directory on one Mac were identical, byte
for byte. In another directory they differ: `openssl-sys` writes its build
directory into the program. Two runs on GitHub were not compared yet.

To verify that GitHub built what is claimed:

```sh
gh attestation verify bargo-<target>.tar.gz -R gilescope/bargo
```
