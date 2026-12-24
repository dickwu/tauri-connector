//! Bundled skill documents embedded in the CLI binary, and the copies of the
//! skill that are installed on this computer.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use crate::versions::{Version, CLI_VERSION};

pub struct SkillDoc {
    pub name: &'static str,
    pub display_path: &'static str,
    pub content: &'static str,
}

const SKILL_DOCS: &[SkillDoc] = &[
    SkillDoc {
        name: "tauri-connector",
        display_path: "SKILL.md",
        content: include_str!("../skill/SKILL.md"),
    },
    SkillDoc {
        name: "setup",
        display_path: "SETUP.md",
        content: include_str!("../skill/SETUP.md"),
    },
    SkillDoc {
        name: "cli-commands",
        display_path: "references/cli-commands.md",
        content: include_str!("../skill/references/cli-commands.md"),
    },
    SkillDoc {
        name: "mcp-tools",
        display_path: "references/mcp-tools.md",
        content: include_str!("../skill/references/mcp-tools.md"),
    },
    SkillDoc {
        name: "snapshot-budget",
        display_path: "references/snapshot-budget.md",
        content: include_str!("../skill/references/snapshot-budget.md"),
    },
    SkillDoc {
        name: "debug-playbook",
        display_path: "references/debug-playbook.md",
        content: include_str!("../skill/references/debug-playbook.md"),
    },
    SkillDoc {
        name: "code-review-playbook",
        display_path: "references/code-review-playbook.md",
        content: include_str!("../skill/references/code-review-playbook.md"),
    },
    SkillDoc {
        name: "upgrade-and-smoke",
        display_path: "references/upgrade-and-smoke.md",
        content: include_str!("../skill/references/upgrade-and-smoke.md"),
    },
    SkillDoc {
        name: "troubleshooting",
        display_path: "references/troubleshooting.md",
        content: include_str!("../skill/references/troubleshooting.md"),
    },
];

pub fn get(name: &str) -> Option<&'static SkillDoc> {
    let normalized = normalize_name(name);
    SKILL_DOCS.iter().find(|doc| {
        normalize_name(doc.name) == normalized || normalize_name(doc.display_path) == normalized
    })
}

pub fn list() {
    for doc in SKILL_DOCS {
        println!("{}\t{}", doc.name, doc.display_path);
    }
}

pub fn print(name: &str) -> Result<(), String> {
    let doc = get(name).ok_or_else(|| unknown_skill(name))?;
    print!("{}", doc.content);
    Ok(())
}

pub fn materialize(name: &str) -> Result<PathBuf, String> {
    let doc = get(name).ok_or_else(|| unknown_skill(name))?;
    materialize_doc(doc)
}

/// The folders of a project and of the home folder in which agents look for
/// `skills`, each with the name of such an agent in `npx skills`.
const AGENT_DIRS: [(&str, &str); 3] = [
    (".claude", "claude-code"),
    (".agents", "codex"),
    (CODEX_DIR, "codex"),
];

/// Codex still reads the skills here, but the installer leaves them alone.
const CODEX_DIR: &str = ".codex";

/// An installed copy of this skill.
#[derive(Debug)]
pub struct SkillCopy {
    /// The project or home folder in which it was found.
    pub base: PathBuf,
    pub dir: PathBuf,
    real_dir: PathBuf,
    /// The agents that read it, named as `npx skills` names them.
    pub agents: Vec<&'static str>,
    /// `version:` in its SKILL.md. 0.12.0 and older had none.
    version: Option<String>,
}

impl SkillCopy {
    /// How its version compares to that of this CLI. Its text can differ at
    /// the same version: the installer takes the newest one, released or not.
    pub fn compared_to_cli(&self) -> Ordering {
        let version = self.version.as_deref().and_then(Version::parse);
        version.cmp(&Version::parse(CLI_VERSION))
    }

    /// Whether `npx skills add` replaces it.
    pub fn is_replaced(&self) -> bool {
        !self.dir.starts_with(self.base.join(CODEX_DIR))
    }

    pub fn describe(&self) -> String {
        let dir = self.dir.display();
        match &self.version {
            Some(version) => format!("{dir}: version {version}"),
            None => format!("{dir}: no version, like 0.12.0 and older"),
        }
    }
}

/// The copies of this skill in these folders. One that several agents reach
/// through links is listed once.
pub fn installed_copies(bases: &[&Path]) -> Vec<SkillCopy> {
    let mut copies: Vec<SkillCopy> = Vec::new();
    for base in bases {
        for (agent_dir, agent) in AGENT_DIRS {
            let dir = base.join(agent_dir).join("skills").join("tauri-connector");
            let Ok(real_dir) = dir.canonicalize() else {
                continue;
            };
            if let Some(copy) = copies.iter_mut().find(|copy| copy.real_dir == real_dir) {
                if copy.base == *base {
                    copy.agents.push(agent);
                }
                continue;
            }
            let Ok(text) = std::fs::read_to_string(dir.join("SKILL.md")) else {
                continue;
            };
            copies.push(SkillCopy {
                base: base.to_path_buf(),
                dir,
                real_dir,
                agents: vec![agent],
                version: front_matter_version(&text),
            });
        }
    }
    copies
}

