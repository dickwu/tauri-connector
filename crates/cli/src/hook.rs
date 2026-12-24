//! Claude Code hook management — auto-detect running Tauri connector.
//!
//! `tauri-connector hook install` writes a lightweight UserPromptSubmit hook
//! that checks for a running connector (via the PID file) and tells Claude
//! which MCP tools are available.  Zero output when the app isn't running.

use std::fs;
use std::path::{Path, PathBuf};

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// In every command that has to do with our script.
const HOOK_MARKER: &str = "tauri-connector-detect";
const SCRIPT_NAME: &str = "tauri-connector-detect.sh";
const HOOK_EVENT: &str = "UserPromptSubmit";

const HOOK_SCRIPT: &str = r#"#!/bin/bash
# tauri-connector auto-detect hook for Claude Code
# Names the running Tauri apps of this project that have
# tauri-plugin-connector, and the available MCP tools.  Prints nothing when
# no app is running.

cd "${CLAUDE_PROJECT_DIR:-.}" 2>/dev/null || exit 0

# Portable JSON field extractor (works on macOS BSD sed + GNU sed)
field() { grep "\"$1\"" "$PID_FILE" | head -1 | sed 's/^[^:]*: *//; s/[",]//g; s/ *$//'; }

# An app writes .connector.json into its target folder; a second instance
# writes .connector-<pid>.json beside it.
SEEN=" "
READY=""
for PID_FILE in \
  target/.connector*.json \
  */target/.connector*.json \
  */*/target/.connector*.json \
  */*/src-tauri/target/.connector*.json \
  ../target/.connector*.json \
  ../src-tauri/target/.connector*.json; do
  [ -f "$PID_FILE" ] || continue
  PID=$(field pid)
  case "$SEEN" in *" $PID "*) continue ;; esac

  # Verify the process is still alive
  [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null || continue
  SEEN="$SEEN$PID "

  APP_NAME=$(field app_name)
  if grep -q '"startup_error"' "$PID_FILE"; then
    echo "[tauri-connector] '${APP_NAME:-Tauri App}' is running but its connector did not start: run 'tauri-connector doctor'"
    continue
  fi
  READY=1

  MCP_PORT=$(field mcp_port)
  WS_PORT=$(field ws_port)
  if [ "$MCP_PORT" = "null" ] || [ -z "$MCP_PORT" ]; then
    echo "[tauri-connector] '${APP_NAME:-Tauri App}' running — WS :${WS_PORT:-?}"
  else
    echo "[tauri-connector] '${APP_NAME:-Tauri App}' running — MCP :${MCP_PORT} WS :${WS_PORT:-?}"
  fi
done
[ -n "$READY" ] || exit 0

echo "Tools: DOM snapshot, screenshot, JS eval, IPC debug, element interaction, drag-and-drop"
echo "Use /tauri-connector skill for guided debugging workflows"
"#;

pub fn script_path(project: &Path) -> PathBuf {
    project.join(".claude").join("hooks").join(SCRIPT_NAME)
}

/// The user's own settings for the project.
fn settings_path(project: &Path) -> PathBuf {
    project.join(".claude").join("settings.local.json")
}

/// Those that the repository shares. Claude Code runs the hooks of both files.
fn shared_settings_path(project: &Path) -> PathBuf {
    project.join(".claude").join("settings.json")
}

/// JSON that keeps the order of its keys, which `Value` would sort: the rest
/// of the settings file is the user's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum Json {
    Array(Vec<Json>),
    Object(Object),
    Other(Value),
}

#[derive(Debug, Clone, PartialEq, Default)]
struct Object(Vec<(String, Json)>);

impl Object {
    fn get(&self, key: &str) -> Option<&Json> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn get_mut(&mut self, key: &str) -> Option<&mut Json> {
        self.0.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn set(&mut self, key: &str, value: Json) {
        match self.get_mut(key) {
            Some(current) => *current = value,
            None => self.0.push((key.to_string(), value)),
        }
    }

    fn remove(&mut self, key: &str) {
        self.0.retain(|(k, _)| k != key);
    }

    /// The value of `key`, added as `default` if it is missing.
    fn entry(&mut self, key: &str, default: Json) -> &mut Json {
        if self.get(key).is_none() {
            self.0.push((key.to_string(), default));
        }
        self.get_mut(key).expect("the key was just added")
    }

    /// Whether this only runs our script.
    fn is_ours(&self) -> bool {
        matches!(
            self.get("command"),
            Some(Json::Other(Value::String(command))) if script_of(command).is_some()
        )
    }
}

impl Serialize for Object {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(key, value)| (key, value)))
    }
}

impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries;
        impl<'de> Visitor<'de> for Entries {
            type Value = Object;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Object, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(Object(entries))
            }
        }
        deserializer.deserialize_map(Entries)
    }
}

/// Turn `handler` into the one Claude Code runs for our script.
fn set_handler(handler: &mut Object, command: &str) {
    handler.set("type", Json::Other("command".into()));
    handler.set("command", Json::Other(command.into()));
}

/// A group of handlers with only ours. `UserPromptSubmit` takes no matcher.
fn hook_entry(command: &str) -> Json {
    let mut handler = Object::default();
    set_handler(&mut handler, command);
    Json::Object(Object(vec![(
        "hooks".to_string(),
        Json::Array(vec![Json::Object(handler)]),
    )]))
}

/// Leave one handler of ours, running `command`, or none for `None`. The flat
/// `{"matcher": "", "command": …}` that 0.17.12 and older wrote becomes a
/// group; everything that is not ours stays as it is.
fn set_our_entry(entries: &mut Vec<Json>, command: Option<&str>) {
    let mut wanted = command;
    entries.retain_mut(|entry| {
        let Json::Object(group) = entry else {
            return true;
        };
        if group.is_ours() {
            if group.get("hooks").is_none() {
                let kept = wanted.take().map(hook_entry);
                return kept.is_some_and(|kept| {
                    *entry = kept;
                    true
                });
            }
            // Somebody has added a list of hooks to the flat entry.
            group.remove("command");
        }
        let Some(Json::Array(handlers)) = group.get_mut("hooks") else {
            return true;
        };
        let before = handlers.len();
        handlers.retain_mut(|handler| match handler {
            Json::Object(handler) if handler.is_ours() => wanted
                .take()
                .map(|command| set_handler(handler, command))
                .is_some(),
            _ => true,
        });
        handlers.len() == before || !handlers.is_empty()
    });
    entries.extend(wanted.map(hook_entry));
}

/// Add our handler to `settings`, or bring an existing one up to date.
fn add_hook(settings: &mut Json, command: &str) -> Result<(), String> {
    let Json::Object(settings) = settings else {
        return Err("Settings is not a JSON object".into());
    };
    let Json::Object(hooks) = settings.entry("hooks", Json::Object(Object::default())) else {
        return Err("hooks is not a JSON object".into());
    };
    let Json::Array(entries) = hooks.entry(HOOK_EVENT, Json::Array(Vec::new())) else {
        return Err(format!("{HOOK_EVENT} is not an array"));
    };
    set_our_entry(entries, Some(command));
    Ok(())
}

/// Take our handler out of `settings`, with the containers it leaves empty.
fn drop_hook(settings: &mut Json) {
    let Json::Object(settings) = settings else {
        return;
    };
    let Some(Json::Object(hooks)) = settings.get_mut("hooks") else {
        return;
    };
    let Some(Json::Array(entries)) = hooks.get_mut(HOOK_EVENT) else {
        return;
    };
    let before = entries.len();
    set_our_entry(entries, None);
    if entries.is_empty() && before > 0 {
        hooks.remove(HOOK_EVENT);
        if hooks.0.is_empty() {
            settings.remove("hooks");
        }
    }
}

/// The path of our script, if `command` runs it with `bash` and does nothing
/// else. Every version wrote such a command; any other is somebody's own.
fn script_of(command: &str) -> Option<String> {
    let (shell, path) = command.trim().split_once(char::is_whitespace)?;
    let path = only_word(path.trim_start()).filter(|_| shell == "bash")?;
    let (_, name) = path.rsplit_once(['/', '\\'])?;
    (name == SCRIPT_NAME).then_some(path)
}

/// The one word that `text` is for a shell, without its quotes.
fn only_word(text: &str) -> Option<String> {
    let mut word = String::new();
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => word.push(c),
            None if c == '\'' || c == '"' => quote = Some(c),
            // How `hook_command` writes a quote.
            None if c == '\\' && chars.as_str().starts_with('\'') => word.extend(chars.next()),
            None if c.is_whitespace() || ";&|<>()`".contains(c) => return None,
            None => word.push(c),
        }
    }
    quote.is_none().then_some(word)
}

