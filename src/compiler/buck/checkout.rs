//! Whether a crate has its checkout's path built in, and so is that
//! checkout's alone.
//!
//! Every action's command is the same in each checkout, a placeholder where
//! the checkout's path goes, so what one builds the others take from the
//! cache. A crate that keeps the path (`env!("CARGO_MANIFEST_DIR")`) would
//! then read, and write, the files of the checkout that built it. Only the
//! compiled crate tells: it is learned, and the path put in that crate's key.
//!
//! A path in bargo's own project does not count. It is `OUT_DIR`, mostly for
//! an `include!`, and what is there is the same in every checkout: counted,
//! no crate with generated code would be shared.

use std::io::Read;
use std::path::Path;

use anyhow::Context as _;
use cargo_util::Sha256;
use cargo_util::paths;
use memchr::memmem;

use super::action::Roots;
use super::action::escaped;
use crate::util::errors::CargoResult;

/// Stands for the checkout in a unit's `--read`s, and in the record of what
/// was learned: `@CHECKOUT@=<digest of its path>`.
pub(super) const CHECKOUT: &str = "@CHECKOUT@";

/// Written beside a program, and never read by it: debug information, and
/// the exports file MSVC's linker makes with a DLL. They name where it was
/// linked, not where it looks.
const BESIDE: &[&str] = &["pdb", "dwp", "exp"];

/// How much of an output is read at a time.
const CHUNK: usize = 1 << 20;
/// How much of what is around a path is shown, before it and from it.
const BEFORE: usize = 40;
const AFTER: usize = 160;

/// `CHECKOUT`'s read for the workspace at `root`.
pub(super) fn read(root: &Path) -> String {
    let path = root.as_os_str().as_encoded_bytes();
    let digest = Sha256::new().update(path).finish_hex();
    format!("{CHECKOUT}={digest}")
}

/// Whether `root` is so short (`/src`, in a container) that crates name it
/// by chance, as the standard library's `/rustc/.../src/` does: its crates
/// are taken to, unasked.
pub(super) fn too_short(root: &Path) -> bool {
    let named = |c: &std::path::Component<'_>| matches!(c, std::path::Component::Normal(_));
    root.components().filter(named).count() < 2
}

/// Stands for HOME in a unit's `--read`s and in the record of what was
/// learned: `@HOME@=<digest of HOME>` or `@HOME@=unset`.
pub(super) const HOME: &str = "@HOME@";

/// Whether HOME is so short (`/`, `/root`) that crates might embed it by chance.
pub(super) fn home_too_short(home: &str) -> bool {
    too_short(Path::new(home))
}

/// The key contribution for HOME: `@HOME@=<sha256>` or `@HOME@=unset`.
pub(super) fn home_read(home: Option<&str>) -> String {
    match home.filter(|h| !h.is_empty()) {
        None => format!("{HOME}=unset"),
        Some(h) => format!("{HOME}={}", Sha256::new().update(h.as_bytes()).finish_hex()),
    }
}

/// Whether any output in `out` embeds `home_path`: dep-info for all crates
/// (catches `env!`/`option_env!`); binary scan for workspace crates (`own`).
pub(super) fn home_named_by_compile(
    out: &Path,
    home_path: &str,
    roots: &Roots,
    own: bool,
) -> CargoResult<Option<String>> {
    let project_b = roots.project.as_bytes();
    let mut outputs = Vec::new();
    for entry in
        std::fs::read_dir(out).with_context(|| format!("failed to read `{}`", out.display()))?
    {
        let path = entry?.path();
        let ext = path.extension().and_then(|x| x.to_str());
        if ext == Some("d") {
            let text = paths::read(&path)?;
            if let Some(var) = home_in_dep_info(&text, home_path, &roots.project) {
                return Ok(Some(format!("`env!` reads `{var}`")));
            }
        } else if path.is_file() && !ext.is_some_and(|x| BESIDE.contains(&x)) {
            outputs.push(path);
        }
    }
    for path in outputs.iter().filter(|_| own) {
        let file = paths::open(path)?;
        if let Some(text) = home_in_stream(file, home_path, project_b)
            .with_context(|| format!("failed to read `{}`", path.display()))?
        {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            return Ok(Some(format!("`{name}` holds `{text}`")));
        }
    }
    Ok(None)
}

/// Whether the script's raw stdout embeds `home_path` (not as CARGO_HOME,
/// RUSTUP_HOME, or the checkout).
pub(super) fn home_in_script_output(stdout: &[u8], home_path: &str, roots: &Roots) -> Option<String> {
    let at = home_in_bytes(stdout, home_path, roots.project.as_bytes())?;
    let text = String::from_utf8_lossy(&stdout[at.saturating_sub(BEFORE)..stdout.len().min(at + AFTER)]);
    let shown: String = text
        .chars()
        .map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { '.' })
        .collect();
    Some(format!("script output `{shown}`"))
}

