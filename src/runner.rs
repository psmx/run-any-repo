//! Offline execution in a local, rootless Podman container. No host fallback.
use crate::detect::Plan;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

static CANCELLED: AtomicBool = AtomicBool::new(false);

pub fn cancel() {
    CANCELLED.store(true, Ordering::Relaxed);
}

pub fn reset_cancel() {
    CANCELLED.store(false, Ordering::Relaxed);
}

pub fn is_cancelled() -> bool {
    CANCELLED.load(Ordering::Relaxed)
}

#[derive(Debug, PartialEq, Eq)]
pub struct RunResult {
    pub returncode: i32,
    pub output: String,
    pub timed_out: bool,
}

// Accept named, qualified registries only, not Podman transport prefixes,
// command options, local filesystem paths, or ambiguous registry aliases.
pub fn validate_image(target: &str) -> Result<(), String> {
    let invalid = || {
        "Use a trusted, fully qualified image, e.g. docker.io/library/python:3.12-slim or REGISTRY/NAME@sha256:DIGEST.".to_string()
    };
    if target.len() > 512 || !target.is_ascii() {
        return Err(invalid());
    }
    let path = if let Some((path, hash)) = target.split_once("@sha256:") {
        if hash.len() != 64
            || !hash
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(invalid());
        }
        path
    } else {
        let (path, tag) = target.rsplit_once(':').ok_or_else(invalid)?;
        if tag.is_empty()
            || tag.len() > 128
            || tag.starts_with(['-', '.'])
            || !tag
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        {
            return Err(invalid());
        }
        path
    };
    let (registry, repo) = path.split_once('/').ok_or_else(invalid)?;
    let host = if let Some((host, port)) = registry.split_once(':') {
        if !port.bytes().all(|c| c.is_ascii_digit()) || port.parse::<u16>().unwrap_or(0) == 0 {
            return Err(invalid());
        }
        host
    } else {
        registry
    };
    let valid = |s: &str, allowed: &[u8]| {
        !s.is_empty()
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.as_bytes()[s.len() - 1].is_ascii_alphanumeric()
            && s.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || allowed.contains(&c))
    };
    if host != "localhost" && !host.contains('.')
        || !host.split('.').all(|part| valid(part, b"-"))
        || !repo.split('/').all(|part| valid(part, b"._-"))
    {
        return Err(invalid());
    }
    Ok(())
}

