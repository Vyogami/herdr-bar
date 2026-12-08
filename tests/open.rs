//! `--open`, run as Herdr runs it.
#![cfg(unix)]

use std::process::{Command, Stdio};

#[test]
fn missing_herdr_is_reported_not_raised() {
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-bar"))
        .arg("--open")
        .env_clear()
        .env("PATH", "/nonexistent")
        .env("HERDR_BIN_PATH", "/nonexistent/herdr")
        .stdin(Stdio::null())
        .output()
        .expect("run herdr-bar --open");
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("herdr-bar: herdr binary not found"), "{}", stderr);
    assert!(output.stdout.is_empty());
}
