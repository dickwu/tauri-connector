//! Which Tauri capabilities grant the connector's permission, and how each
//! gets into the app.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::project::{documents, is_document, read_document, same, Project};
use super::source::{literals, Literal, Place, Sources};

pub(super) const PERMISSION: &str = "connector:default";

/// What `connector:default` contains in the releases 0.16.0 to 0.17.12. Newer
/// ones add to it, but an app with an older plugin cannot list more.
const PERMISSIONS: [&str; 8] = [
    "connector:allow-push-dom",
    "connector:allow-push-logs",
    "connector:allow-set-pointed-element",
    "connector:allow-push-ipc-event",
    "connector:allow-push-capture-events",
    "connector:allow-capture-self-test",
    "connector:allow-push-event",
    "connector:allow-push-runtime",
];

/// Whether `text` names a permission of the connector.
fn names_permission(text: &str) -> bool {
    text.contains(PERMISSION) || text.contains("connector:allow-")
}

/// A capability with the connector's permission.
#[derive(Debug)]
pub(super) struct Grant {
    /// The file that holds the capability, or the code or config with it.
    pub(super) file: PathBuf,
    /// `None`: nothing seems to load it.
    pub(super) loader: Option<Loader>,
    /// Loaded by plain `tauri build` too, which fails on the permission when
    /// that build has no connector.
    pub(super) in_every_build: bool,
    /// The calls that add it at run time, if doctor can tell them all.
    pub(super) calls: Vec<Place>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Loader {
    /// `tauri-build` reads the `capabilities/` folder.
    Folder,
    /// The Tauri config contains it.
    Config,
    /// `build.rs` writes it.
    Generated,
    /// `build.rs` calls `capabilities_path_pattern`.
    Pattern,
    /// `app.add_capability(...)`, or `generate_context!`.
    Code,
}

/// Every capability of the app that grants the connector's permission on this
/// platform, loaded ones first. `sources` is the code that may add
/// capabilities, `runs` tells whether a development build can have it.
pub(super) fn grants(
    project: &Project,
    sources: &Sources,
    build_script: &Path,
    runs: impl Fn(&Place) -> bool,
) -> Vec<Grant> {
    let app = project.app.as_path();
    let plain = project.config.as_ref().unwrap_or(&Value::Null);
    let selected = |capability: &Value| {
        let mut configs = project.configs.iter();
        configs.any(|config| is_selected(config, capability))
    };
    let build = BuildScript::read(build_script, app);
    let path_of = |literal: &Literal| {
        let place = &literal.place;
        named_path(&literal.text, &[place.file.parent()?, &place.krate, app])
    };
    let in_code: Vec<(&Literal, PathBuf)> = sources
        .literals
        .iter()
        .filter_map(|literal| Some((literal, path_of(literal)?)))
        .filter(|(_, path)| is_document(path))
        .collect();
    let added =
        |calls: &[Place]| sources.adds_capability && (calls.is_empty() || calls.iter().any(&runs));

    let mut files = documents(app);
    // An app can load files from outside its folder.
    for path in in_code.iter().map(|(_, path)| path).chain(&build.paths) {
        let outside = if path.is_dir() {
            documents(path)
        } else {
            vec![path.clone()]
        };
        for file in outside {
            if !files.iter().any(|known| same(known, &file)) {
                files.push(file);
            }
        }
    }

    // Other files can be large, and there can be many.
    let matters = |file: &Value| file.get("set").is_some() || !capabilities_in(file).is_empty();
    let read = |file: PathBuf| Some((read_document(&file).ok().filter(matters)?, file));
    let documents: Vec<(Value, PathBuf)> = files.into_iter().filter_map(read).collect();
    let sets = permission_sets(documents.iter().map(|(document, _)| document));
    let grants_connector = |capability: &Value| grants_connector(capability, &sets);

    let mut grants = Vec::new();
    // Code names some capability file, so its `add_capability` is understood.
    let mut code_is_known = false;
    let mut unloaded = Vec::new();
    for (document, file) in &documents {
        let capabilities = capabilities_in(document);
        let includes = in_code.iter().filter(|(_, path)| contains(path, file));
        let includes: Vec<&Literal> = includes.map(|(literal, _)| *literal).collect();
        code_is_known |= !includes.is_empty() && !capabilities.is_empty();
        let mut found = capabilities.into_iter();
        let Some(capability) = found.find(|capability| grants_connector(capability)) else {
            continue;
        };
        let by_build = if build.generates {
            Some(Loader::Generated)
        } else if build.paths.iter().any(|path| contains(path, file)) {
            Some(Loader::Pattern)
        } else if !build.sets_pattern && file.starts_with(app.join("capabilities")) {
            Some(Loader::Folder)
        } else {
            None
        };
        let in_every_build = by_build == Some(Loader::Folder) && is_selected(plain, capability);
        let calls = calls(&includes);
        let by_code = !includes.is_empty() && added(&calls);
        let loader = by_build
            .filter(|_| selected(capability))
            .or(by_code.then_some(Loader::Code));
        if loader.is_none() {
            unloaded.push(grants.len());
        }
        grants.push(Grant {
            file: file.clone(),
            loader,
            in_every_build,
            calls,
        });
    }
    // Something doctor cannot evaluate decides what is loaded.
    let assumed = if build.sets_pattern && build.is_computed {
        Some(Loader::Pattern)
    } else if sources.adds_capability && !code_is_known {
        Some(Loader::Code)
    } else {
        None
    };
    for index in unloaded {
        grants[index].loader = assumed.clone();
    }

    if project
        .configs
        .iter()
        .flat_map(inline)
        .any(grants_connector)
    {
        grants.push(Grant {
            file: project.config_file.clone(),
            loader: Some(Loader::Config),
            in_every_build: inline(plain).any(grants_connector),
            calls: Vec::new(),
        });
    }
    if build.generates {
        grants.push(Grant {
            file: build_script.to_path_buf(),
            loader: Some(Loader::Generated),
            in_every_build: false,
            calls: Vec::new(),
        });
    }
    let inlined = sources.literals.iter();
    let inlined: Vec<&Literal> = inlined
        .filter(|literal| sources.adds_capability && names_permission(&literal.text))
        .collect();
    if let Some(first) = inlined.first() {
        let calls = calls(&inlined);
        grants.push(Grant {
            file: first.place.file.clone(),
            loader: added(&calls).then_some(Loader::Code),
            in_every_build: false,
            calls,
        });
    }
    grants.sort_by_key(|grant| grant.loader.is_none());
    grants
}

/// Where code adds the capability of these literals. Nothing if one of them is
/// a constant, say, that some call uses.
fn calls(literals: &[&Literal]) -> Vec<Place> {
    let is_known = literals.iter().all(|literal| literal.is_added);
    let literals = literals.iter().filter(|_| is_known);
    literals.map(|literal| literal.place.clone()).collect()
}

/// A capability file with the connector's permission that does not parse, and
/// why.
pub(super) fn broken_grant(app: &Path) -> Option<(PathBuf, String)> {
    documents(app).into_iter().find_map(|file| {
        let error = read_document(&file).err()?;
        let text = fs::read_to_string(&file).ok()?;
        names_permission(&text).then_some((file, error))
    })
}

/// What `build.rs` does about capabilities.
#[derive(Default)]
struct BuildScript {
    /// Replaces the default `./capabilities/**/*`.
    sets_pattern: bool,
    /// Writes a capability with the connector's permission.
    generates: bool,
    /// Files and folders it names.
    paths: Vec<PathBuf>,
    /// `paths` may not be all of them.
    is_computed: bool,
}

impl BuildScript {
    fn read(path: &Path, app: &Path) -> Self {
        let Ok(code) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut script = Self {
            sets_pattern: code.contains("capabilities_path_pattern"),
            ..Self::default()
        };
        for text in literals(&code) {
            script.generates |= names_permission(&text);
            match named_path(&text, &[app]) {
                Some(path) => script.paths.push(path),
                None => script.is_computed |= text.contains('*'),
            }
        }
        script.is_computed |= script.paths.is_empty();
        script
    }
}

/// The existing file or folder that a string literal such as
/// `../capabilities-dev/dev.json` or `./caps/**/*` names, seen from one of
/// `dirs`.
fn named_path(literal: &str, dirs: &[&Path]) -> Option<PathBuf> {
    if literal.len() > 300 || literal.contains('\n') {
        return None;
    }
    // `concat!(env!("CARGO_MANIFEST_DIR"), "/caps")`, `{dir}/caps`.
    let literal = literal
        .trim_start_matches("$CARGO_MANIFEST_DIR")
        .trim_start_matches(['/', '\\']);
    let literal = match literal.split_once("}/") {
        Some((variable, rest)) if variable.starts_with('{') => rest,
        _ => literal,
    };
    let path: PathBuf = Path::new(literal)
        .components()
        .take_while(|part| {
            let part = part.as_os_str().to_string_lossy();
            !part.contains(['*', '?', '[', '{'])
        })
        .collect();
    dirs.iter().find_map(|base| {
        let found = base.join(&path).canonicalize().ok()?;
        // An empty literal, `.` or `..` name no capability folder.
        let base = base.canonicalize().ok()?;
        (!base.starts_with(&found)).then_some(found)
    })
}

/// Whether `path`, which exists, is `file` or a folder around it.
fn contains(path: &Path, file: &Path) -> bool {
    file.canonicalize().is_ok_and(|file| file.starts_with(path))
}

/// The permission sets that the app defines, usually in `permissions/`.
fn permission_sets<'a>(
    documents: impl Iterator<Item = &'a Value>,
) -> BTreeMap<&'a str, Vec<&'a str>> {
    let sets = documents.filter_map(|document| document.get("set")?.as_array());
    sets.flatten()
        .filter_map(|set| Some((set["identifier"].as_str()?, permissions(set).collect())))
        .collect()
}

