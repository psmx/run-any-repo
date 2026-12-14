//! Offline, black-box tests of the same executable the user runs.
//! The suite does not install packages, pull images, or run repository code.
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use tempfile::tempdir;

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_run-any-repo"))
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("start the Run Any Repo CLI")
}

fn preview(args: &[&str]) -> Value {
    let output = cli(args);
    assert!(
        output.status.success(),
        "Plan failed for {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: Value = serde_json::from_slice(&output.stdout).expect("a JSON plan on stdout");
    assert_eq!(plan["execution"], false);
    assert_eq!(plan["network"], "off");
    plan
}

fn must_reject(args: &[&str]) {
    let output = cli(args);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "Accepted {args:?}");
    assert!(!err.trim().is_empty(), "Missing diagnostic for {args:?}");
    assert!(!err.contains("panicked at"), "{err}");
}

#[test]
fn plans_all_supplied_examples_without_podman() {
    for (runtime, image, entry) in [
        ("python", "python:3.12-slim", json!(["python", "main.py"])),
        ("node", "node:22-bookworm-slim", json!(["node", "index.js"])),
        ("shell", "debian:bookworm-slim", json!(["bash", "run.sh"])),
        (
            "rust",
            "rust:1-bookworm",
            json!(["cargo", "run", "--offline"]),
        ),
    ] {
        let plan = preview(&[&format!("examples/{runtime}"), "--plan"]);
        assert_eq!(plan["runtime"], runtime);
        assert_eq!(plan["argv"], entry);
        assert_eq!(plan["image"], format!("docker.io/library/{image}"));
        assert_eq!(plan["timeout_seconds"], 30);
        assert!(plan["reason"].as_str().is_some_and(|s| !s.is_empty()));
    }
}

#[test]
fn explicit_arguments_are_preserved_and_timeout_is_configurable() {
    let plan = preview(&[
        "examples/python",
        "--plan",
        "--runtime",
        "python",
        "--timeout",
        "19",
        "--",
        "python",
        "main.py",
        "--label",
        "Coastal route",
    ]);
    assert_eq!(plan["timeout_seconds"], 19);
    assert_eq!(
        plan["argv"],
        json!(["python", "main.py", "--label", "Coastal route"])
    );
}

#[test]
fn custom_runtime_override_is_visible_in_the_plan() {
    let image = "docker.io/library/python:3.11-slim";
    let plan = preview(&["examples/python", "--plan", "--image", image]);
    assert_eq!(plan["image"], image);
}

#[test]
fn inspection_keeps_the_original_project_unchanged() {
    let base = tempdir().unwrap();
    let project = base.path().join("مشروع تجريبي with spaces");
    fs::create_dir(&project).unwrap();
    let entry = project.join("main.py");
    fs::write(&entry, "# ordinary example\n").unwrap();
    fs::write(project.join(".env"), "").unwrap();
    let plan = preview(&[project.to_str().unwrap(), "--plan"]);
    assert_eq!(plan["runtime"], "python");
    assert_eq!(fs::read_to_string(entry).unwrap(), "# ordinary example\n");
    assert!(project.join(".env").is_file());
    assert_eq!(fs::read_dir(&project).unwrap().count(), 2);
}

#[test]
fn ref_is_validated_against_the_source_type() {
    must_reject(&["examples/python", "--ref", "v1", "--plan"]);
    let output = cli(&[
        "https://github.com/team/tiny-project",
        "--ref",
        "release candidate",
        "--plan",
    ]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("Invalid GitHub ref"), "{error}");
}

#[test]
fn invalid_sources_are_rejected_before_download() {
    for source in [
        "https://example.org/owner/project",
        "http://github.com/owner/project",
        "https://github.com/owner",
        "https://github.com/owner/project/tree/main",
    ] {
        must_reject(&[source, "--plan"]);
    }
    let base = tempdir().unwrap();
    must_reject(&[base.path().join("missing").to_str().unwrap(), "--plan"]);
}

#[test]
fn ambiguous_project_requires_an_explicit_choice() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("main.py"), "# sample\n").unwrap();
    fs::write(dir.path().join("index.js"), "// sample\n").unwrap();
    let source = dir.path().to_str().unwrap();
    must_reject(&[source, "--plan"]);
    for runtime in ["node", "python"] {
        let plan = preview(&[source, "--plan", "--runtime", runtime]);
        assert_eq!(plan["runtime"], runtime);
    }
}

