//! Local Linux/WSL desktop front end. Never starts a server or invokes a shell.
//! Zenity is used for native dialogs; the same executable owns all project work.
use std::env;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

const QUICK: &[&str] = &[
    "--entry",
    "--title=Run Any Repo",
    "--width=520",
    "--ok-label=Run",
    "--extra-button=Choose Folder",
    "--extra-button=Options",
    "--text=Paste a public GitHub link to run it offline.",
];
const FORM: &[&str] = &[
    "--forms",
    "--title=Run Any Repo - Options",
    "--width=560",
    "--ok-label=Continue",
    "--text=Set optional run preferences. Leave the URL blank to choose a folder.",
    "--separator=|",
    "--add-entry=GitHub URL",
    "--add-entry=Git ref (optional)",
    "--add-combo=Action (default: run offline)",
    "--combo-values=Run offline|Preview only|Run and download image",
    "--add-combo=Runtime (default: auto)",
    "--combo-values=auto|python|node|shell|rust",
    "--add-entry=Timeout (1–300 s, default 30)",
];
const DISPLAY_LIMIT: usize = 256 * 1024;
const GUI_HELP: &str =
    "The desktop app needs Zenity and a graphical Linux or WSLg session. Use run-any-repo --help for the CLI.";

#[derive(Debug, PartialEq)]
struct Request {
    source: String,
    options: Vec<String>,
    preview: bool,
}

fn public_project_url(source: &str) -> bool {
    source.strip_prefix("https://github.com/").is_some_and(|s| {
        let path = s.strip_suffix('/').unwrap_or(s);
        path.len() <= 150
            && path.split('/').count() == 2
            && path.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
    })
}

fn quick_request(raw: &str) -> Result<Request, &'static str> {
    let source = raw.strip_suffix('\n').unwrap_or(raw).trim_matches(' ');
    if source.chars().any(char::is_control)
        || (!source.is_empty() && source != "Choose Folder" && !public_project_url(source))
    {
        return Err("Paste a public GitHub URL, or choose a local folder.");
    }
    Ok(Request {
        source: if source == "Choose Folder" {
            String::new()
        } else {
            source.to_owned()
        },
        options: Vec::new(),
        preview: false,
    })
}

fn parse_form(raw: &str) -> Result<Request, &'static str> {
    // Treat the entire row as untrusted input. Reject extra fields rather than
    // letting a pasted URL shift the selected action or image-pull permission.
    let row = raw.strip_suffix('\n').unwrap_or(raw);
    if row.chars().any(char::is_control) {
        return Err("Please use single-line values without control characters.");
    }
    let mut fields = row.split('|').map(str::trim);
    let source = fields.next().unwrap_or_default();
    let reference = fields.next().unwrap_or_default();
    let action = fields.next().ok_or("Missing action.")?;
    let runtime = fields.next().ok_or("Missing runtime.")?;
    let timeout = fields.next().ok_or("Missing timeout.")?;
    if fields.next().is_some() {
        return Err("The | character is not supported in the URL or Git ref.");
    }
    if source.is_empty() && !reference.is_empty() {
        return Err("A Git ref only applies to a public GitHub URL.");
    }
    if !source.is_empty() && !public_project_url(source) {
        return Err("Use a public https://github.com/owner/repo URL. For a local folder, leave the URL blank.");
    }
    if reference.len() > 200
        || reference.starts_with('-')
        || !reference
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+@/".contains(&b))
    {
        return Err("Please enter a branch, tag or commit without flags or spaces.");
    }
    let runtime = if runtime.is_empty() { "auto" } else { runtime };
    if !matches!(runtime, "auto" | "python" | "node" | "shell" | "rust") {
        return Err("Choose a supported runtime.");
    }
    let timeout = if timeout.is_empty() { "30" } else { timeout };
    let seconds = timeout
        .parse::<u16>()
        .ok()
        .filter(|n| (1..=300).contains(n))
        .ok_or("The timeout must be a whole number from 1 to 300 seconds.")?;
    let mut options = vec![
        format!("--runtime={runtime}"),
        format!("--timeout={seconds}"),
    ];
    if !reference.is_empty() {
        options.push(format!("--ref={reference}"));
    }
    match action {
        "" | "Run offline" => {}
        "Preview only" => options.push("--plan".into()),
        "Run and download image" => options.push("--pull".into()),
        _ => return Err("Choose Run offline, Preview only, or Run and download image."),
    }
    Ok(Request {
        source: source.into(),
        options,
        preview: action == "Preview only",
    })
}

fn dialog(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.current_dir("/")
        .stdin(Stdio::null())
        .env("LC_ALL", "C.UTF-8")
        .env("LANGUAGE", "en");
    cmd
}

