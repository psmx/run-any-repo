//! The installed Windows CLI can preview a snapshot. Only the packaged Linux
//! CLI, inside our own WSL2 instance, may ask rootless Podman to run a project.
#![cfg_attr(not(windows), allow(dead_code))]

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadyState {
    Ready,
    NeedsWsl,
    NeedsSetup,
    Blocked(String),
}

const DISTRO: &str = "RunAnyRepo";
const UBUNTU: &str = "Ubuntu-26.04";
const PROVISIONING: &str = "ubuntu-26.04-pending";
const RUN_HELPER: &str = "run-any-repo-linux";
const PREVIEW_HELPER: &str = "run-any-repo-cli.exe";
const OUTPUT_LIMIT: usize = 2 * 1024 * 1024;
const RESTART: &str = "Windows has not finished setting up WSL 2. Restart Windows if prompted, then reopen Run Any Repo and click Run. Preview is available without WSL.";

fn validated_url(raw: &str) -> Result<&str, String> {
    let invalid = || "Paste a public https://github.com/owner/repo URL.".to_owned();
    let path = raw
        .strip_prefix("https://github.com/")
        .ok_or_else(invalid)?;
    let (owner, repo) = path
        .strip_suffix('/')
        .unwrap_or(path)
        .split_once('/')
        .ok_or_else(invalid)?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if !(1..=39).contains(&owner.len())
        || !owner.as_bytes()[0].is_ascii_alphanumeric()
        || !owner.as_bytes()[owner.len() - 1].is_ascii_alphanumeric()
        || !owner
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        || !(1..=100).contains(&repo.len())
        || matches!(repo, "." | "..")
        || !repo
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        return Err(invalid());
    }
    Ok(raw)
}

// wsl.exe management commands use UTF-16LE when redirected on some versions.
// Linux commands and the native CLI use UTF-8.
fn decode(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xff, 0xfe])
        || (bytes.len() >= 4
            && bytes.iter().skip(1).step_by(2).filter(|&&c| c == 0).count() > bytes.len() / 6)
    {
        let wide: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&wide)
            .trim_start_matches('\u{feff}')
            .to_owned()
    } else {
        String::from_utf8_lossy(bytes)
            .trim_start_matches('\u{feff}')
            .to_owned()
    }
}

fn registered(list: &str) -> Result<bool, String> {
    for line in list.lines() {
        let mut fields = line.trim().trim_start_matches('*').split_whitespace();
        if fields
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(DISTRO))
        {
            return match fields.next_back() {
                Some("2") => Ok(true),
                Some("1") => Err("RunAnyRepo is registered as WSL 1. This app requires WSL 2 and will not convert an existing distribution.".into()),
                _ => Err("Could not verify the WSL version of RunAnyRepo.".into()),
            };
        }
    }
    Ok(false)
}

fn supported_version(version: &str) -> bool {
    let Some(v) = version.trim().strip_prefix("podman version ") else {
        return false;
    };
    let mut parts = v.split('.');
    let number = |s: &str| s.parse::<u32>().ok();
    matches!((parts.next().and_then(number),parts.next().and_then(number)),(Some(major),Some(minor)) if (major,minor)>=(5,4))
}

fn inspect_info(text: &str) -> ReadyState {
    let Some((version, json)) = text.split_once('\n') else {
        return ReadyState::Blocked("Podman returned incomplete readiness information.".into());
    };
    if !supported_version(version) {
        return ReadyState::NeedsSetup;
    }
    let Ok(data) = serde_json::from_str::<serde_json::Value>(json) else {
        return ReadyState::Blocked(
            "Cannot read Podman status. Check the RunAnyRepo Ubuntu session and try again.".into(),
        );
    };
    let h = &data["host"];
    if h["serviceIsRemote"] != false
        || h["os"] != "linux"
        || h["security"]["rootless"] != true
        || h["security"]["seccompEnabled"] != true
    {
        return ReadyState::Blocked(
            "Podman must be local and rootless with seccomp enabled. No project was run.".into(),
        );
    }
    if h["cgroupManager"] != "systemd"
        || h["cgroupVersion"] != "v2"
        || !h["cgroupControllers"]
            .as_array()
            .is_some_and(|controllers| {
                ["cpu", "memory", "pids"]
                    .iter()
                    .all(|&name| controllers.iter().any(|v| v == name))
            })
    {
        return ReadyState::Blocked("RunAnyRepo needs systemd and cgroup v2 with CPU, memory and PID limits. Restart the dedicated Ubuntu session and check its systemd user session.".into());
    }
    ReadyState::Ready
}

