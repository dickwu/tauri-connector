//! `tauri-connector doctor` — diagnose the current project's setup.
//!
//! Finds the app that every other command would use and the Tauri project it
//! belongs to, then checks the project's files (Cargo dependency, plugin
//! registration, capability, dev script), the running app (WebSocket, MCP)
//! and the configuration of Claude Code. Anything missing is reported with a
//! concrete fix instruction. Exits non-zero when one or more required checks
//! fail so it is CI-friendly.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use connector_client::discovery::{self, ConnectionOptions};
use connector_client::ports;
use connector_client::project::ProjectFacts;

use crate::hook::{self, HookState};
use crate::skills::{self, SkillCopy};
use crate::versions::VersionWarning;

mod capabilities;
mod cfg;
mod launch;
mod manifest;
mod mcp_config;
mod mcp_probe;
mod project;
mod runtime;
mod setup;
mod source;

use mcp_config::Clients;
use project::{repository, Project};
use runtime::{App, Expected};
use setup::{Setup, SetupPattern};

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const SYM_OK: &str = "✓";
const SYM_FAIL: &str = "✗";
const SYM_WARN: &str = "!";
const SYM_INFO: &str = "-";

/// Indent every line of a snippet by two spaces so it nests cleanly under a
/// Fix: header when rendered by `print_text`.
fn indent_snippet(s: &str) -> String {
    s.lines()
        .map(|l| format!("  {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Ok,
    Fail,
    Warn,
    /// Worth knowing, nothing to repair.
    Info,
}

impl Status {
    fn symbol(self) -> &'static str {
        match self {
            Status::Ok => SYM_OK,
            Status::Fail => SYM_FAIL,
            Status::Warn => SYM_WARN,
            Status::Info => SYM_INFO,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Fail => "fail",
            Status::Warn => "warn",
            Status::Info => "info",
        }
    }
}

struct Check {
    label: String,
    status: Status,
    detail: Option<String>,
    fix: Option<String>,
}

impl Check {
    fn ok(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: Status::Ok,
            detail: None,
            fix: None,
        }
    }
    fn fail(label: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: Status::Fail,
            detail: None,
            fix: Some(fix.into()),
        }
    }
    fn warn(label: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: Status::Warn,
            detail: None,
            fix: Some(fix.into()),
        }
    }
    fn info(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            status: Status::Info,
            detail: Some(detail.into()),
            fix: None,
        }
    }
    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

struct Section {
    name: &'static str,
    checks: Vec<Check>,
}

/// Options for the doctor command.
pub struct Options {
    /// Emit machine-readable JSON instead of the text checklist.
    pub json: bool,
    /// Skip live WebSocket/MCP probes (offline/CI mode).
    pub no_runtime: bool,
    /// Global `--pid-file`: read this `.connector.json` instead of searching
    /// the project's target directories.
    pub pid_file: Option<PathBuf>,
    /// The app the global connection flags select (`--port`, `--host`,
    /// `--app-id`, `--project`, ...), resolved like every other command.
    pub connection: connector_client::discovery::ConnectionOptions,
}

