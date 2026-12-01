use std::{
    io::Write,
    process::{Command, Stdio},
};

const PASEO: &str = env!("CARGO_BIN_EXE_paseo");

#[test]
fn terminal_review_rejects_piped_approval_before_daemon_discovery() {
    let root = tempfile::tempdir().unwrap();
    let mut child = Command::new(PASEO)
        .env_clear()
        .env("HOME", root.path())
        .env("USERPROFILE", root.path())
        .env("XDG_CONFIG_HOME", root.path())
        .current_dir(root.path())
        .arg("--home")
        .arg(root.path())
        .args(["terminal", "review", "f5d35f2a-240f-4377-b9d2-2776f33fc88a"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Err(error) = child.stdin.take().unwrap().write_all(b"yes\n") {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8(output.stderr).unwrap().contains("requires an interactive terminal"));
    assert!(!root.path().join("paseo.pid").exists());
}

#[test]
fn terminal_review_rejects_the_host_selector_before_network_access() {
    let root = tempfile::tempdir().unwrap();
    let output = Command::new(PASEO)
        .env_clear()
        .env("HOME", root.path())
        .env("USERPROFILE", root.path())
        .env("XDG_CONFIG_HOME", root.path())
        .current_dir(root.path())
        .args(["terminal", "review", "--host", "127.0.0.1:9"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8(output.stderr).unwrap().contains("--host is not supported"));
}
