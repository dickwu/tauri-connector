//! Finds the Tauri app a directory belongs to, and reads its config, by the
//! rules of the Tauri CLI.

use std::fs;
use std::path::{Path, PathBuf};

use json5::Position;
use serde_json::{Map, Value};

use connector_client::discovery::ConnectorInstance;
use connector_client::identity::is_other_checkout;
use connector_client::project::{is_other_project, ProjectFacts};

use super::manifest::workspace_dir;

pub(super) struct Project {
    pub(super) cwd: PathBuf,
    /// The app crate, usually `src-tauri`: holds the Tauri config.
    pub(super) app: PathBuf,
    /// The folder around `src-tauri`, or `app` if it has another name. The
    /// plugin reports the same folder as the project's root.
    pub(super) root: PathBuf,
    pub(super) config_file: PathBuf,
    /// The config for this platform, or why it cannot be read.
    pub(super) config: Result<Value, String>,
    /// `config`, then what `--config` can make of it: see [`configs`].
    pub(super) configs: Vec<Value>,
    /// `package.json` files that may start the app, nearest first.
    pub(super) packages: Vec<Package>,
    /// Apps beside `app`, when the working directory holds several.
    pub(super) other_apps: Vec<PathBuf>,
}

pub(super) struct Package {
    pub(super) dir: PathBuf,
    pub(super) json: Result<Value, String>,
}

impl Project {
    /// The app that `tauri dev` would start in `cwd`, else the one around it.
    /// Among several below `cwd`, prefer the one that is `running`.
    pub(super) fn locate(cwd: &Path, running: Option<&ProjectFacts<'_>>) -> Option<Self> {
        let start = match std::env::var_os("TAURI_APP_PATH") {
            Some(path) => cwd.join(path),
            None => cwd.to_path_buf(),
        };
        let mut apps = find_apps(&start);
        if apps.is_empty() {
            return None;
        }
        let running = running.filter(|_| apps.len() > 1);
        let chosen = running.and_then(|running| Self::position(cwd, &apps, running));
        let app = apps.remove(chosen.unwrap_or(0));
        Self::open(cwd, app, apps)
    }

    /// The project of a running app: in the folder it reports or, if that is
    /// the workspace around several apps, below it.
    pub(super) fn of(cwd: &Path, running: &ProjectFacts<'_>) -> Option<Self> {
        let root = running.root?;
        let here = app_at(root).and_then(|app| Self::open(cwd, app, Vec::new()));
        if here
            .as_ref()
            .is_some_and(|here| here.owns(running, None) != Some(false))
        {
            return here;
        }
        let mut apps = apps_below(root);
        match Self::position(cwd, &apps, running) {
            Some(index) => Self::open(cwd, apps.swap_remove(index), Vec::new()),
            None => here,
        }
    }

    /// Which of `apps` is the running one: for certain, else possibly.
    fn position(cwd: &Path, apps: &[PathBuf], running: &ProjectFacts<'_>) -> Option<usize> {
        let open = |app: &PathBuf| Self::open(cwd, app.clone(), Vec::new());
        let owns = |app| Some(open(app)?.owns(running, None));
        let find = |wanted| apps.iter().position(|app| owns(app) == Some(wanted));
        find(Some(true)).or_else(|| find(None))
    }