/// Run the doctor. Returns `Err` when one or more FAIL checks were reported so
/// the process exits non-zero; warnings and skips do not fail the run.
pub async fn run(opts: Options) -> Result<(), String> {
    let cwd = opts.connection.cwd.clone();
    let asked = names_an_app(&opts.connection);
    let pid_file = opts
        .pid_file
        .or_else(|| discovery::env_value("TAURI_CONNECTOR_PID_FILE").map(PathBuf::from));
    let survey = match opts.no_runtime {
        true => None,
        false => Some(discovery::survey(opts.connection).await),
    };
    let mut app = survey.as_ref().and_then(App::of);

    let running = app.as_ref().map(App::facts);
    let project = find_project(&cwd, running.as_ref(), asked);
    let setup = project.as_ref().map(Setup::of);
    let root = project.as_ref().map_or(&*cwd, |project| &*project.root);
    // The files here are about another project if the flags chose its app.
    let related = cwd.starts_with(repository(root)) || root.starts_with(&cwd);
    let here = if related { &cwd } else { root };
    let clients = Clients::read(here, root);
    // Fix text names the MCP port the app actually bound, not 9556.
    let mcp_port = app
        .as_ref()
        .and_then(App::mcp_port)
        .or_else(|| recorded_mcp_port(root, project.as_ref(), pid_file.as_deref()))
        .or_else(|| ports::env_exact_port(ports::MCP_PORT_VAR))
        .unwrap_or(ports::DEFAULT_MCP_RANGE.0);

    let warnings = crate::versions::current_warnings(None, None);
    let mut sections = vec![check_environment(&cwd, project.as_ref(), warnings)];
    sections.extend(setup.as_ref().map(Setup::section));
    if let Some(survey) = &survey {
        let expected = Expected {
            project: project.as_ref(),
            start: setup
                .as_ref()
                .map_or("tauri dev --features dev-connector", |setup| {
                    &setup.launch.command
                }),
            asked,
            pid_file: pid_file.as_deref(),
            clients: &clients,
        };
        sections.push(runtime::section(survey, app.as_mut(), &expected).await);
    }
    let home = std::env::home_dir();
    let mut integration = clients.checks(mcp_port);
    if let Some(project) = &project {
        integration.push(check_hook(project, here, home.as_deref()));
    }
    integration.extend(check_skill_copies(project.as_ref(), here, home.as_deref()));
    sections.push(Section {
        name: "Integration",
        checks: integration,
    });

    if opts.json {
        let pattern = setup.map_or(SetupPattern::None, |setup| setup.pattern);
        let app = app.map_or(Value::Null, |app| app.json());
        match serde_json::to_string_pretty(&json_report(&sections, pattern, &app)) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("Failed to serialize doctor JSON: {e}"),
        }
    } else {
        for line in text_lines(&sections) {
            println!("{line}");
        }
    }

    verdict(&sections)
}

/// Any failed check fails the run (exit 1); warnings never do.
fn verdict(sections: &[Section]) -> Result<(), String> {
    if any_fail(sections) {
        Err("doctor found problems — see the Fix lines above".to_string())
    } else {
        Ok(())
    }
}

// ----- project detection ---------------------------------------------------

/// Whether the connection flags say which app is meant.
fn names_an_app(flags: &ConnectionOptions) -> bool {
    flags.host.is_some()
        || flags.port.is_some()
        || flags.app_id.is_some()
        || flags.app_instance_id.is_some()
        || flags.project.is_some()
        || flags.pid_file.is_some()
}

/// The project to check: the one around the working directory, unless the flags
/// name the app of another. Without one, that of the only `running` app.
fn find_project(cwd: &Path, running: Option<&ProjectFacts<'_>>, asked: bool) -> Option<Project> {
    let here = Project::locate(cwd, running);
    let is_other = |here: &Project| running.is_some_and(|app| here.owns(app, None) == Some(false));
    let is_meant = here.as_ref().is_some_and(|here| !(asked && is_other(here)));
    if is_meant {
        return here;
    }
    running.and_then(|app| Project::of(cwd, app)).or(here)
}

/// The MCP port in the newest record of the project's app, which is likely to
/// get the same one again. The records near `root` can also be those of other
/// apps in the same workspace.
fn recorded_mcp_port(
    root: &Path,
    project: Option<&Project>,
    pid_file: Option<&Path>,
) -> Option<u16> {
    let fits = |record: &discovery::ConnectorInstance| {
        let app = ProjectFacts::of(None, Some(record));
        project.is_none_or(|project| project.owns(&app, Some(record)) != Some(false))
    };
    discovery::discover_instances(root, None, pid_file)
        .into_iter()
        .filter(fits)
        .max_by_key(|record| record.started_at)?
        .mcp_port
}

// ----- section: environment ------------------------------------------------

/// `warnings` are those about the versions of the CLI on this machine.
fn check_environment(
    cwd: &Path,
    project: Option<&Project>,
    warnings: Vec<VersionWarning>,
) -> Section {
    let mut checks = Vec::new();

    checks.push(Check::ok(format!("CLI version {CURRENT_VERSION}")));
    checks.extend(version_checks(warnings));
    checks.push(Check::ok(format!("Working directory {}", cwd.display())));

    match project {
        Some(project) => checks.extend(check_project(project)),
        None => checks.push(
            Check::warn(
                "No Tauri project found near the working directory",
                "run from the directory that contains `src-tauri/`:\n  $ cd path/to/your-tauri-app\n  $ tauri-connector doctor",
            )
            .with_detail(
                "setup checks skipped — open a Tauri v2 project first".to_string(),
            ),
        ),
    }

    Section {
        name: "Environment",
        checks,
    }
}

