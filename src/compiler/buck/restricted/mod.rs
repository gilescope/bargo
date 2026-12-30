//! Confines actions on Windows, writes only: each runs with the user's
//! token at Low integrity and write-restricted to bargo's SID, so it may
//! write only where [`grant`] and [`label_low`] let it, `buck-out` and its
//! own temporary directory, as on macOS and Linux, and cannot reach into
//! the user's other processes. Unlike there it reads as the user does and
//! reaches the network. An AppContainer would confine both, but no program
//! that calls `fs::canonicalize` runs in one on any Windows yet: a
//! container may not look a drive's letter up.
//!
//! The grants and labels stay on the directories after the build, so they
//! are made once.
//!
//! `std::process::Command` cannot start a process with another token, so
//! [`output`] starts it as `Command` would, from the command's own program,
//! arguments, directory and environment.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::{
    DEVICES, Jobs, grant, grant_device, label_low, output, restriction, rustc_errors, temp_dir,
};

/// `ERROR_INSUFFICIENT_BUFFER`.
const INSUFFICIENT_BUFFER: i32 = 122;

/// How often [`until_unraced`] tries. A try is lost only to another action
/// that changed the object in the same instant.
const GRANT_TRIES: usize = 32;

/// Does `grant`, again if another action's came between its steps. Windows
/// reads an object's access list in two calls, its size and then the list,
/// and fails if the list has grown since the first.
fn until_unraced(mut grant: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    for _ in 1..GRANT_TRIES {
        match grant() {
            Err(err) if err.raw_os_error() == Some(INSUFFICIENT_BUFFER) => {}
            done => return done,
        }
    }
    grant()
}

/// The command line Windows programs split back into `program` and `args`,
/// quoted as `std::process::Command` quotes it: the program always, an
/// argument only when it is empty or holds a space, tab or quote. Inside
/// quotes, backslashes before a quote, and at the end, are doubled.
fn command_line(program: &str, args: &[&str]) -> String {
    let mut line = String::new();
    quote(&mut line, program, true);
    for arg in args {
        line.push(' ');
        quote(&mut line, arg, false);
    }
    line
}

fn quote(line: &mut String, arg: &str, always: bool) {
    if !always && !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                line.extend(std::iter::repeat_n('\\', backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        if c != '\\' {
            line.push(c);
        } else {
            line.push('\\');
        }
    }
    line.extend(std::iter::repeat_n('\\', backslashes));
    line.push('"');
}

/// `env` as `CreateProcessW` takes it: `KEY=VALUE` strings, each ended by
/// NUL, sorted by key case-insensitively as Windows expects, then a NUL.
fn env_block(env: &[(String, String)]) -> Vec<u16> {
    let mut sorted: Vec<_> = env.iter().collect();
    sorted.sort_by_key(|(key, _)| key.to_uppercase());
    let mut block: Vec<u16> = sorted
        .iter()
        .flat_map(|(key, value)| {
            format!("{key}={value}\0")
                .encode_utf16()
                .collect::<Vec<_>>()
        })
        .collect();
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Error;

    /// Fails with each of `errors` in turn, then works; counts the calls.
    fn after(errors: &[i32]) -> (std::io::Result<()>, usize) {
        let mut calls = 0;
        let done = until_unraced(|| {
            calls += 1;
            errors
                .get(calls - 1)
                .map_or(Ok(()), |code| Err(Error::from_raw_os_error(*code)))
        });
        (done, calls)
    }

    #[test]
    fn a_grant_another_action_s_raced_is_made_again() {
        let (done, calls) = after(&[INSUFFICIENT_BUFFER; 3]);
        done.unwrap();
        assert_eq!(calls, 4);
    }

    #[test]
    fn a_grant_that_fails_otherwise_is_not_made_again() {
        const ACCESS_DENIED: i32 = 5;
        let (done, calls) = after(&[ACCESS_DENIED]);
        assert_eq!(done.unwrap_err().raw_os_error(), Some(ACCESS_DENIED));
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_grant_always_raced_fails_in_the_end() {
        let (done, calls) = after(&[INSUFFICIENT_BUFFER; 2 * GRANT_TRIES]);
        assert_eq!(done.unwrap_err().raw_os_error(), Some(INSUFFICIENT_BUFFER));
        assert_eq!(calls, GRANT_TRIES);
    }

    #[test]
    fn a_command_line_splits_back_into_its_arguments() {
        let line = command_line(
            r"C:\Program Files\rust\rustc.exe",
            &[
                "--crate-name",
                "",
                "a b",
                r#"say "hi""#,
                r"C:\dir\",
                r#"a\"b"#,
            ],
        );
        assert_eq!(
            line,
            r#""C:\Program Files\rust\rustc.exe" --crate-name "" "a b" "say \"hi\"" C:\dir\ "a\\\"b""#
        );
    }

    #[test]
    fn a_quoted_argument_keeps_its_trailing_backslashes() {
        assert_eq!(command_line("p", &[r"a dir\"]), r#""p" "a dir\\""#);
    }

    #[test]
    fn an_environment_is_sorted_and_ended_twice() {
        let env = [
            ("b".to_owned(), "2".to_owned()),
            ("A".to_owned(), "1".to_owned()),
        ];
        let block = String::from_utf16(&env_block(&env)).unwrap();
        assert_eq!(block, "A=1\0b=2\0\0");
        assert_eq!(env_block(&[]), [0, 0]);
    }
}