#[test]
fn no_guess_for_a_build_recipe_or_an_empty_source() {
    let dir = tempdir().unwrap();
    let source = dir.path().to_str().unwrap();
    must_reject(&[source, "--plan"]);
    fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
    must_reject(&[source, "--plan"]);
}

#[test]
fn unsupported_options_report_a_user_facing_error() {
    for value in ["0", "301", "soon"] {
        must_reject(&["examples/python", "--plan", "--timeout", value]);
    }
    must_reject(&["examples/python", "--plan", "--runtime", "unknown"]);
    must_reject(&["examples/python", "--plan", "--pull"]);
}

#[test]
fn no_local_engine_fails_closed_instead_of_running_on_the_host() {
    // Never start a real engine implicitly. Real runs are a separate, opt-in suite.
    if ["/usr/bin", "/bin", "/usr/local/bin", "/sbin", "/usr/sbin"]
        .iter()
        .any(|dir| Path::new(dir).join("podman").exists())
    {
        return;
    }
    let output = cli(&["examples/python"]);
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(message.to_lowercase().contains("podman"), "{message}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Run Any Repo • Python"));
}

#[test]
fn help_and_version_work_without_a_project() {
    let help = cli(&["--help"]);
    assert!(help.status.success());
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("--plan"));
    assert!(text.contains("--gui"));
    let version = cli(&["--version"]);
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn legacy_metadata_is_visible_before_launch() {
    let project = tempdir().unwrap();
    fs::write(project.path().join("main.py"), "# offline report\n").unwrap();
    fs::write(project.path().join("requirements.txt"), "# no packages\n").unwrap();
    fs::write(project.path().join(".python-version"), "3.10\n").unwrap();
    let plan = preview(&[project.path().to_str().unwrap(), "--plan"]);
    let reason = plan["reason"].as_str().unwrap();
    assert!(reason.contains(".python-version"), "{reason}");
    assert!(reason.to_lowercase().contains("dependencies"), "{reason}");
}

#[test]
fn node_project_uses_the_manifest_and_an_offline_start_command() {
    let project = tempdir().unwrap();
    let source = project.path().to_str().unwrap();
    let manifest = project.path().join("package.json");
    fs::write(&manifest, r#"{"scripts":{"start":"node report.js"}}"#).unwrap();
    fs::write(project.path().join("report.js"), "// example\n").unwrap();
    let plan = preview(&["--plan", source]);
    let argv = plan["argv"].as_array().unwrap();
    assert_eq!(argv[0], "npm");
    assert!(argv.contains(&json!("--offline")));
    assert!(argv.contains(&json!("--ignore-scripts")));
    assert_eq!(argv.last().unwrap(), "start");
    fs::write(&manifest, r#"{"main":"report.js"}"#).unwrap();
    let main = preview(&[source, "--plan"]);
    assert_eq!(main["argv"], json!(["node", "report.js"]));
}

#[test]
fn malformed_manifest_produces_a_normal_error_not_a_panic() {
    let dir = tempdir().unwrap();
    let source = dir.path().to_str().unwrap();
    fs::write(dir.path().join("package.json"), r#"{"main":"#).unwrap();
    must_reject(&[source, "--plan"]);
}

#[test]
fn manual_command_helps_with_a_nonstandard_layout() {
    let project = tempdir().unwrap();
    let source = project.path().to_str().unwrap();
    fs::create_dir(project.path().join("scripts")).unwrap();
    fs::write(project.path().join("scripts/report.py"), "# report\n").unwrap();
    let plan = preview(&[
        source,
        "--runtime=python",
        "--timeout=300",
        "--plan",
        "--",
        "python",
        "scripts/report.py",
    ]);
    assert_eq!(plan["argv"], json!(["python", "scripts/report.py"]));
    assert_eq!(plan["timeout_seconds"], 300);
}

#[test]
fn the_cli_rejects_incomplete_commands_and_mixed_gui_flags() {
    must_reject(&[]);
    must_reject(&["examples/python", "--plan", "--"]);
    must_reject(&["examples/python", "--gui", "--plan"]);
    must_reject(&["examples/python", "examples/node", "--plan"]);
}
