//! The values of variables build scripts were learned to read.
//!
//! A script's result depends on every variable it says it reads
//! (`cargo::rerun-if-env-changed`), so each value has to be in its cache key.
//! But a script names whatever it likes, `AWS_SECRET_ACCESS_KEY` as well as
//! `CC`, and a key is written into the action's command: into `buck-out`, and
//! into every cache the action is shared through. Under cargo a value never
//! leaves the process it is given to.
//!
//! So only a variable that configures how native code is built, and is no
//! secret, is keyed by its value ([`is_public`]): a script's result is then
//! shared with every machine that sets it alike. Any other is keyed by an
//! HMAC of its value under a key only this machine holds, and given to the
//! script from a file only its owner can read ([`Sealed`]). Its action runs
//! here and is not uploaded: no executor or cache elsewhere sees its value.
//! Getting [`is_public`] wrong costs speed, never a secret.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use cargo_util::Sha256;
use cargo_util::paths;

use crate::context::GlobalContext;
use crate::util::errors::CargoResult;

/// Where a sealed value is kept, under bargo's project: read by the action
/// that runs the script, never part of its command.
pub(super) const DIR: &str = ".bargo/env";

/// What a name holding any of these is never taken to be public, whatever
/// else it matches: `OPENSSL_KEY_DIR` is still somebody's key.
const SECRET_WORDS: &[&str] = &[
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "AUTH",
    "COOKIE",
    "SESSION",
    "PRIVATE",
];

/// Variables cc, cmake, pkg-config, bindgen, openssl-sys and Substrate's wasm
/// builder read to decide how native code is built.
const PUBLIC: &[&str] = &[
    "AR",
    "ARFLAGS",
    "CC",
    "CFLAGS",
    "CPPFLAGS",
    "CXX",
    "CXXFLAGS",
    "CXXSTDLIB",
    "LD",
    "LDFLAGS",
    "RANLIB",
    "RANLIBFLAGS",
    "CC_ENABLE_DEBUG_OUTPUT",
    "CC_FORCE_DISABLE",
    "CC_SHELL_ESCAPED_FLAGS",
    "CRATE_CC_NO_DEFAULTS",
    "CROSS_COMPILE",
    "NVCC",
    "CMAKE",
    "CMAKE_GENERATOR",
    "CMAKE_TOOLCHAIN_FILE",
    "PKG_CONFIG",
    "PKG_CONFIG_PATH",
    "PKG_CONFIG_LIBDIR",
    "PKG_CONFIG_SYSROOT_DIR",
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
    "SOURCE_DATE_EPOCH",
    "DOCS_RS",
    "SKIP_WASM_BUILD",
    "FORCE_WASM_BUILD",
    "WASM_TARGET_DIRECTORY",
    "SUBSTRATE_RUNTIME_TARGET",
];

/// Of [`PUBLIC`] tools and flags, also with a target after them, as cc reads
/// `CC_aarch64-unknown-linux-gnu`; or a `HOST_` or `TARGET_` before them.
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
    if SECRET_WORDS.iter().any(|word| name.contains(word)) {
        return false;
    }
    let bare = name
        .strip_prefix("HOST_")
        .or_else(|| name.strip_prefix("TARGET_"))
        .unwrap_or(name);
    PUBLIC.contains(&name)
        || name.starts_with("WASM_BUILD_")
        || PER_TARGET.iter().any(|tool| {
            bare == *tool
                || name
                    .strip_prefix(tool)
                    .and_then(|rest| rest.strip_prefix('_'))
                    .is_some_and(is_target)
        })
        || SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

/// Whether `text` reads as a target triple, with `-` or `_`:
/// `aarch64-unknown-linux-gnu`, `x86_64_pc_windows_msvc`.
fn is_target(text: &str) -> bool {
    let parts = text.split(['-', '_']).filter(|p| !p.is_empty()).count();
    parts >= 3
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Seals values with this machine's key, into bargo's project.
pub(super) struct Sealed {
    key: Vec<u8>,
    dir: PathBuf,
}

impl Sealed {
    /// With the key in the cargo home, made on first use, and values kept
    /// in `project`.
    pub(super) fn new(gctx: &GlobalContext, project: &Path) -> CargoResult<Self> {
        let key = super::machine_secret(gctx, "bargo-env-key")?;
        let key = hex::decode(key).context("bargo's env key is not hex")?;
        Ok(Self {
            key,
            dir: project.join(DIR),
        })
    }

    /// What keys `value` of `name`, and the name of the file the action reads
    /// it from: an HMAC, so nothing of the value can be read from it. The file
    /// is written if it is not there yet, readable by its owner alone.
    pub(super) fn seal(&self, name: &str, value: &str) -> CargoResult<String> {
        let sealed = hex::encode(hmac(&self.key, &[name.as_bytes(), b"\0", value.as_bytes()]));
        let path = self.dir.join(&sealed);
        if !path.exists() {
            make_private_dir(&self.dir)?;
            let tmp = self.dir.join(format!(".{sealed}.{}", std::process::id()));
            write_private(&tmp, value.as_bytes())?;
            std::fs::rename(&tmp, &path)
                .with_context(|| format!("failed to write `{}`", path.display()))?;
        }
        Ok(sealed)
    }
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
    let valid = sealed.len() == 64 && sealed.bytes().all(|b| b.is_ascii_hexdigit());
    anyhow::ensure!(valid, "`{sealed}` is not a sealed value of `{name}`");
    let path = project.join(DIR).join(sealed);
    paths::read(&path).with_context(|| {
        format!(
            "the value of `{name}` this build script was keyed with is gone\n\
             help: build again, and bargo writes it again to `{}`",
            path.display()
        )
    })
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

fn write_private(path: &Path, bytes: &[u8]) -> CargoResult<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(path)
        .with_context(|| format!("failed to make `{}`", path.display()))?;
    std::io::Write::write_all(&mut file, bytes)
        .with_context(|| format!("failed to write `{}`", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "OPENSSL_NO_VENDOR",
            "AARCH64_UNKNOWN_LINUX_GNU_OPENSSL_NO_VENDOR",
            "OPENSSL_DIR",
            "ROCKSDB_LIB_DIR",
            "ZSTD_SYS_STATIC",
            "WASM_BUILD_RUSTFLAGS",
            "SKIP_WASM_BUILD",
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
        ];
        for name in secret {
            assert!(!is_public(name), "{name}");
        }
    }
}
