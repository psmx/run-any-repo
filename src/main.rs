//! Run Any Repo: plan and run a staged snapshot, never on the host.
#[cfg(target_os = "linux")]
mod dependencies;
mod detect;
mod runner;
mod source;
mod ui;

use serde_json::json;
use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

const HELP: &str = "\
Run Any Repo — isolated local repository runner

Usage:
  run-any-repo [OPTIONS] SOURCE [-- COMMAND ARG...]
  run-any-repo --gui

SOURCE is a public https://github.com/OWNER/REPO URL or a local directory.
Options:
  --ref REF         GitHub commit, tag or branch; defaults to HEAD
  --runtime NAME    auto (default), python, node, shell, or rust
  --timeout SECONDS 1–300 seconds; defaults to 30
  --image IMAGE     trusted operator-supplied OCI image
  --pull            permit fetching the chosen trusted image
  --prepare-dependencies  download supported pinned Python wheels from PyPI
  --plan            inspect the snapshot without executing code
  --gui             launch the local desktop dialog
  -h, --help        show this help
  -V, --version     show the app version

Execution is offline, requires local rootless Podman, and never falls back to the host.
";

#[derive(Debug)]
struct Options {
    source: String,
    reference: Option<String>,
    runtime: String,
    timeout: u64,
    image: Option<String>,
    pull: bool,
    prepare_dependencies: bool,
    plan: bool,
    command: Option<Vec<String>>,
}
enum Action {
    Help,
    Version,
    Gui,
    Project(Options),
}

fn parse(input: Vec<String>) -> Result<Action, String> {
    match &input[..] {
        [flag] if flag == "--help" || flag == "-h" => return Ok(Action::Help),
        [flag] if flag == "--version" || flag == "-V" => return Ok(Action::Version),
        [flag] if flag == "--gui" => return Ok(Action::Gui),
        _ => {}
    }
    let mut rest = input.into_iter();
    let mut source = None;
    let mut reference = None;
    let mut runtime = String::from("auto");
    let mut timeout = 30;
    let mut image = None;
    let mut pull = false;
    let mut prepare_dependencies = false;
    let mut plan = false;
    let mut command = None;
    while let Some(arg) = rest.next() {
        if arg == "--" {
            let args: Vec<_> = rest.collect();
            if args.first().is_none_or(|x| x.trim().is_empty())
                || args.len() > 128
                || args.iter().map(String::len).sum::<usize>() > 16384
            {
                return Err(
                    "Provide a nonempty command after -- (max 128 arguments, 16 KiB).".into(),
                );
            }
            command = Some(args);
            break;
        }
        if !arg.starts_with('-') {
            if source.replace(arg).is_some() {
                return Err("Provide one source. Put command arguments after --.".into());
            }
            continue;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(a, b)| (a, Some(b)));
        let mut value = || -> Result<String, String> {
            match inline.map(str::to_string).or_else(|| rest.next()) {
                Some(s) if !s.is_empty() && !s.starts_with('-') => Ok(s),
                _ => Err(format!("{flag} requires a value.")),
            }
        };
        match flag {
            "--ref" => reference = Some(value()?),
            "--runtime" => {
                runtime = value()?;
                if !matches!(
                    runtime.as_str(),
                    "auto" | "python" | "node" | "shell" | "rust"
                ) {
                    return Err("Runtime must be auto, python, node, shell, or rust.".into());
                }
            }
            "--timeout" => {
                timeout = value()?
                    .parse::<u64>()
                    .ok()
                    .filter(|t| (1..=300).contains(t))
                    .ok_or_else(|| {
                        "Timeout must be an integer from 1 to 300 seconds.".to_string()
                    })?;
            }
            "--image" => image = Some(value()?),
            "--plan" if inline.is_none() => plan = true,
            "--pull" if inline.is_none() => pull = true,
            "--prepare-dependencies" if inline.is_none() => prepare_dependencies = true,
            "--gui" => return Err("Use --gui on its own.".into()),
            "-h" | "--help" if inline.is_none() => return Ok(Action::Help),
            _ => return Err(format!("Unknown option {flag}. See --help.")),
        }
    }
    let source =
        source.ok_or_else(|| "Provide a project source or use --gui. See --help.".to_string())?;
    if plan && pull {
        return Err("--plan doesn't pull images; omit --pull.".into());
    }
    if plan && prepare_dependencies {
        return Err("--plan does not download dependencies; omit --prepare-dependencies.".into());
    }
    Ok(Action::Project(Options {
        source,
        reference,
        runtime,
        timeout,
        image,
        pull,
        prepare_dependencies,
        plan,
        command,
    }))
}

