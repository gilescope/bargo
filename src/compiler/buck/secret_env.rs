//! How a variable given to a build script is keyed.
//!
//! A script's result depends on every variable it says it reads
//! (`cargo::rerun-if-env-changed`), so each value has to be in its cache key.
//! But a script names whatever it likes, `AWS_SECRET_ACCESS_KEY` as well as
//! `CC`, and a value in the key is written into the action's command: into
//! `buck-out`, and into every cache the action is shared through. Under cargo
//! a value stays on this machine.
//!
//! So only a variable that configures how native code is built, and is no
//! secret, is keyed by its value ([`is_public`]): a script's result is then
//! shared with every machine that sets it alike. Any other is keyed by an
//! HMAC of its value under a key kept in this cargo home, and given to the
//! script from a file beside bargo's projects, owner-only on Unix ([`Sealer`]),
//! that no confined program may read (on macOS) and that goes when the build
//! ends ([`Values`]). The script's action, and
//! every unit built from what it made, runs here and is never uploaded
//! (`private_units`).
//!
//! Taking a public name for a secret costs speed; the reverse writes the
//! secret into the command. So [`SECRET_WORDS`] overrides every other rule.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use cargo_util::Sha256;
use cargo_util::paths;

use crate::context::GlobalContext;
use crate::util::errors::CargoResult;
use crate::util::flock;

/// Where a sealed value is kept, beside every profile's project: read by the action's
/// wrapper before the script starts, so outside every directory an action
/// is given (not `.bargo`), and never part of a command.
/// Leading `.` is mandatory: cargo profile names (letters, digits, `-`, `_`)
/// can never start with `.`, so this name never clashes with a profile dir.
const DIR: &str = ".sealed-env";

/// Where `project`, the directory of all of them, keeps its sealed values.
pub(super) fn dir(project: &Path) -> PathBuf {
    project.join(DIR)
}

/// A name holding any of these, in any case, is never public, whatever else
/// it matches: `OPENSSL_KEY_DIR` is still somebody's key.
const SECRET_WORDS: &[&str] = &[
    "KEY", "TOKEN", "SECRET", "PASS", "PWD", "DSN", "URL", "CRED", "AUTH", "COOKIE", "SESSION",
    "PRIVATE", "BEARER",
];

/// Variables build-tool crates read to decide how native code is built: cc,
/// cmake, pkg-config, bindgen, clang-sys, prost-build, openssl-sys and
/// Substrate's wasm builder. Also with an upper-case target before them, as
/// openssl-sys reads `X86_64_UNKNOWN_LINUX_GNU_OPENSSL_DIR`.
const PUBLIC: &[&str] = &[
    "LD",
    "RUSTC_LINKER",
    "CROSS_COMPILE",
    "CC_ENABLE_DEBUG_OUTPUT",
    "CC_FORCE_DISABLE",
    "CC_SHELL_ESCAPED_FLAGS",
    "CRATE_CC_NO_DEFAULTS",
    "CROSS_COMPILE",
    "NVCC",
    "CMAKE",
    "CMAKE_GENERATOR",
    "PKG_CONFIG_ALL_STATIC",
    "PKG_CONFIG_ALL_DYNAMIC",
    "PKG_CONFIG_ALLOW_CROSS",
    "SDKROOT",
    "MACOSX_DEPLOYMENT_TARGET",
    "IPHONEOS_DEPLOYMENT_TARGET",
    "LIBCLANG_PATH",
    "CLANG_PATH",
    "LLVM_CONFIG_PATH",
    "PROTOC",
    "PROTOC_INCLUDE",
    "OPENSSL_DIR",
    "OPENSSL_LIBS",
    "SOURCE_DATE_EPOCH",
    "DOCS_RS",
    // proc-macro2, anyhow and thiserror name it: secret, it would keep
    // nearly every crate from the cache.
    "RUSTC_BOOTSTRAP",
    "VERGEN_IDEMPOTENT",
    "SKIP_WASM_BUILD",
    "FORCE_WASM_BUILD",
    "WASM_BUILD_CARGO_ARGS",
    "WASM_BUILD_NO_COLOR",
    "WASM_BUILD_RUSTFLAGS",
    "WASM_BUILD_STD",
    "WASM_BUILD_TOOLCHAIN",
    "WASM_BUILD_TYPE",
    "WASM_BUILD_WORKSPACE_HINT",
    "SYSTEM_DEPS_BUILD_INTERNAL",
    "SYSTEM_DEPS_LINK",
    "WASM_TARGET_DIRECTORY",
    "SUBSTRATE_RUNTIME_TARGET",
];

