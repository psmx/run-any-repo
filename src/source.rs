//! Stage data, never run Git, hooks, source code or archive-provided commands.
use flate2::read::MultiGzDecoder;
use std::env;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

const DOWNLOAD_LIMIT: u64 = 64 * 1024 * 1024;
const SIZE_LIMIT: u64 = 256 * 1024 * 1024;
const ENTRY_LIMIT: usize = 24_000;
const TAR_LIMIT: u64 = SIZE_LIMIT + (ENTRY_LIMIT as u64) * 1024 + 10_240;
const PATH_LIMIT: usize = 1024;
const DEPTH_LIMIT: usize = 40;

#[derive(Debug)]
pub struct Checkout {
    // Keep this handle alive until the caller has finished with the snapshot.
    _temp: TempDir,
    root: PathBuf,
}

impl Checkout {
    pub fn path(&self) -> &Path {
        &self.root
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn check_cancelled() -> io::Result<()> {
    if crate::runner::is_cancelled() {
        // io::copy retries ErrorKind::Interrupted; report cancellation as a final error.
        return Err(io::Error::other("Staging interrupted."));
    }
    Ok(())
}

struct Cancellable<R>(R);

impl<R: Read> Read for Cancellable<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        check_cancelled()?;
        self.0.read(buf)
    }
}

fn github_url(source: &str, reference: Option<&str>) -> io::Result<String> {
    const PREFIX: &str = "https://github.com/";
    const BAD_URL: &str =
        "Use a public https://github.com/owner/repo URL and pass the branch as --ref.";
    if !source
        .get(..PREFIX.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(PREFIX))
    {
        return Err(invalid(BAD_URL));
    }
    let rest = &source[PREFIX.len()..];
    let (owner, repo) = rest
        .strip_suffix('/')
        .unwrap_or(rest)
        .split_once('/')
        .ok_or_else(|| invalid(BAD_URL))?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let ordinary = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    if !(1..=39).contains(&owner.len())
        || !owner.as_bytes()[0].is_ascii_alphanumeric()
        || !owner.as_bytes()[owner.len() - 1].is_ascii_alphanumeric()
        || !owner.bytes().all(ordinary)
        || !(1..=100).contains(&repo.len())
        || matches!(repo, "." | "..")
        || !repo.bytes().all(|b| ordinary(b) || b == b'.')
    {
        return Err(invalid(BAD_URL));
    }
    let rev = reference.unwrap_or("HEAD");
    if rev.len() > 200
        || rev.starts_with('-')
        || rev == "@"
        || rev.contains("..")
        || rev
            .split('/')
            .any(|s| s.is_empty() || s.starts_with('.') || s.ends_with('.') || s.ends_with(".lock"))
        || !rev
            .bytes()
            .all(|b| ordinary(b) || matches!(b, b'.' | b'/' | b'+' | b'@'))
    {
        return Err(invalid(
            "Invalid GitHub ref. Provide a commit, branch or tag.",
        ));
    }
    Ok(format!(
        "https://codeload.github.com/{owner}/{repo}/tar.gz/{rev}"
    ))
}

fn curl_path() -> io::Result<PathBuf> {
    // Do not locate a helper executable in the caller's project or current directory.
    #[cfg(windows)]
    let paths =
        [
            PathBuf::from(env::var_os("SystemRoot").ok_or_else(|| invalid("SystemRoot not set."))?)
                .join("System32")
                .join("curl.exe"),
        ];
    #[cfg(not(windows))]
    let paths = [
        "/usr/bin/curl",
        "/bin/curl",
        "/usr/local/bin/curl",
        "/opt/homebrew/bin/curl",
    ]
    .map(PathBuf::from);
    paths
        .into_iter()
        .find(|path| path.is_absolute() && path.is_file())
        .ok_or_else(|| invalid("Install curl to download public GitHub snapshots."))
}