    /// Whether `app`, which runs and left this `record`, is the one of this
    /// project: neither its folder nor its identifier is that of another.
    /// `None` if that cannot be told.
    pub(super) fn owns(
        &self,
        app: &ProjectFacts<'_>,
        record: Option<&ConnectorInstance>,
    ) -> Option<bool> {
        // Plugins before 0.17.5 do not name their folder, but their record is
        // in its `target`. A `target` elsewhere can be for all projects.
        let target = record.and_then(|record| record.pid_file.parent());
        let folder = target.filter(|target| target.ends_with("target"));
        let folder = folder.and_then(Path::parent).map(root_of);
        // The folder of an app on another machine says nothing here.
        let root = app.root.filter(|root| root.is_dir());
        let root = root.or(folder.filter(|folder| self.can_report(folder)));
        if is_other_project(Some(&self.root), root)
            && !root.is_some_and(|root| self.can_report(root))
        {
            return Some(false);
        }
        if app.app_id.is_some_and(|id| self.names(id)) {
            return Some(true);
        }
        let Some(root) = root else {
            return app.app_id.and(self.app_id()).map(|_| false);
        };
        let others = apps_below(root).into_iter();
        let others = others.filter(|other| !same(other, &self.app));
        let others: Vec<Self> = others
            .filter_map(|other| Self::open(&self.cwd, other, Vec::new()))
            .collect();
        if (app.app_id).is_some_and(|id| others.iter().any(|other| other.names(id))) {
            return Some(false);
        }
        // An app can change its identifier when it starts. Then the folder
        // decides, unless several apps report the same.
        let is_shared = || others.iter().any(|other| other.can_report(root));
        (same(root, &self.root) && !is_shared()).then_some(true)
    }

    /// Whether this app can call `dir` its folder. If the Tauri CLI did not
    /// start it, it reports the one around `target/`, that of the workspace.
    fn can_report(&self, dir: &Path) -> bool {
        same(dir, &self.root)
            || workspace_dir(&self.app).is_some_and(|workspace| same(dir, root_of(&workspace)))
    }

    /// Whether a config file or a script gives the app the identifier `id`.
    fn names(&self, id: &str) -> bool {
        // `--config '{"identifier": "..."}'`.
        let in_script = |(dir, _, script): (&Path, &str, &str)| {
            dir.starts_with(&self.root) && mentions(script, id)
        };
        self.app_ids().any(|known| known == id) || self.scripts().any(in_script)
    }

    /// The identifier of the app, without any `--config`.
    pub(super) fn app_id(&self) -> Option<&str> {
        self.app_ids().next()
    }

    fn app_ids(&self) -> impl Iterator<Item = &str> {
        let configs = self.configs.iter();
        configs.filter_map(|config| config["identifier"].as_str())
    }

    /// The scripts of every `package.json`: its folder, their name and text.
    pub(super) fn scripts(&self) -> impl Iterator<Item = (&Path, &str, &str)> {
        self.packages.iter().flat_map(|package| {
            let json = package.json.as_ref().ok();
            let scripts = json.and_then(|json| json.get("scripts")?.as_object());
            let scripts = scripts.into_iter().flatten();
            scripts.filter_map(|(name, text)| Some((&*package.dir, &**name, text.as_str()?)))
        })
    }

    fn open(cwd: &Path, app: PathBuf, other_apps: Vec<PathBuf>) -> Option<Self> {
        let root = root_of(&app).to_path_buf();
        let (config_file, config) = read_config(&app)?;
        Some(Self {
            cwd: cwd.to_path_buf(),
            packages: packages(&app, &root),
            configs: configs(&app, config.as_ref().unwrap_or(&Value::Null)),
            app,
            root,
            config_file,
            config,
            other_apps,
        })
    }

    /// `path` as shown to the user: relative to the working directory, or to
    /// the project when that is above it.
    pub(super) fn rel(&self, path: &Path) -> String {
        [&self.cwd, &self.root]
            .into_iter()
            .find_map(|base| path.strip_prefix(base).ok())
            .unwrap_or(path)
            .display()
            .to_string()
    }

    /// `command`, preceded by a `cd` when it has to run in another directory.
    pub(super) fn in_dir(&self, dir: &Path, command: String) -> String {
        if dir == self.cwd {
            return command;
        }
        let dir = dir.strip_prefix(&self.cwd).unwrap_or(dir);
        format!("cd {} && {command}", quoted(&dir.display().to_string()))
    }
}

/// The project folder of the crate in `dir`: the one around `src-tauri`.
fn root_of(dir: &Path) -> &Path {
    let around = dir.parent().filter(|_| dir.ends_with("src-tauri"));
    around.unwrap_or(dir)
}

