//! Self-update via GitHub releases. A download has to run and report the
//! release's version before it replaces this binary.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;

use crate::versions::{reported_version, Version, CLI_VERSION};

const RELEASES_URL: &str = "https://api.github.com/repos/dickwu/tauri-connector/releases/latest";

/// How long the new binary gets for its first `--version`: the system may
/// scan a new file before it starts it.
const FIRST_RUN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// The release asset for a platform, named as `release.yml` uploads it.
fn asset_name(os: &str, arch: &str) -> Result<String, String> {
    let target = match (os, arch) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc.exe",
        _ => return Err(format!("Unsupported platform: {os}/{arch}")),
    };
    Ok(format!("tauri-connector-{target}"))
}

/// Run the update check and optionally install.
pub async fn run(check_only: bool) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .user_agent("tauri-connector-cli")
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {e}"))?;
    let current_exe =
        std::env::current_exe().map_err(|e| format!("Cannot locate current binary: {e}"))?;
    update(&client, RELEASES_URL, &current_exe, check_only).await
}

async fn update(
    client: &reqwest::Client,
    releases_url: &str,
    current_exe: &Path,
    check_only: bool,
) -> Result<(), String> {
    let asset_name = asset_name(std::env::consts::OS, std::env::consts::ARCH)?;

    eprintln!("Current version: {CLI_VERSION}");
    eprintln!("Checking for updates...");

    let release = fetch(client, releases_url).await?;
    let release: Release =
        serde_json::from_slice(&release).map_err(|e| format!("Failed to parse release: {e}"))?;
    let latest = Version::parse(&release.tag_name)
        .ok_or_else(|| format!("The latest release has no version: {}", release.tag_name))?;
    eprintln!("Latest version:  {latest}");

    if Version::parse(CLI_VERSION).is_some_and(|current| latest <= current) {
        eprintln!("Already up to date.");
        return Ok(());
    }

    eprintln!("New version available: {CLI_VERSION} -> {latest}");

    if check_only {
        return Ok(());
    }

    let asset = release
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| format!("Release {latest} has no asset named {asset_name}"))?;

    eprintln!("Downloading {}...", asset.name);
    let bytes = fetch(client, &asset.browser_download_url).await?;
    eprintln!("Downloaded {}KB", bytes.len() / 1024);

    install(current_exe, &bytes, &latest).await?;
    eprintln!("Updated to v{latest}");
    Ok(())
}

/// The body behind `url`; an error page is an error, not a body.
async fn fetch(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch {url}: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("Failed to fetch {url}: HTTP {status}"));
    }
    let body = response
        .bytes()
        .await
        .map_err(|e| format!("Failed to read {url}: {e}"))?;
    Ok(body.to_vec())
}

/// Replace `current` with `bytes` once they prove to be a working binary of
/// version `expected`. On any error `current` is left as it was.
async fn install(current: &Path, bytes: &[u8], expected: &Version) -> Result<(), String> {
    // Replace the binary a symlink (Homebrew's `bin`) points to, not the link.
    let current = &std::fs::canonicalize(current).unwrap_or_else(|_| current.to_path_buf());
    let new = new_binary_path(current);
    let result = match write_executable(&new, bytes) {
        Ok(()) => match verify(&new, expected).await {
            Ok(()) => replace(current, &new),
            Err(e) => Err(format!("The downloaded file is not usable: {e}")),
        },
        Err(e) => Err(format!("Failed to write {}: {e}", new.display())),
    };
    if result.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    result
}

/// `tauri-connector.download` beside `current`, so that moving it into place is
/// a rename. Windows needs the `.exe` to start it.
fn new_binary_path(current: &Path) -> PathBuf {
    let mut path = current.as_os_str().to_os_string();
    path.push(".download");
    path.push(std::env::consts::EXE_SUFFIX);
    path.into()
}

fn write_executable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Start `binary --version` and compare its answer with the release.
async fn verify(binary: &Path, expected: &Version) -> Result<(), String> {
    let run = tokio::process::Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(FIRST_RUN_TIMEOUT, run)
        .await
        .map_err(|_| format!("no answer within {} s", FIRST_RUN_TIMEOUT.as_secs()))?
        .map_err(|e| e.to_string())?;
    let answer = String::from_utf8_lossy(&output.stdout);
    if output.status.success() && reported_version(&answer).as_ref() == Some(expected) {
        return Ok(());
    }
    Err(format!(
        "`--version` answered {:?} ({}) instead of {expected}",
        answer.trim(),
        output.status
    ))
}