/// Whether any file in `out_dir` embeds `home_path` (not as CARGO_HOME,
/// RUSTUP_HOME, or the checkout).
pub(super) fn home_in_out_dir(
    out_dir: &Path,
    home_path: &str,
    roots: &Roots,
) -> CargoResult<Option<String>> {
    let project_b = roots.project.as_bytes();
    for entry in std::fs::read_dir(out_dir)
        .with_context(|| format!("failed to read `{}`", out_dir.display()))?
    {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }
        let bytes = paths::read_bytes(&path)?;
        if let Some(at) = home_in_bytes(&bytes, home_path, project_b) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let text = String::from_utf8_lossy(
                &bytes[at.saturating_sub(BEFORE)..bytes.len().min(at + AFTER)],
            );
            let shown: String = text
                .chars()
                .map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { '.' })
                .collect();
            return Ok(Some(format!("`{name}` in OUT_DIR holds `{shown}`")));
        }
    }
    Ok(None)
}

fn home_in_stream(mut file: impl Read, home: &str, project: &[u8]) -> std::io::Result<Option<String>> {
    let longest = home.len().max(project.len());
    let mut text = Vec::new();
    loop {
        let read = (&mut file).take(CHUNK as u64).read_to_end(&mut text)?;
        if read == 0 {
            return Ok(home_in_bytes_up_to(&text, home, project, text.len())
                .map(|at| around(&text, at)));
        }
        let whole = text.len().saturating_sub(longest);
        if let Some(at) = home_in_bytes_up_to(&text, home, project, whole) {
            return Ok(Some(around(&text, at)));
        }
        text.drain(..whole);
    }
}

fn home_in_bytes_up_to(bytes: &[u8], home: &str, project: &[u8], end: usize) -> Option<usize> {
    let home_b = home.as_bytes();
    memmem::find_iter(bytes, home_b)
        .take_while(|at| *at < end)
        .find(|at| {
            let rest = &bytes[at + home_b.len()..];
            let sep = rest.first().copied();
            if sep.is_some_and(|b| {
                !matches!(b, b'/' | b'\0' | b'"' | b'\'' | b'\n' | b'\r' | b' ' | b'\t')
            }) {
                return false;
            }
            let at_start = &bytes[*at..];
            !at_start.starts_with(project)
                && !rest.starts_with(b"/.cargo")
                && !rest.starts_with(b"/.rustup")
        })
}

fn home_in_dep_info<'a>(dep_info: &'a str, home: &str, project: &str) -> Option<&'a str> {
    dep_info
        .lines()
        .filter_map(|l| l.strip_prefix("# env-dep:"))
        .filter_map(|var| var.split_once('='))
        .find(|(_, value)| home_value(value, home, project))
        .map(|(name, _)| name)
}

/// Whether `value` embeds `home` meaningfully: not CARGO_HOME, RUSTUP_HOME,
/// or the project directory.
fn home_value(value: &str, home: &str, project: &str) -> bool {
    if !value.starts_with(home) {
        return false;
    }
    let rest = &value[home.len()..];
    if !rest.is_empty() && !rest.starts_with('/') {
        return false;
    }
    !value.starts_with(project) && !rest.starts_with("/.cargo") && !rest.starts_with("/.rustup")
}

/// The first offset in `bytes` at which `home` appears not as CARGO_HOME,
/// RUSTUP_HOME, or a sub-path of `project`.
fn home_in_bytes(bytes: &[u8], home: &str, project: &[u8]) -> Option<usize> {
    home_in_bytes_up_to(bytes, home, project, bytes.len())
}

/// How the crate rustc wrote to `out` names the checkout, if it does: by a
/// variable `env!` read or, if `own`, for a crate of the workspace, by what
/// is in it, as rustc does not say what a proc macro read.
pub(super) fn named_by(out: &Path, roots: &Roots, own: bool) -> CargoResult<Option<String>> {
    let paths = Paths::new(roots);
    let mut outputs = Vec::new();
    for entry in
        std::fs::read_dir(out).with_context(|| format!("failed to read `{}`", out.display()))?
    {
        let path = entry?.path();
        let extension = path.extension().and_then(|x| x.to_str());
        if extension == Some("d") {
            if let Some(var) = in_env(&paths::read(&path)?, &paths) {
                return Ok(Some(format!("`env!` reads `{var}`")));
            }
        } else if path.is_file() && !extension.is_some_and(|x| BESIDE.contains(&x)) {
            outputs.push(path);
        }
    }
    for path in outputs.iter().filter(|_| own) {
        let file = paths::open(path)?;
        let found = paths
            .in_stream(file, CHUNK)
            .with_context(|| format!("failed to read `{}`", path.display()))?;
        if let Some(text) = found {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            return Ok(Some(format!("`{name}` holds `{text}`")));
        }
    }
    Ok(None)
}

/// The text around `at`, on one line: enough to tell what wrote it.
fn around(text: &[u8], at: usize) -> String {
    let text = &text[at.saturating_sub(BEFORE)..text.len().min(at + AFTER)];
    let shown = |b: &u8| match b {
        b'`' => '.',
        b if b.is_ascii_graphic() || *b == b' ' => char::from(*b),
        _ => '.',
    };
    text.iter().map(shown).collect()
}

