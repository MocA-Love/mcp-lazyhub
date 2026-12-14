//! The command line itself.

mod support;

use std::process::{Command, Stdio};

fn run(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(support::hub_bin()).args(args).stdin(Stdio::null()).output().unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
}

#[test]
fn shows_the_help_without_a_command() {
    for args in [&[][..], &["--help"], &["-h"], &["help"]] {
        let (code, stdout, _) = run(args);
        assert_eq!(code, 0, "{args:?}");
        assert!(stdout.contains("lazyhub init"), "{args:?}: {stdout}");
    }
}

#[test]
fn rejects_an_unknown_command() {
    let (code, stdout, stderr) = run(&["no-such-command"]);
    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    assert!(stderr.contains("lazyhub init"), "{stderr}");
}

#[test]
fn prints_the_version() {
    let (code, stdout, _) = run(&["--version"]);
    assert_eq!(code, 0);
    assert_eq!(stdout.trim(), format!("lazyhub {}", env!("CARGO_PKG_VERSION")));
}