fn ask(bin: &Path, options: &[&str]) -> Result<Option<String>, String> {
    let output = dialog(bin)
        .args(options)
        .output()
        .map_err(|e| e.to_string())?;
    let extra = options == QUICK
        && matches!(
            output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout),
            b"Choose Folder" | b"Options"
        );
    match output.status.code() {
        Some(1) if extra => Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned())),
        Some(0) => String::from_utf8(output.stdout)
            .map(Some)
            .map_err(|_| "The desktop returned non-UTF-8 text.".into()),
        Some(1)
            if !String::from_utf8_lossy(&output.stderr)
                .to_lowercase()
                .contains("display") =>
        {
            Ok(None)
        }
        _ => Err(GUI_HELP.into()),
    }
}

// Keep draining even after hitting the limit, so the CLI can finish cleanup.
fn capture(mut reader: impl Read, max: usize) -> io::Result<String> {
    let mut data = Vec::new();
    reader
        .by_ref()
        .take(max as u64 + 1)
        .read_to_end(&mut data)?;
    let truncated = data.len() > max;
    if truncated {
        data.truncate(max);
        io::copy(&mut reader, &mut io::sink())?;
    }
    let mut text = String::from_utf8_lossy(&data).into_owned();
    if truncated {
        text.push_str("\n[Display truncated. Use the CLI to inspect more output.]\n");
    }
    Ok(text)
}

struct Progress(Child);

impl Drop for Progress {
    fn drop(&mut self) {
        if let Some(mut input) = self.0.stdin.take() {
            let _ = input.write_all(b"100\n");
        }
        // A broken dialog must not trap the user after project cleanup.
        for _ in 0..20 {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.0.kill(); // Only the progress window, never the runner.
        let _ = self.0.wait();
    }
}

fn execute(bin: &Path, request: &Request) -> Result<(i32, String), String> {
    let label = if request.preview {
        "--text=Inspecting the snapshot…"
    } else {
        "--text=Preparing the snapshot and running in an offline container…"
    };
    let mut progress = Progress(
        dialog(bin)
            .args([
                "--progress",
                "--title=Run Any Repo",
                "--width=480",
                "--pulsate",
                "--auto-close",
                "--cancel-label=Stop",
                label,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|err| err.to_string())?,
    );
    let exe = env::current_exe().map_err(|err| err.to_string())?;
    let mut child = Command::new(exe)
        .current_dir("/")
        .arg(&request.source)
        .args(&request.options)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("Cannot start the local CLI: {err}"))?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out = thread::spawn(move || capture(stdout, DISPLAY_LIMIT));
    let err = thread::spawn(move || capture(stderr, 32 * 1024));
    let mut stop_requested = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Err(_) => break child.wait(),
            Ok(None) => {}
        }
        if !stop_requested && matches!(progress.0.try_wait(), Ok(Some(_))) {
            // SIGINT lets the CLI clean up its named container and staging area.
            // Never kill a process group or send repository data to a shell.
            stop_requested = true;
            #[cfg(target_os = "linux")]
            if let Ok(pid @ 1..) = libc::pid_t::try_from(child.id()) {
                // SAFETY: this thread owns the unreaped child. Its positive PID
                // cannot be reused before we wait, and never targets a group.
                if unsafe { libc::kill(pid, libc::SIGINT) } != 0 {
                    eprintln!(
                        "Could not interrupt the CLI: {}",
                        io::Error::last_os_error()
                    );
                }
            }
        }
        thread::sleep(Duration::from_millis(75));
    }
    .map_err(|err| err.to_string())?;
    drop(progress);
    let read = |handle: thread::JoinHandle<io::Result<String>>| {
        handle
            .join()
            .map_err(|_| "Cannot read CLI output.".to_owned())?
            .map_err(|err| err.to_string())
    };
    let (out, err) = (read(out)?, read(err)?);
    let code = status
        .code()
        .unwrap_or(if stop_requested { 130 } else { 1 });
    let body = if out.is_empty() && err.is_empty() {
        if stop_requested {
            "Stopped.".to_string()
        } else {
            "No output.".to_string()
        }
    } else {
        format!("{err}{out}")
    };
    Ok((code, body))
}

