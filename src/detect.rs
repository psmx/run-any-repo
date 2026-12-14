//! Static inspection of a private, staged snapshot. Never import project code,
//! evaluate a build recipe, run a package manager, or consult a host runtime.
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::Path;

const IMAGES: [(&str, &str); 4] = [
    ("python", "docker.io/library/python:3.12-slim"),
    ("node", "docker.io/library/node:22-bookworm-slim"),
    ("shell", "docker.io/library/debian:bookworm-slim"),
    ("rust", "docker.io/library/rust:1-bookworm"),
];
const MAX_MANIFEST: u64 = 1024 * 1024;
const JS_EXTS: [&str; 3] = [".js", ".mjs", ".cjs"];
const PY_ENTRIES: [&str; 5] = ["main.py", "app.py", "run.py", "server.py", "cli.py"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub runtime: String,
    pub image: String,
    pub argv: Vec<String>,
    pub reason: String,
}

struct Tree<'a> {
    root: &'a Path,
    files: BTreeSet<String>,
    dirs: BTreeSet<String>,
}

fn read_error(_: std::io::Error) -> String {
    "Cannot read the staged project or its metadata.".into()
}

fn printable(name: &str) -> bool {
    !name.chars().any(|ch| {
        ch.is_control()
            || matches!(ch, '\u{061c}' | '\u{200b}'..='\u{200f}' |
            '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' |
            '\u{e0000}'..='\u{e007f}')
    })
}

impl<'a> Tree<'a> {
    fn inspect(root: &'a Path) -> Result<Self, String> {
        if !fs::symlink_metadata(root).map_err(read_error)?.is_dir() {
            return Err("Expected a staged project directory.".into());
        }
        let mut tree = Self {
            root,
            files: BTreeSet::new(),
            dirs: BTreeSet::new(),
        };
        for entry in fs::read_dir(root).map_err(read_error)? {
            let entry = entry.map_err(read_error)?;
            let kind = entry.file_type().map_err(read_error)?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !printable(&name) {
                continue;
            }
            if kind.is_file() {
                tree.files.insert(name);
            } else if kind.is_dir() {
                tree.dirs.insert(name);
            }
        }
        Ok(tree)
    }

