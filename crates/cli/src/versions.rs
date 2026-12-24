//! Version drift warnings for `status` and `doctor` (0.17.6): several
//! `tauri-connector` binaries on PATH at different versions (an old
//! `~/.cargo/bin` copy shadowing Homebrew), a CLI older or newer than the
//! connected app's plugin, and a Homebrew tap that is behind the plugin.

use std::path::{Path, PathBuf};

pub const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// One `tauri-connector` executable found on PATH.
#[derive(Debug, Clone, PartialEq)]
pub struct PathBinary {
    pub path: PathBuf,
    pub version: Option<String>,
}

/// A version warning: a one-line message and the command that fixes it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct VersionWarning {
    pub code: &'static str,
    pub message: String,
    pub fix: String,
}

/// `X.Y.Z` with an optional pre-release (`0.18.0-rc.1`), ordered as semver
/// orders it: a pre-release comes before its release. Build metadata is
/// ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    numbers: [u64; 3],
    /// Empty for a release.
    pre: Vec<PreRelease>,
}

/// One dot-separated part of a pre-release; the variant order is semver's:
/// numbers sort before text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum PreRelease {
    Number(u64),
    Text(String),
}

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text.strip_prefix('v').unwrap_or(text);
        let text = text.split_once('+').map_or(text, |(version, _)| version);
        let (numbers, pre) = match text.split_once('-') {
            Some((numbers, pre)) => (numbers, Some(pre)),
            None => (text, None),
        };
        let mut parts = numbers.split('.').map(|part| part.parse().ok());
        let numbers = [parts.next()??, parts.next()??, parts.next()??];
        if parts.next().is_some() {
            return None;
        }
        let pre = pre.map_or(Some(Vec::new()), |pre| {
            pre.split('.')
                .map(|part| match part.parse() {
                    Ok(number) => Some(PreRelease::Number(number)),
                    Err(_) if part.is_empty() => None,
                    Err(_) => Some(PreRelease::Text(part.to_string())),
                })
                .collect()
        })?;
        Some(Self { numbers, pre })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.numbers
            .cmp(&other.numbers)
            .then_with(|| self.pre.is_empty().cmp(&other.pre.is_empty()))
            .then_with(|| self.pre.cmp(&other.pre))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [major, minor, patch] = self.numbers;
        write!(f, "{major}.{minor}.{patch}")?;
        for (index, part) in self.pre.iter().enumerate() {
            f.write_str(if index == 0 { "-" } else { "." })?;
            match part {
                PreRelease::Number(number) => write!(f, "{number}")?,
                PreRelease::Text(text) => f.write_str(text)?,
            }
        }
        Ok(())
    }
}

/// Every `tauri-connector` on PATH, in PATH order, deduplicated by real
/// path, with the version each reports for `--version`.
pub fn path_binaries() -> Vec<PathBinary> {
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(if cfg!(windows) {
            "tauri-connector.exe"
        } else {
            "tauri-connector"
        });
        if !candidate.is_file() {
            continue;
        }
        let real = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        if seen.contains(&real) {
            continue;
        }
        seen.push(real.clone());
        let version = if std::env::current_exe()
            .ok()
            .and_then(|exe| std::fs::canonicalize(exe).ok())
            .is_some_and(|exe| exe == real)
        {
            Some(CLI_VERSION.to_string())
        } else {
            binary_version(&candidate)
        };
        out.push(PathBinary {
            path: candidate,
            version,
        });
        if out.len() >= 8 {
            break;
        }
    }
    out
}

/// `tauri-connector X.Y.Z` from `<bin> --version`.
fn binary_version(bin: &Path) -> Option<String> {
    let output = std::process::Command::new(bin)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    reported_version(&text).map(|version| version.to_string())
}

/// The version in `tauri-connector X.Y.Z`, the output of `--version`.
pub fn reported_version(text: &str) -> Option<Version> {
    text.split_whitespace().find_map(Version::parse)
}

/// Version of the formula in a local `dickwu/homebrew-tap` checkout, when
/// Homebrew is installed (no network, no `brew` subprocess).
pub fn local_tap_version() -> Option<String> {
    let mut repos = Vec::new();
    if let Some(repo) = std::env::var_os("HOMEBREW_REPOSITORY") {
        repos.push(PathBuf::from(repo));
    }
    repos.push(PathBuf::from("/opt/homebrew"));
    repos.push(PathBuf::from("/usr/local/Homebrew"));
    repos.push(PathBuf::from("/home/linuxbrew/.linuxbrew/Homebrew"));
    repos.into_iter().find_map(|repo| {
        let formula = repo.join("Library/Taps/dickwu/homebrew-tap/Formula/tauri-connector.rb");
        formula_version(&std::fs::read_to_string(formula).ok()?)
    })
}