fn linux_path(raw: &str) -> Result<&str, String> {
    let path = raw.trim_end_matches(['\r', '\n']);
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.chars().any(char::is_control)
        || path.split('/').any(|part| matches!(part, "." | ".."))
        || path.rsplit('/').next() != Some(RUN_HELPER)
    {
        return Err("WSL could not locate the installed Linux runner. Repair the MSI installation on a local drive.".into());
    }
    Ok(path)
}

fn arguments<'a>(url: &'a str, helper: Option<&'a str>) -> Result<Vec<&'a str>, String> {
    let url = validated_url(url)?;
    if let Some(path) = helper {
        Ok(vec![
            "/usr/bin/timeout",
            "--signal=INT",
            "--kill-after=30s",
            "640s",
            linux_path(path)?,
            "--pull",
            "--prepare-dependencies",
            url,
        ])
    } else {
        Ok(vec!["--plan", url])
    }
}

// Only constant, app-authored scripts ever reach /bin/sh. No URLs, filenames,
// project contents or values typed into the Windows GUI are interpolated.
const IDENTITY: &str = r#"set -eu
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
grep -qx 'ID=ubuntu' /etc/os-release && grep -Eq '^VERSION_ID="?26\.04"?$' /etc/os-release || exit 41
test "$(uname -m)" = x86_64 || exit 42
test "$(id -u)" != 0 || exit 43
test -s /etc/machine-id || exit 44
cat /etc/machine-id"#;

const PROBE: &str = r#"set -eu
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
test "$(id -u)" != 0 || exit 43
test "$(cat /proc/1/comm)" = systemd && test -f /sys/fs/cgroup/cgroup.controllers || exit 45
for f in podman curl newuidmap newgidmap timeout; do test -x "/usr/bin/$f" || exit 46; done
runtime=/run/user/$(id -u)
test -S "$runtime/bus" || exit 47
/usr/bin/podman --version
exec /usr/bin/env -i HOME="$HOME" PATH="$PATH" XDG_RUNTIME_DIR="$runtime" DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime/bus" /usr/bin/podman --remote=false --log-level=error info --format=json"#;

const INSTALL_PACKAGES: &str = r#"set -eu
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
test "$(id -u)" != 0 || exit 43
grep -qx 'ID=ubuntu' /etc/os-release && grep -Eq '^VERSION_ID="?26\.04"?$' /etc/os-release || exit 41
echo 'Run Any Repo: installing Podman and runtime support in your dedicated Ubuntu environment.'
echo 'Enter your Ubuntu password at the sudo prompt. The Windows app never receives it.'
sudo /usr/bin/apt-get update
sudo /usr/bin/apt-get install -y ca-certificates curl podman uidmap dbus-user-session crun fuse-overlayfs"#;

#[cfg(windows)]
pub use native::{check, run, setup};

