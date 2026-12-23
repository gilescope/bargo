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

/// Debug information names where a program was linked, not where it looks.
const DEBUG_INFO: &[&str] = &["pdb", "dwp"];

/// How much of an output is read at a time.
const CHUNK: usize = 1 << 20;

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

/// Whether the crate rustc wrote to `out` names the checkout, by a variable
/// `env!` read or, if `own`, for a crate of the workspace, by what is in it:
/// rustc does not say what a proc macro read.
pub(super) fn named_by(out: &Path, roots: &Roots, own: bool) -> CargoResult<bool> {
    let paths = Paths::new(roots);
    let mut outputs = Vec::new();
    for entry in
        std::fs::read_dir(out).with_context(|| format!("failed to read `{}`", out.display()))?
    {
        let path = entry?.path();
        let extension = path.extension().and_then(|x| x.to_str());
        if extension == Some("d") {
            if in_env(&paths::read(&path)?, &paths) {
                return Ok(true);
            }
        } else if path.is_file() && !extension.is_some_and(|x| DEBUG_INFO.contains(&x)) {
            outputs.push(path);
        }
    }
    for path in outputs.iter().filter(|_| own) {
        let file = paths::open(path)?;
        if paths
            .in_stream(file, CHUNK)
            .with_context(|| format!("failed to read `{}`", path.display()))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a variable dep-info says `env!` read names the checkout.
fn in_env(dep_info: &str, paths: &Paths) -> bool {
    let read = dep_info
        .lines()
        .filter_map(|l| l.strip_prefix("# env-dep:"));
    read.filter_map(|var| var.split_once('='))
        .any(|(_, value)| paths.in_bytes(value.as_bytes()))
}

/// The checkout's path, and bargo's project's, in each way they are spelled.
struct Paths(Vec<(String, String)>);

impl Paths {
    fn new(roots: &Roots) -> Paths {
        let plain = (roots.workspace.clone(), roots.project.clone());
        let spelled = escaped(&roots.workspace).zip(escaped(&roots.project));
        Paths(std::iter::once(plain).chain(spelled).collect())
    }

    /// Whether `text` names the checkout anywhere but in bargo's project.
    fn in_bytes(&self, text: &[u8]) -> bool {
        self.0.iter().any(|(checkout, project)| {
            memmem::find_iter(text, checkout.as_bytes())
                .any(|at| !text[at..].starts_with(project.as_bytes()))
        })
    }

    /// As [`Paths::in_bytes`], reading `chunk` bytes at a time.
    fn in_stream(&self, mut file: impl Read, chunk: usize) -> std::io::Result<bool> {
        // A path cut short by the end of what was read is looked for again
        // with the next: too short, a project's looks like the checkout's.
        let longest = self.0.iter().map(|(c, p)| c.len().max(p.len())).max();
        let longest = longest.unwrap_or(0);
        let mut text = Vec::new();
        loop {
            let read = (&mut file).take(chunk as u64).read_to_end(&mut text)?;
            if read == 0 {
                return Ok(self.in_bytes(&text));
            }
            let whole = text.len().saturating_sub(longest);
            let found = self.0.iter().any(|(checkout, project)| {
                memmem::find_iter(&text, checkout.as_bytes())
                    .take_while(|at| *at < whole)
                    .any(|at| !text[at..].starts_with(project.as_bytes()))
            });
            if found {
                return Ok(true);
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
            in_env(&text, &paths())
        };
        assert!(named("CARGO_MANIFEST_DIR=/home/me/a/member"));
        assert!(named("DATA=x=/home/me/a"));
        assert!(!named("CARGO_PKG_NAME=a"));
        assert!(!named("OUT_DIR=/home/me/a/target/bargo/buck-out/v2/x"));
        // Not set when `env!`'s sister `option_env!` looked.
        assert!(!named("UNSET"));
        // A source's path is not in the crate.
        assert!(!in_env("out/x.d: /home/me/a/src/lib.rs\n", &paths()));
    }

    #[test]
    fn a_path_across_two_reads_of_an_output_is_found() {
        let found = |text: &str| {
            let all: Vec<bool> = (1..=text.len() + 1)
                .map(|chunk| paths().in_stream(text.as_bytes(), chunk).unwrap())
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
    fn a_checkout_near_the_root_is_too_short_to_look_for() {
        for root in ["/", "/src"] {
            assert!(too_short(Path::new(root)), "{root}");
        }
        assert!(!too_short(Path::new("/work/a")));
    }
}
