//! Opt in on a Linux machine with rootless Podman and cached official images:
//! RAR_TEST_PODMAN=1 cargo test --test podman_smoke -- --ignored
//!
//! There is no pull here. The examples are local, benign and dependency-free.
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;

// Modest WSL installations should not have to spin up all six jobs at once.
static ONE_CONTAINER_AT_A_TIME: Mutex<()> = Mutex::new(());

fn run(args: &[&str]) -> Output {
    assert_eq!(
        std::env::var("RAR_TEST_PODMAN").as_deref(),
        Ok("1"),
        "To run containers, explicitly set RAR_TEST_PODMAN=1"
    );
    let _slot = ONE_CONTAINER_AT_A_TIME.lock().unwrap();
    Command::new(env!("CARGO_BIN_EXE_run-any-repo"))
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("start the Run Any Repo CLI")
}

fn example(runtime: &str, language: &str) {
    let output = run(&[&format!("examples/{runtime}"), "--timeout", "60"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "Example failed: {} {stdout}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains(&format!("Run Any Repo • {language}")));
    assert!(stdout.contains("3 routes, 42 km in total."));
    assert!(stdout.contains("Longest route: Hilltop."));
}

#[test]
#[ignore = "requires rootless Podman and a cached Python image"]
fn python_project() {
    example("python", "Python");
}

#[test]
#[ignore = "requires rootless Podman and a cached Node.js image"]
fn node_project() {
    example("node", "Node.js");
}

#[test]
#[ignore = "requires rootless Podman and a cached Debian image"]
fn shell_project() {
    example("shell", "Bash");
}

#[test]
#[ignore = "requires rootless Podman and a cached Rust image"]
fn rust_project() {
    example("rust", "Rust");
}

#[test]
#[ignore = "requires rootless Podman and a cached Python image"]
fn preserves_application_exit_status() {
    let output = run(&[
        "examples/python",
        "--",
        "python",
        "-c",
        "import sys; sys.exit(7)",
    ]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
}

#[test]
#[ignore = "requires rootless Podman and a cached Python image"]
fn stops_a_long_running_command() {
    let output = run(&[
        "examples/python",
        "--timeout",
        "2",
        "--",
        "python",
        "-c",
        "import time; time.sleep(10)",
    ]);
    assert_eq!(output.status.code(), Some(124), "{output:?}");
}