    /// Check even the intermediate components of a manifest-provided path.
    fn regular_file(&self, name: &str) -> Result<bool, String> {
        if name.len() > 1024 || !printable(name) || name.contains(['\\', ':']) {
            return Ok(false);
        }
        let mut path = self.root.to_path_buf();
        let mut parts = name.split('/').peekable();
        while let Some(part) = parts.next() {
            if matches!(part, "" | "." | "..") || part.len() > 255 {
                return Ok(false);
            }
            path.push(part);
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(read_error(e)),
            };
            if parts.peek().is_none() {
                return Ok(meta.is_file());
            }
            if !meta.is_dir() {
                return Ok(false);
            }
        }
        Ok(false)
    }

    fn conventional(&self, names: &[&str], language: &str) -> Result<Option<String>, String> {
        let direct = names.iter().filter(|&&n| self.files.contains(n)).copied();
        if let Some(name) = one(direct, language)? {
            return Ok(Some(name.into()));
        }
        let mut nested = Vec::new();
        if self.dirs.contains("src") {
            for name in names {
                let path = format!("src/{name}");
                if self.regular_file(&path)? {
                    nested.push(path);
                }
            }
        }
        one(nested, language)
    }

    fn python_module(&self) -> Result<Option<&str>, String> {
        let mut modules = Vec::new();
        for dir in &self.dirs {
            let mut chars = dir.chars();
            if chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
                && chars.all(|c| c == '_' || c.is_alphanumeric())
                && self.regular_file(&format!("{dir}/__main__.py"))?
            {
                modules.push(dir.as_str());
            }
        }
        one(modules, "Python module")
    }

    fn python(&self) -> Result<Option<Vec<String>>, String> {
        if self.files.contains("__main__.py") {
            return Ok(Some(script("python", "__main__.py")));
        }
        if let Some(entry) = self.conventional(&PY_ENTRIES, "Python")? {
            return Ok(Some(script("python", &entry)));
        }
        if let Some(module) = self.python_module()? {
            return Ok(Some(args(&["python", "-m", module])));
        }
        if self.dirs.contains("src") {
            // Preserve the project working directory while allowing absolute
            // imports from a src-layout package, without installing the package.
            let src = self.root.join("src");
            let nested = Tree::inspect(&src)?;
            if let Some(module) = nested.python_module()? {
                return Ok(Some(args(&[
                    "env",
                    "PYTHONPATH=src",
                    "python",
                    "-m",
                    module,
                ])));
            }
        }
        // Support a lone legacy script, not packaging or test helpers.
        let scripts = self.files.iter().filter(|f| {
            f.ends_with(".py")
                && !f.starts_with('.')
                && !f.starts_with("__")
                && !f.starts_with("test_")
                && !f.ends_with("_test.py")
                && !matches!(
                    f.as_str(),
                    "setup.py" | "conftest.py" | "manage.py" | "wsgi.py" | "asgi.py"
                )
        });
        Ok(one(scripts, "Python")?.map(|name| script("python", name)))
    }

    fn node(&self) -> Result<Option<Vec<String>>, String> {
        if self.files.contains("package.json") {
            let mut raw = Vec::new();
            File::open(self.root.join("package.json"))
                .map_err(read_error)?
                .take(MAX_MANIFEST + 1)
                .read_to_end(&mut raw)
                .map_err(read_error)?;
            if raw.len() as u64 > MAX_MANIFEST {
                return Err("package.json exceeds the 1 MiB manifest limit.".into());
            }
            let invalid = "Invalid package.json. Expected a UTF-8 JSON object.";
            let bytes = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
            let data: Value = serde_json::from_slice(bytes).map_err(|_| invalid)?;
            let manifest = data.as_object().ok_or(invalid)?;
            if let Some(scripts) = manifest.get("scripts") {
                let scripts = scripts
                    .as_object()
                    .ok_or("Invalid scripts in package.json.")?;
                if let Some(start) = scripts.get("start") {
                    if start.as_str().is_none_or(|s| s.trim().is_empty()) {
                        return Err("Invalid start script in package.json.".into());
                    }
                    // npm still runs the named script with --ignore-scripts,
                    // but skips automatic prestart/poststart hooks.
                    return Ok(Some(args(&[
                        "npm",
                        "--offline",
                        "--ignore-scripts",
                        "--no-update-notifier",
                        "start",
                    ])));
                }
            }
            if let Some(main) = manifest.get("main") {
                let name = main.as_str().ok_or("Invalid main in package.json.")?;
                let name = name.strip_prefix("./").unwrap_or(name);
                if !JS_EXTS.iter().any(|ext| name.ends_with(ext)) || !self.regular_file(name)? {
                    return Err("package.json main must name an existing in-project .js, .mjs or .cjs file. Specify a command for other layouts.".into());
                }
                return Ok(Some(script("node", name)));
            }
        }
        let names: Vec<String> = ["index", "server", "app", "main", "cli", "run"]
            .iter()
            .flat_map(|base| JS_EXTS.map(|ext| format!("{base}{ext}")))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        Ok(self
            .conventional(&names, "Node")?
            .map(|name| script("node", &name)))
    }

    fn entry(&self, runtime: &str) -> Result<Option<Vec<String>>, String> {
        match runtime {
            "python" => self.python(),
            "node" => self.node(),
            "shell" => {
                let scripts = ["main.sh", "run.sh", "start.sh"]
                    .into_iter()
                    .filter(|name| self.files.contains(*name));
                Ok(one(scripts, "shell")?.map(|name| script("bash", name)))
            }
            "rust" if self.files.contains("Cargo.toml") && self.regular_file("src/main.rs")? => {
                Ok(Some(args(&["cargo", "run", "--offline"])))
            }
            _ => Ok(None),
        }
    }

    fn reason(&self, runtime: &str, argv: &[String], explicit: bool) -> String {
        let mut reason = if explicit {
            "Explicit command.".into()
        } else if runtime == "rust" {
            "Detected Cargo.toml and src/main.rs.".into()
        } else if argv[0] == "npm" {
            "Detected package.json start script.".into()
        } else {
            format!("Detected {runtime} entry: {}.", argv[argv.len() - 1])
        };
        let has = |names: &[&str]| names.iter().any(|&n| self.files.contains(n));
        if runtime == "python"
            && (has(&[
                "pyproject.toml",
                "setup.py",
                "setup.cfg",
                "Pipfile",
                "Pipfile.lock",
                "uv.lock",
                "poetry.lock",
                "environment.yml",
            ]) || self.files.iter().any(|f| f.starts_with("requirements")))
        {
            reason.push_str(
                " Python project metadata found; dependencies are not installed automatically.",
            );
        } else if runtime == "node"
            && has(&[
                "package.json",
                "package-lock.json",
                "pnpm-lock.yaml",
                "yarn.lock",
            ])
        {
            reason.push_str(
                " Node project metadata found; dependencies are not installed automatically.",
            );
        } else if runtime == "rust" {
            reason.push_str(" Rust dependencies and tools must already be available offline.");
        }
        let versions: &[&str] = match runtime {
            "python" => &[".python-version"],
            "node" => &[".node-version", ".nvmrc"],
            "rust" => &["rust-toolchain", "rust-toolchain.toml"],
            _ => &[],
        };
        if let Some(version) = versions.iter().find(|&&n| self.files.contains(n)) {
            reason.push_str(&format!(
                " Check {version} for compatibility with the selected image."
            ));
        }
        reason
    }
}

