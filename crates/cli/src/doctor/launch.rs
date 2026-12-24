//! The command that starts the app in development with the connector in it.

use std::path::Path;

use serde_json::Value;

use super::project::{mentions, words, Package, Project};

/// How to start the app so that the connector is compiled in.
pub(super) struct Launch {
    /// Ready to run in the working directory.
    pub(super) command: String,
    /// What `command` asks for by name.
    pub(super) features: Vec<String>,
    /// `command` runs a script of a `package.json`.
    pub(super) is_script: bool,
    /// Scripts run `tauri dev`, and none asks for what the connector needs.
    pub(super) lacks_feature: bool,
}

impl Launch {
    /// `features` are the names a script can ask for, `needed` those to ask
    /// for on the command line. `compiles` tells whether a development build
    /// with some of them has the connector.
    pub(super) fn find(
        project: &Project,
        features: &[String],
        needed: &[String],
        compiles: impl Fn(&[String]) -> bool,
    ) -> Self {
        let named = |script: &str| -> Vec<String> {
            let all = mentions(script, "--all-features");
            let named = features.iter().filter(|name| all || mentions(script, name));
            named.cloned().collect()
        };
        let own = project.scripts().find_map(|(dir, name, script)| {
            let features = named(after_tauri_dev(script)?);
            compiles(&features).then_some((dir, name, features))
        });
        if let Some((dir, name, features)) = own {
            let run = format!("{} run {name}", PackageManager::of(dir).name());
            return Self {
                command: project.in_dir(dir, run),
                features,
                is_script: true,
                lacks_feature: false,
            };
        }
        let runs = |(.., script): (&Path, &str, &str)| {
            after_tauri_dev(script).is_some() && !mentions(script, "tauri:dev")
        };
        // A config file or a wrapper around the Tauri CLI can ask for the
        // feature too.
        let may_ask = |(_, name, script): (&Path, &str, &str)| {
            let has_config = |rest| mentions(rest, "--config") || mentions(rest, "-c");
            compiles(&named(script))
                || after_tauri_dev(script).is_some_and(has_config)
                || (name == "tauri" && !mentions(script, "tauri"))
        };
        Self {
            command: tauri_dev(project, needed),
            features: needed.to_vec(),
            is_script: false,
            lacks_feature: project.scripts().any(runs) && !project.scripts().any(may_ask),
        }
    }
}

