//! The command line without a mount: license output and help text.

use std::process::{Command, Output};

fn dicomfs(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dicomfs"))
        .args(args)
        .output()
        .expect("dicomfs runs")
}

fn stdout(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).expect("UTF-8 output")
}

#[test]
fn license_prints_the_license_and_every_notice() {
    let text = stdout(dicomfs(&["--license"]));
    for part in [
        "BSD 3-Clause License",
        "- tokio ",
        "- aws-lc-sys ",
        "AWS-LC is a fork of BoringSSL",
        "Rust standard library",
        "Rich Felker",
    ] {
        assert!(text.contains(part), "{part} is missing");
    }
}

#[test]
fn help_names_the_license_in_one_line() {
    let text = stdout(dicomfs(&["--help"]));
    assert_eq!(
        text.lines()
            .filter(|l| l.contains("BSD-3-Clause") && l.contains("dicomfs --license"))
            .count(),
        1,
        "{text}"
    );
}

#[test]
fn license_conflicts_with_a_command() {
    let out = dicomfs(&[
        "--license",
        "cache",
        "clear",
        "--disk-cache",
        "/nonexistent",
    ]);
    assert!(!out.status.success());
}