/// Move `new` into `current`'s place.
fn replace(current: &Path, new: &Path) -> Result<(), String> {
    if cfg!(windows) {
        return replace_running(current, new);
    }
    std::fs::rename(new, current).map_err(|e| format!("Failed to install the new binary: {e}"))
}

/// Windows refuses to overwrite or delete a running binary but lets it be
/// renamed.
fn replace_running(current: &Path, new: &Path) -> Result<(), String> {
    let backup = current.with_extension("old");
    if backup.exists() {
        std::fs::remove_file(&backup)
            .map_err(|e| format!("Failed to remove {}: {e}", backup.display()))?;
    }
    std::fs::rename(current, &backup)
        .map_err(|e| format!("Failed to backup current binary: {e}"))?;
    if let Err(e) = std::fs::rename(new, current) {
        return Err(match std::fs::rename(&backup, current) {
            Ok(()) => format!("Failed to install the new binary: {e}"),
            Err(restore) => format!(
                "Failed to install the new binary: {e}. The old one is at {} ({restore})",
                backup.display()
            ),
        });
    }
    if std::fs::remove_file(&backup).is_err() {
        eprintln!(
            "The previous version stays at {} until the next update.",
            backup.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    /// Answer every request with `respond(base_url, path)`: status and body.
    fn serve(
        respond: impl Fn(&str, &str) -> (&'static str, String) + Send + 'static,
    ) -> (String, reqwest::Client) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let url = base.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                let path = request.split(' ').nth(1).unwrap_or_default();
                let (status, body) = respond(&url, path);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        (base, client)
    }

    fn release(base: &str, tag: &str, asset: &str) -> String {
        serde_json::json!({
            "tag_name": tag,
            "assets": [{ "name": asset, "browser_download_url": format!("{base}/asset") }],
        })
        .to_string()
    }

    /// An installed binary with known content, in its own directory.
    fn installed(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tc-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join(format!("tauri-connector{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&binary, "old").unwrap();
        (dir, binary)
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn this_platform() -> String {
        asset_name(std::env::consts::OS, std::env::consts::ARCH).unwrap()
    }

    #[test]
    fn assets_are_named_as_the_release_uploads_them() {
        assert_eq!(
            asset_name("windows", "x86_64").unwrap(),
            "tauri-connector-x86_64-pc-windows-msvc.exe"
        );
        assert_eq!(
            asset_name("macos", "aarch64").unwrap(),
            "tauri-connector-aarch64-apple-darwin"
        );
        assert_eq!(
            asset_name("linux", "x86_64").unwrap(),
            "tauri-connector-x86_64-unknown-linux-gnu"
        );
        assert!(asset_name("freebsd", "x86_64").is_err());
    }

    #[tokio::test]
    async fn an_error_page_is_never_installed() {
        let (dir, binary) = installed("http-error");
        let (base, client) = serve(|base, path| match path {
            "/latest" => ("200 OK", release(base, "v99.0.0", &this_platform())),
            "/limited" => ("403 Forbidden", r#"{"message":"rate limited"}"#.into()),
            _ => ("404 Not Found", "<html>not found</html>".into()),
        });
        let error = update(&client, &format!("{base}/latest"), &binary, false)
            .await
            .unwrap_err();
        assert!(error.contains("404"), "{error}");
        let error = update(&client, &format!("{base}/limited"), &binary, false)
            .await
            .unwrap_err();
        assert!(error.contains("403"), "{error}");
        assert_eq!(std::fs::read(&binary).unwrap(), b"old");
        assert_eq!(files(&dir).len(), 1, "{:?}", files(&dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_download_that_does_not_run_leaves_the_old_binary() {
        let (dir, binary) = installed("not-a-binary");
        let (base, client) = serve(|base, path| match path {
            "/latest" => ("200 OK", release(base, "v99.0.0", &this_platform())),
            _ => ("200 OK", "<html>please sign in</html>".into()),
        });
        let like_the_download = new_binary_path(&binary);
        std::fs::write(&like_the_download, "old").unwrap();
        for binary in [like_the_download, binary] {
            let error = update(&client, &format!("{base}/latest"), &binary, false)
                .await
                .unwrap_err();
            assert!(error.contains("not usable"), "{error}");
            assert_eq!(std::fs::read(&binary).unwrap(), b"old");
        }
        assert_eq!(files(&dir).len(), 1, "{:?}", files(&dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn only_a_newer_release_is_downloaded() {
        let (dir, binary) = installed("up-to-date");
        let (base, client) = serve(|base, path| {
            let tag = path.trim_start_matches('/');
            ("200 OK", release(base, tag, "other-platform"))
        });
        // The CLI's own version, older ones and `--check` stop before the
        // asset, which this release does not have.
        let run = |tag: String, check_only| {
            let (client, binary) = (client.clone(), binary.clone());
            let url = format!("{base}/{tag}");
            async move { update(&client, &url, &binary, check_only).await }
        };
        assert_eq!(run(format!("v{CLI_VERSION}"), false).await, Ok(()));
        assert_eq!(run(format!("v{CLI_VERSION}-rc.1"), false).await, Ok(()));
        assert_eq!(run("v0.1.0".into(), false).await, Ok(()));
        assert_eq!(run("v99.0.0".into(), true).await, Ok(()));
        let error = run("v99.0.0".into(), false).await.unwrap_err();
        assert!(error.contains(&this_platform()), "{error}");
        assert!(run("nightly".into(), false).await.is_err());
        assert_eq!(std::fs::read(&binary).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_running_binary_is_moved_aside_and_the_backup_removed() {
        let (dir, binary) = installed("replace");
        let new = new_binary_path(&binary);
        std::fs::write(&new, "new").unwrap();
        // An earlier Windows update leaves its backup behind.
        std::fs::write(binary.with_extension("old"), "older").unwrap();
        replace_running(&binary, &new).unwrap();
        assert_eq!(std::fs::read(&binary).unwrap(), b"new");
        assert_eq!(files(&dir).len(), 1, "{:?}", files(&dir));

        // `new` is gone now: the old binary comes back.
        assert!(replace_running(&binary, &new).is_err());
        assert_eq!(std::fs::read(&binary).unwrap(), b"new");
        assert_eq!(files(&dir).len(), 1, "{:?}", files(&dir));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_binary_that_reports_the_release_replaces_the_old_one() {
        let (dir, binary) = installed("success");
        let link = dir.join("link");
        std::os::unix::fs::symlink(&binary, &link).unwrap();
        let (base, client) = serve(|base, path| match path {
            "/asset" => ("200 OK", "#!/bin/sh\necho tauri-connector 99.0.0\n".into()),
            "/latest" => ("200 OK", release(base, "v99.0.0", &this_platform())),
            _ => ("200 OK", release(base, "v98.0.0", &this_platform())),
        });
        let error = update(&client, &format!("{base}/mislabelled"), &link, false)
            .await
            .unwrap_err();
        assert!(error.contains("instead of 98.0.0"), "{error}");
        assert_eq!(std::fs::read(&binary).unwrap(), b"old");

        // The user's own files, which can be a CLI themselves.
        let others = ["tauri-connector.new", "tauri-connector.old"].map(|name| dir.join(name));
        for other in &others {
            std::fs::write(other, "old").unwrap();
        }
        update(&client, &format!("{base}/latest"), &link, false)
            .await
            .unwrap();
        assert!(std::fs::read_to_string(&binary).unwrap().contains("99.0.0"));
        assert!(link.symlink_metadata().unwrap().is_symlink());
        for other in &others {
            assert_eq!(std::fs::read(other).unwrap(), b"old");
            update(&client, &format!("{base}/latest"), other, false)
                .await
                .unwrap();
            assert!(std::fs::read_to_string(other).unwrap().contains("99.0.0"));
        }
        assert_eq!(files(&dir).len(), 4, "{:?}", files(&dir));
        let _ = std::fs::remove_dir_all(dir);
    }
}