/// Whether both paths lead to the same file or folder.
pub(super) fn same(a: &Path, b: &Path) -> bool {
    let (a, b) = (a.canonicalize(), b.canonicalize());
    a.is_ok_and(|a| b.is_ok_and(|b| a == b))
}

/// Where `name` stands in `text` as a word of its own: `dev-tools` has no
/// `dev`.
pub(super) fn words<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    let is_name = |c: char| c.is_alphanumeric() || "-_+.".contains(c);
    let found = text.match_indices(name).map(|(at, _)| at);
    found.filter(move |at| {
        let (before, after) = (&text[..*at], &text[at + name.len()..]);
        !before.ends_with(is_name) && !after.starts_with(is_name)
    })
}

pub(super) fn mentions(text: &str, name: &str) -> bool {
    words(text, name).next().is_some()
}

/// `text` as one shell word.
fn quoted(text: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "/\\._-:@+".contains(c);
    if text.chars().all(plain) {
        text.to_string()
    } else {
        format!("\"{text}\"")
    }
}

/// The folder that holds the repository `dir` is in, else `dir`.
pub(super) fn repository(dir: &Path) -> &Path {
    dir.ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(dir)
}

/// The app crate that is `dir` or its `src-tauri`.
fn app_at(dir: &Path) -> Option<PathBuf> {
    [dir.to_path_buf(), dir.join("src-tauri")]
        .into_iter()
        .find(|dir| config_path(dir, None).is_some())
}

fn find_apps(start: &Path) -> Vec<PathBuf> {
    if let Some(app) = app_at(start) {
        return vec![app];
    }
    let below = apps_below(start);
    if !below.is_empty() {
        return below;
    }
    // Around a worktree can be the main checkout, whose app is another one.
    start
        .ancestors()
        .skip(1)
        .take_while(|dir| !is_other_checkout(start, dir))
        .find_map(app_at)
        .into_iter()
        .collect()
}

/// Apps up to three folders down, as deep as the Tauri CLI looks.
fn apps_below(start: &Path) -> Vec<PathBuf> {
    // Neither a disk nor a home folder is a project, and both are slow to walk.
    let home = std::env::home_dir();
    if start.parent().is_none() || home.is_some_and(|home| home == start) {
        return Vec::new();
    }
    let mut apps = Vec::new();
    let mut level = vec![start.to_path_buf()];
    let mut visited = 0;
    for _ in 0..3 {
        let mut next = Vec::new();
        for dir in level {
            visited += 1;
            if visited > 2000 {
                return apps;
            }
            for child in subfolders(&dir) {
                if config_path(&child, None).is_some() {
                    apps.push(child);
                } else {
                    next.push(child);
                }
            }
        }
        level = next;
    }
    apps
}

/// Folders in `dir` that can hold source files, sorted by name.
pub(super) fn subfolders(dir: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            !name.starts_with('.') && !matches!(&*name, "node_modules" | "target")
        })
        .map(|entry| entry.path())
        .collect();
    folders.sort();
    folders
}

/// Whether Tauri would read a config or a capability from this file. Large
/// ones are data.
pub(super) fn is_document(path: &Path) -> bool {
    let extension = path.extension().and_then(|extension| extension.to_str());
    matches!(extension, Some("json" | "json5" | "toml"))
        && fs::metadata(path).is_ok_and(|file| file.is_file() && file.len() < 1_000_000)
}

/// Files below `dir` that can hold a config or capabilities, up to four
/// folders down.
pub(super) fn documents(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut level = vec![dir.to_path_buf()];
    let mut visited = 0;
    for _ in 0..5 {
        let mut next = Vec::new();
        for dir in level {
            visited += 1;
            // Tauri writes its schemas to `gen/schemas`.
            if visited > 1000 || dir.ends_with("gen") || dir.ends_with("schemas") {
                continue;
            }
            let entries = fs::read_dir(&dir).into_iter().flatten().flatten();
            let mut here: Vec<PathBuf> = entries.map(|entry| entry.path()).collect();
            here.retain(|path| is_document(path));
            here.sort();
            files.extend(here);
            next.extend(subfolders(&dir));
        }
        level = next;
    }
    files
}

