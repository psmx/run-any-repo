//! Optional host-side download of pinned PyPI data. No Python, pip, import or
//! wheel extraction occurs here. Only the offline runner installs these files.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const MAX_PINS: usize = 24;
const MAX_INPUT: usize = 32 * 1024;
const MAX_METADATA: usize = 1024 * 1024;
const MAX_WHEEL: usize = 16 * 1024 * 1024;
const MAX_TOTAL: usize = 48 * 1024 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(120);
const WHEEL_PREFIX: &str = "https://files.pythonhosted.org/packages/";
const ALTERNATIVE: &str = "Use exact name==version pins for every dependency, or omit --prepare-dependencies and supply a trusted image with dependencies preinstalled.";

fn check(deadline: Instant) -> Result<(), String> {
    if crate::runner::is_cancelled() {
        Err("Dependency preparation interrupted.".into())
    } else if Instant::now() >= deadline {
        Err("PyPI preparation timed out. Retry or use a trusted prebuilt image.".into())
    } else {
        Ok(())
    }
}

fn normalized_name(name: &str) -> Option<String> {
    if !(1..=128).contains(&name.len())
        || !name.as_bytes()[0].is_ascii_alphanumeric()
        || !name.as_bytes().last()?.is_ascii_alphanumeric()
    {
        return None;
    }
    let mut result = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() {
            result.push(b.to_ascii_lowercase() as char);
        } else if matches!(b, b'.' | b'_' | b'-') {
            if !result.ends_with('-') {
                result.push('-');
            }
        } else {
            return None;
        }
    }
    Some(result)
}

// Narrow, canonical subset of public versions. No wildcard, epoch, or local version.
fn version_ok(mut s: &str) -> bool {
    fn number(n: &str) -> bool {
        !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) && (n == "0" || !n.starts_with('0'))
    }
    if s.len() > 64 {
        return false;
    }
    for suffix in [".dev", ".post", "rc", "b", "a"] {
        if let Some((release, n)) = s.split_once(suffix) {
            if !number(n) {
                return false;
            }
            s = release;
            if matches!(suffix, "rc" | "b" | "a") {
                break;
            }
        }
    }
    s.split('.').all(number)
}

fn pins(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut result = BTreeMap::new();
    // Parse the whole manifest before making even the first network request.
    for (index, raw) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = raw.trim_matches([' ', '\t']);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let err = || {
            format!(
                "Unsupported requirements.txt line {}. {ALTERNATIVE}",
                index + 1
            )
        };
        let (name, version) = line.split_once("==").ok_or_else(err)?;
        let name = normalized_name(name).ok_or_else(err)?;
        if !version_ok(version) {
            return Err(err());
        }
        if result
            .insert(name, version.to_owned())
            .is_some_and(|old| old != version)
        {
            return Err(format!(
                "Conflicting pins at line {}. {ALTERNATIVE}",
                index + 1
            ));
        }
        if result.len() > MAX_PINS {
            return Err(format!(
                "At most {MAX_PINS} pinned packages are supported. {ALTERNATIVE}"
            ));
        }
    }
    Ok(result)
}

fn requirements(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(root.join("requirements.txt"))
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(_) => return Err("Cannot open the staged requirements.txt as a regular file.".into()),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_INPUT as u64 {
        return Err(format!(
            "requirements.txt must be a regular file up to 32 KiB. {ALTERNATIVE}"
        ));
    }
    let mut text = String::new();
    file.take((MAX_INPUT + 1) as u64)
        .read_to_string(&mut text)
        .map_err(|_| "Cannot read requirements.txt as UTF-8.".to_string())?;
    if text.len() > MAX_INPUT {
        return Err("requirements.txt exceeds 32 KiB.".into());
    }
    pins(&text)
}

