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
    DEVICES, Jobs, PROBE, grant, grant_device, label_low, output, probe, probe_report, restriction,
    rustc_errors, temp_dir,
};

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