/// `version "X.Y.Z"`, else the `/vX.Y.Z/` in the formula's download URL.
fn formula_version(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("version ") {
            if let Some(version) = Version::parse(rest.trim().trim_matches('"')) {
                return Some(version.to_string());
            }
        }
    }
    text.split(['/', '"'])
        .filter(|part| part.starts_with('v'))
        .find_map(Version::parse)
        .map(|version| version.to_string())
}

fn is_homebrew_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.contains("/Cellar/") || text.contains("/homebrew/") || text.contains("/linuxbrew/")
}

/// Where the app's lockfile takes `tauri-plugin-connector` from; decides
/// how the drift warning tells the user to update it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginSource {
    Registry,
    Git,
    Path,
    Unknown,
}

/// The `source` of `tauri-plugin-connector` in the nearest `Cargo.lock` at or
/// above `start` (also `start/src-tauri/Cargo.lock`).
pub fn plugin_source(start: &Path) -> PluginSource {
    let mut dirs: Vec<PathBuf> = vec![start.join("src-tauri")];
    dirs.extend(start.ancestors().map(Path::to_path_buf));
    dirs.iter()
        .find_map(|dir| std::fs::read_to_string(dir.join("Cargo.lock")).ok())
        .map(|lock| lock_plugin_source(&lock))
        .unwrap_or(PluginSource::Unknown)
}

fn lock_plugin_source(lock: &str) -> PluginSource {
    for package in lock.split("[[package]]") {
        let field = |key: &str| {
            package.lines().find_map(|line| {
                let (name, value) = line.split_once('=')?;
                (name.trim() == key).then(|| value.trim().trim_matches('"').to_string())
            })
        };
        if field("name").as_deref() != Some("tauri-plugin-connector") {
            continue;
        }
        return match field("source") {
            Some(source) if source.starts_with("git+") => PluginSource::Git,
            Some(_) => PluginSource::Registry,
            None => PluginSource::Path,
        };
    }
    PluginSource::Unknown
}

/// How to bring the app's plugin up to this CLI.
pub fn plugin_update_fix(source: PluginSource) -> String {
    const UPDATE: &str = "`cargo update -p tauri-plugin-connector -p connector-client`";
    match source {
        PluginSource::Git => format!(
            "update the app's plugin, a git dependency: {UPDATE} in src-tauri (moves both crates to the branch's latest commit; `--precise <version>` does not apply to git sources), then rebuild and restart the app"
        ),
        PluginSource::Path => "the app uses a path dependency on tauri-plugin-connector: update that checkout, then rebuild and restart the app".to_string(),
        PluginSource::Registry | PluginSource::Unknown => format!(
            "update the app's plugin: `cargo update -p tauri-plugin-connector -p connector-client --precise {CLI_VERSION}` in src-tauri, then rebuild and restart the app (if Cargo.toml pins an older requirement, raise it to \"{CLI_VERSION}\" first). Use one shared --precise for both registry crates; do not pass --recursive. Compare Cargo.lock before/after: Cargo may still re-resolve unrelated dependencies when the new requirements need them"
        ),
    }
}

/// `(Some(a), Some(b))` only when `keep(a, b)`; otherwise `(None, None)`.
trait FilterPair<T> {
    fn filter_pair(self, keep: impl Fn(&T, &T) -> bool) -> (Option<T>, Option<T>);
}

impl<T> FilterPair<T> for (Option<T>, Option<T>) {
    fn filter_pair(self, keep: impl Fn(&T, &T) -> bool) -> (Option<T>, Option<T>) {
        match self {
            (Some(a), Some(b)) if keep(&a, &b) => (Some(a), Some(b)),
            _ => (None, None),
        }
    }
}