/// Tools and flags, public as they are, with a target after them, as cc
/// reads `CC_aarch64-unknown-linux-gnu`, or a `HOST_` or `TARGET_` before them.
const PER_TARGET: &[&str] = &[
    "AR",
    "ARFLAGS",
    "CC",
    "CFLAGS",
    "CPPFLAGS",
    "CXX",
    "CXXFLAGS",
    "CXXSTDLIB",
    "LDFLAGS",
    "NVCC",
    "RANLIB",
    "RANLIBFLAGS",
    "BINDGEN_EXTRA_CLANG_ARGS",
    "PKG_CONFIG",
    "PKG_CONFIG_PATH",
    "PKG_CONFIG_LIBDIR",
    "PKG_CONFIG_SYSROOT_DIR",
    "CMAKE_TOOLCHAIN_FILE",
];

/// Libraries `-sys` crates link, as their variables name them: each with a
/// [`SUFFIXES`] after it, and `_SYS` or an upper-case target allowed around it.
const LIBRARIES: &[&str] = &[
    "OPENSSL",
    "ZSTD",
    "ROCKSDB",
    "SNAPPY",
    "LZ4",
    "BZIP2",
    "LIBZ",
    "Z",
    "SQLITE3",
    "LIBSQLITE3",
    "PROTOBUF",
    "JEMALLOC",
    "LIBSSH2",
    "LIBGIT2",
    "GMP",
    "SODIUM",
    "LIBSODIUM",
    "PQ",
    "MYSQLCLIENT",
    "LIBUSB",
    "HIDAPI",
    "LZMA",
    "LIBLZMA",
    "FREETYPE",
    "FONTCONFIG",
    "EXPAT",
    "PCRE2",
    "ONIG",
    "LIBNGHTTP2",
    "LIBUV",
];

/// How `-sys` crates are told where, and how, to link a library:
/// `OPENSSL_NO_VENDOR`, `ZSTD_SYS_STATIC`, `ROCKSDB_LIB_DIR`.
const SUFFIXES: &[&str] = &[
    "_NO_VENDOR",
    "_STATIC",
    "_DYNAMIC",
    "_LIB_DIR",
    "_INCLUDE_DIR",
    "_CONFIG_DIR",
    "_NO_PKG_CONFIG",
];

/// Whether `name` is a variable whose value may be written into a command
/// and shared: one that says how native code is built, and no secret.
pub(super) fn is_public(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if SECRET_WORDS.iter().any(|word| upper.contains(word)) {
        return false;
    }
    let bare = name
        .strip_prefix("HOST_")
        .or_else(|| name.strip_prefix("TARGET_"))
        .unwrap_or(name);
    let per_target = PER_TARGET.iter().any(|tool| {
        bare == *tool
            || name
                .strip_prefix(tool)
                .and_then(|rest| rest.strip_prefix('_'))
                .is_some_and(is_target)
    });
    let library = |rest: &str| {
        SUFFIXES.iter().any(|suffix| {
            let lib = rest.strip_suffix(suffix).unwrap_or_default();
            let lib = lib.strip_suffix("_SYS").unwrap_or(lib);
            LIBRARIES.contains(&lib)
        })
    };
    let untargeted = |rest: &str| library(rest) || PUBLIC.contains(&rest);
    // system-deps reads `SYSTEM_DEPS_<library>_<one of these>`.
    let system_deps = name.strip_prefix("SYSTEM_DEPS_").is_some_and(|rest| {
        const SETTINGS: &[&str] = &[
            "_SEARCH_NATIVE",
            "_SEARCH_FRAMEWORK",
            "_LIB",
            "_LIB_FRAMEWORK",
            "_INCLUDE",
            "_NO_PKG_CONFIG",
            "_BUILD_INTERNAL",
            "_LINK",
        ];
        SETTINGS.iter().any(|setting| rest.ends_with(setting))
    });
    per_target || system_deps || untargeted(name) || {
        // After an upper-case target, of however many parts.
        let splits = name.match_indices('_').map(|(at, _)| at);
        let mut splits = splits.filter(|at| is_target(&name[..*at].to_ascii_lowercase()));
        splits.any(|at| untargeted(&name[at + 1..]))
    }
}