fn front_matter_version(text: &str) -> Option<String> {
    let body = text.strip_prefix("---")?;
    let front = &body[..body.find("\n---")?];
    front.lines().find_map(|line| {
        line.trim()
            .strip_prefix("version:")
            .map(|v| v.trim().trim_matches('"').to_string())
    })
}

fn materialize_doc(doc: &SkillDoc) -> Result<PathBuf, String> {
    let path = materialized_root().join(doc.display_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let write = match std::fs::read_to_string(&path) {
        Ok(existing) => existing != doc.content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(format!("failed to read {}: {e}", path.display())),
    };
    if write {
        std::fs::write(&path, doc.content)
            .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    }
    Ok(path)
}

fn materialized_root() -> PathBuf {
    if let Ok(cache_home) = std::env::var("XDG_CACHE_HOME") {
        return Path::new(&cache_home)
            .join("tauri-connector")
            .join("skills")
            .join(env!("CARGO_PKG_VERSION"));
    }
    if let Some(home) = home_dir() {
        return home
            .join(".cache")
            .join("tauri-connector")
            .join("skills")
            .join(env!("CARGO_PKG_VERSION"));
    }
    std::env::temp_dir()
        .join("tauri-connector")
        .join("skills")
        .join(env!("CARGO_PKG_VERSION"))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn normalize_name(name: &str) -> String {
    name.trim()
        .trim_start_matches("./")
        .trim_start_matches("skill/")
        .trim_start_matches("references/")
        .trim_end_matches(".md")
        .trim_end_matches("/SKILL")
        .trim_end_matches("/SETUP")
        .replace('\\', "/")
        .to_ascii_lowercase()
}

fn unknown_skill(name: &str) -> String {
    let names = SKILL_DOCS
        .iter()
        .map(|doc| doc.name)
        .collect::<Vec<_>>()
        .join(", ");
    format!("unknown skill doc '{name}'. Available: {names}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_aliases() {
        assert_eq!(get("tauri-connector").unwrap().display_path, "SKILL.md");
        assert_eq!(get("SKILL.md").unwrap().name, "tauri-connector");
        assert_eq!(get("references/mcp-tools.md").unwrap().name, "mcp-tools");
    }

    #[test]
    fn embedded_mcp_reference_mentions_agent_oriented_schema() {
        let mcp = get("mcp-tools").unwrap().content;
        for needle in [
            "webview_locator",
            "annotate",
            "loadState",
            "`fn`",
            "`state`",
        ] {
            assert!(mcp.contains(needle), "missing {needle}");
        }
    }

    #[test]
    fn embedded_docs_match_workspace_skill_docs_when_available() {
        let workspace_skill = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skill");
        if !workspace_skill.exists() {
            return;
        }

        for doc in SKILL_DOCS {
            let path = workspace_skill.join(doc.display_path);
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            assert_eq!(
                content, doc.content,
                "stale embedded doc {}",
                doc.display_path
            );
        }
    }

    #[test]
    fn a_copy_is_as_old_as_its_version_says() {
        let copy = |version: Option<&str>| SkillCopy {
            base: PathBuf::new(),
            dir: PathBuf::new(),
            real_dir: PathBuf::new(),
            agents: Vec::new(),
            version: version.map(str::to_string),
        };
        let bundled = front_matter_version(get("SKILL.md").unwrap().content);
        for (version, expected) in [
            (None, Ordering::Less),
            (Some("0.1.0"), Ordering::Less),
            (bundled.as_deref(), Ordering::Equal),
            (Some("999.0.0"), Ordering::Greater),
        ] {
            assert_eq!(copy(version).compared_to_cli(), expected, "{version:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_that_several_agents_reach_is_found_once() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("tc-skill-copies-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (home, project) = (root.join("home"), root.join("project"));
        for base in [&home, &project] {
            for (agent_dir, _) in AGENT_DIRS {
                std::fs::create_dir_all(base.join(agent_dir).join("skills")).unwrap();
            }
        }
        // As `npx skills add` leaves it: the files once, and links to them.
        let files = home.join(".agents/skills/tauri-connector");
        std::fs::create_dir(&files).unwrap();
        std::fs::write(files.join("SKILL.md"), "---\r\nversion: 0.17.12\r\n---\r\n").unwrap();
        for link in [
            home.join(".claude/skills/tauri-connector"),
            project.join(".claude/skills/tauri-connector"),
        ] {
            symlink(&files, link).unwrap();
        }
        // No skill, only a folder with its name.
        std::fs::create_dir(home.join(".codex/skills/tauri-connector")).unwrap();
        let own = project.join(".codex/skills/tauri-connector");
        std::fs::create_dir(&own).unwrap();
        std::fs::write(own.join("SKILL.md"), "# Tauri connector").unwrap();

        let copies = installed_copies(&[&home, &project]);
        let found: Vec<_> = copies
            .iter()
            .map(|copy| (&copy.dir, &*copy.agents, copy.version.as_deref()))
            .collect();
        let shared = home.join(".claude/skills/tauri-connector");
        let expected: [(_, &[_], _); 2] = [
            (&shared, &["claude-code", "codex"], Some("0.17.12")),
            (&own, &["codex"], None),
        ];
        assert_eq!(found, expected);
        assert!(copies[0].is_replaced());
        assert!(!copies[1].is_replaced());
        let _ = std::fs::remove_dir_all(&root);
    }
}