fn download(url: &str, private_dir: &Path) -> io::Result<File> {
    check_cancelled()?;
    let mut archive = tempfile::tempfile_in(private_dir)?;
    // --disable MUST be the first argument. No curlrc, credentials, shell or redirects.
    // Also bound stdout ourselves: older curl releases only check Content-Length.
    let mut child = Command::new(curl_path()?)
        .current_dir(private_dir)
        .args([
            "--disable",
            "--silent",
            "--fail",
            "--globoff",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--location",
            "--max-redirs",
            "0",
            "--connect-timeout",
            "15",
            "--max-time",
            "120",
            "--max-filesize",
        ])
        .arg(DOWNLOAD_LIMIT.to_string())
        .args([
            "--user-agent",
            "RunAnyRepo/1.0",
            "--output",
            "-",
            "--write-out",
            "%{stderr}%{http_code}",
            "--url",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| invalid("Could not start curl. Install curl to download GitHub snapshots."))?;
    let output = child.stdout.take().expect("piped curl stdout");
    // A blocked network read must not keep the GUI's Stop button waiting.
    // Scope the transfer so it cannot outlive its unnamed, private archive file.
    let started = Instant::now();
    let copied = thread::scope(|scope| -> io::Result<u64> {
        let transfer = thread::Builder::new().spawn_scoped(scope, || {
            io::copy(&mut output.take(DOWNLOAD_LIMIT + 1), &mut archive)
        })?;
        while !transfer.is_finished() {
            if crate::runner::is_cancelled() || started.elapsed() > Duration::from_secs(125) {
                let _ = child.kill();
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        transfer
            .join()
            .map_err(|_| io::Error::other("Download interrupted."))?
    });
    if !matches!(copied, Ok(n) if n <= DOWNLOAD_LIMIT) {
        let _ = child.kill();
    }
    let result = child.wait_with_output()?;
    check_cancelled()?;
    if copied? > DOWNLOAD_LIMIT || result.status.code() == Some(63) {
        return Err(invalid("GitHub archive exceeds the 64 MiB download limit."));
    }
    if result.stderr == b"404" {
        return Err(invalid(
            "Public GitHub repository or ref not found. Check the URL and ref.",
        ));
    }
    if !result.status.success() || result.stderr != b"200" {
        return Err(invalid("GitHub download failed. Check the connection, public URL and ref. Redirects are not allowed."));
    }
    archive.rewind()?;
    Ok(archive)
}

fn skip(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        ".env.example" | ".env.sample" | ".env.template" => false,
        ".git" | ".hg" | ".svn" | ".aws" | ".ssh" | ".azure" | ".docker" | ".kube" | ".gnupg"
        | ".config" | ".netrc" | "_netrc" | ".envrc" | ".npmrc" | ".pypirc"
        | ".git-credentials" | ".yarnrc" | ".yarnrc.yml" | "credentials.json" | "secrets.json"
        | "credentials.toml" | "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519" | "node_modules"
        | ".venv" | "venv" | ".tox" | "__pycache__" | ".cache" | ".pytest_cache"
        | ".mypy_cache" | ".terraform" | ".env" | "target" | "credentials" | ".bash_history"
        | ".zsh_history" | ".gitconfig" => true,
        _ => {
            name.starts_with(".env.")
                || [".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        }
    }
}

fn check_name(name: &str) -> io::Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|s| s.chars().count() == 1 && "0123456789¹²³".contains(s));
    if name.is_empty()
        || name.len() > 255
        || name.ends_with(['.', ' '])
        || device
        || name
            .chars()
            .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
    {
        return Err(invalid(
            "Project contains an unsafe or non-portable filename.",
        ));
    }
    Ok(())
}

#[derive(Default)]
struct Budget {
    members: usize,
    staged: usize,
    bytes: u64,
}

impl Budget {
    fn charge(&mut self, size: u64) -> io::Result<()> {
        check_cancelled()?;
        self.members += 1;
        if self.members > ENTRY_LIMIT || size > SIZE_LIMIT - self.bytes {
            return Err(invalid(
                "Project exceeds 24,000 entries or 256 MiB of source files.",
            ));
        }
        self.bytes += size;
        Ok(())
    }

    fn stage(&mut self) -> io::Result<()> {
        self.staged += 1;
        if self.staged > ENTRY_LIMIT {
            return Err(invalid("Too many files or directories in this project."));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn permissions(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}
#[cfg(not(unix))]
fn permissions(_: &Path, _: u32) -> io::Result<()> {
    Ok(())
}

fn make_dir(path: &Path, budget: &mut Budget) -> io::Result<()> {
    budget.stage()?;
    fs::create_dir(path)?;
    permissions(path, 0o755)
}

fn write_file(
    input: &mut impl Read,
    target: &Path,
    size: u64,
    executable: bool,
    budget: &mut Budget,
) -> io::Result<()> {
    budget.stage()?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    if io::copy(&mut Cancellable(input).take(size + 1), &mut output)? != size {
        return Err(invalid(
            "Project file was incomplete or changed during staging.",
        ));
    }
    permissions(target, if executable { 0o755 } else { 0o644 })
}

fn unpack(input: impl Read, root: &Path) -> io::Result<()> {
    let mut budget = Budget::default();
    let mut prefix = None::<String>;
    let mut archive =
        tar::Archive::new(Cancellable(MultiGzDecoder::new(input)).take(TAR_LIMIT + 1));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let size = entry.size();
        budget.charge(size)?;
        if kind.is_pax_global_extensions() {
            // GitHub's git archive includes a global comment with the commit ID.
            continue;
        }
        if !(kind.is_file() || (kind.is_dir() && size == 0)) {
            return Err(invalid(
                "Archive contains links or unsupported special entries.",
            ));
        }
        let raw = entry.path_bytes();
        let name = std::str::from_utf8(&raw).map_err(|_| invalid("Non-UTF-8 archive path."))?;
        let name = if kind.is_dir() {
            name.strip_suffix('/').unwrap_or(name)
        } else {
            name
        };
        if name.len() > PATH_LIMIT || name.split('/').count() > DEPTH_LIMIT {
            return Err(invalid("Archive path is too long or deep."));
        }
        let mut parts = name.split('/').peekable();
        let first = parts.next().ok_or_else(|| invalid("Empty archive path."))?;
        check_name(first)?;
        if prefix.get_or_insert_with(|| first.to_owned()) != first
            || (parts.peek().is_none() && !kind.is_dir())
        {
            return Err(invalid("Expected one GitHub archive root directory."));
        }
        let mut target = root.to_path_buf();
        let mut omit = false;
        while let Some(part) = parts.next() {
            check_name(part)?;
            omit |= skip(part);
            if !omit {
                target.push(part);
                if (parts.peek().is_some() || kind.is_dir()) && !target.is_dir() {
                    make_dir(&target, &mut budget)?;
                }
            }
        }
        if !omit && kind.is_file() {
            let executable = entry.header().mode()? & 0o111 != 0;
            write_file(&mut entry, &target, size, executable, &mut budget)?;
        }
    }
    let mut expanded = archive.into_inner();
    io::copy(&mut expanded, &mut io::sink())?; // Require the gzip trailer and checksum.
    if expanded.limit() == 0 || prefix.is_none() {
        return Err(invalid(
            "GitHub snapshot is empty or exceeds the expanded limit.",
        ));
    }
    Ok(())
}

fn check_local(meta: &Metadata) -> io::Result<()> {
    let mut unsupported = !meta.is_file() && !meta.is_dir();
    #[cfg(unix)]
    {
        unsupported |= meta.is_file() && meta.nlink() != 1;
    }
    #[cfg(windows)]
    {
        unsupported |= meta.file_attributes() & 0x400 != 0;
    } // FILE_ATTRIBUTE_REPARSE_POINT
    if unsupported {
        return Err(invalid(
            "Local snapshots cannot contain links or special files.",
        ));
    }
    Ok(())
}

fn open_checked(path: &Path, expected: &Metadata) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        let directory = if expected.is_dir() {
            libc::O_DIRECTORY
        } else {
            0
        };
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | directory);
    }
    #[cfg(windows)]
    options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    let file = options.open(path)?;
    let opened = file.metadata()?;
    check_local(&opened)?;
    #[cfg(unix)]
    if opened.dev() != expected.dev() || opened.ino() != expected.ino() {
        return Err(invalid("Project changed while taking the snapshot."));
    }
    if opened.is_dir() != expected.is_dir() || opened.len() != expected.len() {
        return Err(invalid("Project changed while taking the snapshot."));
    }
    Ok(file)
}

fn walk(
    source: &Path,
    dest: &Path,
    current: &Metadata,
    depth: usize,
    prefix: usize,
    budget: &mut Budget,
) -> io::Result<()> {
    // On Linux keep the actual directory open while traversing and opening its children.
    #[cfg(target_os = "linux")]
    let directory = open_checked(source, current)?;
    #[cfg(target_os = "linux")]
    let base = {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()))
    };
    #[cfg(not(target_os = "linux"))]
    let base = {
        check_local(current)?;
        source
    };

    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| invalid("Non-UTF-8 local filename."))?;
        check_name(name)?;
        let length = prefix + name.len();
        if depth >= DEPTH_LIMIT || length > PATH_LIMIT {
            return Err(invalid("Local path is too long or deep."));
        }
        if skip(name) {
            budget.charge(0)?;
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        check_local(&meta)?;
        #[cfg(unix)]
        if meta.dev() != current.dev() {
            return Err(invalid("Local snapshots cannot cross filesystems."));
        }
        let target = dest.join(name);
        if meta.is_dir() {
            budget.charge(0)?;
            make_dir(&target, budget)?;
            walk(&path, &target, &meta, depth + 1, length + 1, budget)?;
        } else {
            budget.charge(meta.len())?;
            let mut input = open_checked(&path, &meta)?;
            #[cfg(unix)]
            let executable = meta.mode() & 0o111 != 0;
            #[cfg(not(unix))]
            let executable = false;
            write_file(&mut input, &target, meta.len(), executable, budget)?;
        }
    }
    Ok(())
}