/// Cargo features named in the Tauri config, on in every `tauri dev`.
pub(super) fn build_features(config: &Value) -> Vec<String> {
    match config.pointer("/build/features") {
        Some(Value::String(feature)) => vec![feature.clone()],
        Some(Value::Array(features)) => features
            .iter()
            .filter_map(|feature| feature.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// What a script says after `tauri dev` or after the name of a script for it:
/// `npm run tauri:dev -- --features x`.
fn after_tauri_dev(script: &str) -> Option<&str> {
    words(script, "tauri").find_map(|at| {
        let rest = &script[at + "tauri".len()..];
        let dev = words(rest, "dev").next()?;
        // `npm run tauri -- dev`, but not `tauri android dev`.
        let separates = |c: char| c == ':' || c == '-' || c.is_whitespace();
        let follows = rest[..dev].chars().all(separates);
        follows.then_some(&rest[dev + "dev".len()..])
    })
}

/// `tauri dev` with `features`, through whatever starts the Tauri CLI here.
pub(super) fn tauri_dev(project: &Project, features: &[String]) -> String {
    let flags = match features {
        [] => String::new(),
        features => format!(" --features {}", features.join(",")),
    };
    let has = |package: &&Package, pointer: &str| {
        let json = package.json.as_ref().ok();
        json.is_some_and(|json| json.pointer(pointer).is_some())
    };
    let find = |pointer: &str| project.packages.iter().find(|p| has(p, pointer));
    if let Some(package) = find("/scripts/tauri") {
        let manager = PackageManager::of(&package.dir);
        // npm keeps flags for itself unless they follow `--`.
        let separator = if manager == PackageManager::Npm && !flags.is_empty() {
            " --"
        } else {
            ""
        };
        let command = format!("{} run tauri dev{separator}{flags}", manager.name());
        return project.in_dir(&package.dir, command);
    }
    let cli = find("/devDependencies/@tauri-apps~1cli")
        .or_else(|| find("/dependencies/@tauri-apps~1cli"));
    if let Some(package) = cli {
        let run = PackageManager::of(&package.dir).run_binary();
        return project.in_dir(&package.dir, format!("{run} tauri dev{flags}"));
    }
    project.in_dir(&project.root, format!("cargo tauri dev{flags}"))
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PackageManager {
    Bun,
    Npm,
    Pnpm,
    Yarn,
}

impl PackageManager {
    /// The one whose lock file is nearest to `dir`, else npm.
    fn of(dir: &Path) -> Self {
        let locks = [
            ("bun.lock", Self::Bun),
            ("bun.lockb", Self::Bun),
            ("pnpm-lock.yaml", Self::Pnpm),
            ("yarn.lock", Self::Yarn),
            ("package-lock.json", Self::Npm),
        ];
        let top = super::project::repository(dir);
        dir.ancestors()
            .take_while(|dir| dir.starts_with(top))
            .find_map(|dir| {
                let lock = locks.iter().find(|(lock, _)| dir.join(lock).is_file());
                lock.map(|(_, manager)| *manager)
            })
            .unwrap_or(Self::Npm)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Bun => "bun",
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
        }
    }

    /// Runs a binary of an installed package.
    fn run_binary(self) -> &'static str {
        match self {
            Self::Bun => "bunx",
            Self::Npm => "npx",
            Self::Pnpm => "pnpm exec",
            Self::Yarn => "yarn",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::project::tests::{Files, Fixture};
    use super::*;
    use serde_json::json;

    /// How to start a project whose connector needs all of `needed`.
    fn launch(name: &str, needed: &[&str], files: Files) -> Launch {
        let fixture = Fixture::new(name, files);
        fixture.write("src-tauri/tauri.conf.json", "{}");
        let project = fixture.locate("").unwrap();
        let needed: Vec<String> = needed.iter().map(|name| name.to_string()).collect();
        Launch::find(&project, &needed, &needed, |features| {
            needed.iter().all(|feature| features.contains(feature))
        })
    }

    #[test]
    fn scripts_that_turn_the_connector_on_are_found() {
        for (index, (script, starts, lacks_feature)) in [
            ("tauri dev --features dev-connector", true, false),
            (
                "tauri dev -f=dev-connector --port 3 && echo ok",
                true,
                false,
            ),
            ("cargo tauri dev -- -F other,dev-connector", true, false),
            (
                "cd src-tauri && A='b c' cargo tauri dev --features \\\"dev-connector\\\"",
                true,
                false,
            ),
            (
                "concurrently vite 'tauri dev --features dev-connector'",
                true,
                false,
            ),
            ("npm run tauri dev -- --features dev-connector", true, false),
            ("npm run tauri -- dev --features dev-connector", true, false),
            // Of the script `tauri:dev`, wherever that is.
            ("npm run tauri:dev -- --features dev-connector", true, false),
            ("tauri dev --all-features", true, false),
            ("tauri dev", false, true),
            ("tauri dev --features dev-connector-2", false, true),
            // What these ask for is written somewhere else.
            ("npm run tauri:dev", false, false),
            (
                "tauri dev --config src-tauri/tauri.dev.conf.json",
                false,
                false,
            ),
            ("tauri dev -c src-tauri/tauri.dev.conf.json", false, false),
            ("FEATURES=dev-connector node run.mjs", false, false),
            // Not `tauri dev`.
            ("tauri build --features dev-connector", false, false),
            ("tauri android dev", false, false),
            ("vite dev", false, false),
            ("echo tauri-dev", false, false),
        ]
        .into_iter()
        .enumerate()
        {
            let package = format!(r#"{{ "scripts": {{ "app": "{script}" }} }}"#);
            let files = [("package.json", &*package)];
            let launch = launch(&format!("run-{index}"), &["dev-connector"], &files);
            assert_eq!(launch.is_script, starts, "{script}");
            assert_eq!(launch.command == "npm run app", starts, "{script}");
            assert_eq!(launch.lacks_feature, lacks_feature, "{script}");
        }
    }

    #[test]
    fn a_wrapper_around_the_tauri_cli_can_add_the_feature() {
        for (index, (tauri, lacks_feature)) in [
            ("node scripts/tauri.mjs", false),
            ("tauri", true),
            ("cargo tauri", true),
        ]
        .into_iter()
        .enumerate()
        {
            let package =
                format!(r#"{{ "scripts": {{ "tauri": "{tauri}", "app": "npm run tauri dev" }} }}"#);
            let files = [("package.json", &*package)];
            let launch = launch(&format!("wrapper-{index}"), &["dev-connector"], &files);
            assert_eq!(launch.lacks_feature, lacks_feature, "{tauri}");
            assert_eq!(
                launch.command, "npm run tauri dev -- --features dev-connector",
                "{tauri}"
            );
        }
    }

    #[test]
    fn features_in_the_config_are_a_name_or_a_list() {
        for (config, features) in [
            (json!({ "build": { "features": "one" } }), &["one"][..]),
            (json!({ "build": { "features": ["a", "b"] } }), &["a", "b"]),
            (json!({ "build": {} }), &[]),
        ] {
            assert_eq!(build_features(&config), features);
        }
    }

    #[test]
    fn the_suggested_command_compiles_the_connector_in() {
        let dev = r#"{ "scripts": {
            "dev": "vite", "tauri": "tauri", "tauri:dev": "tauri dev",
            "tauri:dev:connector": "tauri dev --features dev-connector" } }"#;
        let tauri = r#"{ "devDependencies": { "@tauri-apps/cli": "2" } }"#;
        let cases: &[(&str, &[&str], Files, &str)] = &[
            (
                "script",
                &["dev-connector"],
                &[("package.json", dev), ("bun.lock", "")],
                "bun run tauri:dev:connector",
            ),
            (
                "plain",
                &[],
                &[("package.json", dev), ("yarn.lock", "")],
                "yarn run tauri:dev",
            ),
            // Another feature than the script turns on.
            (
                "npm",
                &["connector"],
                &[("package.json", dev)],
                "npm run tauri dev -- --features connector",
            ),
            (
                "binary",
                &["a", "b"],
                &[("ui/package.json", tauri), ("pnpm-lock.yaml", "")],
                "cd ui && pnpm exec tauri dev --features a,b",
            ),
            (
                "cargo",
                &["dev-connector"],
                &[],
                "cargo tauri dev --features dev-connector",
            ),
        ];
        for (name, needed, files, command) in cases {
            let launch = launch(&format!("command-{name}"), needed, files);
            assert_eq!(launch.command, *command, "{name}");
        }
    }
}