/// The first variable dep-info says `env!` read that names the checkout.
fn in_env<'a>(dep_info: &'a str, paths: &Paths) -> Option<&'a str> {
    let read = dep_info
        .lines()
        .filter_map(|l| l.strip_prefix("# env-dep:"));
    read.filter_map(|var| var.split_once('='))
        .find(|(_, value)| paths.find(value.as_bytes(), value.len()).is_some())
        .map(|(name, _)| name)
}

/// The checkout's path, and bargo's project's, in each way they are spelled.
struct Paths(Vec<(String, String)>);

impl Paths {
    fn new(roots: &Roots) -> Paths {
        let plain = (roots.workspace.clone(), roots.project.clone());
        let spelled = escaped(&roots.workspace).zip(escaped(&roots.project));
        Paths(std::iter::once(plain).chain(spelled).collect())
    }

    /// Where in `text`, before `end`, the checkout is named, anywhere but in
    /// bargo's project.
    fn find(&self, text: &[u8], end: usize) -> Option<usize> {
        self.0.iter().find_map(|(checkout, project)| {
            memmem::find_iter(text, checkout.as_bytes())
                .take_while(|at| *at < end)
                .find(|at| !text[*at..].starts_with(project.as_bytes()))
        })
    }

    /// As [`Paths::find`], reading `chunk` bytes at a time: what is around it.
    fn in_stream(&self, mut file: impl Read, chunk: usize) -> std::io::Result<Option<String>> {
        // A path cut short by the end of what was read is looked for again
        // with the next: too short, a project's looks like the checkout's.
        let longest = self.0.iter().map(|(c, p)| c.len().max(p.len())).max();
        let longest = longest.unwrap_or(0);
        let mut text = Vec::new();
        loop {
            let read = (&mut file).take(chunk as u64).read_to_end(&mut text)?;
            if read == 0 {
                let found = self.find(&text, text.len());
                return Ok(found.map(|at| around(&text, at)));
            }
            let whole = text.len().saturating_sub(longest);
            if let Some(at) = self.find(&text, whole) {
                return Ok(Some(around(&text, at)));
            }
            text.drain(..whole);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> Paths {
        Paths::new(&Roots {
            project: "/home/me/a/target/bargo".to_owned(),
            workspace: "/home/me/a".to_owned(),
        })
    }

    #[test]
    fn a_variable_env_read_names_the_checkout() {
        let named = |value: &str| {
            let text = format!("out/x.d: src/lib.rs\n\nsrc/lib.rs:\n\n# env-dep:{value}\n");
            in_env(&text, &paths()).is_some()
        };
        assert!(named("CARGO_MANIFEST_DIR=/home/me/a/member"));
        assert!(named("DATA=x=/home/me/a"));
        assert!(!named("CARGO_PKG_NAME=a"));
        assert!(!named("OUT_DIR=/home/me/a/target/bargo/buck-out/v2/x"));
        // Not set when `env!`'s sister `option_env!` looked.
        assert!(!named("UNSET"));
        // A source's path is not in the crate.
        assert!(in_env("out/x.d: /home/me/a/src/lib.rs\n", &paths()).is_none());
    }

    #[test]
    fn a_path_across_two_reads_of_an_output_is_found() {
        let found = |text: &str| {
            let all: Vec<bool> = (1..=text.len() + 1)
                .map(|chunk| {
                    let found = paths().in_stream(text.as_bytes(), chunk);
                    found.unwrap().is_some()
                })
                .collect();
            assert!(all.iter().all(|f| *f == all[0]), "{text}: {all:?}");
            all[0]
        };
        assert!(found("..../home/me/a/data...."));
        assert!(found("/home/me/a"));
        assert!(found("/home/me/a/target/bargo/x /home/me/a/y"));
        assert!(!found("..../home/me/a/target/bargo/buck-out...."));
        assert!(!found("/home/me/a/target/bargo"));
        assert!(!found("/home/me/b"));
        assert!(!found(""));
    }

    #[test]
    fn a_side_file_of_the_linker_s_does_not_count() {
        let out = std::env::temp_dir().join(format!("bargo-checkout-{}", std::process::id()));
        std::fs::create_dir_all(&out).unwrap();
        let roots = Roots {
            project: "/home/me/a/target/bargo".to_owned(),
            workspace: "/home/me/a".to_owned(),
        };
        let mut found = Vec::new();
        for name in ["x.dll.exp", "x.pdb", "x.dll"] {
            let file = out.join(name);
            std::fs::write(&file, "cwd\0/home/me/a\0exe").unwrap();
            found.push(named_by(&out, &roots, true).unwrap());
            std::fs::remove_file(&file).unwrap();
        }
        std::fs::remove_dir(&out).unwrap();
        let dll = "`x.dll` holds `cwd./home/me/a.exe`".to_owned();
        assert_eq!(found, [None, None, Some(dll)]);
    }

    #[test]
    fn a_checkout_near_the_root_is_too_short_to_look_for() {
        for root in ["/", "/src"] {
            assert!(too_short(Path::new(root)), "{root}");
        }
        assert!(!too_short(Path::new("/work/a")));
    }
}