fn local(source: &str, root: &Path) -> io::Result<()> {
    let home = env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let path = if let (Some(home), Ok(suffix)) = (&home, Path::new(source).strip_prefix("~")) {
        home.join(suffix)
    } else {
        env::current_dir()?.join(source)
    };
    // Remove trailing separators and "." without resolving any symlinks first.
    let path: PathBuf = path.components().collect();
    let meta = fs::symlink_metadata(&path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            invalid("Local project not found. Check the folder path or paste a public GitHub URL.")
        } else {
            err
        }
    })?;
    if !meta.is_dir() {
        return Err(invalid(
            "Select a local project directory, not a file or link.",
        ));
    }
    for parent in path.ancestors() {
        check_local(&fs::symlink_metadata(parent)?)?;
    }
    let origin = path.canonicalize()?;
    if origin.parent().is_none()
        || root.starts_with(&origin)
        || home
            .and_then(|p| p.canonicalize().ok())
            .is_some_and(|p| p == origin)
        || origin.iter().filter_map(|p| p.to_str()).any(|p| {
            matches!(
                p.to_ascii_lowercase().as_str(),
                ".git" | ".ssh" | ".aws" | ".gnupg"
            )
        })
    {
        return Err(invalid(
            "Choose a project folder, not a system, home or credentials directory.",
        ));
    }
    walk(&origin, root, &meta, 0, 0, &mut Budget::default())
}