/// All warnings for this CLI, the binaries on PATH, the connected plugin
/// (when known) and the local tap version (when Homebrew is installed).
pub fn warnings(
    binaries: &[PathBinary],
    plugin_version: Option<&str>,
    tap_version: Option<&str>,
    plugin_source: PluginSource,
) -> Vec<VersionWarning> {
    let mut out = Vec::new();
    let cli = Version::parse(CLI_VERSION);
    let versions: Vec<&str> = binaries
        .iter()
        .filter_map(|b| b.version.as_deref())
        .collect();
    let distinct = versions
        .iter()
        .filter_map(|v| Version::parse(v))
        .collect::<std::collections::BTreeSet<_>>();
    if distinct.len() > 1 {
        let list = binaries
            .iter()
            .map(|b| {
                format!(
                    "{} ({})",
                    b.path.display(),
                    b.version.as_deref().unwrap_or("unknown")
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        let stale = binaries
            .iter()
            .filter(|b| b.version.as_deref().and_then(Version::parse).as_ref() < distinct.last())
            .map(|b| b.path.display().to_string())
            .collect::<Vec<_>>();
        out.push(VersionWarning {
            code: "multiple_cli_versions",
            message: format!(
                "{} tauri-connector binaries on PATH at different versions; the first one wins: {list}",
                binaries.len()
            ),
            fix: format!(
                "remove or upgrade the older copies ({}), e.g. `cargo uninstall connector-cli` for ~/.cargo/bin, then `hash -r`",
                stale.join(", ")
            ),
        });
    }
    if let (Some(plugin), Some(cli)) =
        (plugin_version.and_then(Version::parse), cli.clone()).filter_pair(|p, c| p != c)
    {
        let plugin_text = plugin_version.unwrap_or_default();
        let fix = if plugin > cli {
            let brew = binaries.first().is_some_and(|b| is_homebrew_path(&b.path))
                || std::env::current_exe().is_ok_and(|exe| is_homebrew_path(&exe));
            if brew {
                "upgrade the CLI: `brew update && brew upgrade tauri-connector` (`brew update` refreshes the tap first)".to_string()
            } else {
                "upgrade the CLI: `brew update && brew upgrade tauri-connector`, or `cargo install connector-cli --locked --force`".to_string()
            }
        } else {
            plugin_update_fix(plugin_source)
        };
        out.push(VersionWarning {
            code: "cli_plugin_version_mismatch",
            message: format!(
                "CLI {CLI_VERSION} is {} the connected app's plugin {plugin_text}",
                if plugin > cli {
                    "older than"
                } else {
                    "newer than"
                }
            ),
            fix,
        });
    }
    let newest_known = [plugin_version.and_then(Version::parse), cli]
        .into_iter()
        .flatten()
        .max();
    if let (Some(_), Some(newest)) =
        (tap_version.and_then(Version::parse), newest_known).filter_pair(|t, n| t < n)
    {
        out.push(VersionWarning {
            code: "homebrew_tap_stale",
            message: format!(
                "the local dickwu/homebrew-tap formula is at {}, behind {newest}",
                tap_version.unwrap_or_default(),
            ),
            fix: "run `brew update` before `brew upgrade tauri-connector`".into(),
        });
    }
    out
}

/// The warnings for this machine and an optional connected plugin.
/// `project` is the app's directory (for the plugin's dependency source).
pub fn current_warnings(
    plugin_version: Option<&str>,
    project: Option<&Path>,
) -> Vec<VersionWarning> {
    warnings(
        &path_binaries(),
        plugin_version,
        local_tap_version().as_deref(),
        project.map_or(PluginSource::Unknown, plugin_source),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bin(path: &str, version: &str) -> PathBinary {
        PathBinary {
            path: PathBuf::from(path),
            version: Some(version.into()),
        }
    }

    #[test]
    fn versions_order_like_semver() {
        let ordered = [
            "0.17.12",
            "0.18.0-alpha",
            "0.18.0-alpha.1",
            "0.18.0-alpha.beta",
            "0.18.0-beta.2",
            "0.18.0-beta.11",
            "0.18.0-rc.1",
            "0.18.0",
            "0.18.1",
            "1.0.0",
        ];
        for pair in ordered.windows(2) {
            let [a, b] = [pair[0], pair[1]].map(|v| Version::parse(v).unwrap());
            assert!(a < b, "{a} < {b}");
        }
        assert_eq!(
            Version::parse("v0.18.0-rc.1+build.7"),
            Version::parse(" 0.18.0-rc.1 ")
        );
        for text in ["0.17.12", "0.18.0-rc.1"] {
            assert_eq!(Version::parse(text).unwrap().to_string(), text);
        }
        for bad in [
            "",
            "bad",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1.2.3-",
            "tauri-connector",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_pre_release_plugin_is_older_than_its_release() {
        let next = Version::parse(CLI_VERSION).unwrap();
        let found = warnings(
            &[],
            Some(&format!("{next}-rc.1")),
            None,
            PluginSource::Unknown,
        );
        assert_eq!(found[0].code, "cli_plugin_version_mismatch");
        assert!(found[0].message.contains("newer than"), "{found:?}");
    }

    #[test]
    fn several_cli_versions_on_path_are_named_with_the_stale_copy() {
        let found = warnings(
            &[
                bin("/Users/me/.cargo/bin/tauri-connector", "0.16.0"),
                bin("/opt/homebrew/bin/tauri-connector", CLI_VERSION),
            ],
            None,
            None,
            PluginSource::Unknown,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code, "multiple_cli_versions");
        assert!(found[0]
            .message
            .contains(".cargo/bin/tauri-connector (0.16.0)"));
        assert!(found[0]
            .fix
            .contains("/Users/me/.cargo/bin/tauri-connector"));
        assert!(!found[0].fix.contains("/opt/homebrew/bin"));
        // The same version twice (a symlink farm) is not drift.
        let same = [
            bin("/a/tauri-connector", CLI_VERSION),
            bin("/b/tauri-connector", CLI_VERSION),
        ];
        assert!(warnings(&same, None, None, PluginSource::Unknown).is_empty());
    }

    #[test]
    fn a_plugin_version_mismatch_names_the_side_to_upgrade() {
        let older_cli = warnings(
            &[bin("/opt/homebrew/bin/tauri-connector", CLI_VERSION)],
            Some("99.0.0"),
            None,
            PluginSource::Unknown,
        );
        assert_eq!(older_cli[0].code, "cli_plugin_version_mismatch");
        assert!(older_cli[0].message.contains("older than"));
        assert!(older_cli[0].fix.contains("brew update && brew upgrade"));
        let older_plugin = warnings(&[], Some("0.1.0"), None, PluginSource::Unknown);
        assert!(older_plugin[0].message.contains("newer than"));
        assert!(older_plugin[0]
            .fix
            .contains("cargo update -p tauri-plugin-connector"));
        assert!(warnings(&[], Some(CLI_VERSION), None, PluginSource::Unknown).is_empty());
        assert!(warnings(&[], None, None, PluginSource::Unknown).is_empty());
    }

    #[test]
    fn the_plugin_update_hint_follows_the_dependency_source() {
        let git_lock = "[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n\n[[package]]\nname = \"tauri-plugin-connector\"\nversion = \"0.17.7\"\nsource = \"git+https://github.com/dickwu/tauri-connector?branch=main#abc\"\n";
        assert_eq!(lock_plugin_source(git_lock), PluginSource::Git);
        assert_eq!(
            lock_plugin_source(&git_lock.replace(
                "git+https://github.com/dickwu/tauri-connector?branch=main#abc",
                "registry+https://github.com/rust-lang/crates.io-index"
            )),
            PluginSource::Registry
        );
        assert_eq!(
            lock_plugin_source(
                "[[package]]\nname = \"tauri-plugin-connector\"\nversion = \"0.17.7\"\n"
            ),
            PluginSource::Path
        );
        assert_eq!(
            lock_plugin_source("[[package]]\nname = \"x\"\n"),
            PluginSource::Unknown
        );

        let git = warnings(&[], Some("0.1.0"), None, PluginSource::Git);
        assert!(
            git[0]
                .fix
                .contains("cargo update -p tauri-plugin-connector -p connector-client"),
            "{}",
            git[0].fix
        );
        assert!(!git[0].fix.contains("--precise {"), "{}", git[0].fix);
        assert!(git[0].fix.contains("git dependency"));
        let registry = warnings(&[], Some("0.1.0"), None, PluginSource::Registry);
        assert!(registry[0]
            .fix
            .contains("cargo update -p tauri-plugin-connector -p connector-client"));
        assert!(registry[0]
            .fix
            .contains("re-resolve unrelated dependencies"));
        assert!(registry[0]
            .fix
            .contains(&format!("-p connector-client --precise {CLI_VERSION}")));
        assert_eq!(
            registry[0]
                .fix
                .matches(&format!("--precise {CLI_VERSION}"))
                .count(),
            1
        );

        let dir = std::env::temp_dir().join(format!("tc-lock-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src-tauri/src")).unwrap();
        std::fs::write(dir.join("src-tauri/Cargo.lock"), git_lock).unwrap();
        assert_eq!(plugin_source(&dir), PluginSource::Git);
        assert_eq!(plugin_source(&dir.join("src-tauri/src")), PluginSource::Git);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stale_tap_hints_brew_update() {
        let stale = warnings(&[], None, Some("0.1.0"), PluginSource::Unknown);
        assert_eq!(stale[0].code, "homebrew_tap_stale");
        assert!(stale[0].fix.contains("brew update"));
        assert!(warnings(&[], None, Some(CLI_VERSION), PluginSource::Unknown).is_empty());
        assert_eq!(
            formula_version("class TauriConnector < Formula\n  version \"0.17.5\"\n"),
            Some("0.17.5".into())
        );
        assert_eq!(
            formula_version("  url \"https://github.com/dickwu/tauri-connector/releases/download/v0.17.4/x.tar.gz\""),
            Some("0.17.4".into())
        );
    }
}