/// What Claude Code runs with every prompt.
fn entries(settings: &Value) -> &[Value] {
    let entries = settings.pointer("/hooks/UserPromptSubmit");
    entries.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn handlers(entry: &Value) -> impl Iterator<Item = &Value> {
    entry["hooks"].as_array().into_iter().flatten()
}

/// The command of a handler, if our script is in it.
fn marked_command(handler: &Value) -> Option<&str> {
    let command = handler["command"].as_str()?;
    command.contains(HOOK_MARKER).then_some(command)
}

/// How a settings file carries our hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookState {
    Missing,
    /// `{"hooks": [{"type": "command", "command": …}]}`.
    Installed,
    /// Any other shape: Claude Code does not run it.
    Invalid,
    /// It runs this script, which is not there.
    NoScript(PathBuf),
}

/// `project` is the folder of the settings `file`, or `None` for the settings
/// of all projects.
pub fn state(file: &Path, project: Option<&Path>) -> HookState {
    let text = fs::read_to_string(file).unwrap_or_default();
    state_of(&serde_json::from_str(&text).unwrap_or_default(), project)
}

fn state_of(settings: &Value, project: Option<&Path>) -> HookState {
    let mut state = HookState::Missing;
    for entry in entries(settings) {
        if marked_command(entry).is_some() {
            return HookState::Invalid;
        }
        for handler in handlers(entry) {
            let Some(command) = marked_command(handler) else {
                continue;
            };
            if handler["type"] != "command" {
                return HookState::Invalid;
            }
            // An entry from another checkout, or from before this one was
            // renamed, has the path of that place.
            let script = script_of(command).and_then(|path| {
                let path = PathBuf::from(path);
                let is_absolute = path.is_absolute();
                is_absolute.then_some(path).or(project.map(script_path))
            });
            if let Some(script) = script.filter(|script| !script.is_file()) {
                return HookState::NoScript(script);
            }
            state = HookState::Installed;
        }
    }
    state
}

/// The command for the script in `project`, as an absolute path: Claude Code
/// also reads a repository's settings.local.json for sessions started in its
/// subfolders and worktrees, where `$CLAUDE_PROJECT_DIR` is another folder.
fn hook_command(script: &Path) -> Result<String, String> {
    let script = std::path::absolute(script)
        .map_err(|e| format!("Failed to resolve {}: {e}", script.display()))?;
    let script = script
        .to_str()
        .ok_or_else(|| format!("{} is not valid UTF-8", script.display()))?;
    Ok(format!("bash '{}'", script.replace('\'', r"'\''")))
}

/// A settings file, with its text and what is in it if it exists.
type SettingsFile = (PathBuf, Option<(String, Json)>);

/// The settings files of `project`, the user's own first. Fails if one of them
/// is not ours to change, before anything is written.
fn read_both(project: &Path) -> Result<[SettingsFile; 2], String> {
    let (own, shared) = (settings_path(project), shared_settings_path(project));
    let own_settings = read_settings(&own)?;
    // Claude Code does not read shared ones that are not valid either.
    let shared_settings = read_settings(&shared).unwrap_or_default();
    let files = [(own, own_settings), (shared, shared_settings)];
    for (file, settings) in &files {
        let settings = settings.as_ref().map(|(_, settings)| settings);
        if let Some(command) = settings.and_then(foreign_command) {
            return Err(format!(
                "{} has a hook that `tauri-connector hook` did not write:\n  {command}\nNothing was changed. Take `{HOOK_MARKER}` out of that command, then run this again.",
                file.display()
            ));
        }
    }
    Ok(files)
}

/// A command that does more than run our script, or runs one that only looks
/// like it.
fn foreign_command(settings: &Json) -> Option<String> {
    let settings = serde_json::to_value(settings).ok()?;
    let all = entries(&settings).iter();
    let mut commands = all
        .flat_map(|entry| std::iter::once(entry).chain(handlers(entry)))
        .filter_map(marked_command);
    let foreign = commands.find(|command| script_of(command).is_none())?;
    Some(foreign.to_string())
}