/// The Tauri config in `dir`, or the file of it for one platform.
fn config_path(dir: &Path, platform: Option<&str>) -> Option<PathBuf> {
    let infix = platform.map(|os| format!(".{os}")).unwrap_or_default();
    [
        format!("tauri{infix}.conf.json"),
        format!("tauri{infix}.conf.json5"),
        format!("Tauri{infix}.toml"),
    ]
    .into_iter()
    .map(|name| dir.join(name))
    .find(|path| path.is_file())
}

/// The config file of `app` with this platform's changes merged in.
fn read_config(app: &Path) -> Option<(PathBuf, Result<Value, String>)> {
    let file = config_path(app, None)?;
    let mut config = read_document(&file);
    if let (Ok(config), Some(platform)) =
        (&mut config, config_path(app, Some(std::env::consts::OS)))
    {
        match read_document(&platform) {
            Ok(changes) => merge(config, changes),
            Err(error) => return Some((platform, Err(error))),
        }
    }
    Some((file, config))
}

/// `config`, then what it becomes with each other file of the app that sets an
/// identifier or selects capabilities, as `tauri dev --config <file>` does.
/// Such a file can have any name.
fn configs(app: &Path, config: &Value) -> Vec<Value> {
    let files = documents(app).into_iter();
    let changes = files.filter_map(|file| read_document(&file).ok());
    // A capability has an identifier too.
    let changes = changes.filter(|change| {
        let selects = change.pointer("/app/security/capabilities").is_some();
        change.get("permissions").is_none() && (change["identifier"].is_string() || selects)
    });
    let changed = changes.map(|change| {
        let mut config = config.clone();
        merge(&mut config, change);
        config
    });
    std::iter::once(config.clone()).chain(changed).collect()
}

/// Read JSON, JSON5 or TOML.
pub(super) fn read_document(path: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    if path
        .extension()
        .is_some_and(|extension| extension == "toml")
    {
        return parse_toml(&text);
    }
    parse_json(&text)
}

pub(super) fn parse_json(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).or_else(|_| {
        json5::from_str(text).map_err(|error| match error.code() {
            // For a file that ends too early, json5 names no place or the start.
            Some(code) if code.to_string().starts_with("EOF") => {
                format!("{code} at {}", end_of(text))
            }
            _ => error.to_string(),
        })
    })
}

/// Parse TOML, with errors on one line like those of `parse_json`.
pub(super) fn parse_toml<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, String> {
    toml::from_str(text).map_err(|error| {
        let before = error.span().and_then(|span| text.get(..span.start));
        match before {
            Some(before) => format!("{} at {}", error.message(), end_of(before)),
            None => error.message().to_string(),
        }
    })
}

/// "line N column M" of the end of `text`.
fn end_of(text: &str) -> Position {
    Position::from_offset(text.len(), text)
}

/// `url` without `user:password@`. The `git@` of an SSH address is no secret.
pub(super) fn without_password(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = match host.rsplit_once('@') {
        Some((user, _)) if scheme == "ssh" && !user.contains(':') => host,
        Some((_, host)) => host,
        None => host,
    };
    format!("{scheme}://{host}{path}")
}

/// JSON Merge Patch (RFC 7396), which Tauri merges its config files with.
pub(super) fn merge(target: &mut Value, changes: Value) {
    let Value::Object(changes) = changes else {
        *target = changes;
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Map::new());
    }
    if let Value::Object(target) = target {
        for (key, value) in changes {
            if value.is_null() {
                target.remove(&key);
            } else {
                merge(target.entry(key).or_insert(Value::Null), value);
            }
        }
    }
}