/// The permissions that a capability or a set lists, each as a string or as an
/// object with a scope.
fn permissions(list: &Value) -> impl Iterator<Item = &str> {
    let list = list.get("permissions").and_then(Value::as_array);
    list.into_iter().flatten().filter_map(|permission| {
        let identifier = permission.get("identifier").unwrap_or(permission);
        identifier.as_str()
    })
}

/// The capabilities in a file: one, a list, or a list under `capabilities`.
fn capabilities_in(document: &Value) -> Vec<&Value> {
    let list = document.as_array().or_else(|| {
        let list = document.get("capabilities")?;
        list.as_array()
    });
    match list {
        Some(list) => list.iter().collect(),
        None => vec![document],
    }
    .into_iter()
    .filter(|item| item.get("permissions").is_some_and(Value::is_array))
    .collect()
}

/// Whether a capability has the permission or everything in it, itself or
/// through `sets`, and is meant for this platform.
fn grants_connector(capability: &Value, sets: &BTreeMap<&str, Vec<&str>>) -> bool {
    let mut granted = BTreeSet::new();
    let mut todo: Vec<&str> = permissions(capability).collect();
    while let Some(name) = todo.pop() {
        if granted.insert(name) {
            todo.extend(sets.get(name).into_iter().flatten());
        }
    }
    let platforms = capability.get("platforms").and_then(Value::as_array);
    let here = platforms.is_none_or(|platforms| {
        let mut names = platforms.iter().filter_map(Value::as_str);
        names.any(|name| name.eq_ignore_ascii_case(std::env::consts::OS))
    });
    let all = PERMISSIONS.iter().all(|part| granted.contains(part));
    here && (all || granted.contains(PERMISSION))
}