/// Whether `name` is given to every script, named or not: public, and not
/// one that changes with every commit, which would run every script again.
pub(super) fn given_unnamed(name: &str) -> bool {
    is_public(name) && name != "SOURCE_DATE_EPOCH"
}

/// Whether `text` reads as a target triple, with `-` or `_`:
/// `aarch64-unknown-linux-gnu`, `x86_64_pc_windows_msvc`.
fn is_target(text: &str) -> bool {
    /// rustc's targets (`rustc --print target-list`), as of the toolchain
    /// this was built with: a newer one is not public, which costs sharing.
    /// Variable names write a target with `-` or `_`, so both are `-` here.
    static TARGETS: std::sync::LazyLock<BTreeSet<String>> = std::sync::LazyLock::new(|| {
        let targets = include_str!("targets.txt").lines();
        targets.map(|target| target.replace('_', "-")).collect()
    });
    TARGETS.contains(&text.to_ascii_lowercase().replace('_', "-"))
}

/// Seals values with this machine's key, into bargo's project.
pub(super) struct Sealer {
    key: Vec<u8>,
    dir: PathBuf,
    /// Written already, by this one.
    sealed: BTreeSet<String>,
}

impl Sealer {
    /// With the key in the cargo home, made on first use, and values kept
    /// in `project`.
    pub(super) fn new(gctx: &GlobalContext, project: &Path) -> CargoResult<Self> {
        let key = super::machine_secret(gctx, "bargo-env-key")?;
        let key = hex::decode(key).context("bargo's env key is not hex")?;
        Ok(Self {
            key,
            dir: project.join(DIR),
            sealed: BTreeSet::new(),
        })
    }

    /// What keys `value` of `name`, and the name of the file the action reads
    /// it from: an HMAC, so nothing of the value can be read from it. The file
    /// is readable by its owner alone, and there until [`Values::clear`].
    pub(super) fn seal(&mut self, name: &str, value: &str) -> CargoResult<String> {
        let sealed = hex::encode(hmac(&self.key, &[name.as_bytes(), b"\0", value.as_bytes()]));
        if self.sealed.contains(&sealed) {
            return Ok(sealed);
        }
        let path = self.dir.join(&sealed);
        make_private_dir(&self.dir)?;
        // Under a name no other process has, owner-only (on Unix), and
        // removed if anything fails before it is in place.
        let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)
            .with_context(|| format!("failed to make a file in `{}`", self.dir.display()))?;
        std::io::Write::write_all(&mut tmp, value.as_bytes())
            .with_context(|| format!("failed to write `{}`", tmp.path().display()))?;
        // Another build's file holds the same value, and stays: on Windows it
        // cannot be replaced while an action has it open.
        match tmp.persist_noclobber(&path) {
            Err(e) if e.error.kind() != std::io::ErrorKind::AlreadyExists => {
                let failed = || format!("failed to write `{}`", path.display());
                return Err(e.error).with_context(failed);
            }
            _ => {}
        }
        self.sealed.insert(sealed.clone());
        Ok(sealed)
    }
}

/// Locked, shared, by every build for as long as it may seal a value or run
/// an action that reads one. Beside [`DIR`], which goes when they do.
/// Leading `.` is mandatory: same reason as [`DIR`].
const LOCK: &str = ".sealed-env.lock";

/// The values sealed in a project, for as long as a build may use them. The
/// last build to end removes them all: `target` may outlive it, as in the
/// image layer a container build saves.
pub(super) struct Values {
    dir: PathBuf,
    /// Until cleared.
    lock: Option<File>,
}

