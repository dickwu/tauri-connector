//! Endpoint identity verification; local files are discovery hints, never authority.
use crate::project::ProjectFacts;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppIdentity {
    pub app_instance_id: String,
    pub app_id: String,
    pub pid: u32,
    pub started_at: u64,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub workspace_path: Option<PathBuf>,
    pub inspection_protocol_version: u64,
    #[serde(default)]
    pub workflow_protocol_version: Option<u64>,
    /// `tauri-plugin-connector` crate version (plugins 0.17.5+; `None` = older).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_version: Option<String>,
    /// Product name from the app's package info (plugins 0.17.5+).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// App version from the app's package info (plugins 0.17.5+).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    /// Project name (plugins 0.17.5+): builder name, productName, Cargo
    /// package or directory. `None` = older plugin ("unknown project").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    /// Directory holding the Tauri project (plugins 0.17.5+).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<PathBuf>,
    /// `[package] name` of the app crate (plugins 0.17.5+).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_package: Option<String>,
    /// Where this instance keeps its logs, snapshots and workflow journal
    /// (plugins newer than 0.17.12, which also leave one record per instance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_dir: Option<PathBuf>,
}

impl AppIdentity {
    pub fn parse(value: Value) -> Result<Self, String> {
        let identity: Self = serde_json::from_value(value)
            .map_err(|e| format!("identity_unavailable: invalid endpoint identity: {e}"))?;
        if identity.app_instance_id.is_empty() || identity.app_id.is_empty() || identity.pid == 0 {
            return Err("identity_unavailable: incomplete endpoint identity".into());
        }
        Ok(identity)
    }
}

/// Whether `current` is the app `previous` was, perhaps restarted (see
/// [`ProjectFacts::same_app`]). Another folder means another app even if the
/// old one is gone: a moved app looks just like the main checkout's after its
/// worktree was deleted.
pub fn same_app(previous: &AppIdentity, current: &AppIdentity) -> bool {
    ProjectFacts::of(Some(previous), None).same_app(&ProjectFacts::of(Some(current), None))
}

/// The git checkouts around `dir`, nearest first, each with the folder of its
/// repository. If that is not its `.git`, a file of this name leads to it, for
/// a linked worktree by way of the `commondir` file there.
pub(crate) fn checkouts(dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Ok(dir) = dir.canonicalize() else {
        return Vec::new();
    };
    let read = |file: PathBuf| {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        text.trim_end_matches(['\r', '\n']).to_owned()
    };
    let checkout = |root: &Path| {
        let file = read(root.join(".git"));
        let git = root.join(file.strip_prefix("gitdir: ").unwrap_or(".git"));
        let repository = git.join(read(git.join("commondir")));
        Some((root.to_path_buf(), repository.canonicalize().ok()?))
    };
    dir.ancestors().filter_map(checkout).collect()
}

/// Whether `a` and `b` are in different checkouts of one git repository, such
/// as a worktree and the main checkout. A submodule is a part of the checkout
/// around it.
pub fn is_other_checkout(a: &Path, b: &Path) -> bool {
    let (a, b) = (checkouts(a), checkouts(b));
    let shared = a.iter().find_map(|(root, repository)| {
        let (other, _) = b.iter().find(|(_, of)| of == repository)?;
        Some((root, other))
    });
    shared.is_some_and(|(a, b)| a != b)
}

/// Whether `workspace` holds `cwd`, by the segments of their canonical paths.
/// A git worktree inside it is another checkout, not a part of it.
pub fn workspace_matches(cwd: &Path, workspace: &Path) -> bool {
    let (Ok(cwd), Ok(workspace)) = (cwd.canonicalize(), workspace.canonicalize()) else {
        return false;
    };
    cwd.starts_with(&workspace) && !is_other_checkout(&cwd, &workspace)
}

pub fn instance_from_handle(handle: &str) -> Option<&str> {
    handle
        .split_once(":picker:")
        .or_else(|| handle.split_once(":capture:"))
        .or_else(|| handle.split_once(":artifact:"))
        .map(|(instance, _)| instance)
        .filter(|s| !s.is_empty())
}