/// Entries of `app.security.capabilities`. With none, Tauri uses every
/// capability file.
fn entries(config: &Value) -> impl Iterator<Item = &Value> {
    let entries = config.pointer("/app/security/capabilities");
    entries.and_then(Value::as_array).into_iter().flatten()
}

/// Capabilities written directly into the config.
fn inline(config: &Value) -> impl Iterator<Item = &Value> {
    entries(config).filter(|entry| entry.is_object())
}

/// Whether the app uses this capability file.
fn is_selected(config: &Value, capability: &Value) -> bool {
    let mut entries = entries(config).peekable();
    entries.peek().is_none() || entries.any(|entry| Some(entry) == capability.get("identifier"))
}

#[cfg(test)]
mod tests {
    use super::super::manifest::Crate;
    use super::super::project::tests::Fixture;
    use super::*;
    use serde_json::json;

    const GRANT: &str = r#"{ "identifier": "dev", "windows": ["*"], "permissions": ["core:default", "connector:default"] }"#;

    /// `file: loader` of every grant, with `!` when every build loads it.
    fn found(name: &str, files: &[(&str, &str)]) -> Vec<String> {
        let fixture = Fixture::new(name, files);
        if !files
            .iter()
            .any(|(path, _)| path.ends_with("tauri.conf.json"))
        {
            fixture.write("src-tauri/tauri.conf.json", "{}");
        }
        fixture.write("src-tauri/Cargo.toml", "[package]\nname = \"app\"");
        let project = fixture.locate("").unwrap();
        let krate = Crate::load(&project.app).unwrap();
        // Under some condition that no development build meets.
        let runs = |place: &Place| place.gates.is_empty();
        grants(&project, &Sources::of(&krate), &krate.build_script, runs)
            .iter()
            .map(|grant| {
                let every = if grant.in_every_build { "!" } else { "" };
                let file = grant.file.canonicalize().unwrap();
                let file = file.strip_prefix(&fixture.0).unwrap().display().to_string();
                let loader = grant.loader.as_ref();
                let loader = loader.map(|loader| format!("{loader:?}").to_lowercase());
                format!(
                    "{}: {}{every}",
                    file.replace('\\', "/"),
                    loader.as_deref().unwrap_or("not loaded")
                )
            })
            .collect()
    }