fn stage(source: &str, reference: Option<&str>) -> io::Result<Checkout> {
    check_cancelled()?;
    if source.trim().is_empty() || source.contains('\0') {
        return Err(invalid("Enter a public GitHub URL or local directory."));
    }
    let temp = tempfile::Builder::new()
        .prefix("run-any-repo-")
        .rand_bytes(8)
        .tempdir()?;
    permissions(temp.path(), 0o700)?;
    let root = temp.path().canonicalize()?.join("project");
    fs::create_dir(&root)?;
    permissions(&root, 0o755)?;
    let drive = cfg!(windows)
        && source
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && source.as_bytes().get(1) == Some(&b':')
        && matches!(source.as_bytes().get(2), Some(b'/' | b'\\'));
    if !drive
        && (source.contains(':')
            || source.starts_with("//")
            || source.starts_with(r"\\")
            || source.starts_with("git@"))
    {
        let url = github_url(source, reference)?;
        let archive = download(&url, temp.path())?;
        unpack(archive, &root)?;
    } else if reference.is_some() {
        return Err(invalid("--ref is only supported for public GitHub URLs."));
    } else {
        local(source, &root)?;
    }
    check_cancelled()?;
    Ok(Checkout { _temp: temp, root })
}

/// Stage a new, private snapshot. Dropping the handle removes the entire workspace.
pub fn checkout(source: &str, reference: Option<&str>) -> Result<Checkout, String> {
    stage(source, reference).map_err(|e| format!("Could not stage project: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};

    fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for &(name, data) in files {
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o644);
            h.set_size(data.len() as u64);
            tar.append_data(&mut h, name, data).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn accepts_public_github_and_separate_ref() {
        assert_eq!(
            github_url("https://github.com/Example/hello.git/", None).unwrap(),
            "https://codeload.github.com/Example/hello/tar.gz/HEAD"
        );
        assert_eq!(
            github_url("https://github.com/o/project", Some("release/1.0")).unwrap(),
            "https://codeload.github.com/o/project/tar.gz/release/1.0"
        );
        for bad in [
            "http://github.com/o/project",
            "https://github.com/o/project/tree/main",
            "https://example.com/o/project",
            "https://github.com/o/project?query",
            "https://github.com/o/project#docs",
        ] {
            assert!(github_url(bad, None).is_err());
        }
        for bad in ["", "invalid ref", "release//1.0", "heads/", "x..y"] {
            assert!(github_url("https://github.com/o/project", Some(bad)).is_err());
        }
    }

    #[test]
    fn local_snapshot_is_independent_private_and_disposable() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path();
        fs::create_dir(path.join("nested")).unwrap();
        fs::write(path.join("nested/report.txt"), "before").unwrap();
        for name in [".env", ".npmrc", ".env.example", "demo.key"] {
            fs::write(path.join(name), "").unwrap();
        }
        for folder in [".git", "node_modules", "target", ".venv"] {
            fs::create_dir(path.join(folder)).unwrap();
        }
        let staged = checkout(path.to_str().unwrap(), None).unwrap();
        let root = staged.path().to_owned();
        fs::write(path.join("nested/report.txt"), "after").unwrap();
        assert_eq!(
            fs::read_to_string(root.join("nested/report.txt")).unwrap(),
            "before"
        );
        assert!(root.join(".env.example").is_file());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        #[cfg(unix)]
        {
            assert_eq!(
                root.parent().unwrap().metadata().unwrap().mode() & 0o777,
                0o700
            );
            assert_eq!(
                root.join("nested").metadata().unwrap().mode() & 0o777,
                0o755
            );
        }
        drop(staged);
        assert!(!root.exists());
        assert!(path.join(".env").is_file());
        assert!(checkout(path.to_str().unwrap(), Some("v1")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_links_at_the_root_and_within_the_project() {
        use std::os::unix::fs::symlink;
        let folder = tempfile::tempdir().unwrap();
        let p = folder.path();
        fs::create_dir(p.join("folder")).unwrap();
        symlink("folder", p.join("shortcut")).unwrap();
        assert!(checkout(&format!("{}/shortcut/", p.display()), None).is_err());
        fs::remove_file(p.join("shortcut")).unwrap();
        fs::write(p.join("file"), "ordinary text").unwrap();
        symlink("file", p.join("copy")).unwrap();
        assert!(checkout(p.to_str().unwrap(), None).is_err());
        fs::remove_file(p.join("copy")).unwrap();
        fs::hard_link(p.join("file"), p.join("another")).unwrap();
        assert!(checkout(p.to_str().unwrap(), None).is_err());
    }

    #[test]
    fn github_archive_does_not_materialize_links() {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut h = tar::Header::new_gnu();
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        tar.append_link(&mut h, "demo-HEAD/current", "README")
            .unwrap();
        let data = tar.into_inner().unwrap().finish().unwrap();
        let root = tempfile::tempdir().unwrap();
        assert!(unpack(data.as_slice(), root.path()).is_err());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn github_archive_strips_one_prefix_and_excludes_local_artifacts() {
        let data = archive(&[
            ("demo-HEAD/src/main.rs", b"// sample"),
            ("demo-HEAD/src/sub/file.txt", b"example"),
            ("demo-HEAD/node_modules/demo/readme", b"local cache"),
            ("demo-HEAD/.env", b""),
        ]);
        let root = tempfile::tempdir().unwrap();
        unpack(data.as_slice(), root.path()).unwrap();
        assert_eq!(
            fs::read(root.path().join("src/main.rs")).unwrap(),
            b"// sample"
        );
        assert!(root.path().join("src/sub/file.txt").is_file());
        assert!(!root.path().join(".env").exists());
        assert!(!root.path().join("node_modules").exists());
    }

    #[test]
    fn incomplete_archive_and_multiple_roots_are_not_staged() {
        let data = archive(&[("project/README", b"example")]);
        let root = tempfile::tempdir().unwrap();
        assert!(unpack(&data[..data.len() - 4], root.path()).is_err());
        let data = archive(&[("one/README", b"example"), ("two/README", b"unrelated")]);
        let root = tempfile::tempdir().unwrap();
        assert!(unpack(data.as_slice(), root.path()).is_err());
    }

    #[test]
    fn byte_count_and_member_budgets_are_independent() {
        let mut b = Budget::default();
        b.charge(SIZE_LIMIT).unwrap();
        assert!(b.charge(1).is_err());
        assert!(b.charge(u64::MAX).is_err());
        let mut b = Budget {
            members: ENTRY_LIMIT,
            ..Budget::default()
        };
        assert!(b.charge(0).is_err());
        let mut b = Budget {
            staged: ENTRY_LIMIT,
            ..Budget::default()
        };
        assert!(b.stage().is_err());
    }
}