#[cfg(windows)]
mod native {
    use super::*;
    use std::os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
        process::CommandExt,
    };
    use std::{
        env, fs,
        io::{self, Read, Write},
        path::{Path, PathBuf},
        process::{Command, Stdio},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::{
            SystemInformation::{GetSystemDirectoryW, IMAGE_FILE_MACHINE_AMD64},
            Threading::{
                GetCurrentProcess, GetExitCodeProcess, IsWow64Process2, WaitForSingleObject,
                CREATE_NEW_CONSOLE, CREATE_NO_WINDOW,
            },
        },
        UI::{
            Shell::{
                SHGetFolderPathW, ShellExecuteExW, CSIDL_LOCAL_APPDATA, SEE_MASK_NOASYNC,
                SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            },
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    };

    fn architecture() -> Result<(), String> {
        let (mut process, mut native) = (0, 0);
        // SAFETY: these are two valid out-parameters and a process pseudo-handle.
        let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) };
        if ok == 0 || native != IMAGE_FILE_MACHINE_AMD64 {
            return Err(
                "This release requires native Intel or AMD 64-bit Windows, not ARM or x86.".into(),
            );
        }
        Ok(())
    }

    fn wsl_exe() -> Result<PathBuf, String> {
        architecture()?;
        let mut dir = [0u16; 32768];
        // SAFETY: the buffer has the advertised length in UTF-16 code units.
        let n = unsafe { GetSystemDirectoryW(dir.as_mut_ptr(), dir.len() as u32) } as usize;
        if n == 0 || n >= dir.len() {
            return Err("Cannot locate Windows System32.".into());
        }
        let path = PathBuf::from(std::ffi::OsString::from_wide(&dir[..n])).join("wsl.exe");
        if !path.is_file() {
            return Err("This Windows installation has no wsl.exe. Install WSL from Microsoft and restart Windows. Preview still works without it.".into());
        }
        Ok(path)
    }

    fn sibling(name: &str) -> Result<PathBuf, String> {
        let helper = env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name(name);
        if !helper.is_absolute()
            || !helper
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.file_attributes() & 0x400 == 0)
        {
            return Err(format!(
                "Missing or invalid {name}. Repair Run Any Repo using the MSI installer."
            ));
        }
        Ok(helper)
    }

    fn record_path() -> Result<PathBuf, String> {
        let mut dir = [0u16; 260];
        // SAFETY: SHGetFolderPathW requires a MAX_PATH-sized output buffer.
        let hr = unsafe {
            SHGetFolderPathW(
                std::ptr::null_mut(),
                CSIDL_LOCAL_APPDATA as i32,
                std::ptr::null_mut(),
                0,
                dir.as_mut_ptr(),
            )
        };
        let n = dir.iter().position(|&c| c == 0).unwrap_or(0);
        if hr != 0 || n == 0 {
            return Err("Cannot locate the Windows user's local app data.".into());
        }
        Ok(PathBuf::from(std::ffi::OsString::from_wide(&dir[..n]))
            .join("RunAnyRepo")
            .join("ubuntu-26.04.instance"))
    }

    fn save_record(value: &str) -> Result<(), String> {
        let path = record_path()?;
        let dir = path.parent().ok_or("Invalid app data folder.")?;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        tmp.write_all(value.as_bytes()).map_err(|e| e.to_string())?;
        tmp.persist(path).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn record() -> Result<String, String> {
        let path = record_path()?;
        let err = "A distribution named RunAnyRepo already exists but this app could not verify ownership. No changes were made to it.";
        let meta = path.symlink_metadata().map_err(|_| err)?;
        if !meta.is_file() || meta.len() > 64 {
            return Err(err.into());
        }
        let text = fs::read_to_string(path).map_err(|_| err)?;
        if text != PROVISIONING && !machine_id(&text) {
            return Err(err.into());
        }
        Ok(text)
    }

    fn machine_id(id: &str) -> bool {
        id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()) && id.bytes().any(|c| c != b'0')
    }

    struct Output {
        code: i32,
        out: String,
        err: String,
    }
    impl Output {
        fn result(self, name: &str) -> Result<String, String> {
            let combined = format!("{}\n{}", self.err.trim(), self.out.trim_end())
                .trim()
                .to_owned();
            if self.code != 0 {
                Err(format!("{name} failed (exit {}).\n{combined}", self.code))
            } else if combined.is_empty() {
                Ok("Finished without output.".into())
            } else {
                Ok(combined)
            }
        }
    }

    // Two independent readers share one byte ceiling. The bounded channel also
    // bounds queued chunks even if the foreground UI thread is busy.
    fn drain(
        mut input: impl Read + Send + 'static,
        stream: usize,
        tx: mpsc::SyncSender<(usize, io::Result<Vec<u8>>)>,
    ) {
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match input.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send((stream, Ok(buf[..n].to_vec()))).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = tx.send((stream, Err(e)));
                        break;
                    }
                }
            }
        });
    }

    fn capture(mut cmd: Command, seconds: u64) -> Result<Output, String> {
        let mut child = cmd
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Could not start the installed helper: {e}"))?;
        let (tx, rx) = mpsc::sync_channel(8);
        drain(child.stdout.take().expect("piped stdout"), 0, tx.clone());
        drain(child.stderr.take().expect("piped stderr"), 1, tx);
        let mut bytes = [Vec::new(), Vec::new()];
        let deadline = Instant::now() + Duration::from_secs(seconds);
        let mut status = None;
        let mut closed = false;
        let result = loop {
            if Instant::now() >= deadline {
                break Err(format!(
                    "The helper exceeded its {seconds}-second time limit. Check WSL and try again."
                ));
            }
            if status.is_none() {
                match child.try_wait() {
                    Ok(exit) => status = exit,
                    Err(e) => break Err(format!("Could not read helper status: {e}")),
                }
            }
            if closed {
                if let Some(exit) = status {
                    break Ok(exit.code().unwrap_or(1));
                }
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            match rx.recv_timeout(Duration::from_millis(40)) {
                Ok((stream, Ok(chunk))) => {
                    if bytes[0].len() + bytes[1].len() + chunk.len() > OUTPUT_LIMIT {
                        break Err("The helper exceeded its 2 MiB output limit.".into());
                    }
                    bytes[stream].extend_from_slice(&chunk);
                }
                Ok((_, Err(e))) => break Err(format!("Could not read helper output: {e}")),
                Err(mpsc::RecvTimeoutError::Disconnected) => closed = true,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        if result.is_err() && status.is_none() {
            let _ = child.kill();
        }
        Ok(Output {
            code: result?,
            out: decode(&bytes[0]),
            err: decode(&bytes[1]),
        })
    }

    fn wsl(path: &Path) -> Command {
        let mut cmd = Command::new(path);
        cmd.current_dir(path.parent().expect("system directory"))
            .env_remove("WSLENV");
        cmd
    }

    fn guest(path: &Path, args: &[&str]) -> Command {
        let mut cmd = wsl(path);
        cmd.args(["--distribution", DISTRO, "--cd", "/", "--exec"])
            .args(args);
        cmd
    }

    fn script(path: &Path, source: &'static str) -> Result<Output, String> {
        capture(guest(path, &["/bin/sh", "-c", source]), 45)
    }

    fn management(path: &Path, args: &[&str]) -> Result<Output, String> {
        let mut cmd = wsl(path);
        cmd.args(args);
        capture(cmd, 20)
    }

    fn installed(path: &Path) -> Result<bool, String> {
        let listing = management(path, &["--list", "--verbose"])?;
        if listing.code != 0 {
            // No distros is also a nonzero status on some WSL versions. A new
            // --install never overwrites a registration with the same name.
            if record_path()?.exists() {
                return Err(RESTART.into());
            }
            return Ok(false);
        }
        registered(&listing.out)
    }

    fn identity(path: &Path) -> Result<String, String> {
        let result = script(path, IDENTITY)?;
        let msg=match result.code{
            0 if machine_id(result.out.trim())=>return Ok(result.out.trim().to_owned()),
            41=>"The RunAnyRepo instance is not Ubuntu 26.04. No changes were made.",
            42=>"The Linux runner requires a native x86-64 Ubuntu system.",
            43=>"Ubuntu must start as a regular user. Finish creating your non-root Ubuntu account and try again.",
            _=>"Cannot verify the dedicated Ubuntu instance. Finish its first launch and restart Windows if prompted.",
        };
        Err(msg.into())
    }

    fn inspect(path: &Path) -> Result<ReadyState, String> {
        if management(path, &["--version"])?.code != 0 || !installed(path)? {
            return Ok(ReadyState::NeedsWsl);
        }
        let owner = record()?;
        if owner == PROVISIONING {
            return Ok(ReadyState::NeedsSetup);
        }
        if identity(path)? != owner {
            return Err("The RunAnyRepo registration has changed. The app will not use or modify a different distribution.".into());
        }
        let probe = script(path, PROBE)?;
        match probe.code {
            0=>Ok(inspect_info(&probe.out)),
            46=>Ok(ReadyState::NeedsSetup),
            45|47=>Err("The dedicated Ubuntu instance needs a running systemd user session and cgroup v2. Save your work in that instance, restart Windows, and try again.".into()),
            _=>Err(format!("Rootless Podman is unavailable in RunAnyRepo. No project was run.\n{}",probe.err.trim().chars().take(500).collect::<String>())),
        }
    }

    pub fn check() -> ReadyState {
        wsl_exe()
            .and_then(|exe| inspect(&exe))
            .unwrap_or_else(ReadyState::Blocked)
    }

    // Only the fixed Windows feature install runs elevated. Distro registration,
    // normal execution and Ubuntu package management stay in the caller's account.
    fn enable_wsl(path: &Path) -> Result<(), String> {
        let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: windows_sys::core::w!("runas"),
            lpFile: file.as_ptr(),
            lpParameters: windows_sys::core::w!("--install --no-distribution"),
            nShow: SW_SHOWNORMAL,
            ..Default::default()
        };
        // SAFETY: the structure and all UTF-16 buffers are valid through the
        // synchronous call. Only the handle returned by ShellExecuteExW is used.
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            return Err(format!(
                "Windows did not approve or start WSL setup: {}",
                io::Error::last_os_error()
            ));
        }
        if info.hProcess.is_null() {
            return Err(RESTART.into());
        }
        let mut code = 1;
        // SAFETY: SEE_MASK_NOCLOSEPROCESS provided this owned process handle.
        let state = unsafe { WaitForSingleObject(info.hProcess, 15 * 60 * 1000) };
        let done =
            state == WAIT_OBJECT_0 && unsafe { GetExitCodeProcess(info.hProcess, &mut code) } != 0;
        unsafe {
            CloseHandle(info.hProcess);
        }
        if state == WAIT_TIMEOUT {
            return Err("WSL setup is still open. Finish it in Windows, then try again.".into());
        }
        if !done || code != 0 {
            return Err(RESTART.into());
        }
        Ok(())
    }

    fn console(mut cmd: Command, action: &str) -> Result<(), String> {
        // No redirected streams: OOBE and sudo read from the new user-visible
        // console, never from the application or an unattended input stream.
        let mut child = cmd
            .creation_flags(CREATE_NEW_CONSOLE)
            .spawn()
            .map_err(|e| format!("Cannot open {action}: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(1800);
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("{action} did not finish ({}). Restart Windows if requested, then click Run to retry.",status))
                };
            }
            if Instant::now() >= deadline {
                // Do not interrupt a package manager or Windows installation.
                return Err(format!("{action} is taking longer than expected. Finish the setup console, then click Run again."));
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    pub fn setup(state: ReadyState) -> Result<String, String> {
        if !matches!(state, ReadyState::NeedsWsl | ReadyState::NeedsSetup) {
            return Err("No installation was requested.".into());
        }
        let path = wsl_exe()?;
        // Recheck after confirmation. Never silently escalate a package-only
        // request to a Windows feature install if conditions have changed.
        match inspect(&path)? {
            ReadyState::Ready => return Ok("The isolated environment is ready.".into()),
            ReadyState::Blocked(reason) => return Err(reason),
            ReadyState::NeedsWsl if state != ReadyState::NeedsWsl => {
                return Err("WSL setup is required. Click Run again to review it.".into())
            }
            ReadyState::NeedsWsl => {
                if management(&path, &["--version"])?.code != 0 {
                    enable_wsl(&path)?;
                    if management(&path, &["--version"])?.code != 0 {
                        return Err(RESTART.into());
                    }
                }
                if installed(&path)? {
                    return Err(
                        "The WSL registration changed. Click Run to verify it again.".into(),
                    );
                }
                let help = management(&path, &["--help"])?;
                if help.code != 0
                    || !help.out.contains("--name")
                    || !help.out.contains("--no-launch")
                {
                    return Err("Update Windows Subsystem for Linux from Microsoft, then retry. This app needs support for named WSL 2 installations.".into());
                }
                let mut cmd = wsl(&path);
                cmd.args([
                    "--install",
                    UBUNTU,
                    "--name",
                    DISTRO,
                    "--version",
                    "2",
                    "--no-launch",
                ]);
                console(cmd, "Ubuntu 26.04 installation")?;
                if !installed(&path)? {
                    return Err(RESTART.into());
                }
                save_record(PROVISIONING)?;
            }
            ReadyState::NeedsSetup => {}
        }
        if record()? == PROVISIONING {
            let mut first = wsl(&path);
            first.args(["--distribution", DISTRO, "--cd", "/"]);
            console(
                first,
                "Ubuntu account setup (type exit after creating your account)",
            )?;
            save_record(&identity(&path)?)?;
        }
        match inspect(&path)? {
            ReadyState::Ready => return Ok("Ubuntu and rootless Podman are ready.".into()),
            ReadyState::NeedsSetup => {}
            ReadyState::Blocked(reason) => return Err(reason),
            ReadyState::NeedsWsl => return Err(RESTART.into()),
        }
        console(
            guest(&path, &["/bin/sh", "-c", INSTALL_PACKAGES]),
            "Ubuntu package setup",
        )?;
        match inspect(&path)? {
            ReadyState::Ready=>Ok("Ubuntu 26.04 and rootless Podman are ready.".into()),
            ReadyState::Blocked(reason)=>Err(reason),
            _=>Err("Setup is incomplete. Check Ubuntu's package installation and Podman 5.4+, then click Run again.".into()),
        }
    }

    pub fn run(url: &str, preview: bool) -> Result<String, String> {
        validated_url(url)?;
        architecture()?;
        if preview {
            let cli = sibling(PREVIEW_HELPER)?;
            let mut cmd = Command::new(&cli);
            cmd.current_dir(cli.parent().expect("installer folder"))
                .args(arguments(url, None)?);
            return capture(cmd, 180)?.result("Preview");
        }
        let path = wsl_exe()?;
        match inspect(&path)? {
            ReadyState::Ready => {}
            ReadyState::Blocked(reason) => return Err(reason),
            _ => return Err("RunAnyRepo is not ready. Click Run to review setup.".into()),
        }
        let helper = sibling(RUN_HELPER)?;
        let raw = helper
            .to_str()
            .ok_or("The installed runner path must be valid Unicode.")?;
        let local = raw.strip_prefix(r"\\?\").unwrap_or(raw);
        if local.as_bytes().get(1..3) != Some(b":\\") || !local.as_bytes()[0].is_ascii_alphabetic()
        {
            return Err(
                "Install Run Any Repo on a local Windows drive, not a network share.".into(),
            );
        }
        let mapped = capture(guest(&path, &["/usr/bin/wslpath", "-a", "-u", local]), 30)?;
        if mapped.code != 0 {
            return Err("Cannot map the installed runner into WSL. Check Windows drive mounting and repair the MSI if necessary.".into());
        }
        let args = arguments(url, Some(&mapped.out))?;
        let output = capture(guest(&path, &args), 700)?;
        output.result("Run")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_is_native_and_run_uses_fixed_linux_options() {
        let url = "https://github.com/example/hello.git";
        let helper = "/mnt/c/Program Files/Run Any Repo/run-any-repo-linux";
        assert_eq!(arguments(url, None).unwrap(), ["--plan", url]);
        assert_eq!(
            arguments(url, Some(helper)).unwrap(),
            [
                "/usr/bin/timeout",
                "--signal=INT",
                "--kill-after=30s",
                "640s",
                helper,
                "--pull",
                "--prepare-dependencies",
                url
            ]
        );
    }

    #[test]
    fn only_complete_public_github_repository_urls() {
        for url in [
            "https://github.com/owner/test",
            "https://github.com/test-org/Name.With.Dots/",
            "https://github.com/owner/test.git/",
        ] {
            assert_eq!(validated_url(url), Ok(url));
        }
        for url in [
            "",
            "example",
            "file:///local/project",
            "http://github.com/a/b",
            "https://github.com/a/b/tree/main",
            "https://github.com/a/b?q=1",
            "https://github.com/a/..",
            "https://example.org/a/b",
            "https://github.com/a/b\n",
        ] {
            assert!(validated_url(url).is_err(), "{url:?}");
        }
    }

    #[test]
    fn list_handles_utf16_and_localized_rows() {
        let text = "  NAME                   STATE           VERSION\r\n* Ubuntu                 Running         2\r\n  RunAnyRepo             En cours        2\r\n";
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(registered(&decode(&bytes)), Ok(true));
        assert_eq!(
            registered(&decode(&[&[0xff, 0xfe][..], &bytes].concat())),
            Ok(true)
        );
        assert!(!registered("  Ubuntu  Running  2\n  RunAnyRepoBackup  Stopped  2").unwrap());
        assert!(registered("* RunAnyRepo   Running  1").is_err());
        assert!(registered("RunAnyRepo Stopped unknown").is_err());
        assert_eq!(decode("output مرحبا".as_bytes()), "output مرحبا");
    }

    #[test]
    fn translated_path_must_be_one_absolute_helper_path() {
        assert_eq!(
            linux_path("/mnt/d/Apps/Repo/run-any-repo-linux\r\n").unwrap(),
            "/mnt/d/Apps/Repo/run-any-repo-linux"
        );
        for invalid in [
            "",
            "local/path",
            "/tmp/other",
            "/dir/../run-any-repo-linux",
            "/a\n/b/run-any-repo-linux",
        ] {
            assert!(linux_path(invalid).is_err());
        }
    }

    #[test]
    fn enforces_supported_podman_and_rootless_controller_requirements() {
        use serde_json::json;
        assert!(supported_version("podman version 5.4.0"));
        assert!(supported_version("podman version 6.1.0"));
        assert!(!supported_version("podman version 5.3.9"));
        let info = json!({"host":{"os":"linux","serviceIsRemote":false,
            "security":{"rootless":true,"seccompEnabled":true},
            "cgroupManager":"systemd","cgroupVersion":"v2",
            "cgroupControllers":["cpu","memory","pids"]}});
        assert_eq!(
            inspect_info(&format!("podman version 5.4.2\n{info}")),
            ReadyState::Ready
        );
        assert_eq!(
            inspect_info(&format!("podman version 4.9.1\n{info}")),
            ReadyState::NeedsSetup
        );
        for (key, value) in [
            ("/host/serviceIsRemote", json!(true)),
            ("/host/security/rootless", json!(false)),
            ("/host/security/seccompEnabled", json!(false)),
            ("/host/cgroupVersion", json!("v1")),
            ("/host/cgroupControllers", json!(["memory", "pids"])),
        ] {
            let mut bad = info.clone();
            *bad.pointer_mut(key).unwrap() = value;
            assert!(matches!(
                inspect_info(&format!("podman version 5.4.2\n{bad}")),
                ReadyState::Blocked(_)
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn fixed_ubuntu_commands_are_valid_posix_shell() {
        for script in [IDENTITY, PROBE, INSTALL_PACKAGES] {
            let status = std::process::Command::new("/bin/sh")
                .env_clear()
                .args(["-n", "-c", script])
                .status()
                .unwrap();
            assert!(status.success());
        }
    }
}