    #[test]
    fn the_default_folder_is_read_like_tauri_reads_it() {
        assert_eq!(
            found(
                "caps-folder",
                &[
                    ("src-tauri/capabilities/default.json", r#"{ "identifier": "a", "permissions": ["core:default"] }"#),
                    ("src-tauri/capabilities/dev/tools.toml", "identifier = \"b\"\npermissions = [\"connector:default\"]"),
                    ("src-tauri/capabilities/more.json5", "{ capabilities: [{ identifier: 'c', permissions: [{ identifier: 'connector:default' }] }] }"),
                    ("src-tauri/capabilities/list.json", r#"[{ "identifier": "d", "permissions": ["connector:default"], "platforms": ["macOS", "windows", "linux"] }]"#),
                    ("src-tauri/capabilities/phone.json", r#"{ "identifier": "e", "permissions": ["connector:default"], "platforms": ["iOS", "android"] }"#),
                    ("src-tauri/capabilities/schemas/x.json", GRANT),
                    ("src-tauri/gen/schemas/capabilities.json", GRANT),
                    ("src-tauri/target/debug/x.json", GRANT),
                ],
            ),
            [
                "src-tauri/capabilities/list.json: folder!",
                "src-tauri/capabilities/more.json5: folder!",
                "src-tauri/capabilities/dev/tools.toml: folder!",
            ]
        );
    }

    #[test]
    fn the_config_selects_capabilities_and_can_contain_them() {
        let config = json!({ "app": { "security": { "capabilities": [
            "main", { "identifier": "inline", "permissions": ["connector:default"] }
        ] } } })
        .to_string();
        assert_eq!(
            found(
                "caps-config",
                &[
                    ("src-tauri/tauri.conf.json", &config),
                    ("src-tauri/capabilities/dev.json", GRANT),
                ],
            ),
            [
                "src-tauri/tauri.conf.json: config!",
                "src-tauri/capabilities/dev.json: not loaded"
            ]
        );
    }

    #[test]
    fn everything_in_the_permission_grants_the_same() {
        let capability = |permissions: &[&str]| {
            json!({ "identifier": "dev", "permissions": permissions }).to_string()
        };
        let mut all = PERMISSIONS.to_vec();
        // Newer plugins have more, and nobody has to keep the order.
        all.insert(0, "core:default");
        all.push("connector:allow-page-ready");
        let set = |name: &str, permissions: &[&str]| {
            json!({ "set": [{ "identifier": name, "permissions": permissions }] }).to_string()
        };
        let place = "src-tauri/capabilities/dev.json";
        let granted = [format!("{place}: folder!")];
        for (index, (permissions, sets, expected)) in [
            (&*all, vec![], &granted[..]),
            (&all[..all.len() - 2], vec![], &[]),
            (&["connector:allow-push-logs"], vec![], &[]),
            // A set that the app defines, also one inside another.
            (
                &["devtools"],
                vec![set("devtools", &["connector:default"])],
                &granted,
            ),
            (
                &["devtools"],
                vec![set("devtools", &["inner"]), set("inner", &all)],
                &granted,
            ),
            (
                &["devtools"],
                vec![set("devtools", &["devtools", "connector:allow-push-dom"])],
                &[],
            ),
            (&["devtools"], vec![], &[]),
        ]
        .into_iter()
        .enumerate()
        {
            let text = capability(permissions);
            let names: Vec<String> = (0..sets.len())
                .map(|index| format!("src-tauri/permissions/{index}.json"))
                .collect();
            let mut files = vec![(place, &*text)];
            files.extend(
                names
                    .iter()
                    .map(String::as_str)
                    .zip(sets.iter().map(String::as_str)),
            );
            let found = found(&format!("caps-list-{index}"), &files);
            assert_eq!(found, expected, "{permissions:?} {sets:?}");
        }
    }

    #[test]
    fn another_config_file_can_select_a_capability() {
        let config = |identifier: &str| {
            json!({ "app": { "security": { "capabilities": [identifier] } } }).to_string()
        };
        let (plain, dev) = (config("main"), config("dev"));
        assert_eq!(
            found(
                "caps-dev-config",
                &[
                    ("src-tauri/tauri.conf.json", &plain),
                    // For `tauri dev --config src-tauri/tauri.dev.conf.json`.
                    ("src-tauri/tauri.dev.conf.json", &dev),
                    ("src-tauri/capabilities/dev.json", GRANT),
                ],
            ),
            ["src-tauri/capabilities/dev.json: folder"]
        );
    }

    #[test]
    fn capabilities_added_by_code_are_found() {
        let dev = ("src-tauri/capabilities-dev/nested/dev.json", GRANT);
        for (index, (code, expected)) in [
            (
                r#"fn f() { app.add_capability(include_str!("../capabilities-dev/nested/dev.json")); }"#,
                "code",
            ),
            (
                r#"const DEV: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/capabilities-dev/nested/dev.json"));
                   fn f() { app.add_capability(DEV); }"#,
                "code",
            ),
            (
                r#"fn f() { tauri::generate_context!(capabilities = ["capabilities-dev/nested/dev.json"]) }"#,
                "code",
            ),
            // The path is computed.
            ("fn f() { app.add_capability(read(path())); }", "code"),
            // Another capability is added, not this one.
            (
                r#"fn f() { app.add_capability(include_str!("../other.json")); }"#,
                "not loaded",
            ),
            // Not compiled in development, or perhaps in another place.
            (
                r#"fn f() { #[cfg(test)] app.add_capability(include_str!("../capabilities-dev/nested/dev.json")); }"#,
                "not loaded",
            ),
            (
                r#"#[cfg(test)] const DEV: &str = include_str!("../capabilities-dev/nested/dev.json");
                   fn f() { app.add_capability(DEV); }"#,
                "code",
            ),
            (
                r#"fn f() { #[cfg(test)] app.add_capability(include_str!("../capabilities-dev/nested/dev.json"));
                   #[cfg(not(test))] app.add_capability(include_str!("../other.json")); }"#,
                "not loaded",
            ),
            ("fn f() {}", "not loaded"),
        ]
        .into_iter()
        .enumerate()
        {
            let other = r#"{ "identifier": "other", "permissions": [] }"#;
            let files = [dev, ("src-tauri/src/lib.rs", code), ("src-tauri/other.json", other)];
            assert_eq!(
                found(&format!("caps-code-{index}"), &files),
                [format!("{}: {expected}", dev.0)],
                "{code}"
            );
        }
        // In a module, with a file beside the app folder or without a file.
        assert_eq!(
            found(
                "caps-module",
                &[
                    ("shared/dev.json", GRANT),
                    ("src-tauri/src/lib.rs", "mod setup;"),
                    (
                        "src-tauri/src/setup/mod.rs",
                        r#"fn a() { app.add_capability(include_str!("../../../shared/dev.json")) }
                           fn b() { app.add_capability(CapabilityBuilder::new("x").permission("connector:default")) }"#,
                    ),
                ],
            ),
            ["shared/dev.json: code", "src-tauri/src/setup/mod.rs: code",]
        );
    }

    #[test]
    fn build_scripts_can_choose_or_write_capabilities() {
        let dev = ("src-tauri/capabilities-dev/dev.json", GRANT);
        let default = ("src-tauri/capabilities/dev.json", GRANT);
        let pattern = |text: &str| {
            format!("fn main() {{ let a = Attributes::new().capabilities_path_pattern({text}); }}")
        };
        for (index, (script, expected)) in [
            (
                pattern(r#""./capabilities-dev/**/*""#),
                ["src-tauri/capabilities-dev/dev.json: pattern", "src-tauri/capabilities/dev.json: not loaded"],
            ),
            // Chosen by a feature, so no build needs to fail.
            (
                pattern(r#"if cfg!(feature = "dev") { "./capabilities*/*.json" } else { "./capabilities/*.json" }"#),
                ["src-tauri/capabilities/dev.json: pattern", "src-tauri/capabilities-dev/dev.json: pattern"],
            ),
            (
                pattern(r#"&format!("{manifest}/capabilities-dev/*.json")"#),
                ["src-tauri/capabilities-dev/dev.json: pattern", "src-tauri/capabilities/dev.json: not loaded"],
            ),
            (
                pattern(r#"&std::env::var("CAPS").unwrap()"#),
                ["src-tauri/capabilities/dev.json: pattern", "src-tauri/capabilities-dev/dev.json: pattern"],
            ),
            (
                "// capabilities-dev/dev.json\nfn main() { tauri_build::build() }".to_string(),
                ["src-tauri/capabilities/dev.json: folder!", "src-tauri/capabilities-dev/dev.json: not loaded"],
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let files = [dev, default, ("src-tauri/build.rs", script.as_str())];
            assert_eq!(found(&format!("caps-build-{index}"), &files), expected, "{script}");
        }
        // Written for some builds only, whether or not the file is there now.
        let script = r##"fn main() { let file = dir().join("connector.json");
            if cfg!(feature = "connector") { std::fs::write(file, r#"{"permissions":["connector:default"]}"#); } }"##;
        let written = ("src-tauri/capabilities/connector.json", GRANT);
        assert_eq!(
            found("caps-generated", &[("src-tauri/build.rs", script)]),
            ["src-tauri/build.rs: generated"]
        );
        assert_eq!(
            found(
                "caps-generated-2",
                &[("src-tauri/build.rs", script), written]
            ),
            [
                "src-tauri/capabilities/connector.json: generated",
                "src-tauri/build.rs: generated"
            ]
        );
    }
}