fn show_result(bin: &Path, title: &str, text: &str) -> Result<(), String> {
    // --text-info reads literal UTF-8 from stdin. Do not use markup, URL mode,
    // --html or --text=<content> with project-controlled data.
    let mut dialog = dialog(bin)
        .args([
            "--text-info",
            "--width=760",
            "--height=470",
            "--font=Monospace 11",
            "--ok-label=Done",
            &format!("--title=Run Any Repo · {title}"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut input) = dialog.stdin.take() {
        let _ = input.write_all(crate::plain_text(text).as_bytes());
    }
    match dialog.wait().map_err(|e| e.to_string())?.code() {
        Some(0 | 1) => Ok(()),
        _ => Err("Cannot display CLI output in Zenity.".to_owned()),
    }
}

fn session(bin: &Path) -> Result<i32, String> {
    let Some(raw) = ask(bin, QUICK)? else {
        return Ok(0);
    };
    let request = if raw.strip_suffix('\n').unwrap_or(&raw) == "Options" {
        let Some(advanced) = ask(bin, FORM)? else {
            return Ok(0);
        };
        parse_form(&advanced)
    } else {
        quick_request(&raw)
    };
    let mut request = match request {
        Ok(request) => request,
        Err(message) => {
            dialog(bin)
                .args([
                    "--error",
                    "--no-markup",
                    "--title=Check the project",
                    &format!("--text={message}"),
                ])
                .status()
                .map_err(|e| e.to_string())?;
            return Ok(2);
        }
    };
    if request.source.is_empty() {
        let Some(folder) = ask(
            bin,
            &[
                "--file-selection",
                "--directory",
                "--title=Choose a project folder",
                if request.preview {
                    "--ok-label=Preview plan"
                } else {
                    "--ok-label=Run"
                },
            ],
        )?
        else {
            return Ok(0);
        };
        let folder = folder.strip_suffix('\n').unwrap_or(&folder);
        if !Path::new(folder).is_absolute() || folder.chars().any(char::is_control) {
            return Err("Select a local folder using the file chooser.".into());
        }
        request.source = folder.to_owned();
    }
    let (code, mut body) = execute(bin, &request)?;
    if code != 0
        && !request.preview
        && body.contains("image")
        && !request.options.iter().any(|arg| arg == "--pull")
    {
        body.push_str(
            "\nIf the runtime image is missing, open Options and choose Run and download image.\n",
        );
    }
    let title = match (code, request.preview) {
        (0, true) => "Plan · no code executed".to_owned(),
        (0, false) => "Completed · exit 0".to_owned(),
        (130, _) => "Interrupted".to_owned(),
        (n, _) => format!("Failed · exit {n}"),
    };
    if let Err(message) = show_result(bin, &title, &body) {
        eprintln!("{}", crate::plain_text(&body));
        return Err(message);
    }
    Ok(code)
}

pub fn launch() -> i32 {
    let zenity = ["/usr/bin/zenity", "/bin/zenity"]
        .into_iter()
        .map(Path::new)
        .find(|p| p.is_file());
    let graphical = ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|var| env::var_os(var).is_some_and(|s| !s.is_empty()));
    let Some(bin) = zenity.filter(|_| graphical && cfg!(target_os = "linux")) else {
        eprintln!("{GUI_HELP}");
        return 2;
    };
    session(bin).unwrap_or_else(|message| {
        eprintln!("Run Any Repo: {}", crate::plain_text(&message));
        2
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_is_not_a_run_or_pull() {
        let form = parse_form("https://github.com/example/repo|dev/stable|Preview only|rust|60\n")
            .unwrap();
        assert_eq!(form.source, "https://github.com/example/repo");
        assert_eq!(
            form.options,
            [
                "--runtime=rust",
                "--timeout=60",
                "--ref=dev/stable",
                "--plan"
            ]
        );
        assert!(form.preview);
    }

    #[test]
    fn offline_default_and_explicit_download() {
        let default = parse_form("||||\n").unwrap();
        assert!(default.source.is_empty());
        assert_eq!(default.options, ["--runtime=auto", "--timeout=30"]);
        let pull = parse_form("||Run and download image|node|20").unwrap();
        assert_eq!(pull.options, ["--runtime=node", "--timeout=20", "--pull"]);
    }

    #[test]
    fn quick_run_is_offline_and_uses_safe_defaults() {
        let quick = quick_request("https://github.com/example/repo\n").unwrap();
        assert!(quick.options.is_empty() && !quick.preview);
        assert!(quick_request("Choose Folder\n").unwrap().source.is_empty());
        assert!(quick_request("https://github.com/x/y|--pull\n").is_err());
        assert!(quick_request("https://github.com/x/y\nhttps://github.com/z/a\n").is_err());
        assert!(QUICK.contains(&"--ok-label=Run"));
        assert!(!QUICK.iter().any(|arg| arg.starts_with("--add-")));
    }

    #[test]
    fn reject_invalid_form_values() {
        for row in [
            "not-a-link||||",
            "||Preview only|rust|301",
            "|||invalid|",
            "|not-local|||",
            "||invalid|node|",
            "||Run offline|auto|0",
            "https://github.com/x/y|ref|extra|Preview only|python|30",
            "https://github.com/x/y\t||||",
        ] {
            assert!(parse_form(row).is_err(), "unexpectedly accepted {row:?}");
        }
    }

    #[test]
    fn capture_drains_but_bounds_display_data() {
        let mut reader = io::Cursor::new(b"123456789");
        let display = capture(&mut reader, 5).unwrap();
        assert!(display.starts_with("12345\n[Display truncated"));
        assert_eq!(reader.position(), 9);
    }
}