fn transfer(url: &str, limit: usize, deadline: Instant) -> Result<Vec<u8>, String> {
    check(deadline)?;
    let curl = ["/usr/bin/curl", "/bin/curl", "/usr/local/bin/curl"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .ok_or("Install curl for PyPI preparation.")?;
    let mut cmd = Command::new(curl);
    cmd.env_clear().current_dir("/");
    // Honor a system HTTPS proxy without inheriting any proxy credentials.
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "NO_PROXY",
        "no_proxy",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ] {
        if let Ok(value) = std::env::var(key) {
            if !value.contains('@') {
                cmd.env(key, value);
            }
        }
    }
    let mut child = cmd
        .args([
            "--disable",
            "--silent",
            "--fail",
            "--globoff",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-redirs",
            "0",
            "--connect-timeout",
            "8",
            "--max-time",
            "25",
            "--max-filesize",
        ])
        .arg(limit.to_string())
        .args([
            "--user-agent",
            "RunAnyRepo/1.1",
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
        .map_err(|_| "Cannot launch the system curl for PyPI.".to_owned())?;
    let stdout = child.stdout.take().expect("piped curl stdout");
    let stop = deadline.min(Instant::now() + Duration::from_secs(27));
    let read = thread::scope(|scope| -> io::Result<Vec<u8>> {
        let task = thread::Builder::new().spawn_scoped(scope, move || {
            let mut bytes = Vec::new();
            stdout.take(limit as u64 + 1).read_to_end(&mut bytes)?;
            Ok(bytes)
        })?;
        while !task.is_finished() {
            if crate::runner::is_cancelled() || Instant::now() >= stop {
                let _ = child.kill();
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        task.join()
            .map_err(|_| io::Error::other("PyPI transfer interrupted."))?
    });
    if !matches!(&read, Ok(body) if body.len() <= limit) {
        let _ = child.kill();
    }
    let response = child
        .wait_with_output()
        .map_err(|_| "Cannot collect PyPI response.".to_string())?;
    check(deadline)?;
    let bytes = read.map_err(|_| "Failed reading the PyPI download.".to_owned())?;
    if bytes.len() > limit || response.status.code() == Some(63) {
        return Err("PyPI file exceeds the allowed size.".into());
    }
    if response.stderr == b"404" {
        return Err(format!("Pinned release unavailable on PyPI. {ALTERNATIVE}"));
    }
    if !response.status.success() || response.stderr != b"200" {
        return Err("PyPI download failed. Check network access to pypi.org and files.pythonhosted.org, then retry. Redirects are not followed.".into());
    }
    Ok(bytes)
}

struct Wheel {
    name: String,
    url: String,
    digest: String,
    size: usize,
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn wheel_url(url: &str, name: &str) -> bool {
    let Some(path) = url.strip_prefix(WHEEL_PREFIX) else {
        return false;
    };
    let mut parts = path.split('/');
    [2, 2, 60]
        .into_iter()
        .all(|len| parts.next().is_some_and(|s| hex(s, len)))
        && parts.next() == Some(name)
        && parts.next().is_none()
}

fn wheel(data: &[u8], name: &str, version: &str) -> Result<Wheel, String> {
    let json: Value =
        serde_json::from_slice(data).map_err(|_| "Invalid PyPI JSON response.".to_owned())?;
    let info = &json["info"];
    if info["name"].as_str().and_then(normalized_name).as_deref() != Some(name)
        || info["version"].as_str() != Some(version)
        || info["yanked"].as_bool() != Some(false)
    {
        return Err(format!(
            "PyPI release identity does not match or was withdrawn. {ALTERNATIVE}"
        ));
    }
    let mut selected = None;
    for item in json["urls"].as_array().ok_or("Missing PyPI file list.")? {
        if item["packagetype"] != "bdist_wheel" || item["yanked"].as_bool() != Some(false) {
            continue;
        }
        let Some(filename) = item["filename"].as_str() else {
            continue;
        };
        let Some((dist, release)) = filename
            .strip_suffix("-py3-none-any.whl")
            .and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        if release != version
            || normalized_name(dist).as_deref() != Some(name)
            || filename.len() > 255
        {
            continue;
        }
        let url = item["url"].as_str().ok_or("Missing PyPI wheel URL.")?;
        let digest = item["digests"]["sha256"]
            .as_str()
            .ok_or("Missing PyPI wheel digest.")?;
        if !wheel_url(url, filename) || !hex(digest, 64) {
            return Err("PyPI returned an invalid wheel URL or SHA-256 digest.".into());
        }
        let size = item["size"]
            .as_u64()
            .filter(|n| (4..=MAX_WHEEL as u64).contains(n))
            .ok_or("Invalid PyPI wheel size (16 MiB maximum).")? as usize;
        if selected.is_some() {
            return Err("More than one matching PyPI wheel; refusing to guess.".into());
        }
        selected = Some(Wheel {
            name: filename.to_owned(),
            url: url.to_owned(),
            digest: digest.to_owned(),
            size,
        });
    }
    selected.ok_or_else(|| {
        format!("No matching py3-none-any wheel for {name}=={version}. {ALTERNATIVE}")
    })
}

fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut output = OpenOptions::new().create_new(true).write(true).open(path)?;
    output.write_all(bytes)?;
    output.set_permissions(fs::Permissions::from_mode(0o644))
}

fn prepare(
    root: &Path,
    mut get: impl FnMut(&str, usize, Instant) -> Result<Vec<u8>, String>,
) -> Result<Option<TempDir>, String> {
    let deadline = Instant::now() + TIME_LIMIT;
    check(deadline)?;
    let packages = requirements(root)?;
    if packages.is_empty() {
        return Ok(None);
    }
    let private = tempfile::Builder::new()
        .prefix("run-any-repo-py-")
        .rand_bytes(8)
        .tempdir()
        .map_err(|e| e.to_string())?;
    let dir = private.path().join("wheels");
    fs::set_permissions(private.path(), fs::Permissions::from_mode(0o700))
        .and_then(|_| fs::create_dir(&dir))
        .and_then(|_| fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)))
        .map_err(|e| format!("Cannot create private wheelhouse: {e}"))?;
    let mut remaining = MAX_TOTAL;
    let mut canonical = String::new();
    for (name, version) in packages {
        check(deadline)?;
        let metadata = get(
            &format!("https://pypi.org/pypi/{name}/{version}/json"),
            MAX_METADATA,
            deadline,
        )
        .map_err(|e| format!("{name}=={version}: {e}"))?;
        let file = wheel(&metadata, &name, &version)?;
        remaining = remaining
            .checked_sub(file.size)
            .ok_or("Wheels exceed the combined 48 MiB limit.")?;
        let bytes =
            get(&file.url, file.size, deadline).map_err(|e| format!("{name}=={version}: {e}"))?;
        check(deadline)?;
        if bytes.len() != file.size
            || !bytes.starts_with(b"PK\x03\x04")
            || format!("{:x}", Sha256::digest(&bytes)) != file.digest
        {
            return Err(format!(
                "Wheel verification failed for {name}=={version}. Nothing will be installed."
            ));
        }
        write(&dir.join(file.name), &bytes).map_err(|e| format!("Cannot stage PyPI wheel: {e}"))?;
        canonical.push_str(&format!(
            "{name}=={version} --hash=sha256:{}\n",
            file.digest
        ));
    }
    check(deadline)?;
    write(&dir.join("requirements.txt"), canonical.as_bytes())
        .map_err(|e| format!("Cannot write verified pins: {e}"))?;
    Ok(Some(private))
}

/// Only call on an explicit request. Mount the returned directory's "wheels"
/// child read-only; the generated hash-locked manifest is the only pip input.
pub fn prepare_python(root: &Path) -> Result<Option<TempDir>, String> {
    prepare(root, transfer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PIN: &str = "Demo_Package==2.1.post1";
    const FILENAME: &str = "demo_package-2.1.post1-py3-none-any.whl";
    const BYTES: &[u8] = b"PK\x03\x04opaque fixture: no extraction";

    fn listing() -> Value {
        json!({
            "info": { "name":"Demo-Package", "version":"2.1.post1", "yanked":false },
            "urls": [{
                "filename": FILENAME, "size":BYTES.len(),
                "url":format!("{WHEEL_PREFIX}ab/cd/{}/{FILENAME}", "a".repeat(60)),
                "packagetype":"bdist_wheel", "yanked":false,
                "digests":{"sha256":format!("{:x}", Sha256::digest(BYTES))}
            }]
        })
    }

    #[test]
    fn recognizes_normalized_exact_public_pins() {
        let packages = pins(&format!(
            "# only pinned wheels\r\n{PIN}\r\ndemo.package==2.1.post1\n"
        ))
        .unwrap();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages["demo-package"], "2.1.post1");
        for version in ["1", "0.9", "2.3.5", "1.1rc1", "1.7.post1.dev2", "1.0b1"] {
            assert!(version_ok(version), "{version}");
        }
    }

    #[test]
    fn no_requirements_means_no_download() {
        let directory = tempfile::tempdir().unwrap();
        for text in [None, Some(""), Some("# details only\n\n")] {
            if let Some(text) = text {
                fs::write(directory.path().join("requirements.txt"), text).unwrap();
            }
            assert!(
                prepare(directory.path(), |_, _, _| panic!("unexpected download"))
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn refuses_unsupported_manifest_before_network() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = directory.path().join("requirements.txt");
        for bad in [
            "example",
            "example>=1.0",
            "example==1.*",
            "example===2",
            "example[extra]==1.0",
            "example==1.2; python_version > '3.9'",
            "-r pins.txt",
            "./vendor",
            "example @ https://example.org/files",
            "example==$VERSION",
            "demo.package==3.0",
        ] {
            fs::write(&manifest, format!("{PIN}\n{bad}")).unwrap();
            let e = prepare(directory.path(), |_, _, _| panic!("unexpected download")).unwrap_err();
            assert!(e.contains("line 2"), "{bad}: {e}");
        }
        let text = (0..=MAX_PINS)
            .map(|i| format!("demo{i}==1\n"))
            .collect::<String>();
        assert!(pins(&text).is_err());
        fs::write(&manifest, vec![b' '; MAX_INPUT + 1]).unwrap();
        assert!(prepare_python(directory.path()).is_err());
    }

    #[test]
    fn rejects_wrong_release_unavailable_wheel_and_invalid_metadata() {
        for (ptr, value) in [
            ("/info/name", json!("another")),
            ("/info/version", json!("2.0")),
            ("/info/yanked", json!(true)),
            ("/urls/0/yanked", json!(true)),
            (
                "/urls/0/filename",
                json!("example-2.1.post1-py3-none-any.whl"),
            ),
            (
                "/urls/0/filename",
                json!("demo_package-2.1.post1-cp312-none-any.whl"),
            ),
            (
                "/urls/0/url",
                json!("https://example.org/packages/wheel.whl"),
            ),
            ("/urls/0/size", json!(MAX_WHEEL + 1)),
            ("/urls/0/digests/sha256", json!("absent")),
        ] {
            let mut data = listing();
            *data.pointer_mut(ptr).unwrap() = value;
            assert!(
                wheel(data.to_string().as_bytes(), "demo-package", "2.1.post1").is_err(),
                "{ptr}"
            );
        }
    }

    #[test]
    fn verified_wheels_are_hash_locked_and_cleaned_up() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("requirements.txt"), PIN).unwrap();
        let mut calls = 0;
        let output = prepare(root.path(), |url, limit, _| {
            calls += 1;
            if calls == 1 {
                assert_eq!(url, "https://pypi.org/pypi/demo-package/2.1.post1/json");
                assert_eq!(limit, MAX_METADATA);
                Ok(listing().to_string().into_bytes())
            } else {
                assert_eq!(url, listing()["urls"][0]["url"].as_str().unwrap());
                assert_eq!(limit, BYTES.len());
                Ok(BYTES.to_vec())
            }
        })
        .unwrap()
        .unwrap();
        assert_eq!(calls, 2);
        let wheels = output.path().join("wheels");
        assert_eq!(fs::read(wheels.join(FILENAME)).unwrap(), BYTES);
        assert_eq!(
            fs::read_to_string(wheels.join("requirements.txt")).unwrap(),
            format!(
                "demo-package==2.1.post1 --hash=sha256:{:x}\n",
                Sha256::digest(BYTES)
            )
        );
        assert_eq!(
            output.path().metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            wheels.metadata().unwrap().permissions().mode() & 0o777,
            0o755
        );
        drop(output);
        assert!(!wheels.exists());
    }

    #[test]
    fn data_mismatch_does_not_produce_a_wheelhouse() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("requirements.txt"), PIN).unwrap();
        let err = prepare(root.path(), |url, _, _| {
            if url.starts_with(WHEEL_PREFIX) {
                let mut changed = BYTES.to_vec();
                *changed.last_mut().unwrap() = b'!';
                Ok(changed)
            } else {
                Ok(listing().to_string().into_bytes())
            }
        })
        .unwrap_err();
        assert!(err.contains("verification failed"));
        assert!(check(Instant::now()).unwrap_err().contains("timed out"));
    }
}