/// Make `root` a linked worktree of the repository in `git`, as Git does.
#[cfg(test)]
pub(crate) fn create_worktree(git: &Path, root: &Path) {
    let entry = git.join("worktrees").join(root.file_name().unwrap());
    std::fs::create_dir_all(&entry).unwrap();
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(entry.join("commondir"), "../..\n").unwrap();
    std::fs::write(root.join(".git"), format!("gitdir: {}\n", entry.display())).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkouts_of_one_repository_are_told_apart() {
        let base =
            std::env::temp_dir().join(format!("connector-checkouts-{}", uuid::Uuid::new_v4()));
        let dir = |path: &str| base.join(path);
        for (git, root) in [
            ("main/.git", "main/.worktrees/below"),
            ("main/.git", "beside"),
            ("main/.git", "relative"),
            // A bare repository has only worktrees.
            ("bare.git", "bare/one"),
            ("bare.git", "bare/two"),
            ("separate.git", "of-separate"),
        ] {
            create_worktree(&dir(git), &dir(root));
        }
        let separate = dir("separate.git").display().to_string();
        for (root, git) in [
            // `git worktree add --relative-paths`, with another line ending.
            ("relative", "../main/.git/worktrees/relative\r\n"),
            // `git init --separate-git-dir`
            ("separate", &separate),
            // The submodule `lib` in two of the checkouts.
            ("main/lib", "../.git/modules/lib\n"),
            (
                "beside/lib",
                "../../main/.git/worktrees/beside/modules/lib\n",
            ),
        ] {
            std::fs::create_dir_all(dir(root)).unwrap();
            std::fs::write(dir(root).join(".git"), format!("gitdir: {git}")).unwrap();
        }
        // A folder, its repository, and the checkout it is in.
        let places = [
            ("main/apps/a", "main", "main"),
            ("main/lib/app", "main", "main"),
            ("main/clone/.git", "main", "main"),
            ("main/.worktrees/below/apps/a", "main", "below"),
            ("beside", "main", "beside"),
            ("beside/lib", "main", "beside"),
            ("relative", "main", "relative"),
            ("bare/one", "bare", "one"),
            ("bare/two", "bare", "two"),
            ("separate", "separate", "main"),
            ("of-separate", "separate", "worktree"),
            ("unrelated/.git", "unrelated", "main"),
            ("no-repository/here", "", "here"),
            ("no-repository/there", "none", "there"),
        ];
        for path in [
            "main/.git/modules/lib",
            "main/.git/worktrees/beside/modules/lib",
        ]
        .into_iter()
        .chain(places.map(|(path, ..)| path))
        {
            std::fs::create_dir_all(dir(path)).unwrap();
        }
        for (a, repository, checkout) in places {
            for (b, other_repository, other_checkout) in places {
                let expected = repository == other_repository && checkout != other_checkout;
                assert_eq!(is_other_checkout(&dir(a), &dir(b)), expected, "{a}, {b}");
            }
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_app_of_a_deleted_worktree_is_not_the_main_checkouts() {
        let app = |root: &str| AppIdentity {
            app_id: "com.example.shop".into(),
            project_root: Some(root.into()),
            ..AppIdentity::default()
        };
        let (worktree, main) = (app("/gone/.worktrees/fix"), app("/gone"));
        assert!(same_app(&worktree, &worktree));
        assert!(!same_app(&worktree, &main));
    }

    #[test]
    fn canonical_workspace_boundaries_and_symlinks() {
        let root =
            std::env::temp_dir().join(format!("connector-identity-{}", uuid::Uuid::new_v4()));
        let app = root.join("app");
        let apple = root.join("apple");
        std::fs::create_dir_all(app.join("child")).unwrap();
        std::fs::create_dir_all(&apple).unwrap();
        assert!(workspace_matches(&app.join("child"), &app));
        assert!(!workspace_matches(&apple, &app));
        assert!(!workspace_matches(&app, &root.join("missing")));
        #[cfg(unix)]
        {
            let alias = root.join("alias");
            std::os::unix::fs::symlink(&app, &alias).unwrap();
            assert!(workspace_matches(&alias.join("child"), &app));
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