fn check_project(project: &Project) -> Vec<Check> {
    let file = project.config_file.display().to_string();
    let mut checks = vec![match &project.config {
        Ok(_) => Check::ok("Tauri v2 project detected").with_detail(file),
        Err(error) => Check::fail(
            format!("{file} cannot be read"),
            "correct the file; the Tauri CLI cannot read it either",
        )
        .with_detail(error.clone()),
    }];
    if !project.other_apps.is_empty() {
        let others: Vec<String> = project
            .other_apps
            .iter()
            .map(|app| project.rel(app))
            .collect();
        checks.push(Check::info(
            "There are more Tauri apps in this directory",
            format!(
                "run doctor in the folder of one to check it: {}",
                others.join(", ")
            ),
        ));
    }
    checks
}

/// Version drift warnings as doctor checks (warn, never fail).
fn version_checks(warnings: Vec<VersionWarning>) -> Vec<Check> {
    warnings
        .into_iter()
        .map(|warning| {
            Check::warn(warning.message, warning.fix).with_detail(warning.code.to_string())
        })
        .collect()
}

// ----- section: integration ------------------------------------------------

/// Where a project can keep settings and skills for agents: this directory,
/// the project's and the repository's.
fn agent_dirs<'a>(project: &'a Project, here: &'a Path) -> Vec<&'a Path> {
    let mut dirs = vec![here];
    for dir in [&project.root, repository(&project.root)] {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The hook that `tauri-connector hook install` writes, in the settings of the
/// project and of the user.
fn check_hook(project: &Project, here: &Path, home: Option<&Path>) -> Check {
    let install = |dir: &Path| project.in_dir(dir, "tauri-connector hook install".to_string());
    let mut installed = None;
    let mut unused = None;
    let dirs = agent_dirs(project, here).into_iter();
    for dir in dirs.map(Some).chain([None]) {
        let Some(base) = dir.or(home) else {
            continue;
        };
        let script = hook::script_path(base);
        let mut found = false;
        // Claude Code has no local settings for all projects.
        let files: &[&str] = match dir {
            Some(_) => &["settings.local.json", "settings.json"],
            None => &["settings.json"],
        };
        for file in files {
            let path = base.join(".claude").join(file);
            let place = project.rel(&path);
            // `hook install` writes the user's own entry, and the script.
            let mut is_repaired = *file == "settings.local.json";
            let (label, detail) = match hook::state(&path, dir) {
                HookState::Missing => continue,
                HookState::Installed => {
                    found = true;
                    installed = installed.or(Some(place));
                    continue;
                }
                HookState::Invalid => (
                    format!("Claude Code ignores the auto-detect hook in {place}"),
                    "its entry does not have the format of a Claude Code hook; 0.17.12 and older wrote it like that".to_string(),
                ),
                HookState::NoScript(missing) => {
                    is_repaired |= missing == script;
                    (
                        format!("Hook entry in {place} but its script is missing"),
                        format!("it runs {}", missing.display()),
                    )
                }
            };
            let first = if is_repaired {
                "install it again".to_string()
            } else {
                format!("remove the entry from {place}, then install the hook")
            };
            let install = install(dir.unwrap_or(&project.root));
            return Check::warn(label, format!("{first}:\n  $ {install}")).with_detail(detail);
        }
        if !found && dir.is_some() && script.is_file() {
            unused = unused.or(dir);
        }
    }
    match (installed, unused) {
        (Some(place), _) => {
            Check::ok("Claude Code auto-detect hook installed").with_detail(place)
        }
        (None, Some(dir)) => Check::warn(
            "Hook script present but no Claude Code settings run it",
            format!("finish wiring the hook:\n  $ {}", install(dir)),
        ),
        (None, None) => Check::info(
            "Claude Code auto-detect hook not installed (optional)",
            "it tells Claude Code with every prompt which app of the project runs, and on which ports: tauri-connector hook install",
        ),
    }
}

/// The copies of the skill that agents read in the project and in the home
/// folder. An old one describes commands and answers that have changed since.
fn check_skill_copies(project: Option<&Project>, here: &Path, home: Option<&Path>) -> Vec<Check> {
    let mut dirs: Vec<&Path> = home.into_iter().collect();
    let in_project = project.map_or(Vec::new(), |project| agent_dirs(project, here));
    dirs.extend(in_project.into_iter().filter(|dir| Some(*dir) != home));
    let copies = skills::installed_copies(&dirs);
    let list = |copies: Vec<&SkillCopy>| {
        let lines: Vec<_> = copies.into_iter().map(SkillCopy::describe).collect();
        lines.join("\n")
    };

    let mut checks = Vec::new();
    for dir in dirs {
        let is_old = |copy: &&SkillCopy| copy.base == dir && copy.compared_to_cli().is_lt();
        let old: Vec<_> = copies.iter().filter(is_old).collect();
        if old.is_empty() {
            continue;
        }
        let agents: BTreeSet<_> = old.iter().flat_map(|copy| &copy.agents).collect();
        let agents: String = agents.iter().map(|agent| format!(" -a {agent}")).collect();
        // The installer replaces the whole folder. This CLI has only its
        // documents, not the scripts beside them.
        let add = |scope| format!("npx skills add dickwu/tauri-connector{scope}{agents} -y");
        let (place, command) = match project {
            Some(project) if Some(dir) != home => ("this project", project.in_dir(dir, add(""))),
            _ => ("the home folder", add(" -g")),
        };
        let mut fix = format!("install it again, with its scripts:\n  $ {command}");
        for copy in old.iter().filter(|copy| !copy.is_replaced()) {
            let dir = copy.dir.display();
            fix.push_str(&format!("\nthen delete {dir}, which this leaves as it is"));
        }
        let label = format!(
            "The tauri-connector skill in {place} is older than this CLI ({CURRENT_VERSION})"
        );
        checks.push(Check::warn(label, fix).with_detail(list(old)));
    }
    let is_newer = |copy: &&SkillCopy| copy.compared_to_cli().is_gt();
    let newer: Vec<_> = copies.iter().filter(is_newer).collect();
    if !newer.is_empty() {
        let label = format!(
            "This CLI ({CURRENT_VERSION}) is older than the installed tauri-connector skill"
        );
        let fix = "upgrade the CLI so it matches the skill: `brew upgrade tauri-connector` or `cargo install connector-cli --locked`";
        checks.push(Check::warn(label, fix).with_detail(list(newer)));
    }
    if checks.is_empty() && !copies.is_empty() {
        let label = "The installed tauri-connector skill matches this CLI";
        checks.push(Check::ok(label).with_detail(list(copies.iter().collect())));
    }
    checks
}

// ----- rendering -----------------------------------------------------------

fn text_lines(sections: &[Section]) -> Vec<String> {
    let mut lines = vec![
        format!("tauri-connector doctor v{CURRENT_VERSION}"),
        "=".repeat(29 + CURRENT_VERSION.len()),
        String::new(),
    ];
    for section in sections {
        lines.push(section.name.to_string());
        for c in &section.checks {
            lines.push(format!("  {} {}", c.status.symbol(), c.label));
            let detail = c.detail.iter().flat_map(|detail| detail.lines());
            lines.extend(detail.map(|line| format!("      {line}")));
            for (i, line) in c.fix.iter().flat_map(|fix| fix.lines()).enumerate() {
                let head = if i == 0 { "Fix: " } else { "     " };
                lines.push(format!("      {head}{line}"));
            }
        }
        lines.push(String::new());
    }

    let count = |status| count(sections, status);
    let (fail, warn) = (count(Status::Fail), count(Status::Warn));
    lines.push(format!(
        "Summary: {} ok · {warn} warn · {fail} fail",
        count(Status::Ok)
    ));
    lines.push(
        if fail > 0 {
            "Run the `Fix` commands above and re-run `tauri-connector doctor`."
        } else if warn > 0 {
            "Warnings are non-blocking; address them when convenient."
        } else {
            "All checks passed — you're good to go."
        }
        .to_string(),
    );
    lines
}

/// The repairs are only in `fixes`; `section` and `label` name the check.
fn json_report(sections: &[Section], pattern: SetupPattern, app: &Value) -> Value {
    let count = |status| count(sections, status);
    json!({
        "cli_version": CURRENT_VERSION,
        "setup_pattern": pattern.as_str(),
        "app": app,
        "summary": {
            "ok": count(Status::Ok),
            "fail": count(Status::Fail),
            "warn": count(Status::Warn),
            "info": count(Status::Info),
            "passed": !any_fail(sections),
        },
        "fixes": fix_suggestions(sections),
        "sections": sections.iter().map(|s| json!({
            "name": s.name,
            "checks": s.checks.iter().map(|c| json!({
                "label": c.label,
                "status": c.status.as_str(),
                "detail": c.detail,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

fn fix_suggestions(sections: &[Section]) -> Vec<Value> {
    sections
        .iter()
        .flat_map(|section| {
            section.checks.iter().filter_map(move |check| {
                check.fix.as_ref().map(|fix| {
                    json!({
                        "section": section.name,
                        "label": check.label,
                        "status": check.status.as_str(),
                        "fix": fix,
                    })
                })
            })
        })
        .collect()
}

fn count(sections: &[Section], status: Status) -> usize {
    let checks = sections.iter().flat_map(|section| &section.checks);
    checks.filter(|check| check.status == status).count()
}

fn any_fail(sections: &[Section]) -> bool {
    count(sections, Status::Fail) > 0
}

// ----- tests ---------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::project::tests::{Files, Fixture};
    use super::*;

    fn section(checks: Vec<Check>) -> Section {
        Section {
            name: "Test",
            checks,
        }
    }

    #[test]
    fn a_failed_check_fails_the_run_and_a_warning_does_not() {
        let harmless = section(vec![
            Check::ok("a"),
            Check::info("b", "detail"),
            Check::warn("c", "fix"),
        ]);
        let failed = section(vec![Check::fail("d", "fix")]);
        assert!(verdict(std::slice::from_ref(&harmless)).is_ok());
        assert!(verdict(&[harmless, failed]).is_err());
    }

    #[test]
    fn every_fix_is_printed_once() {
        let sections = [section(vec![
            Check::ok("fine").with_detail("where"),
            Check::warn("odd", "do this\nand that"),
            Check::fail("broken", "repair it").with_detail("why"),
        ])];
        let text = text_lines(&sections).join("\n");
        let expected = "\
  ✓ fine
      where
  ! odd
      Fix: do this
           and that
  ✗ broken
      why
      Fix: repair it

Summary: 1 ok · 1 warn · 1 fail
";
        assert!(text.contains(expected), "{text}");

        let app = json!({ "name": "App" });
        assert_eq!(
            json_report(&sections, SetupPattern::Legacy, &app),
            json!({
                "cli_version": CURRENT_VERSION,
                "setup_pattern": "legacy",
                "app": app,
                "summary": { "ok": 1, "fail": 1, "warn": 1, "info": 0, "passed": false },
                "fixes": [
                    { "section": "Test", "label": "odd", "status": "warn", "fix": "do this\nand that" },
                    { "section": "Test", "label": "broken", "status": "fail", "fix": "repair it" },
                ],
                "sections": [{
                    "name": "Test",
                    "checks": [
                        { "label": "fine", "status": "ok", "detail": "where" },
                        { "label": "odd", "status": "warn", "detail": null },
                        { "label": "broken", "status": "fail", "detail": "why" },
                    ],
                }],
            })
        );
    }

    #[test]
    fn the_project_is_the_one_that_the_flags_or_the_directory_mean() {
        let fixture = Fixture::new(
            "find",
            &[
                ("here/src-tauri/tauri.conf.json", "{}"),
                ("here/src/x", ""),
                ("there/src-tauri/tauri.conf.json", "{}"),
                ("none/x", ""),
            ],
        );
        let dir = |name: &str| fixture.0.join(name);
        let (here, there) = (dir("here"), dir("there"));
        let found = |cwd: &Path, running_at: Option<&Path>, asked| {
            let running = running_at.map(|root| ProjectFacts {
                root: Some(root),
                ..ProjectFacts::default()
            });
            find_project(cwd, running.as_ref(), asked).map(|project| project.root)
        };
        // Flags mean one app, wherever its project is.
        assert_eq!(found(&here, Some(&there), true), Some(there.clone()));
        // An app that merely runs does not make this another project,
        assert_eq!(found(&here, Some(&there), false), Some(here.clone()));
        assert_eq!(found(&here.join("src"), None, false), Some(here.clone()));
        // but settles which of several is meant.
        assert_eq!(found(&fixture.0, None, false), Some(here.clone()));
        assert_eq!(found(&fixture.0, Some(&there), false), Some(there.clone()));
        assert_eq!(found(&dir("none"), Some(&there), false), Some(there));
        assert_eq!(found(&dir("none"), None, false), None);
        // The project of an app on another machine is not here.
        assert_eq!(found(&here, Some(&dir("remote")), true), Some(here));

        // Of a workspace whose folder holds an app itself, started from
        // `target/`: each of its apps names that folder.
        let fixture = project::tests::workspace("find-workspace");
        fixture.write("src-tauri/Cargo.toml", "[package]\nname = \"main\"");
        let config = r#"{ "identifier": "com.example.main" }"#;
        fixture.write("src-tauri/tauri.conf.json", config);
        let (main, a) = (&fixture.0, fixture.0.join("apps/a"));
        for (cwd, app_id, expected) in [
            (&a, "com.example.a", &a),
            (&a, "com.example.main", main),
            (&a, "com.example.debug", &a),
            (main, "com.example.a", &a),
            (main, "com.example.main", main),
            (main, "com.example.debug", main),
        ] {
            let running = ProjectFacts {
                root: Some(main),
                app_id: Some(app_id),
                ..ProjectFacts::default()
            };
            let found = find_project(cwd, Some(&running), true).unwrap();
            assert_eq!(&found.root, expected, "{} {app_id}", cwd.display());
        }
    }

    #[test]
    fn a_project_is_named_with_what_is_odd_about_it() {
        let fixture = Fixture::new(
            "environment",
            &[
                ("a/src-tauri/tauri.conf.json", "{\n  identifier 'a' }"),
                ("b/src-tauri/tauri.conf.json", "{}"),
            ],
        );
        let project = fixture.locate("").unwrap();
        let checks = check_project(&project);
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].status, Status::Fail);
        let label = &checks[0].label;
        assert!(label.ends_with("tauri.conf.json cannot be read"), "{label}");
        assert_eq!(
            checks[0].detail.as_deref(),
            Some("expected colon at line 2 column 14")
        );
        assert_eq!(checks[1].status, Status::Info);
        let others = checks[1].detail.as_deref().unwrap();
        let other = Path::new("b").join("src-tauri").display().to_string();
        assert!(others.ends_with(&other), "{others}");

        let old = VersionWarning {
            code: "cli",
            message: "an older binary".into(),
            fix: "update it".into(),
        };
        let section = check_environment(&fixture.0.join("a"), None, vec![old]);
        let labels = |status| {
            let checks = section.checks.iter();
            let checks = checks.filter(move |check| check.status == status);
            checks.map(|check| check.label.as_str()).collect::<Vec<_>>()
        };
        assert_eq!(
            labels(Status::Warn),
            [
                "an older binary",
                "No Tauri project found near the working directory"
            ]
        );
        assert_eq!(labels(Status::Ok).len(), 2, "version and directory");
    }

    #[test]
    fn the_newest_record_of_the_project_names_the_mcp_port() {
        let fixture = Fixture::new(
            "records",
            &[
                ("here/src-tauri/tauri.conf.json", "{}"),
                ("there/src-tauri/tauri.conf.json", "{}"),
            ],
        );
        let (here, there) = (fixture.0.join("here"), fixture.0.join("there"));
        for (file, started_at, root, mcp_port) in [
            (".connector.json", 1, &here, 9557),
            (".connector-2.json", 2, &here, 9558),
            (".connector-3.json", 3, &there, 9559),
        ] {
            let record = json!({
                "pid": 1,
                "ws_port": 9555,
                "mcp_port": mcp_port,
                "started_at": started_at,
                "project_root": root,
            });
            fixture.write(
                &format!("here/src-tauri/target/{file}"),
                &record.to_string(),
            );
        }
        let port = |dir: &str, pid_file| {
            let project = fixture.locate(dir);
            recorded_mcp_port(&fixture.0.join(dir), project.as_ref(), pid_file)
        };
        assert_eq!(port("here", None), Some(9558));
        let newest = here.join("src-tauri/target/.connector-3.json");
        assert_eq!(port("there", Some(&newest)), Some(9559));
        assert_eq!(port("there", None), None);

        // Two apps of a workspace leave their records in one folder.
        let fixture = project::tests::workspace("records-workspace");
        for (app, started_at) in [("a", 2), ("b", 1)] {
            let record = json!({
                "pid": 1,
                "ws_port": 9555,
                "mcp_port": 9556 + started_at,
                "started_at": started_at,
                "app_id": format!("com.example.{app}"),
                "project_root": fixture.0,
            });
            let file = format!("target/.connector-{started_at}.json");
            fixture.write(&file, &record.to_string());
        }
        for (dir, port) in [("apps/a", 9558), ("apps/b", 9557)] {
            let project = fixture.locate(dir).unwrap();
            let found = recorded_mcp_port(&project.root, Some(&project), None);
            assert_eq!(found, Some(port), "{dir}");
        }
    }

    /// The check for a project in `app/`, a folder of a repository, with the
    /// home folder in `home/`.
    fn hook_check(name: &str, files: Files) -> Check {
        let fixture = Fixture::new(name, files);
        fixture.write("app/src-tauri/tauri.conf.json", "{}");
        let project = fixture.locate("app").unwrap();
        let here = fixture.0.join("app");
        check_hook(&project, &here, Some(&fixture.0.join("home")))
    }

    #[test]
    fn the_hook_must_be_one_that_claude_code_runs() {
        const HOOK: &str = r#"{ "hooks": { "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "bash .claude/hooks/tauri-connector-detect.sh" }] }] } }"#;
        const FLAT: &str = r#"{ "hooks": { "UserPromptSubmit": [{ "matcher": "", "command": "bash .claude/hooks/tauri-connector-detect.sh" }] } }"#;
        const SCRIPT: (&str, &str) = ("app/.claude/hooks/tauri-connector-detect.sh", "");
        const LOCAL: &str = "app/.claude/settings.local.json";
        const SHARED: &str = "app/.claude/settings.json";
        // From before the project's folder got another name.
        let gone = if cfg!(windows) { "C:/gone" } else { "/gone" };
        let moved = &*HOOK.replace(".claude/hooks", gone);

        let cases: &[(Files, Status, &str, &str)] = &[
            (&[], Status::Info, "not installed (optional)", ""),
            (&[(LOCAL, "{}")], Status::Info, "not installed", ""),
            (
                &[SCRIPT, (LOCAL, HOOK)],
                Status::Ok,
                "Claude Code auto-detect hook installed",
                "",
            ),
            (&[SCRIPT, (SHARED, HOOK)], Status::Ok, "installed", ""),
            (
                &[
                    (".claude/hooks/tauri-connector-detect.sh", ""),
                    (".claude/settings.local.json", HOOK),
                ],
                Status::Ok,
                "installed",
                "",
            ),
            (
                &[("home/.claude/settings.json", HOOK)],
                Status::Ok,
                "installed",
                "",
            ),
            (
                &[("home/.claude/settings.local.json", HOOK)],
                Status::Info,
                "not installed",
                "",
            ),
            (
                &[SCRIPT, (LOCAL, FLAT)],
                Status::Warn,
                "Claude Code ignores the auto-detect hook in .claude/settings.local.json",
                "install it again:\n  $ tauri-connector hook install",
            ),
            (
                &[SCRIPT, (LOCAL, HOOK), (SHARED, FLAT)],
                Status::Warn,
                "Claude Code ignores the auto-detect hook in .claude/settings.json",
                "remove the entry from .claude/settings.json, then install the hook:\n  $ tauri-connector hook install",
            ),
            (
                &[(LOCAL, HOOK)],
                Status::Warn,
                "Hook entry in .claude/settings.local.json but its script is missing",
                "install it again:\n  $ tauri-connector hook install",
            ),
            (
                &[(SHARED, HOOK)],
                Status::Warn,
                "Hook entry in .claude/settings.json but its script is missing",
                "install it again:\n  $ tauri-connector hook install",
            ),
            (
                &[SCRIPT, (LOCAL, moved)],
                Status::Warn,
                "Hook entry in .claude/settings.local.json but its script is missing",
                "install it again:\n  $ tauri-connector hook install",
            ),
            (
                &[SCRIPT, (SHARED, moved)],
                Status::Warn,
                "Hook entry in .claude/settings.json but its script is missing",
                "remove the entry from .claude/settings.json, then install the hook:\n  $ tauri-connector hook install",
            ),
            (
                &[("home/.claude/settings.json", moved)],
                Status::Warn,
                "home/.claude/settings.json but its script is missing",
                "remove the entry from ",
            ),
            (
                &[SCRIPT],
                Status::Warn,
                "Hook script present but no Claude Code settings run it",
                "finish wiring the hook:\n  $ tauri-connector hook install",
            ),
        ];
        for (index, (files, status, label, fix)) in cases.iter().enumerate() {
            let check = hook_check(&format!("hook-{index}"), files);
            let found = check.label.replace('\\', "/");
            assert_eq!(check.status, *status, "{files:?}: {found}");
            assert!(found.contains(label), "{files:?}: {found}");
            let found = check.fix.unwrap_or_default().replace('\\', "/");
            assert!(found.starts_with(fix), "{files:?}: {found}");
            assert_eq!(found.is_empty(), fix.is_empty(), "{files:?}: {found}");
        }
    }

    #[test]
    fn an_old_copy_of_the_skill_is_installed_again() {
        let fixture = Fixture::new("skills", &[("app/src-tauri/tauri.conf.json", "{}")]);
        let project = fixture.locate("app").unwrap();
        let (here, home) = (fixture.0.join("app"), fixture.0.join("home"));
        // The folder of a copy, as the installer names it.
        let copy = |agent_dir: &str, version: &str| {
            let dir = format!("{agent_dir}/skills/tauri-connector");
            let text = format!("---\nversion: {version}\n---\nother than the bundled text");
            fixture.write(&format!("{dir}/SKILL.md"), &text);
            fixture.0.join(dir)
        };
        // Label, detail and fix of each check, with paths as on Unix.
        let checks = || {
            let checks = check_skill_copies(Some(&project), &here, Some(&home)).into_iter();
            let text = |text: Option<String>| text.unwrap_or_default().replace('\\', "/");
            let all = checks.map(|c| (c.status, c.label, text(c.detail), text(c.fix)));
            all.collect::<Vec<_>>()
        };
        let place = |dir: &Path| dir.display().to_string().replace('\\', "/");
        let old = |place: &str| {
            format!(
                "The tauri-connector skill in {place} is older than this CLI ({CURRENT_VERSION})"
            )
        };
        let install = |command: &str| format!("install it again, with its scripts:\n  $ {command}");
        assert_eq!(checks(), []);

        let in_app = place(&copy("app/.claude", CURRENT_VERSION));
        assert_eq!(
            checks(),
            [(
                Status::Ok,
                "The installed tauri-connector skill matches this CLI".to_string(),
                format!("{in_app}: version {CURRENT_VERSION}"),
                String::new(),
            )]
        );

        copy("app/.claude", "0.17.9");
        let of_app = (
            Status::Warn,
            old("this project"),
            format!("{in_app}: version 0.17.9"),
            install("npx skills add dickwu/tauri-connector -a claude-code -y"),
        );
        assert_eq!(checks(), std::slice::from_ref(&of_app));

        // Around the project, in the repository, and in the home folder.
        let around = place(&copy(".agents", "0.17.9"));
        let claude = place(&copy("home/.claude", "0.17.9"));
        let codex = place(&copy("home/.codex", "0.17.8"));
        let newer = place(&copy("home/.agents", "999.0.0"));
        let of_home = (
            Status::Warn,
            old("the home folder"),
            format!("{claude}: version 0.17.9\n{codex}: version 0.17.8"),
            format!(
                "{}\nthen delete {codex}, which this leaves as it is",
                install("npx skills add dickwu/tauri-connector -g -a claude-code -a codex -y")
            ),
        );
        let add = "npx skills add dickwu/tauri-connector -a codex -y".to_string();
        let of_repository = (
            Status::Warn,
            old("this project"),
            format!("{around}: version 0.17.9"),
            install(&project.in_dir(&fixture.0, add)).replace('\\', "/"),
        );
        let of_cli = (
            Status::Warn,
            format!("This CLI ({CURRENT_VERSION}) is older than the installed tauri-connector skill"),
            format!("{newer}: version 999.0.0"),
            "upgrade the CLI so it matches the skill: `brew upgrade tauri-connector` or `cargo install connector-cli --locked`".to_string(),
        );
        assert_eq!(checks(), [of_home, of_app, of_repository, of_cli]);
    }
}