pub fn run(
    root: &Path,
    plan: &Plan,
    timeout: u64,
    pull: bool,
    image: Option<&str>,
    prepare_dependencies: bool,
) -> Result<RunResult, String> {
    let target = image.unwrap_or(&plan.image);
    validate_image(target)?;
    if !(1..=300).contains(&timeout) {
        return Err("Timeout must be between 1 and 300 seconds.".into());
    }
    if plan
        .argv
        .first()
        .is_none_or(|s| s.trim().is_empty() || s.starts_with('-'))
        || plan.argv.len() > 128
        || plan.argv.iter().any(|s| s.contains('\0'))
        || plan.argv.iter().map(String::len).sum::<usize>() > 16_384
    {
        return Err("Invalid or excessive command arguments.".into());
    }
    if is_cancelled() {
        return Err("Execution interrupted.".into());
    }
    #[cfg(target_os = "linux")]
    {
        let source = linux::snapshot(root)?;
        linux::Engine::local()?.launch(
            source,
            plan,
            timeout,
            pull,
            target,
            prepare_dependencies && image.is_none(),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root, pull, prepare_dependencies);
        Err("Execution requires local rootless Podman on Linux or WSL2. Use --plan to inspect without running.".into())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::fs;
    use std::io::{self, Read};
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    const OUTPUT_LIMIT: usize = 1024 * 1024;
    const BIN_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin";
    const RESOURCE_ERROR: &str = "Requires local rootless Linux Podman with seccomp and systemd cgroup v2 delegation for CPU, memory, and PIDs.";
    // This fixed script runs inside the trusted image. Only positional arguments
    // contain project commands. Verify real ceilings before loading the project,
    // even when Podman only warns that a controller isn't delegated.
    const BOOTSTRAP: &str = r#"set -eu
limits_ok() {
    read -r quota period < /sys/fs/cgroup/cpu.max &&
    read -r memory < /sys/fs/cgroup/memory.max &&
    read -r pids < /sys/fs/cgroup/pids.max &&
    [ "$quota" -gt 0 ] && [ "$quota" -le "$period" ] &&
    [ "$memory" -gt 0 ] && [ "$memory" -le 805306368 ] &&
    [ "$pids" -gt 0 ] && [ "$pids" -le 128 ]
}
if ! limits_ok; then
    echo 'Container resource limits unavailable; check cgroup v2 delegation.' >&2
    exit 125
fi
umask 077
mkdir /tmp/home /tmp/project
if [ "${RAR_PYTHON_WHEELS:-}" = 1 ]; then
    export PIP_CONFIG_FILE=/dev/null
    python -I -m pip --isolated --disable-pip-version-check install --no-index --no-cache-dir \
        --only-binary=:all: --require-hashes --find-links=/wheels \
        --target /tmp/dependencies -r /wheels/requirements.txt || {
            echo 'Offline Python dependency install failed. Pin every required dependency in requirements.txt.' >&2
            exit 125
        }
    export PYTHONPATH=/tmp/dependencies
fi
cp -R /src/. /tmp/project/
cd /tmp/project
exec "$@"
"#;

    fn io_error(e: io::Error) -> String {
        format!("Local Podman operation failed: {e}")
    }

    /// Restrict the SELinux relabel and bind mount to a disposable checkout.
    pub(super) fn snapshot(root: &Path) -> Result<&str, String> {
        let invalid = || "Expected a private staged project from checkout().".to_string();
        let path = root.to_str().ok_or_else(invalid)?;
        let parent = root.parent().ok_or_else(invalid)?;
        let meta = parent.symlink_metadata().map_err(io_error)?;
        if root.file_name().and_then(|s| s.to_str()) != Some("project")
            || !parent
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("run-any-repo-"))
            || parent.parent()
                != Some(
                    std::env::temp_dir()
                        .canonicalize()
                        .map_err(io_error)?
                        .as_path(),
                )
            || !meta.is_dir()
            || meta.mode() & 0o077 != 0
            || !root.symlink_metadata().map_err(io_error)?.is_dir()
            || !root.is_absolute()
            || path.contains([',', '"', ':', '\n', '\r'])
        {
            return Err(invalid());
        }
        Ok(path)
    }

    fn preflight(data: &str) -> Result<(), String> {
        let info: serde_json::Value =
            serde_json::from_str(data).map_err(|_| RESOURCE_ERROR.to_string())?;
        let host = &info["host"];
        let controllers = host["cgroupControllers"]
            .as_array()
            .ok_or_else(|| RESOURCE_ERROR.to_string())?;
        if host["os"] != "linux"
            || host["serviceIsRemote"] != false
            || host["security"]["rootless"] != true
            || host["security"]["seccompEnabled"] != true
            || host["cgroupVersion"] != "v2"
            || host["cgroupManager"] != "systemd"
            || !["cpu", "memory", "pids"]
                .iter()
                .all(|&c| controllers.iter().any(|entry| entry == c))
        {
            return Err(RESOURCE_ERROR.into());
        }
        Ok(())
    }

    // Use one nonblocking channel for both streams to avoid deadlocking on
    // either stream, unbounded buffering, or waiting for a final newline.
    fn execute(
        mut command: Command,
        timeout: Duration,
        cancellable: bool,
    ) -> Result<RunResult, String> {
        if cancellable && is_cancelled() {
            return Err("Execution interrupted.".into());
        }
        let (mut reader, writer) = UnixStream::pair().map_err(io_error)?;
        reader.set_nonblocking(true).map_err(io_error)?;
        let copy = writer.try_clone().map_err(io_error)?;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .stderr(Stdio::from(OwnedFd::from(copy)))
            .process_group(0)
            .spawn()
            .map_err(io_error)?;
        drop(command);
        let start = Instant::now();
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 16_384];
        let mut status = None;
        let (returncode, timed_out) = loop {
            if (cancellable && is_cancelled()) || start.elapsed() >= timeout {
                if status.is_none() {
                    stop(&mut child)?;
                }
                if cancellable && is_cancelled() {
                    bytes.extend_from_slice(b"\n[Interrupted.]\n");
                    break (130, false);
                }
                break (124, true);
            }
            match reader.read(&mut chunk) {
                Ok(n) if n > 0 => {
                    let room = OUTPUT_LIMIT - bytes.len();
                    bytes.extend_from_slice(&chunk[..n.min(room)]);
                    if n > room {
                        if status.is_none() {
                            stop(&mut child)?;
                        }
                        bytes.extend_from_slice(b"\n[Stopped: output exceeded 1 MiB.]\n");
                        break (125, false);
                    }
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if status.is_none() {
                        stop(&mut child)?;
                    }
                    return Err(io_error(e));
                }
            }
            if let Some(code) = status {
                break (code, false);
            }
            match child.try_wait() {
                Ok(Some(code)) => {
                    // Drain once more in case bytes arrived just before exit.
                    status = Some(
                        code.code()
                            .unwrap_or_else(|| 128 + code.signal().unwrap_or(1)),
                    );
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => {
                    stop(&mut child)?;
                    return Err(io_error(e));
                }
            }
        };
        Ok(RunResult {
            returncode,
            output: String::from_utf8_lossy(&bytes).into_owned(),
            timed_out,
        })
    }

    fn stop(child: &mut Child) -> Result<(), String> {
        if child.try_wait().map_err(io_error)?.is_some() {
            return Ok(());
        }
        // SAFETY: process_group(0) made this unreaped child its own process
        // group leader. Its PID can't be reused until this process reaps it.
        unsafe {
            libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while child.try_wait().map_err(io_error)?.is_none() {
            if Instant::now() >= deadline {
                return Err("Podman client did not stop within 3 seconds.".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    fn checked(
        cmd: Command,
        seconds: u64,
        action: &str,
        cancellable: bool,
    ) -> Result<String, String> {
        let result = execute(cmd, Duration::from_secs(seconds), cancellable)?;
        if result.timed_out {
            return Err(format!("Podman {action} timed out after {seconds}s."));
        }
        if result.returncode != 0 {
            let detail: String = result.output.trim().chars().take(1500).collect();
            return Err(format!("Podman {action} failed: {detail}"));
        }
        Ok(result.output)
    }

    pub(super) struct Engine {
        binary: PathBuf,
        home: tempfile::TempDir,
        runtime: PathBuf,
        data: PathBuf,
    }

    impl Engine {
        pub(super) fn local() -> Result<Self, String> {
            let binary = BIN_PATH
                .split(':')
                .map(|dir| Path::new(dir).join("podman"))
                .find(|path| path.is_file())
                .ok_or_else(|| {
                    "Install local rootless Podman, or use --plan without execution.".to_string()
                })?;
            // SAFETY: these two libc accessors take no arguments and cannot fail.
            let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
            if uid == 0 || uid != euid {
                return Err(
                    "Run as a regular user with rootless Podman, not as root or sudo.".into(),
                );
            }
            let runtime = PathBuf::from(format!("/run/user/{uid}"));
            if !runtime
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
            {
                return Err(
                    "Rootless Podman needs a private /run/user/<uid> systemd session.".into(),
                );
            }
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| {
                    p.is_absolute() && p.metadata().is_ok_and(|m| m.is_dir() && m.uid() == uid)
                })
                .ok_or_else(|| {
                    "A regular user home is required for the Podman image cache.".to_string()
                })?;
            Self::prepare(binary, runtime, home.join(".local/share")).map_err(io_error)
        }

        fn prepare(binary: PathBuf, runtime: PathBuf, data: PathBuf) -> io::Result<Self> {
            let home = tempfile::Builder::new()
                .prefix("rar-engine-")
                .rand_bytes(20)
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(std::env::temp_dir().canonicalize()?)?;
            let config = home.path().join(".config/containers");
            fs::create_dir_all(&config)?;
            fs::create_dir(home.path().join("hooks"))?;
            // Block implicit home configuration and automatic subscription
            // credential mounts. Explicit pulls are anonymous as well.
            fs::write(config.join("containers.conf"), "")?;
            fs::write(config.join("mounts.conf"), "")?;
            fs::write(home.path().join("auth.json"), r#"{"auths":{}}"#)?;
            Ok(Self {
                binary,
                home,
                runtime,
                data,
            })
        }

        fn command(&self, verb: &str) -> Command {
            let home = self.home.path();
            let mut cmd = Command::new(&self.binary);
            cmd.current_dir("/")
                .env_clear()
                .env("PATH", BIN_PATH)
                .env("HOME", home)
                .env("XDG_RUNTIME_DIR", &self.runtime)
                .env("XDG_DATA_HOME", &self.data)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env(
                    "DBUS_SESSION_BUS_ADDRESS",
                    format!("unix:path={}/bus", self.runtime.display()),
                )
                .env(
                    "CONTAINERS_CONF",
                    home.join(".config/containers/containers.conf"),
                )
                .env("REGISTRY_AUTH_FILE", home.join("auth.json"))
                .args(["--remote=false", "--log-level=error"])
                .arg(format!("--hooks-dir={}/hooks", home.display()))
                .arg(verb);
            cmd
        }

        fn run_cmd(
            &self,
            name: &str,
            source: &str,
            plan: &Plan,
            timeout: u64,
            target: &str,
            wheels: Option<&str>,
        ) -> Command {
            let mut cmd = self.command("run");
            cmd.arg("--rm").arg(format!("--name={name}")).args([
                "--pull=never",
                "--network=none",
                "--no-hosts",
                "--http-proxy=false",
                "--hostname=repo",
                "--pid=private",
                "--ipc=private",
                "--uts=private",
                "--cgroupns=private",
                "--userns=keep-id:uid=10001,gid=10001",
                "--user=10001:10001",
                "--passwd=false",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--no-healthcheck",
                "--read-only",
                "--read-only-tmpfs=false",
                "--image-volume=ignore",
                "--tmpfs=/tmp:rw,exec,nosuid,nodev,size=384m,mode=1777",
                "--cpus=1",
                "--memory=768m",
                "--memory-swap=1024m",
                "--pids-limit=128",
                "--ulimit=nofile=1024:1024",
                "--ulimit=core=0:0",
                "--log-driver=none",
                "--stop-timeout=1",
                "--systemd=false",
                "--env=HOME=/tmp/home",
                "--env=TMPDIR=/tmp",
                "--workdir=/",
                "--entrypoint=/bin/sh",
            ]);
            if plan.runtime == "rust" && target == plan.image {
                cmd.arg("--env=CARGO_HOME=/tmp/home/.cargo");
            }
            if let Some(wheels) = wheels {
                cmd.arg("--env=RAR_PYTHON_WHEELS=1").arg(format!(
                    "--mount=type=bind,src={wheels},dst=/wheels,ro=true,bind-nonrecursive,relabel=private"
                ));
            }
            cmd.arg(format!(
                "--mount=type=bind,src={source},dst=/src,ro=true,bind-nonrecursive,relabel=private"
            ))
            // Backstop on abrupt client exit. The foreground deadline is stricter.
            .arg(format!("--timeout={}", timeout + 2))
            .args([target, "-c", BOOTSTRAP, "run-any-repo"])
            .args(&plan.argv);
            cmd
        }

        fn cleanup(&self, name: &str) -> Result<(), String> {
            // --rm covers normal completion. On an interrupted or failed client
            // also remove by unique name, retrying a race with automatic removal.
            let remove = || {
                let mut cmd = self.command("rm");
                cmd.args(["--force", "--ignore", "--time=0", name]);
                checked(cmd, 10, "cleanup", false)
            };
            remove()
                .or_else(|_| remove())
                .map(|_| ())
                .map_err(|e| format!("Could not confirm cleanup of {name}: {e}"))
        }

        pub(super) fn launch(
            &self,
            source: &str,
            plan: &Plan,
            timeout: u64,
            pull: bool,
            target: &str,
            prepare_dependencies: bool,
        ) -> Result<RunResult, String> {
            let mut info = self.command("info");
            info.arg("--format=json");
            preflight(&checked(info, 15, "preflight", true)?)?;
            let mut image = self.command("image");
            image.args(["exists", target]);
            let cached = execute(image, Duration::from_secs(15), true)?;
            match (cached.returncode, cached.timed_out, pull) {
                (0, false, _) => {}
                (1, false, true) => {
                    let mut cmd = self.command("pull");
                    cmd.args(["--quiet", "--tls-verify=true", "--authfile"])
                        .arg(self.home.path().join("auth.json"))
                        .arg(target);
                    checked(cmd, 180, "image pull", true)?;
                }
                (1, false, false) => {
                    return Err(format!("The runtime image {target} is not cached. Allow an image download to continue."));
                }
                (130, _, _) => return Err("Execution interrupted.".into()),
                (_, true, _) => return Err("Checking the local runtime image timed out.".into()),
                _ => {
                    return Err(format!(
                        "Could not check the local runtime image: {}",
                        cached.output.chars().take(1500).collect::<String>()
                    ))
                }
            }
            if is_cancelled() {
                return Err("Execution interrupted.".into());
            }
            let wheelhouse = if prepare_dependencies && plan.runtime == "python" {
                crate::dependencies::prepare_python(Path::new(source))?
            } else {
                None
            };
            let wheels = wheelhouse.as_ref().map(|dir| dir.path().join("wheels"));
            let wheels = wheels
                .as_deref()
                .map(|dir| {
                    dir.to_str()
                        .filter(|path| !path.contains([',', '"', ':', '\n', '\r']))
                        .ok_or_else(|| "The wheelhouse path cannot safely be mounted.".to_string())
                })
                .transpose()?;
            let id = self
                .home
                .path()
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| "Invalid temporary name.".to_string())?;
            let name = format!("run-any-repo-{id}");
            let cmd = self.run_cmd(&name, source, plan, timeout, target, wheels);
            let result = execute(cmd, Duration::from_secs(timeout), true);
            self.cleanup(&name)?;
            result
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;
        use std::os::unix::fs::symlink;

        fn plan() -> Plan {
            Plan {
                runtime: "python".into(),
                image: "docker.io/library/python:3.12-slim".into(),
                argv: vec!["python".into(), "a b.py".into(), "$HOME".into()],
                reason: "test".into(),
            }
        }

        fn sample_info() -> serde_json::Value {
            json!({"host":{"os":"linux","serviceIsRemote":false,
                "security":{"rootless":true,"seccompEnabled":true},
                "cgroupManager":"systemd","cgroupVersion":"v2",
                "cgroupControllers":["memory", "cpu", "pids"]}})
        }

        #[test]
        fn refuses_unknown_remote_rootful_and_missing_controllers() {
            let info = sample_info();
            assert_eq!(preflight(&info.to_string()), Ok(()));
            assert!(preflight("not valid JSON").is_err());
            for (key, replacement) in [
                ("/host/serviceIsRemote", json!(true)),
                ("/host/security/rootless", json!(false)),
                ("/host/security/seccompEnabled", json!(false)),
                ("/host/cgroupControllers", json!(["memory", "pids"])),
                ("/host/cgroupManager", json!("cgroupfs")),
                ("/host/cgroupVersion", json!("v1")),
                ("/host/os", json!(null)),
            ] {
                let mut broken = info.clone();
                *broken.pointer_mut(key).unwrap() = replacement;
                assert!(preflight(&broken.to_string()).is_err(), "{key}");
            }
        }

        #[test]
        fn curated_environment_and_exact_isolation_flags() {
            let engine = Engine::prepare(
                "/usr/bin/podman".into(),
                "/run/user/1000".into(),
                "/example/data".into(),
            )
            .unwrap();
            let plan = plan();
            let cmd = engine.run_cmd("job", "/tmp/staged", &plan, 5, &plan.image, None);
            let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
            for flag in [
                "--remote=false", "--pull=never", "--network=none", "--http-proxy=false",
                "--no-healthcheck", "--read-only", "--read-only-tmpfs=false", "--image-volume=ignore",
                "--user=10001:10001", "--userns=keep-id:uid=10001,gid=10001",
                "--cap-drop=ALL", "--security-opt=no-new-privileges", "--pid=private",
                "--cpus=1", "--memory=768m", "--pids-limit=128", "--timeout=7", "--rm",
                "--mount=type=bind,src=/tmp/staged,dst=/src,ro=true,bind-nonrecursive,relabel=private",
            ] {
                assert!(args.contains(&flag), "missing {flag}");
            }
            assert_eq!(&args[args.len() - 3..], ["python", "a b.py", "$HOME"]);
            assert!(!BOOTSTRAP.contains("a b.py"));
            assert_eq!(args.iter().filter(|s| s.starts_with("--mount=")).count(), 1);
            let keys: Vec<_> = cmd.get_envs().map(|(k, _)| k.to_str().unwrap()).collect();
            for key in [
                "CONTAINER_HOST",
                "CONTAINER_CONNECTION",
                "SSH_AUTH_SOCK",
                "HTTPS_PROXY",
                "DOCKER_HOST",
            ] {
                assert!(!keys.contains(&key));
            }
            assert_eq!(
                fs::read(engine.home.path().join(".config/containers/mounts.conf")).unwrap(),
                b""
            );
            assert_eq!(engine.home.path().metadata().unwrap().mode() & 0o077, 0);
        }

        #[test]
        fn only_mount_private_checkout_not_a_link() {
            let tmp = tempfile::Builder::new()
                .prefix("run-any-repo-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap();
            let temp = tmp.path().canonicalize().unwrap();
            let root = temp.join("project");
            fs::create_dir(&root).unwrap();
            assert_eq!(snapshot(&root).unwrap(), root.to_str().unwrap());
            assert!(snapshot(&temp).is_err());
            fs::remove_dir(&root).unwrap();
            symlink(&temp, &root).unwrap();
            assert!(snapshot(&root).is_err());
        }

        #[test]
        fn fixed_container_bootstrap_is_valid_posix_shell() {
            assert!(Command::new("/bin/sh")
                .env_clear()
                .args(["-n", "-c", BOOTSTRAP])
                .status()
                .unwrap()
                .success());
        }

        #[test]
        fn bootstrap_requires_real_bounded_controller_values() {
            // Run only the static resource-checking function, against sample
            // text files. Never run a project or the workspace setup here.
            let dir = tempfile::tempdir().unwrap();
            let (check, _) = BOOTSTRAP.split_once("if ! limits_ok").unwrap();
            let script = format!("{}\nlimits_ok", check.replace("/sys/fs/cgroup/", "./"));
            for (cpu, memory, pids, valid) in [
                ("100000 100000", "805306368", "128", true),
                ("50000 100000", "536870912", "100", true),
                ("max 100000", "805306368", "128", false),
                ("200000 100000", "805306368", "128", false),
                ("100000 100000", "max", "128", false),
                ("100000 100000", "805306368", "129", false),
            ] {
                for (file, value) in [("cpu.max", cpu), ("memory.max", memory), ("pids.max", pids)]
                {
                    fs::write(dir.path().join(file), format!("{value}\n")).unwrap();
                }
                let status = Command::new("/bin/sh")
                    .env_clear()
                    .current_dir(dir.path())
                    .args(["-c", &script])
                    .stderr(Stdio::null())
                    .status()
                    .unwrap();
                assert_eq!(status.success(), valid, "{cpu}, {memory}, {pids}");
            }
        }

        #[test]
        fn process_preserves_both_streams_and_status() {
            let mut cmd = Command::new("/bin/sh");
            cmd.env_clear()
                .args(["-c", "printf 'hello'; printf ' مرحبا' >&2; exit 23"]);
            let result = execute(cmd, Duration::from_secs(2), false).unwrap();
            assert_eq!(result.output, "hello مرحبا");
            assert_eq!(result.returncode, 23);
            assert!(!result.timed_out);
        }

        #[test]
        fn process_stops_at_output_and_time_limits() {
            let mut cmd = Command::new("/usr/bin/head");
            cmd.env_clear().args(["-c", "1060000", "/dev/zero"]);
            let result = execute(cmd, Duration::from_secs(3), false).unwrap();
            assert_eq!(result.returncode, 125);
            assert!(result.output.len() < OUTPUT_LIMIT + 100);
            assert!(result.output.ends_with("1 MiB.]\n"));
            let mut cmd = Command::new("/bin/sh");
            cmd.env_clear()
                .args(["-c", "exec 1>&- 2>&-; exec /bin/sleep 4"]);
            let result = execute(cmd, Duration::from_millis(80), false).unwrap();
            assert_eq!(result.returncode, 124);
            assert!(result.timed_out);
        }

        // This tiny executable is only a protocol fixture. It never loads
        // project code and cannot be selected by the production engine.
        fn fixture() -> Engine {
            let mut engine =
                Engine::prepare("/unused".into(), "/example".into(), "/example".into()).unwrap();
            engine.binary = engine.home.path().join("fake-podman");
            fs::write(engine.home.path().join("info"), sample_info().to_string()).unwrap();
            fs::write(
                &engine.binary,
                r#"#!/bin/sh
set -eu
printf '%s\n' "$4" >> "$HOME/events"
case "$4" in
  info) /bin/cat "$HOME/info" ;;
  image) test "$5" = exists; test ! -f "$HOME/no-image" ;;
  pull) test -s "$HOME/auth.json"; /bin/rm -f "$HOME/no-image" ;;
  run) printf '%s\n' "$6" > "$HOME/name"
       if [ -f "$HOME/slow" ]; then exec /bin/sleep 5; fi
       printf 'fixture only'; exit 9 ;;
  rm) test ! -f "$HOME/fail-cleanup"
      test "--name=$8" = "$(/bin/cat "$HOME/name")" ;;
  *) exit 99 ;;
esac
"#,
            )
            .unwrap();
            fs::set_permissions(&engine.binary, fs::Permissions::from_mode(0o700)).unwrap();
            engine
        }

        #[test]
        fn protocol_removes_named_job_on_nonzero_exit_and_timeout() {
            let engine = fixture();
            let p = plan();
            let events = engine.home.path().join("events");
            let result = engine
                .launch("/tmp/staged", &p, 3, false, &p.image, false)
                .unwrap();
            assert_eq!(result.output, "fixture only");
            assert_eq!(result.returncode, 9);
            assert_eq!(
                fs::read_to_string(&events).unwrap(),
                "info\nimage\nrun\nrm\n"
            );
            fs::write(engine.home.path().join("slow"), "").unwrap();
            fs::write(engine.home.path().join("no-image"), "").unwrap();
            let result = engine
                .launch("/tmp/staged", &p, 1, true, &p.image, false)
                .unwrap();
            assert_eq!(result.returncode, 124);
            assert!(result.timed_out);
            assert_eq!(
                fs::read_to_string(events).unwrap(),
                "info\nimage\nrun\nrm\ninfo\nimage\npull\nrun\nrm\n"
            );
        }

        #[test]
        fn protocol_stops_before_pull_and_run_on_bad_preflight() {
            let engine = fixture();
            fs::write(engine.home.path().join("info"), "{}").unwrap();
            let p = plan();
            assert!(engine
                .launch("/tmp/staged", &p, 1, true, &p.image, false)
                .is_err());
            assert_eq!(
                fs::read_to_string(engine.home.path().join("events")).unwrap(),
                "info\n"
            );
        }

        #[test]
        fn protocol_retries_and_reports_cleanup_failure() {
            let engine = fixture();
            fs::write(engine.home.path().join("fail-cleanup"), "").unwrap();
            let p = plan();
            let err = engine
                .launch("/tmp/staged", &p, 3, false, &p.image, false)
                .unwrap_err();
            assert!(err.contains("Could not confirm cleanup of run-any-repo-"));
            assert_eq!(
                fs::read_to_string(engine.home.path().join("events")).unwrap(),
                "info\nimage\nrun\nrm\nrm\n"
            );
        }

        #[test]
        fn only_downloads_a_missing_image_when_allowed() {
            let engine = fixture();
            let p = plan();
            let events = engine.home.path().join("events");
            engine
                .launch("/tmp/staged", &p, 3, true, &p.image, false)
                .unwrap();
            assert_eq!(
                fs::read_to_string(&events).unwrap(),
                "info\nimage\nrun\nrm\n"
            );
            fs::write(engine.home.path().join("no-image"), "").unwrap();
            let error = engine
                .launch("/tmp/staged", &p, 3, false, &p.image, false)
                .unwrap_err();
            assert!(error.contains("is not cached"));
            assert_eq!(
                fs::read_to_string(events).unwrap(),
                "info\nimage\nrun\nrm\ninfo\nimage\n"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_qualified_tagged_or_pinned_image_names() {
        for image in [
            "docker.io/library/python:3.12-slim",
            "docker.io/library/node:22-bookworm-slim",
            "localhost/test:dev",
            "my.registry:5555/project/name:v1.0",
        ] {
            assert_eq!(validate_image(image), Ok(()));
        }
        assert!(validate_image(&format!("ghcr.io/user/app@sha256:{}", "a".repeat(64))).is_ok());
        for image in [
            "python:3",
            "--bad",
            "foo.io/bar",
            "docker://acme.io/pkg:test",
            "oci:/tmp/image:tag",
            "docker.io/library/app@sha256:123",
            "user:password@acme.io/app:v1",
            "registry.io/../app:v1",
            "registry.io/a:bad tag",
        ] {
            assert!(validate_image(image).is_err(), "{image}");
        }
    }
}