/// `package.json` files from the app folder up to the repository, then those
/// of a frontend folder beside the app.
fn packages(app: &Path, root: &Path) -> Vec<Package> {
    let top = repository(root);
    app.ancestors()
        .take_while(|dir| dir.starts_with(top))
        .map(Path::to_path_buf)
        .chain(subfolders(root))
        .filter_map(|dir| {
            let text = fs::read_to_string(dir.join("package.json")).ok()?;
            let json = serde_json::from_str(&text).map_err(|e| e.to_string());
            Some(Package { dir, json })
        })
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    /// Paths and contents.
    pub(in crate::doctor) type Files<'a> = &'a [(&'a str, &'a str)];

    /// A project on disk, removed when dropped.
    pub(in crate::doctor) struct Fixture(pub(in crate::doctor) PathBuf);

    impl Fixture {
        pub(in crate::doctor) fn new(name: &str, files: Files) -> Self {
            let dir = std::env::temp_dir().join(format!("tc-doctor-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            // Ends the search for a repository and a workspace above.
            fs::create_dir_all(dir.join(".git")).unwrap();
            let fixture = Self(dir.canonicalize().unwrap());
            for (path, text) in files {
                fixture.write(path, text);
            }
            fixture
        }

        pub(in crate::doctor) fn write(&self, path: &str, text: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        pub(in crate::doctor) fn locate(&self, cwd: &str) -> Option<Project> {
            Project::locate(&self.0.join(cwd), None)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_app_is_found_from_every_folder_of_the_project() {
        let fixture = Fixture::new(
            "locate",
            &[
                ("package.json", "{}"),
                ("src/main.ts", ""),
                ("src-tauri/tauri.conf.json", "{}"),
                ("src-tauri/src/lib.rs", ""),
            ],
        );
        for cwd in ["", "src", "src-tauri", "src-tauri/src"] {
            let project = fixture.locate(cwd).unwrap_or_else(|| panic!("{cwd:?}"));
            assert_eq!(project.app, fixture.0.join("src-tauri"), "{cwd:?}");
            assert_eq!(project.root, fixture.0, "{cwd:?}");
            assert_eq!(project.packages.len(), 1, "{cwd:?}");
        }
        let project = fixture.locate("").unwrap();
        assert_eq!(
            project.rel(&project.config_file),
            Path::new("src-tauri/tauri.conf.json")
                .display()
                .to_string()
                .replace('/', std::path::MAIN_SEPARATOR_STR)
        );
        assert_eq!(project.in_dir(&project.cwd, "run".into()), "run");
        assert_eq!(
            project.in_dir(&project.app, "run".into()),
            "cd src-tauri && run"
        );
        assert!(Fixture::new("no-app", &[("package.json", "{}")])
            .locate("")
            .is_none());
    }

    #[test]
    fn a_worktree_without_an_app_does_not_have_that_of_the_checkout_around_it() {
        let fixture = Fixture::new(
            "worktree",
            &[
                ("src-tauri/tauri.conf.json", "{}"),
                // What `git worktree add` writes.
                (".git/worktrees/fix/commondir", "../..\n"),
                ("trees/fix/.git", "gitdir: ../../.git/worktrees/fix\n"),
                ("trees/fix/docs/index.md", ""),
            ],
        );
        assert!(fixture.locate("trees").is_some());
        assert!(fixture.locate("trees/fix").is_none());
        assert!(fixture.locate("trees/fix/docs").is_none());
    }

    #[test]
    fn apps_in_a_monorepo_are_found_below() {
        let fixture = Fixture::new(
            "monorepo",
            &[
                ("package.json", "{}"),
                ("node_modules/x/tauri.conf.json", "{}"),
                ("apps/admin/desktop/Tauri.toml", ""),
                ("apps/main/package.json", "{}"),
                ("apps/main/src-tauri/tauri.conf.json5", "{}"),
            ],
        );
        let admin = fixture.0.join("apps/admin/desktop");
        let main = fixture.0.join("apps/main/src-tauri");
        let project = fixture.locate("").unwrap();
        assert_eq!(project.app, admin);
        assert_eq!(project.root, admin, "a folder with another name");
        assert_eq!(project.other_apps, std::slice::from_ref(&main));
        // The app that is running decides.
        let root = fixture.0.join("apps/main");
        let project = Project::locate(&fixture.0, Some(&facts(Some(&root), None))).unwrap();
        assert_eq!(project.app, main);
        let dirs: Vec<_> = project.packages.iter().map(|p| p.dir.clone()).collect();
        assert_eq!(dirs, [root, fixture.0.clone()]);
    }

    fn facts<'a>(root: Option<&'a Path>, app_id: Option<&'a str>) -> ProjectFacts<'a> {
        ProjectFacts {
            root,
            app_id,
            ..ProjectFacts::default()
        }
    }

    /// Two apps of one Cargo workspace.
    pub(in crate::doctor) fn workspace(name: &str) -> Fixture {
        Fixture::new(
            name,
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"apps/*/src-tauri\"]",
                ),
                ("apps/a/src-tauri/Cargo.toml", "[package]\nname = \"a\""),
                (
                    "apps/a/src-tauri/tauri.conf.json",
                    r#"{ "identifier": "com.example.a" }"#,
                ),
                ("apps/b/src-tauri/Cargo.toml", "[package]\nname = \"b\""),
                (
                    "apps/b/src-tauri/tauri.conf.json",
                    r#"{ "identifier": "com.example.b" }"#,
                ),
            ],
        )
    }

    #[test]
    fn a_running_app_is_told_from_the_others_of_its_workspace() {
        let fixture = workspace("owns");
        fixture.write(
            "apps/b/src-tauri/tauri.dev.conf.json",
            r#"{ "identifier": "com.example.b.dev" }"#,
        );
        fixture.write(
            "apps/b/package.json",
            r#"{ "scripts": { "try": "tauri dev --config '{\"identifier\":\"com.example.b.try\"}'" } }"#,
        );
        let dir = |name: &str| fixture.0.join(name);
        let (workspace, a, b) = (dir(""), dir("apps/a"), dir("apps/b"));
        let elsewhere = dir("elsewhere");
        let project = fixture.locate("apps/b").unwrap();
        for (root, app_id, owns) in [
            (Some(&b), Some("com.example.b"), Some(true)),
            (Some(&a), Some("com.example.b"), Some(false)),
            (Some(&a), None, Some(false)),
            // Started from `target/`, an app names the workspace.
            (Some(&workspace), Some("com.example.b"), Some(true)),
            (Some(&workspace), Some("com.example.b.dev"), Some(true)),
            (Some(&workspace), Some("com.example.b.try"), Some(true)),
            (Some(&workspace), Some("com.example.a"), Some(false)),
            (Some(&workspace), None, None),
            // Older plugins name no folder, and one of another machine says
            // nothing.
            (None, Some("com.example.b"), Some(true)),
            (Some(&elsewhere), Some("com.example.b"), Some(true)),
            (None, Some("com.example.a"), Some(false)),
            (None, None, None),
            // Set by the app's code: it can be any of them.
            (Some(&b), Some("com.example.debug"), Some(true)),
            (Some(&workspace), Some("com.example.debug"), None),
        ] {
            let found = project.owns(&facts(root.map(PathBuf::as_path), app_id), None);
            assert_eq!(found, owns, "{root:?} {app_id:?}");
        }

        // The project of an app that names the workspace is found by its
        // identifier.
        let of = |app_id| {
            let project = Project::of(&fixture.0, &facts(Some(&workspace), Some(app_id)));
            project.map(|project| project.root)
        };
        assert_eq!(of("com.example.b.dev"), Some(b));
        assert_eq!(of("com.example.a"), Some(a.clone()));
        assert_eq!(of("com.example.debug"), Some(a), "it can be any of them");

        // An app in the folder of the workspace does not take over the others.
        fixture.write("src-tauri/Cargo.toml", "[package]\nname = \"main\"");
        fixture.write(
            "src-tauri/tauri.conf.json",
            r#"{ "identifier": "com.example.main" }"#,
        );
        let owns = |cwd: &str, app_id| {
            let project = fixture.locate(cwd).unwrap();
            project.owns(&facts(Some(&workspace), app_id), None)
        };
        assert_eq!(fixture.locate("").unwrap().root, workspace);
        assert_eq!(owns("", Some("com.example.main")), Some(true));
        assert_eq!(owns("", Some("com.example.a")), Some(false));
        assert_eq!(owns("apps/a", Some("com.example.a")), Some(true));
        assert_eq!(owns("apps/a", Some("com.example.main")), Some(false));
        // Each of them can report this folder.
        for cwd in ["", "apps/a"] {
            assert_eq!(owns(cwd, Some("com.example.debug")), None);
            assert_eq!(owns(cwd, None), None);
        }
        fixture.write("src-tauri/tauri.conf.json", "{ broken");
        assert_eq!(owns("", Some("com.example.a")), Some(false));
        // Not one that is built on its own, an example say.
        let fixture = Fixture::new(
            "owns-example",
            &[
                ("src-tauri/tauri.conf.json", r#"{ "identifier": "main" }"#),
                ("src-tauri/Cargo.toml", "[package]\nname = \"main\""),
                (
                    "examples/a/tauri.conf.json",
                    r#"{ "identifier": "example" }"#,
                ),
                ("examples/a/Cargo.toml", "[package]\nname = \"a\""),
            ],
        );
        let project = fixture.locate("").unwrap();
        let owns = |app_id| project.owns(&facts(Some(&fixture.0), app_id), None);
        assert_eq!(owns(Some("debug")), Some(true));
        assert_eq!(owns(Some("example")), Some(false));
        assert_eq!(owns(None), Some(true));
    }

    #[test]
    fn a_record_in_the_target_folder_tells_where_an_older_plugin_is() {
        let fixture = workspace("owns-record");
        let project = fixture.locate("apps/b").unwrap();
        for (target, app_id, owns) in [
            ("apps/b/src-tauri/target", "com.example.debug", Some(true)),
            ("apps/b/src-tauri/target", "com.example.b", Some(true)),
            // That of the workspace: it can be another app of it.
            ("target", "com.example.debug", None),
            ("target", "com.example.b", Some(true)),
            ("target", "com.example.a", Some(false)),
            // A folder for the builds of all projects, or of an installed app.
            ("shared/target", "com.example.b", Some(true)),
            ("shared/target", "com.example.debug", Some(false)),
            ("apps/b", "com.example.debug", Some(false)),
        ] {
            fixture.write(&format!("{target}/.connector.json"), "{}");
            let record = json!({ "pid": 1, "ws_port": 9555 });
            let mut record: ConnectorInstance = serde_json::from_value(record).unwrap();
            record.pid_file = fixture.0.join(target).join(".connector.json");
            let found = project.owns(&facts(None, Some(app_id)), Some(&record));
            assert_eq!(found, owns, "{target} {app_id}");
        }
    }

    #[test]
    fn config_files_are_read_and_merged_like_tauri_does() {
        let fixture = Fixture::new(
            "config",
            &[
                (
                    "a/tauri.conf.json",
                    "{ // the .json file may hold JSON5\n identifier: 'com.a', build: { features: ['x'] }, app: {} }",
                ),
                ("a/tauri.conf.json5", "{ identifier: 'ignored' }"),
                (
                    "b/Tauri.toml",
                    "identifier = \"com.b\"\n[app]\nwith-global-tauri = true",
                ),
                ("c/tauri.conf.json", "{ broken"),
            ],
        );
        let os = std::env::consts::OS;
        fixture.write(
            &format!("a/Tauri.{os}.toml"),
            "identifier = \"com.a.here\"\n[app]\nwithGlobalTauri = true",
        );
        fixture.write(
            "a/tauri.other.conf.json",
            r#"{ "identifier": "elsewhere" }"#,
        );
        let config = |dir: &str| fixture.locate(dir).unwrap().config;
        assert_eq!(
            config("a").unwrap(),
            json!({
                "identifier": "com.a.here",
                "build": { "features": ["x"] },
                "app": { "withGlobalTauri": true },
            })
        );
        assert_eq!(
            config("b").unwrap(),
            json!({ "identifier": "com.b", "app": { "with-global-tauri": true } })
        );
        assert!(config("c").unwrap_err().contains("line 1"));
    }

    #[test]
    fn json5_adds_to_json_what_tauri_accepts() {
        let text = r#"
// Tauri config
{
  identifier: 'com.example.app', /* unquoted
  key */
  "productName": "Caf\u00e9 \uD83D\uDE00 it's",
  app: { withGlobalTauri: true, windows: [{ width: +800, }, ], },
  numbers: [.5, 5., 0x1F, -3, 1e3],
  text: 'one \
two',
  "url": "http://127.0.0.1", none: null,
}
"#;
        assert_eq!(
            parse_json(text).unwrap(),
            json!({
                "identifier": "com.example.app",
                "productName": "Café 😀 it's",
                "app": { "withGlobalTauri": true, "windows": [{ "width": 800 }] },
                "numbers": [0.5, 5.0, 31, -3, 1000.0],
                "text": "one two",
                "url": "http://127.0.0.1",
                "none": null,
            })
        );
    }

    #[test]
    fn plain_json_reads_the_same_as_json5() {
        let text = r#"{"a":[1,-2.5,"x\n\"y\"",{"b":false}],"c":{},"d":[]}"#;
        assert_eq!(
            json5::from_str::<Value>(text).unwrap(),
            serde_json::from_str::<Value>(text).unwrap()
        );
    }

    #[test]
    fn errors_say_what_is_wrong_and_where() {
        for (text, expected) in [
            ("{\n  a: 1\n  b: 2\n}", "expected comma at line 3 column 3"),
            ("{\n  a 1 }", "expected colon at line 2 column 5"),
            ("{} {}", "trailing characters at line 1 column 4"),
            ("", "EOF parsing value at line 1 column 1"),
            ("{\n  a: [1,\n", "EOF parsing value at line 3 column 1"),
            ("{\n  a: 'open", "EOF parsing string at line 2 column 11"),
        ] {
            assert_eq!(parse_json(text).unwrap_err(), expected, "{text:?}");
        }
        for (text, place) in [
            ("a = 1\nkey = \"open", "at line 2 column 12"),
            ("[a]\nb = x", "at line 2 column 5"),
            ("[a", "at line 1 column 3"),
        ] {
            let error = parse_toml::<toml::Table>(text).unwrap_err();
            assert!(error.ends_with(place), "{text:?}: {error}");
            assert!(error.len() > place.len() + 1, "{text:?}: {error}");
        }
    }

    #[test]
    fn passwords_are_cut_out_of_urls() {
        for (url, shown) in [
            (
                "https://user:pass@example.com/a@b.git",
                "https://example.com/a@b.git",
            ),
            ("https://token@example.com", "https://example.com"),
            ("http://127.0.0.1:9556/mcp", "http://127.0.0.1:9556/mcp"),
            ("git@example.com:a/b.git", "git@example.com:a/b.git"),
            ("ssh://git@example.com/a.git", "ssh://git@example.com/a.git"),
            ("ssh://user:pass@example.com/a", "ssh://example.com/a"),
        ] {
            assert_eq!(without_password(url), shown);
        }
    }

    #[test]
    fn changes_are_merged_as_a_merge_patch() {
        let mut config = json!({ "a": { "b": 1, "c": [1, 2] }, "d": "x" });
        merge(
            &mut config,
            json!({ "a": { "b": null, "c": [3], "e": { "f": 1 } }, "d": {} }),
        );
        assert_eq!(
            config,
            json!({ "a": { "c": [3], "e": { "f": 1 } }, "d": {} })
        );
    }
}
