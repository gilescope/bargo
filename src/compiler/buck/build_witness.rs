// Included into `main` of bargo's `build.rs`, so that file differs from
// upstream cargo's by one line.
{
/// Builds the library the buck2 backend loads into build scripts to see what
/// they read (`src/compiler/buck/witness.c`). macOS only; elsewhere, or if it
/// cannot be built, the file is left empty and scripts run unwatched.
fn witness() {
    let source = "src/compiler/buck/witness.c";
    println!("cargo:rerun-if-changed={source}");
    let out = input::out_dir().join("libbargo_witness.dylib");
    let target = input::target();
    let arch = match target.split('-').next() {
        Some("aarch64") => "arm64",
        Some(arch) => arch,
        None => "",
    };
    let built = target.contains("apple-darwin")
        && Command::new("cc")
            .args(["-dynamiclib", "-O2", "-arch", arch, "-o"])
            .arg(&out)
            .arg(source)
            .status()
            .is_ok_and(|status| status.success());
    if !built {
        if target.contains("apple-darwin") {
            println!("cargo:warning=could not build {source}: build scripts will run unwatched");
        }
        std::fs::write(&out, b"").unwrap();
    }
}

    witness();
}