fn one<T>(entries: impl IntoIterator<Item = T>, language: &str) -> Result<Option<T>, String> {
    let mut iter = entries.into_iter();
    let first = iter.next();
    if iter.next().is_some() {
        return Err(format!(
            "Ambiguous {language} entry points. Specify a command after -- in the CLI."
        ));
    }
    Ok(first)
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|&p| p.to_owned()).collect()
}

fn script(executable: &str, name: &str) -> Vec<String> {
    // A filename must not be interpreted as an interpreter option.
    let name = if name.starts_with('-') {
        format!("./{name}")
    } else {
        name.into()
    };
    vec![executable.into(), name]
}

/// Explicit runtime and command skip entry discovery. Interpreter commands
/// can also select their own runtime in auto mode on an otherwise empty tree.
pub fn detect(root: &Path, runtime: &str, command: Option<&[String]>) -> Result<Plan, String> {
    if runtime != "auto" && !IMAGES.iter().any(|(name, _)| runtime == *name) {
        return Err("Unsupported runtime. Choose auto, python, node, shell or rust.".into());
    }
    let mut selected = runtime;
    if let Some(argv) = command {
        if argv
            .first()
            .is_none_or(|s| s.trim().is_empty() || s.starts_with('-'))
            || argv.iter().any(|s| s.contains('\0'))
            || argv.len() > 128
            || argv.iter().map(String::len).sum::<usize>() > 16384
        {
            return Err(
                "Invalid command. Supply a nonempty command after -- (max 128 arguments, 16 KiB)."
                    .into(),
            );
        }
        if runtime == "auto" {
            selected = match argv[0].as_str() {
                "python" | "python3" | "python3.12" => "python",
                "node" | "npm" => "node",
                "sh" | "bash" => "shell",
                "cargo" | "rustc" => "rust",
                _ => "auto",
            };
        }
    }
    let tree = Tree::inspect(root)?;
    let mut result: Option<Plan> = None;
    for (name, image) in IMAGES {
        if selected != "auto" && name != selected {
            continue;
        }
        let argv = match command {
            Some(cmd) if selected != "auto" => cmd.to_vec(),
            _ => match tree.entry(name)? {
                None => continue,
                Some(detected) => command.map_or(detected, |cmd| cmd.to_vec()),
            },
        };
        if let Some(other) = result {
            return Err(format!(
                "Ambiguous runtimes ({}, {name}). Select one explicitly.",
                other.runtime
            ));
        }
        result = Some(Plan {
            runtime: name.into(),
            image: image.into(),
            reason: tree.reason(name, &argv, command.is_some()),
            argv,
        });
    }
    result.ok_or_else(|| "No supported entry point found. In the CLI, select --runtime and provide a command after --. Dockerfiles and dependency installation are not run automatically.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for (name, contents) in files {
            let path = root.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        root
    }

    fn auto(files: &[(&str, &str)]) -> Result<Plan, String> {
        let root = project(files);
        detect(root.path(), "auto", None)
    }

    #[test]
    fn discovers_common_scripts_and_fixed_images() {
        for (file, runtime, exe, image) in [
            ("main.py", "python", "python", "python:3.12-slim"),
            ("src/cli.py", "python", "python", "python:3.12-slim"),
            ("hello world.py", "python", "python", "python:3.12-slim"),
            ("src/index.mjs", "node", "node", "node:22-bookworm-slim"),
            ("app.cjs", "node", "node", "node:22-bookworm-slim"),
            ("run.sh", "shell", "bash", "debian:bookworm-slim"),
        ] {
            let plan = auto(&[(file, "")]).unwrap();
            assert_eq!(plan.runtime, runtime);
            assert_eq!(plan.argv, [exe, file]);
            assert_eq!(plan.image, format!("docker.io/library/{image}"));
        }
    }

    #[test]
    fn plans_rust_binaries_offline_but_not_libraries() {
        let plan = auto(&[("src/main.rs", ""), ("Cargo.toml", "")]).unwrap();
        assert_eq!(plan.runtime, "rust");
        assert_eq!(plan.image, "docker.io/library/rust:1-bookworm");
        assert_eq!(plan.argv, ["cargo", "run", "--offline"]);
        assert!(auto(&[("Cargo.toml", ""), ("src/lib.rs", "")]).is_err());
    }

    #[test]
    fn discovers_python_package_and_explains_compatibility() {
        let plan = auto(&[
            ("demo/__main__.py", ""),
            ("requirements.txt", ""),
            (".python-version", "3.9"),
        ])
        .unwrap();
        assert_eq!(plan.argv, ["python", "-m", "demo"]);
        assert!(plan.reason.contains("dependencies"));
        assert!(plan.reason.contains(".python-version"));
    }

    #[test]
    fn handles_src_layout_without_installing_the_python_package() {
        let plan = auto(&[("src/report/__main__.py", ""), ("pyproject.toml", "")]).unwrap();
        assert_eq!(
            plan.argv,
            ["env", "PYTHONPATH=src", "python", "-m", "report"]
        );
        assert_eq!(plan.runtime, "python");
        assert!(auto(&[("src/a/__main__.py", ""), ("src/b/__main__.py", "")]).is_err());
    }

    #[test]
    fn honors_declared_javascript_entrypoint() {
        let plan = auto(&[
            ("package.json", r#"{"main":"./src/task.cjs"}"#),
            ("index.js", ""),
            ("src/task.cjs", ""),
        ])
        .unwrap();
        assert_eq!(plan.argv, ["node", "src/task.cjs"]);
    }

    #[test]
    fn npm_start_is_an_offline_plan_not_a_host_command() {
        let plan = auto(&[(
            "package.json",
            r#"{"main":"unused.js","scripts":{"start":"node server.js"}}"#,
        )])
        .unwrap();
        assert_eq!(
            plan.argv,
            [
                "npm",
                "--offline",
                "--ignore-scripts",
                "--no-update-notifier",
                "start"
            ]
        );
    }

    #[test]
    fn rejects_malformed_and_oversized_manifests() {
        for bad in [
            "not json",
            "[]",
            r#"{"main":"missing.js"}"#,
            r#"{"scripts":null}"#,
            r#"{"scripts":{"start":""}}"#,
        ] {
            assert!(auto(&[("package.json", bad)])
                .unwrap_err()
                .contains("package.json"));
        }
        let big = " ".repeat(MAX_MANIFEST as usize + 1);
        assert!(auto(&[("package.json", &big)])
            .unwrap_err()
            .contains("1 MiB"));
    }

    #[test]
    fn rejects_ambiguity_and_allows_explicit_resolution() {
        let root = project(&[("main.py", ""), ("server.js", "")]);
        assert!(detect(root.path(), "auto", None)
            .unwrap_err()
            .contains("Ambiguous"));
        assert_eq!(
            detect(root.path(), "node", None).unwrap().argv,
            ["node", "server.js"]
        );
        let root = project(&[("foo.py", ""), ("bar.py", "")]);
        assert!(detect(root.path(), "python", None)
            .unwrap_err()
            .contains("Ambiguous"));
        let command = args(&["python", "bar.py", "two words"]);
        assert_eq!(
            detect(root.path(), "auto", Some(&command)).unwrap().argv,
            command
        );
    }

    #[test]
    fn explicit_runtime_and_command_bypass_entry_discovery() {
        let root = project(&[("package.json", "not json")]);
        let command = args(&["node", "custom.js"]);
        let plan = detect(root.path(), "node", Some(&command)).unwrap();
        assert_eq!(plan.argv, command);
        assert!(plan.reason.contains("Explicit"));
        assert!(detect(root.path(), "unknown", Some(&command)).is_err());
        for bad in [vec![], args(&[" "]), args(&["-x"]), args(&["node", "a\0b"])] {
            assert!(detect(root.path(), "node", Some(&bad)).is_err());
        }
    }

    #[test]
    fn excludes_metadata_and_dockerfiles() {
        assert!(auto(&[]).is_err());
        assert!(auto(&[
            ("Dockerfile", "FROM scratch"),
            ("setup.py", ""),
            ("requirements.txt", ""),
            ("conftest.py", ""),
            ("build.sh", "")
        ])
        .is_err());
    }

    #[test]
    fn keeps_script_names_literal() {
        let plan = auto(&[("-demo.py", "")]).unwrap();
        assert_eq!(plan.argv, ["python", "./-demo.py"]);
    }

    #[cfg(unix)]
    #[test]
    fn directory_links_are_not_metadata_paths() {
        let root = project(&[("package.json", r#"{"main":"src/index.js"}"#)]);
        let other = project(&[("index.js", "")]);
        std::os::unix::fs::symlink(other.path(), root.path().join("src")).unwrap();
        assert!(detect(root.path(), "node", None).is_err());
    }
}