impl Values {
    /// Before anything is sealed in `project`. Removes what a build that was
    /// killed left, if no other build runs.
    pub(super) fn hold(project: &Path) -> CargoResult<Self> {
        let path = project.join(LOCK);
        // Not truncated: on Windows that is a write, which another build's
        // lock denies.
        let mut options = File::options();
        options.write(true).create(true).truncate(false);
        let lock = options
            .open(&path)
            .with_context(|| format!("failed to open `{}`", path.display()))?;
        let dir = project.join(DIR);
        remove_unused(&dir, &lock)?;
        // Waits only while another build removes the values.
        flock::lock_shared(&lock)
            .with_context(|| format!("failed to lock `{}`", path.display()))?;
        let lock = Some(lock);
        Ok(Self { dir, lock })
    }

    /// Once no action of this build runs: removes every value, unless another
    /// build still holds them, which then does.
    pub(super) fn clear(mut self) -> CargoResult<()> {
        self.release()
    }

    fn release(&mut self) -> CargoResult<()> {
        let Some(lock) = self.lock.take() else {
            return Ok(());
        };
        // Not upgraded in place: two builds ending together would each wait
        // for the other, or neither remove anything.
        flock::unlock(&lock).context("failed to unlock the sealed values")?;
        remove_unused(&self.dir, &lock)
    }
}

/// For a build that failed.
impl Drop for Values {
    fn drop(&mut self) {
        if let Err(e) = self.release() {
            // Its failure is the one to report; the next build tries again.
            tracing::error!("sealed values are left behind: {e:#}");
        }
    }
}

/// Removes `dir` if no build holds `lock`, which this process does not.
fn remove_unused(dir: &Path, lock: &File) -> CargoResult<()> {
    match flock::try_lock_exclusive(lock) {
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(e)) => {
            return Err(e).context("failed to lock the sealed values");
        }
        Ok(()) => {}
    }
    let removed = match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("failed to remove `{}`", dir.display()))
        }
        _ => Ok(()),
    };
    flock::unlock(lock).context("failed to unlock the sealed values")?;
    removed
}

/// 32 random bytes as hex, made once at `path`, readable by its owner alone
/// (on Unix). Written whole beside it and linked into place, so a bargo
/// racing this one reads the key it made, never a file half written.
pub(super) fn secret_at(path: &Path) -> CargoResult<String> {
    let seed = match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => make_secret(path)?,
        seed => seed.with_context(|| format!("failed to read `{}`", path.display()))?,
    };
    let seed = seed.trim().to_owned();
    if !is_hex32(&seed) {
        anyhow::bail!(
            "`{}` is not a seed: expected 64 hex digits, as bargo writes\n\
             help: remove it, and bargo will make a new one",
            path.display()
        );
    }
    Ok(seed)
}

/// A new secret at `path`, or the one a racer put there first.
fn make_secret(path: &Path) -> CargoResult<String> {
    let dir = path.parent().context("a secret's path has a directory")?;
    let fresh = hex::encode(rand::random::<[u8; 32]>());
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("failed to make a file in `{}`", dir.display()))?;
    std::io::Write::write_all(&mut tmp, fresh.as_bytes())
        .and_then(|()| tmp.as_file().sync_all())
        .with_context(|| format!("failed to write `{}`", tmp.path().display()))?;
    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(fresh),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => paths::read(path),
        Err(e) => Err(e.error).with_context(|| format!("failed to make `{}`", path.display())),
    }
}

/// 32 bytes as bargo writes them: 64 hex digits.
fn is_hex32(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// HMAC-SHA256 (RFC 2104) of `parts`, one after another, under `key`.
fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::new().update(key).finish());
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|b| b ^ byte);
    let mut inner = Sha256::new();
    inner.update(&pad(0x36));
    for part in parts {
        inner.update(part);
    }
    let inner = inner.finish();
    Sha256::new().update(&pad(0x5c)).update(&inner).finish()
}

