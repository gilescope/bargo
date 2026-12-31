// Included into `main` of bargo's `build.rs`, so that file differs from
// upstream cargo's by one line.
{
/// Builds the library the buck2 backend loads into build scripts to see what
/// they read: `witness.c` on macOS, `witness_linux.c` on glibc Linux.
/// Elsewhere, or if it cannot be built, the file is left empty and scripts
/// run unwatched.
fn witness() {
    let out = input::out_dir().join("libbargo_witness");
    let target = input::target();
    let arch = match target.split('-').next() {
        Some("aarch64") => "arm64",
        Some(arch) => arch,
        None => "",
    };
    // Compile `source` with `flags` before `-o out source`; trailing args after.
    let try_cc = |source: &str, flags: &[&str], trailing: &[&str]| -> bool {
        Command::new("cc")
            .args(flags)
            .arg("-o")
            .arg(&out)
            .arg(source)
            .args(trailing)
            .status()
            .is_ok_and(|s| s.success())
    };
    if target.contains("apple-darwin") {
        let source = "src/compiler/buck/witness.c";
        println!("cargo:rerun-if-changed={source}");
        // On aarch64, Apple system programs (/bin/sh, /usr/bin/cc, git, etc.) are
        // arm64e.  With SIP off they inherit DYLD_INSERT_LIBRARIES and dyld selects
        // the slice by architecture: an arm64-only witness kills them on the mismatch.
        // Build fat (arm64 + arm64e) so the right slice loads regardless of the child's
        // architecture.  x86_64 has no arm64e, so it stays thin.
        if arch == "arm64"
            && try_cc(
                source,
                &["-dynamiclib", "-O2", "-arch", "arm64", "-arch", "arm64e"],
                &[],
            )
        {
            return;
        }
        if arch == "arm64" {
            // arm64e may not be available on this toolchain; fall back to arm64 alone.
            println!(
                "cargo:warning=could not build {source} as arm64+arm64e: \
                 build script children that are Apple system programs (arm64e) will \
                 crash with DYLD_INSERT_LIBRARIES on a machine with SIP off; \
                 falling back to arm64 only"
            );
        }
        if !try_cc(source, &["-dynamiclib", "-O2", "-arch", arch], &[]) {
            println!("cargo:warning=could not build {source}: build scripts will run unwatched");
            std::fs::write(&out, b"").unwrap();
        }
    } else if target.contains("linux-gnu") {
        let source = "src/compiler/buck/witness_linux.c";
        println!("cargo:rerun-if-changed={source}");
        if !try_cc(source, &["-shared", "-fPIC", "-O2"], &["-ldl"]) {
            println!("cargo:warning=could not build {source}: build scripts will run unwatched");
            std::fs::write(&out, b"").unwrap();
        }
    } else {
        std::fs::write(&out, b"").unwrap();
    }
}

    witness();
}