fn read_settings(path: &Path) -> Result<Option<(String, Json)>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            // Writing would replace a link whose file is not there now.
            let link = fs::read_link(path).ok();
            if link.is_none() && e.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            let link = link.map(|file| format!(", a link to {}", file.display()));
            return Err(format!(
                "Failed to read {}{}: {e}",
                path.display(),
                link.unwrap_or_default()
            ));
        }
    };
    let settings = serde_json::from_str(&text)
        .map_err(|e| format!("Invalid JSON in {}: {e}", path.display()))?;
    Ok(Some((text, settings)))
}

/// Write `settings` indented like `previous`, the file's old text.
fn write_settings(path: &Path, settings: &Json, previous: &str) -> Result<(), String> {
    let indent = previous
        .lines()
        .map(|line| &line[..line.len() - line.trim_start().len()])
        .find(|indent| !indent.is_empty())
        .unwrap_or("  ");
    let mut text = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
    settings
        .serialize(&mut serde_json::Serializer::with_formatter(
            &mut text, formatter,
        ))
        .map_err(|e| format!("Failed to serialize settings: {e}"))?;
    text.push(b'\n');
    replace_file(path, &text).map_err(|e| format!("Failed to write {}: {e}", path.display()))
}

/// Swap in the new contents in one step: on a full disk the file keeps the old
/// ones, which are the user's.
fn replace_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    // Not the link, but the file it points to.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    // A rename would replace a file that must not be written, too.
    let permissions = match fs::OpenOptions::new().write(true).open(path) {
        Ok(file) => Some(file.metadata()?.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let staged = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = fs::write(&staged, contents)
        .and_then(|()| match permissions {
            Some(permissions) => fs::set_permissions(&staged, permissions),
            None => Ok(()),
        })
        .and_then(|()| fs::rename(&staged, path));
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

fn write_script(script: &Path) -> Result<(), String> {
    if let Some(dir) = script.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("Failed to create {}: {e}", dir.display()))?;
    }
    fs::write(script, HOOK_SCRIPT)
        .map_err(|e| format!("Failed to write {}: {e}", script.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(script, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("Failed to chmod {}: {e}", script.display()))?;
    }
    Ok(())
}

/// Install the auto-detect hook into the current project.
pub fn install() -> Result<(), String> {
    install_in(Path::new(""))
}

fn install_in(project: &Path) -> Result<(), String> {
    let script = script_path(project);
    let command = hook_command(&script)?;
    let [(settings_file, own), (shared, _)] = read_both(project)?;
    let (previous, before) =
        own.unwrap_or_else(|| (String::new(), Json::Object(Object::default())));
    let mut settings = before.clone();
    add_hook(&mut settings, &command)?;

    let is_new = !script.exists();
    write_script(&script)?;
    // Beside the entry that the repository shares, a new one would say
    // everything twice. One that is there stays: Claude Code reads the shared
    // settings only for sessions started in this folder.
    if state(&settings_file, Some(project)) == HookState::Missing
        && state(&shared, Some(project)) == HookState::Installed
    {
        println!("Hook already installed in {}.", shared.display());
        return Ok(());
    }
    if settings == before {
        println!("Hook already installed.");
        return Ok(());
    }
    let written = write_settings(&settings_file, &settings, &previous);
    if written.is_err() && is_new {
        let _ = fs::remove_file(&script);
    }
    written?;

    println!("Installed tauri-connector auto-detect hook:");
    println!("  Script:   {}", script.display());
    println!("  Settings: {}", settings_file.display());
    println!();
    println!("On every prompt, the hook checks for a running Tauri app and");
    println!("signals available MCP tools.  Zero output when the app is off.");

    Ok(())
}

/// Remove the auto-detect hook from the current project.
pub fn remove() -> Result<(), String> {
    remove_in(Path::new(""))
}

fn remove_in(project: &Path) -> Result<(), String> {
    let mut removed = false;

    // The entries first: one without its script is an error on every prompt.
    for (file, settings) in read_both(project)? {
        let Some((previous, before)) = settings else {
            continue;
        };
        let mut settings = before.clone();
        drop_hook(&mut settings);
        if settings != before {
            write_settings(&file, &settings, &previous)?;
            println!("Removed hook entry from {}", file.display());
            removed = true;
        }
    }

    let script = script_path(project);
    if script.exists() {
        fs::remove_file(&script)
            .map_err(|e| format!("Failed to remove {}: {e}", script.display()))?;
        println!("Removed {}", script.display());
        removed = true;
    }

    if !removed {
        println!("No tauri-connector hook found to remove.");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const COMMAND: &str = r#"bash "$CLAUDE_PROJECT_DIR"/.claude/hooks/tauri-connector-detect.sh"#;

    fn added(settings: &str) -> Value {
        let mut settings: Json = serde_json::from_str(settings).unwrap();
        add_hook(&mut settings, COMMAND).unwrap();
        serde_json::to_value(&settings).unwrap()
    }

    fn dropped(settings: &str) -> Value {
        let mut settings: Json = serde_json::from_str(settings).unwrap();
        drop_hook(&mut settings);
        serde_json::to_value(&settings).unwrap()
    }

    fn ours() -> Value {
        json!({ "hooks": [{ "type": "command", "command": COMMAND }] })
    }

    /// What 0.17.12 and older wrote.
    fn flat() -> Value {
        json!({ "matcher": "", "command": "bash .claude/hooks/tauri-connector-detect.sh" })
    }

    fn with_entries(entries: Value) -> String {
        json!({ "hooks": { "UserPromptSubmit": entries } }).to_string()
    }

    fn with_command(command: &str) -> String {
        with_entries(json!([{ "hooks": [{ "type": "command", "command": command }] }]))
    }

    #[test]
    fn only_a_command_that_runs_the_script_and_nothing_else_is_ours() {
        const FILE: &str = ".claude/hooks/tauri-connector-detect.sh";
        for (command, path) in [
            // Up to 0.17.12, also on Windows.
            (format!("bash {FILE}"), FILE.to_string()),
            (
                r"bash .claude\hooks\tauri-connector-detect.sh".into(),
                r".claude\hooks\tauri-connector-detect.sh".into(),
            ),
            (format!("bash '/a b/{FILE}'"), format!("/a b/{FILE}")),
            (
                hook_command(Path::new("/it's/tauri-connector-detect.sh")).unwrap(),
                std::path::absolute("/it's/tauri-connector-detect.sh")
                    .unwrap()
                    .display()
                    .to_string(),
            ),
            // By hand, for settings that a repository shares.
            (
                format!(r#"bash "$CLAUDE_PROJECT_DIR"/{FILE}"#),
                format!("$CLAUDE_PROJECT_DIR/{FILE}"),
            ),
            (
                format!(r#" bash  "$CLAUDE_PROJECT_DIR/{FILE}" "#),
                format!("$CLAUDE_PROJECT_DIR/{FILE}"),
            ),
            (
                format!("bash ${{CLAUDE_PROJECT_DIR}}/{FILE}"),
                format!("${{CLAUDE_PROJECT_DIR}}/{FILE}"),
            ),
        ] {
            assert_eq!(script_of(&command), Some(path), "{command}");
        }
        for command in [
            format!("bash {FILE}; ./scripts/ticket.sh"),
            format!("bash {FILE}&"),
            format!("bash {FILE} && say done"),
            format!("bash {FILE} --quiet"),
            format!("bash {FILE}|tee log"),
            format!("bash {FILE}\n./scripts/ticket.sh"),
            format!("bash './scripts/ticket.sh; bash {FILE}"),
            format!("./scripts/ticket.sh; bash {FILE}"),
            format!("bash -x {FILE}"),
            format!("cat {FILE}"),
            FILE.into(),
            "bash .claude/hooks/my-tauri-connector-detect.sh".into(),
            "bash .claude/hooks/tauri-connector-detect.sh.bak".into(),
            "bash .claude/hooks/tauri-connector-detect.sh/other.sh".into(),
            "bash".into(),
            String::new(),
        ] {
            assert_eq!(script_of(&command), None, "{command}");
        }
    }

    #[test]
    fn the_hook_is_written_as_a_group_of_command_handlers() {
        let settings = added("{}");
        assert_eq!(
            settings,
            json!({ "hooks": { "UserPromptSubmit": [ours()] } })
        );
        assert_eq!(state_of(&settings, None), HookState::Installed);
        assert_eq!(added(&settings.to_string()), settings);
        assert_eq!(dropped(&settings.to_string()), json!({}));
    }

    #[test]
    fn the_old_flat_entry_is_migrated_in_place() {
        let other = json!({ "hooks": [{ "type": "command", "command": "lint" }] });
        let old = with_entries(json!([flat(), other, flat()]));
        assert_eq!(
            state_of(&serde_json::from_str(&old).unwrap(), None),
            HookState::Invalid
        );
        let settings = added(&old);
        assert_eq!(
            settings["hooks"]["UserPromptSubmit"],
            json!([ours(), other])
        );
        assert_eq!(state_of(&settings, None), HookState::Installed);
        // Both formats are removed; what is not ours stays.
        for settings in [old, settings.to_string()] {
            assert_eq!(
                dropped(&settings)["hooks"]["UserPromptSubmit"],
                json!([other])
            );
        }
        assert_eq!(dropped(&with_entries(json!([flat()]))), json!({}));
        let mut both = flat();
        both["hooks"] = other["hooks"].clone();
        let both = with_entries(json!([both]));
        let kept = json!({ "matcher": "", "hooks": other["hooks"] });
        assert_eq!(
            added(&both)["hooks"]["UserPromptSubmit"],
            json!([kept, ours()])
        );
        assert_eq!(dropped(&both)["hooks"]["UserPromptSubmit"], json!([kept]));
    }

    #[test]
    fn a_handler_inside_a_shared_group_is_corrected_and_keeps_its_options() {
        let group = |handler: Value| {
            with_entries(json!([{ "hooks": [{ "type": "command", "command": "lint" }, handler] }]))
        };
        // Without a type, and with the script of a project that has moved.
        let settings = group(json!({
            "command": "bash '/old/.claude/hooks/tauri-connector-detect.sh'", "timeout": 5,
        }));
        assert_eq!(
            state_of(&serde_json::from_str(&settings).unwrap(), None),
            HookState::Invalid
        );
        assert_eq!(
            added(&settings).to_string(),
            group(json!({ "type": "command", "command": COMMAND, "timeout": 5 }))
        );
        assert_eq!(
            dropped(&settings).to_string(),
            with_entries(json!([{ "hooks": [{ "type": "command", "command": "lint" }] }]))
        );
    }

    #[test]
    fn unrelated_hooks_are_not_ours() {
        for settings in [
            json!({}),
            json!({ "hooks": { "UserPromptSubmit": "broken" } }),
            json!({ "hooks": { "UserPromptSubmit": [{ "matcher": "", "command": "echo hi" }] } }),
            json!({ "hooks": { "PreToolUse": [flat()] } }),
        ] {
            assert_eq!(state_of(&settings, None), HookState::Missing, "{settings}");
            assert_eq!(dropped(&settings.to_string()), settings);
        }
        let mut broken: Json =
            serde_json::from_str(r#"{ "hooks": { "UserPromptSubmit": "broken" } }"#).unwrap();
        assert!(add_hook(&mut broken, COMMAND).is_err());
    }

    fn project(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tc-hook-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".claude")).unwrap();
        dir
    }

    #[test]
    fn the_rest_of_the_settings_file_is_left_alone() {
        let dir = project("settings");
        let file = settings_path(&dir);
        let original = r#"{
    "permissions": {
        "allow": [
            "Bash(npm test)"
        ]
    },
    "env": {
        "Z": "1",
        "A": "é \"quoted\""
    },
    "hooks": {
        "Stop": [
            {
                "hooks": [
                    {
                        "type": "command",
                        "command": "say done",
                        "timeout": 1.5
                    }
                ]
            }
        ]
    },
    "cleanupPeriodDays": 20
}
"#;
        fs::write(&file, original).unwrap();
        install_in(&dir).unwrap();
        let installed = fs::read_to_string(&file).unwrap();
        assert_eq!(state(&file, Some(&dir)), HookState::Installed);
        assert!(
            installed
                .starts_with(&original[..original.find("        ]\n    },\n    \"clean").unwrap()]),
            "{installed}"
        );
        install_in(&dir).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), installed);

        remove_in(&dir).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
        assert!(!script_path(&dir).exists());
        remove_in(&dir).unwrap();

        // A file we cannot parse is the user's to fix.
        fs::write(&file, "{ // comment\n}").unwrap();
        assert!(install_in(&dir).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{ // comment\n}");
        assert!(!script_path(&dir).exists(), "nothing is written");
        let _ = fs::remove_dir_all(dir);
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let entries = fs::read_dir(dir).unwrap().flatten();
        let mut names: Vec<String> = entries
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn settings_that_must_not_be_written_stay_and_so_does_the_folder() {
        let dir = project("read-only");
        let file = settings_path(&dir);
        fs::write(&file, "{}").unwrap();
        let writable = fs::metadata(&file).unwrap().permissions();
        let mut permissions = writable.clone();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions).unwrap();
        let error = install_in(&dir).unwrap_err();
        assert!(error.contains("settings.local.json"), "{error}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "{}");
        assert!(!script_path(&dir).exists());
        let claude = dir.join(".claude");
        assert_eq!(files_in(&claude), ["hooks", "settings.local.json"]);
        fs::set_permissions(&file, writable).unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_settings_file_is_replaced_and_not_written_over() {
        let dir = project("replace");
        let (file, second_name) = (settings_path(&dir), dir.join("second-name.json"));
        fs::write(&file, "{}").unwrap();
        fs::hard_link(&file, &second_name).unwrap();
        install_in(&dir).unwrap();
        assert!(fs::read_to_string(&file).unwrap().contains(HOOK_MARKER));
        assert_eq!(fs::read_to_string(&second_name).unwrap(), "{}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_hook_that_the_repository_shares_is_not_added_again() {
        let dir = project("shared");
        let (own, shared) = (settings_path(&dir), shared_settings_path(&dir));
        let own_command = hook_command(&script_path(&dir)).unwrap();
        for command in [
            COMMAND,
            "bash .claude/hooks/tauri-connector-detect.sh",
            &own_command,
        ] {
            fs::write(&shared, with_command(command)).unwrap();
            install_in(&dir).unwrap();
            assert!(!own.exists(), "{command}");
            assert!(script_path(&dir).is_file(), "{command}");
            // But one that is there stays, up to date.
            fs::write(&own, with_entries(json!([flat()]))).unwrap();
            install_in(&dir).unwrap();
            let kept: Value = serde_json::from_str(&fs::read_to_string(&own).unwrap()).unwrap();
            assert_eq!(kept.to_string(), with_command(&own_command), "{command}");
            assert_eq!(fs::read_to_string(&shared).unwrap(), with_command(command));
            remove_in(&dir).unwrap();
            for file in [&own, &shared] {
                assert_eq!(fs::read_to_string(file).unwrap(), "{}\n", "{command}");
            }
            assert!(!script_path(&dir).exists(), "{command}");
            fs::remove_file(&own).unwrap();
        }

        // Not one that Claude Code ignores or that finds no script here.
        let gone = dir.join("gone").join(SCRIPT_NAME);
        let elsewhere = with_command(&hook_command(&gone).unwrap());
        for unusable in [with_entries(json!([flat()])), elsewhere, "{ broken".into()] {
            fs::write(&shared, &unusable).unwrap();
            install_in(&dir).unwrap();
            assert_eq!(state(&own, Some(&dir)), HookState::Installed, "{unusable}");
            assert_eq!(fs::read_to_string(&shared).unwrap(), unusable);
            fs::remove_file(&own).unwrap();
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_command_that_does_more_than_run_the_script_stops_both_commands() {
        let dir = project("foreign");
        for command in [
            "bash .claude/hooks/tauri-connector-detect.sh; ./scripts/ticket.sh",
            "bash .claude/hooks/my-tauri-connector-detect.sh",
        ] {
            let entry = json!({ "matcher": "", "command": command });
            for settings in [with_command(command), with_entries(json!([ours(), entry]))] {
                for file in [settings_path(&dir), shared_settings_path(&dir)] {
                    fs::write(&file, &settings).unwrap();
                    for run in [install_in, remove_in] {
                        let error = run(&dir).unwrap_err();
                        assert!(error.starts_with(&file.display().to_string()), "{error}");
                        assert!(error.contains(command), "{error}");
                        assert_eq!(fs::read_to_string(&file).unwrap(), settings);
                        let name = file.file_name().unwrap().to_str().unwrap();
                        assert_eq!(files_in(&dir.join(".claude")), [name]);
                    }
                    fs::remove_file(&file).unwrap();
                }
            }
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_entry_without_its_script_is_noticed() {
        let dir = project("no-script");
        let file = settings_path(&dir);
        let script = std::path::absolute(script_path(&dir)).unwrap();
        for command in [COMMAND, &hook_command(&script).unwrap()] {
            fs::write(&file, with_command(command)).unwrap();
            let missing = HookState::NoScript(script.clone());
            assert_eq!(state(&file, Some(&dir)), missing, "{command}");
            write_script(&script).unwrap();
            assert_eq!(state(&file, Some(&dir)), HookState::Installed, "{command}");
            fs::remove_file(&script).unwrap();
        }
        // Each project has its own, or the command does something else as well.
        fs::write(&file, with_command(COMMAND)).unwrap();
        assert_eq!(state(&file, None), HookState::Installed);
        fs::write(&file, with_command(&format!("{COMMAND}; say hi"))).unwrap();
        assert_eq!(state(&file, Some(&dir)), HookState::Installed);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_settings_file_stays_a_link_with_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = project("link");
        let (link, target) = (settings_path(&dir), dir.join("dotfiles.json"));
        fs::write(&target, "{}").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        install_in(&dir).unwrap();
        assert!(link.symlink_metadata().unwrap().is_symlink());
        let settings = fs::read_to_string(&target).unwrap();
        assert!(settings.contains(HOOK_MARKER), "{settings}");
        let mode = fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(files_in(&dir), [".claude", "dotfiles.json"]);

        // Its file is not there now, on a disk that is not mounted say.
        fs::remove_file(&target).unwrap();
        for run in [install_in, remove_in] {
            let error = run(&dir).unwrap_err();
            assert!(error.contains("dotfiles.json"), "{error}");
            assert_eq!(fs::read_link(&link).unwrap(), target);
        }
        let _ = fs::remove_dir_all(dir);
    }

    /// Run the installed hook as Claude Code does for a session started in
    /// `session_dir`.
    #[cfg(unix)]
    fn run_hook(project: &Path, session_dir: &Path) -> String {
        let settings = fs::read_to_string(settings_path(project)).unwrap();
        let settings: Value = serde_json::from_str(&settings).unwrap();
        let handler = &settings["hooks"]["UserPromptSubmit"][0]["hooks"][0];
        let output = std::process::Command::new("sh")
            .args(["-c", handler["command"].as_str().unwrap()])
            .current_dir(std::env::temp_dir())
            .env("CLAUDE_PROJECT_DIR", session_dir)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn the_installed_command_names_the_projects_running_apps() {
        let dir = project("it's a project");
        install_in(&dir).unwrap();
        assert_eq!(run_hook(&dir, &dir), "");

        let app = |file: &str, pid: u32, name: &str, extra: &str| {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                path,
                format!(
                    "{{\n  \"app_name\": \"{name}\",\n  \"mcp_port\": 9556,\n  \"pid\": {pid},{extra}\n  \"ws_port\": 9555\n}}"
                ),
            )
            .unwrap();
        };
        let live = std::process::id();
        app("src-tauri/target/.connector.json", u32::MAX, "Gone", "");
        assert_eq!(run_hook(&dir, &dir), "", "the app has exited");

        app("src-tauri/target/.connector-9.json", live, "Notes: dev", "");
        let output = run_hook(&dir, &dir);
        assert!(
            output.contains("'Notes: dev' running — MCP :9556 WS :9555"),
            "{output}"
        );
        assert!(output.contains("Tools:"), "{output}");
        // From the app folder the same file is reachable by two paths.
        let output = run_hook(&dir, &dir.join("src-tauri"));
        assert_eq!(output.matches("running").count(), 1, "{output}");

        app(
            "src-tauri/target/.connector-9.json",
            live,
            "Notes",
            "\n  \"startup_error\": \"port in use\",",
        );
        let output = run_hook(&dir, &dir);
        assert!(output.contains("did not start"), "{output}");
        assert!(!output.contains("Tools:"), "{output}");
        fs::remove_file(dir.join("src-tauri/target/.connector-9.json")).unwrap();

        // The app crate of a monorepo.
        app(
            "apps/desktop/src-tauri/target/.connector.json",
            live,
            "Desk",
            "",
        );
        assert!(run_hook(&dir, &dir).contains("'Desk' running"));
        let _ = fs::remove_dir_all(dir);
    }
}