/// The value sealed as `sealed`, read by the action from bargo's `project`.
pub(super) fn unseal(project: &Path, name: &str, sealed: &str) -> CargoResult<String> {
    anyhow::ensure!(
        is_hex32(sealed),
        "`{sealed}` is not a sealed value of `{name}`"
    );
    let path = project.join(DIR).join(sealed);
    match std::fs::read_to_string(&path) {
        Ok(value) => Ok(value),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
            "the value of `{name}` this build script was keyed with is gone\n\
             help: build again, and bargo writes it again to `{}`",
            path.display()
        ),
        Err(e) => Err(e).with_context(|| {
            format!(
                "failed to read the value of `{name}` from `{}`",
                path.display()
            )
        }),
    }
}

fn make_private_dir(dir: &Path) -> CargoResult<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .with_context(|| format!("failed to make `{}`", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `DIR` and `LOCK` must use a leading `.` so they can never equal a cargo
    /// profile name. Cargo profile names accept only letters, digits, `-`, `_`;
    /// a leading `.` is impossible, so `projects/<profile>` and
    /// `projects/<profile>.lock` can never equal `projects/.sealed-env` or
    /// `projects/.sealed-env.lock`, preventing a name-clash deadlock.
    ///
    /// Red until `DIR` and `LOCK` are renamed with a leading `.`.
    #[test]
    fn sealed_env_names_cannot_be_profile_names() {
        assert!(
            DIR.starts_with('.'),
            "DIR must start with `.` to avoid profile-name collisions; found {DIR:?}"
        );
        assert!(
            LOCK.starts_with('.'),
            "LOCK must start with `.` to avoid profile-name collisions; found {LOCK:?}"
        );
    }

    /// RFC 4231, test case 2.
    #[test]
    fn hmac_is_hmac_sha256() {
        let mac = hmac(b"Jefe", &[b"what do ya want ", b"for nothing?"]);
        assert_eq!(
            hex::encode(mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn build_configuration_is_public_and_anything_else_is_not() {
        let public = [
            "CC",
            "CFLAGS_aarch64-unknown-linux-gnu",
            "CC_x86_64_pc_windows_msvc",
            "HOST_CC",
            "TARGET_CFLAGS",
            "AARCH64_UNKNOWN_LINUX_GNU_OPENSSL_NO_VENDOR",
            "OPENSSL_DIR",
            "ROCKSDB_LIB_DIR",
            "ZSTD_SYS_STATIC",
            "WASM_BUILD_RUSTFLAGS",
            "SKIP_WASM_BUILD",
            "OPENSSL_NO_VENDOR",
            "X86_64_UNKNOWN_LINUX_GNU_OPENSSL_DIR",
            "OPENSSL_LIBS",
            "RUSTC_LINKER",
            "LIBSQLITE3_SYS_STATIC",
            "RUSTC_BOOTSTRAP",
            "VERGEN_IDEMPOTENT",
            "SYSTEM_DEPS_GLIB_NO_PKG_CONFIG",
            "SYSTEM_DEPS_BUILD_INTERNAL",
            "WASM_BUILD_TYPE",
            "CC_armv7-unknown-linux-gnueabihf",
            "CC_mipsel_unknown_linux_gnu",
            "CC_s390x-unknown-linux-gnu",
            "CC_avr-none",
            "CC_xtensa-esp32-espidf",
            "CC_powerpc-unknown-linux-gnu",
            "CC_mips_unknown_linux_gnu",
            "CC_sparc-unknown-linux-gnu",
            "CC_aarch64-linux-android",
        ];
        for name in public {
            assert!(is_public(name), "{name}");
        }
        let secret = [
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "NODE_GIT_TOKEN",
            "OPENSSL_KEY_DIR",
            "DATABASE_URL",
            "HOME",
            "CC_ME",
            "CCACHE_DIR",
            "MY_PASSWORD_STATIC",
            "API_PASS_STATIC",
            "my_token_STATIC",
            "Api_Key_LIB_DIR",
            "DATABASE_URL_STATIC",
            "SENTRY_DSN_STATIC",
            "CFLAGS_my_db_pass",
            "CC_foo_bar_baz",
            "MYAPP_STATIC",
            "BARGO_TEST_NO_VENDOR",
            "BUILD_LIB_DIR",
            "MY_OPENSSL_DIR",
            "CC_army_of_me",
            "ARMY_OF_ME_OPENSSL_DIR",
            "CC_avrage_joe_here",
            "SYSTEM_DEPS_API_TOKEN",
            "SYSTEM_DEPS_DEPLOY_BEARER",
            "WASM_BUILD_DEPLOY_BEARER",
            "WASM_BUILD_UPLOAD_TO",
            "CC_wasm_app_server",
            "CC_riscv_db_host",
            "CC_x86_ci_worker",
            "SYSTEM_DEPS_API_CRED_LIB",
            "CC_army7-unknown-linux",
            "CC_mipssecret1-unknown-linux",
            "CC_aarch64_linux_prod",
            "CC_arm_none_secret",
            "X86ISH_TOOL_BOX_OPENSSL_DIR",
        ];
        for name in secret {
            assert!(!is_public(name), "{name}");
        }
    }

    #[test]
    fn a_per_commit_variable_is_public_but_given_only_when_named() {
        assert!(is_public("SOURCE_DATE_EPOCH"));
        assert!(!given_unnamed("SOURCE_DATE_EPOCH"));
        assert!(given_unnamed("CC"));
    }

    fn sealer(dir: &Path) -> Sealer {
        Sealer {
            key: vec![7; 32],
            dir: dir.join(DIR),
            sealed: BTreeSet::new(),
        }
    }

    /// Several bargo processes may start on a fresh cargo home at once:
    /// each gets the one key, none a file another has not finished.
    #[test]
    fn every_racer_for_a_new_secret_gets_the_same_one() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("bargo-env-key");
        let keys: Vec<String> = std::thread::scope(|scope| {
            let racers: Vec<_> = (0..16)
                .map(|_| scope.spawn(|| secret_at(&path).unwrap()))
                .collect();
            racers.into_iter().map(|r| r.join().unwrap()).collect()
        });
        assert!(keys.iter().all(|k| *k == keys[0]), "{keys:?}");
        assert_eq!(keys[0].len(), 64);
    }

    #[test]
    fn a_sealed_value_comes_back_whatever_it_holds() {
        let project = tempfile::tempdir().unwrap();
        let mut sealed = sealer(project.path());
        for value in ["", "a\nb", "k=v", "sentinel"] {
            let hex = sealed.seal("X", value).unwrap();
            assert_eq!(sealed.seal("X", value).unwrap(), hex, "the same each time");
            assert_eq!(unseal(project.path(), "X", &hex).unwrap(), value);
        }
        let x = sealed.seal("X", "same").unwrap();
        assert_ne!(
            sealed.seal("Y", "same").unwrap(),
            x,
            "the name is in the key"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&project.path().join(DIR)), 0o700);
            assert_eq!(mode(&project.path().join(DIR).join(&x)), 0o600);
        }
    }

    #[test]
    fn every_target_rustc_knows_is_one() {
        // A secret word wins even here: `pauthtest` holds `AUTH`.
        let worded = |t: &str| {
            SECRET_WORDS
                .iter()
                .any(|w| t.to_ascii_uppercase().contains(w))
        };
        for target in include_str!("targets.txt").lines().filter(|t| !worded(t)) {
            assert!(is_public(&format!("CC_{target}")), "{target}");
            assert!(
                is_public(&format!("CC_{}", target.replace('-', "_"))),
                "{target}"
            );
        }
    }

    #[test]
    fn a_secret_that_exists_is_only_read() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("seed");
        let first = secret_at(&path).unwrap();
        let before = std::fs::metadata(home.path()).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(secret_at(&path).unwrap(), first);
        let after = std::fs::metadata(home.path()).unwrap().modified().unwrap();
        assert_eq!(before, after, "a file was made and removed beside it");
    }

    #[test]
    fn only_a_sealed_value_s_own_name_is_read() {
        let project = tempfile::tempdir().unwrap();
        for bad in ["../../etc/passwd", &"a".repeat(63), &"g".repeat(64)] {
            assert!(unseal(project.path(), "X", bad).is_err(), "{bad}");
        }
        let gone = unseal(project.path(), "X", &"a".repeat(64)).unwrap_err();
        let gone = format!("{gone:#}");
        assert!(
            gone.contains("`X`") && gone.contains("help: build again"),
            "{gone}"
        );
    }

    /// Building again writes a missing value back, but not one it cannot
    /// read: that is said as it is.
    #[cfg(unix)]
    #[test]
    fn a_value_that_cannot_be_read_is_not_called_gone() {
        use std::os::unix::fs::PermissionsExt as _;
        let project = tempfile::tempdir().unwrap();
        let mut sealed = sealer(project.path());
        let hex = sealed.seal("X", "v").unwrap();
        let path = project.path().join(DIR).join(&hex);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            return; // root reads it anyway
        }
        let err = format!("{:#}", unseal(project.path(), "X", &hex).unwrap_err());
        assert!(
            !err.contains("gone") && err.contains("failed to read"),
            "{err}"
        );
    }

    /// Windows refuses to replace a file another build has open.
    #[test]
    fn a_value_another_build_wrote_is_not_written_again() {
        let project = tempfile::tempdir().unwrap();
        let hex = sealer(project.path()).seal("X", "v").unwrap();
        let path = project.path().join(DIR).join(&hex);
        let then = filetime::FileTime::from_unix_time(1_000_000_000, 0);
        filetime::set_file_mtime(&path, then).unwrap();
        assert_eq!(sealer(project.path()).seal("X", "v").unwrap(), hex);
        let now = filetime::FileTime::from_last_modification_time(&path.metadata().unwrap());
        assert_eq!(now, then);
        let held = std::fs::read_dir(project.path().join(DIR)).unwrap();
        assert_eq!(held.count(), 1, "nothing else is left there");
    }

    #[test]
    fn the_last_build_to_end_removes_the_values() {
        let project = tempfile::tempdir().unwrap();
        let project = project.path();
        let ours = Values::hold(project).unwrap();
        let theirs = Values::hold(project).unwrap();
        let hex = sealer(project).seal("X", "v").unwrap();
        ours.clear().unwrap();
        assert_eq!(unseal(project, "X", &hex).unwrap(), "v", "still in use");
        theirs.clear().unwrap();
        assert!(!project.join(DIR).exists());
    }

    /// Truncating is a write, which another build's lock denies on Windows.
    #[test]
    fn a_build_that_starts_does_not_write_to_the_lock() {
        let project = tempfile::tempdir().unwrap();
        let lock = project.path().join(LOCK);
        std::fs::write(&lock, "kept").unwrap();
        Values::hold(project.path()).unwrap().clear().unwrap();
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "kept");
    }

    #[test]
    fn a_build_that_starts_removes_only_what_none_holds() {
        let project = tempfile::tempdir().unwrap();
        let project = project.path();
        // Left by a build that was killed.
        let left = sealer(project).seal("X", "left").unwrap();
        let first = Values::hold(project).unwrap();
        assert!(unseal(project, "X", &left).is_err());
        let hex = sealer(project).seal("X", "v").unwrap();
        let second = Values::hold(project).unwrap();
        assert_eq!(unseal(project, "X", &hex).unwrap(), "v", "in use");
        drop((first, second));
        assert!(
            !project.join(DIR).exists(),
            "a failed build removes them too"
        );
    }

    /// Whatever other builds start and end alongside, a value is there from
    /// when it is sealed until its own build lets go; after the last, none is.
    #[test]
    fn builds_alongside_never_lose_a_value_nor_leave_one() {
        let project = tempfile::tempdir().unwrap();
        let project = project.path();
        std::thread::scope(|scope| {
            for build in 0..8 {
                scope.spawn(move || {
                    for round in 0..50 {
                        let values = Values::hold(project).unwrap();
                        // Some share a value, some have their own.
                        let value = format!("{}", (build * round) % 5);
                        let hex = sealer(project).seal("X", &value).unwrap();
                        std::thread::yield_now();
                        assert_eq!(unseal(project, "X", &hex).unwrap(), value);
                        values.clear().unwrap();
                    }
                });
            }
        });
        assert!(!project.join(DIR).exists());
    }
}
