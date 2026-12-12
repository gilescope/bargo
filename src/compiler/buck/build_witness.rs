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
    let (source, args): (&str, &[&str]) = if target.contains("apple-darwin") {
        ("src/compiler/buck/witness.c", &["-dynamiclib", "-O2", "-arch", arch])
    } else if target.contains("linux-gnu") {
        ("src/compiler/buck/witness_linux.c", &["-shared", "-fPIC", "-O2"])
    } else {
        std::fs::write(&out, b"").unwrap();
        return;
    };
    println!("cargo:rerun-if-changed={source}");
    let built = Command::new("cc")
        .args(args)
        .arg("-o")
        .arg(&out)
        .arg(source)
        .args(target.contains("linux").then_some("-ldl"))
        .status()
        .is_ok_and(|status| status.success());
    if !built {
        println!("cargo:warning=could not build {source}: build scripts will run unwatched");
        std::fs::write(&out, b"").unwrap();
    }
}

    witness();
}