fn plain_text(s: &str) -> String {
    let mut text = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch == '\n' || ch == '\t' {
            text.push(ch);
        } else if ch.is_control()
            || matches!(ch,
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
        {
            text.extend(ch.escape_default());
        } else {
            text.push(ch);
        }
    }
    text
}

fn project(o: Options) -> Result<i32, String> {
    if let Some(image) = &o.image {
        runner::validate_image(image)?;
    }
    runner::reset_cancel();
    ctrlc::set_handler(runner::cancel)
        .map_err(|err| format!("Could not set interrupt handling: {err}"))?;
    let checkout = source::checkout(&o.source, o.reference.as_deref())?;
    let plan = detect::detect(checkout.path(), &o.runtime, o.command.as_deref())?;
    if o.plan {
        let output = json!({
            "runtime": plan.runtime,
            "image": o.image.as_ref().unwrap_or(&plan.image),
            "argv": plan.argv.iter().map(|arg| plain_text(arg)).collect::<Vec<_>>(),
            "reason": plain_text(&plan.reason),
            "network": "off",
            "timeout_seconds": o.timeout,
            "execution": false
        });
        let mut out = io::stdout().lock();
        serde_json::to_writer_pretty(&mut out, &output).map_err(|err| err.to_string())?;
        writeln!(&mut out).map_err(|err| err.to_string())?;
        return Ok(0);
    }
    eprintln!(
        "Running {} (offline, limit {}s). {}",
        plan.runtime,
        o.timeout,
        plain_text(&plan.reason)
    );
    let result = runner::run(
        checkout.path(),
        &plan,
        o.timeout,
        o.pull,
        o.image.as_deref(),
        o.prepare_dependencies,
    )?;
    if !result.output.is_empty() {
        let output = plain_text(&result.output);
        let mut out = io::stdout().lock();
        write!(&mut out, "{output}").map_err(|err| err.to_string())?;
        if !output.ends_with('\n') {
            writeln!(&mut out).map_err(|err| err.to_string())?;
        }
    }
    if result.timed_out {
        eprintln!("Execution exceeded {}s.", o.timeout);
        return Ok(124);
    }
    Ok(result.returncode)
}

fn main() -> ExitCode {
    let args = env::args_os()
        .skip(1)
        .map(|a| {
            a.into_string()
                .map_err(|_| "Inputs must be valid Unicode.".to_string())
        })
        .collect::<Result<Vec<_>, _>>();
    let opts = match args.and_then(parse) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("Run Any Repo: {}", plain_text(&err));
            return ExitCode::from(2);
        }
    };
    let result = match opts {
        Action::Project(o) => project(o),
        Action::Help => {
            print!("{HELP}");
            Ok(0)
        }
        Action::Version => {
            println!("run-any-repo {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Action::Gui => Ok(ui::launch()),
    };
    match result {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(err) => {
            eprintln!("Run Any Repo: {}", plain_text(&err));
            if runner::is_cancelled() {
                ExitCode::from(130)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn keeps_literal_arguments_after_separator() {
        let Action::Project(opts) = parse(args(&[
            "repo",
            "--runtime=python",
            "--",
            "python",
            "file.py",
            "--x",
            "hello world",
        ]))
        .unwrap() else {
            panic!("expected project");
        };
        assert_eq!(opts.runtime, "python");
        assert_eq!(
            opts.command.unwrap(),
            args(&["python", "file.py", "--x", "hello world"])
        );
    }

    #[test]
    fn rejects_ambiguous_preview_and_out_of_bounds_timeout() {
        assert!(parse(args(&["repo", "--plan", "--pull"])).is_err());
        assert!(parse(args(&["repo", "--timeout", "301"])).is_err());
        assert!(parse(args(&["repo", "--"])).is_err());
    }

    #[test]
    fn escapes_terminal_controls_but_preserves_readable_output() {
        assert_eq!(
            plain_text("OK\x1b[31m\rمرحبا\u{202e}\n"),
            "OK\\u{1b}[31m\\rمرحبا\\u{202e}\n"
        );
    }
}
