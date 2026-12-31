//! Snapshot system with ref-based element addressing.
//!
//! Takes the raw DOM and builds an accessibility-tree style snapshot
//! with stable ref IDs (ref=e1, ref=e2, ...) for subsequent interactions.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use connector_client::discovery::ResolvedConnection;

/// Metadata for a referenced DOM element.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RefEntry {
    pub tag: String,
    pub role: Option<String>,
    pub name: String,
    pub selector: String,
    pub nth: Option<usize>,
    #[serde(default)]
    pub identity: Option<String>,
    #[serde(default, rename = "semanticVersion")]
    pub semantic_version: Option<String>,
    #[serde(default, rename = "pageEpoch")]
    pub page_epoch: Option<String>,
    /// Which of the stored snapshots showed it last: see [`add_refs`].
    #[serde(default)]
    pub shown: u64,
}

impl RefEntry {
    /// For a number that was shown for an element nobody can name: the page
    /// finds nothing by it, rather than what was stored for the number before.
    pub fn unknown() -> Self {
        Self {
            identity: Some(String::new()),
            ..Self::default()
        }
    }
}

/// How many refs a file holds before it forgets the oldest snapshots.
const MAX_REFS: usize = 5_000;

pub type RefMap = HashMap<String, RefEntry>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefCache {
    pub schema_version: u8,
    #[serde(default)]
    pub app_instance_id: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    pub app_id: Option<String>,
    pub app_name: Option<String>,
    pub pid: Option<u32>,
    pub ws_port: u16,
    pub window_id: String,
    pub snapshot_id: Option<String>,
    pub snapshot_mode: String,
    pub created_at_ms: u64,
    pub refs: RefMap,
}

#[derive(Debug, Clone)]
pub struct SnapshotRefs {
    pub refs: RefMap,
    pub snapshot_id: Option<String>,
    pub snapshot_mode: String,
    /// `refs` take the place of the stored ones, because the plugin has given
    /// their numbers to other elements. False when `refs` add to them.
    pub replaces_stored: bool,
}

pub fn ref_cache_path(resolved: &ResolvedConnection, window_id: &str) -> PathBuf {
    if let Some(identity) = &resolved.identity {
        let key = serde_json::json!([
            resolved.host,
            resolved.port,
            identity.app_instance_id,
            window_id
        ])
        .to_string();
        return cache_root().join(format!(
            "{}.json",
            crate::commands::sha256_hex(key.as_bytes())
        ));
    }
    let app = resolved
        .instance
        .as_ref()
        .and_then(|i| i.app_id.as_deref())
        .map(slug)
        .or_else(|| resolved.instance.as_ref().map(|i| format!("pid{}", i.pid)))
        .unwrap_or_else(|| "explicit".to_string());
    let file = format!("{app}-{}-{}.json", resolved.port, slug(window_id));
    cache_root().join(file)
}

pub fn legacy_ref_cache_path() -> PathBuf {
    std::env::temp_dir().join("tauri-connector-refs.json")
}

/// The refs stored for this app and window. An unusable file is reported and
/// ignored: most commands need no refs, and the next snapshot replaces it.
pub fn stored_refs(resolved: &ResolvedConnection, window_id: &str) -> RefMap {
    match load_ref_cache_full(resolved, window_id) {
        Ok(cache) => cache.map(|cache| cache.refs).unwrap_or_default(),
        Err(error) => {
            eprintln!(
                "Warning: {error}. Ignoring it; `tauri-connector snapshot -i` stores new refs."
            );
            RefMap::new()
        }
    }
}

pub fn load_ref_cache_full(
    resolved: &ResolvedConnection,
    window_id: &str,
) -> Result<Option<RefCache>, String> {
    if let Some(cache) = read_ref_cache(resolved, window_id)? {
        return Ok(Some(cache));
    }

    if resolved.identity.is_some() {
        return Ok(None);
    }
    let legacy = legacy_ref_cache_path();
    if let Ok(data) = std::fs::read_to_string(&legacy) {
        if let Ok(refs) = serde_json::from_str::<RefMap>(&data) {
            eprintln!(
                "Warning: using legacy global ref cache at {}. Run snapshot again to create scoped refs for this app/window.",
                legacy.display()
            );
            return Ok(Some(RefCache {
                schema_version: 0,
                app_instance_id: None,
                host: None,
                app_id: None,
                app_name: None,
                pid: None,
                ws_port: resolved.port,
                window_id: window_id.to_string(),
                snapshot_id: None,
                snapshot_mode: "legacy".to_string(),
                created_at_ms: 0,
                refs,
            }));
        }
    }

    Ok(None)
}

fn read_ref_cache(
    resolved: &ResolvedConnection,
    window_id: &str,
) -> Result<Option<RefCache>, String> {
    let path = ref_cache_path(resolved, window_id);
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Ref cache {} is unreadable: {e}", path.display())),
    };
    let cache: RefCache = serde_json::from_slice(&data)
        .map_err(|e| format!("Ref cache {} is invalid: {e}", path.display()))?;
    validate_ref_cache(&cache, resolved, window_id)?;
    Ok(Some(cache))
}

pub fn save_ref_cache(
    resolved: &ResolvedConnection,
    window_id: &str,
    snapshot: SnapshotRefs,
) -> Result<(), String> {
    if !snapshot.replaces_stored && snapshot.refs.is_empty() {
        return Ok(());
    }
    let dir = cache_root();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create ref cache dir {}: {e}", dir.display()))?;
    // Held until the new file is in place: a command that adds refs at the same
    // time has to read that one, or it would write a file without these.
    let _lock = lock_file(&dir.join("refs.lock"))
        .map_err(|e| format!("Failed to lock ref cache dir {}: {e}", dir.display()))?;
    let path = ref_cache_path(resolved, window_id);
    let mut stored_refs = RefMap::new();
    let mut snapshot_id = snapshot.snapshot_id;
    if let Ok(Some(stored)) = read_ref_cache(resolved, window_id) {
        // The output may not show it: rows can be in a subtree file. And the
        // stored refs may not tell: the last snapshot replaced those before it.
        let now_another = |(id, entry): (&String, &RefEntry)| {
            let known = stored.refs.get(id);
            known.is_some_and(|known| known.identity != entry.identity)
        };
        if snapshot.replaces_stored || snapshot.refs.iter().any(now_another) {
            eprintln!("Do not use earlier refs any more: the same numbers mean other elements now. A tauri-plugin-connector newer than 0.17.12 uses no number twice.");
        }
        if !snapshot.replaces_stored {
            stored_refs = stored.refs;
            snapshot_id = snapshot_id.or(stored.snapshot_id);
        }
    }
    let refs = add_refs(stored_refs, snapshot.refs);
    let instance = resolved.instance.as_ref();
    let cache = RefCache {
        schema_version: 1,
        app_instance_id: resolved
            .identity
            .as_ref()
            .map(|v| v.app_instance_id.clone()),
        host: Some(resolved.host.clone()),
        app_id: instance.and_then(|i| i.app_id.clone()),
        app_name: instance.and_then(|i| i.app_name.clone()),
        pid: instance.map(|i| i.pid),
        ws_port: resolved.port,
        window_id: window_id.to_string(),
        snapshot_id,
        snapshot_mode: snapshot.snapshot_mode,
        created_at_ms: now_ms(),
        refs,
    };
    let json = serde_json::to_string_pretty(&cache).map_err(|e| e.to_string())?;
    replace_file(&path, &json)
        .map_err(|e| format!("Failed to write ref cache {}: {e}", path.display()))
}

/// `stored` with the refs that another snapshot shows. With more than
/// [`MAX_REFS`] it forgets what was shown longest ago, but only whole snapshots:
/// parts of one would leave some rows of a page readable and others not.
fn add_refs(mut stored: RefMap, snapshot: RefMap) -> RefMap {
    let newest = stored.values().map(|entry| entry.shown + 1).max();
    let shown = newest.unwrap_or(0);
    stored.extend(
        snapshot
            .into_iter()
            .map(|(id, entry)| (id, RefEntry { shown, ..entry })),
    );
    if stored.len() > MAX_REFS {
        let mut order: Vec<u64> = stored.values().map(|entry| entry.shown).collect();
        order.sort_unstable();
        let oldest_kept = order[order.len() - MAX_REFS];
        stored.retain(|_, entry| entry.shown >= oldest_kept);
    }
    stored
}

/// Wait for the lock on `path` and hold it for as long as the returned file is
/// open. A drive without locks grants it at once.
pub(crate) fn lock_file(path: &Path) -> std::io::Result<File> {
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Err(TryLockError::WouldBlock) = lock.try_lock() {
        if Instant::now() >= deadline {
            let error = format!("{} is locked by another process", path.display());
            return Err(std::io::Error::other(error));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(lock)
}

/// Swap in the new contents in one step, so a command that reads the file
/// meanwhile sees the old or the new version, never half of one.
fn replace_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let staged = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = std::fs::write(&staged, contents).and_then(|()| std::fs::rename(&staged, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result
}

fn validate_ref_cache(
    cache: &RefCache,
    resolved: &ResolvedConnection,
    window_id: &str,
) -> Result<(), String> {
    let current = resolved.instance.as_ref();
    let current_app = current.and_then(|i| i.app_id.as_deref());
    if cache
        .host
        .as_deref()
        .is_some_and(|host| host != resolved.host)
        || resolved.identity.as_ref().is_some_and(|identity| {
            cache.app_instance_id.as_deref() != Some(&identity.app_instance_id)
        })
        || cache.ws_port != resolved.port
        || cache.window_id != window_id
        || (cache.app_id.as_deref().is_some()
            && current_app.is_some()
            && cache.app_id.as_deref() != current_app)
    {
        return Err(format!(
            "Ref cache belongs to app {} window {}, ws port {}, but current target is app {} window {}, ws port {}",
            cache.app_id.as_deref().unwrap_or(cache.app_name.as_deref().unwrap_or("?")),
            cache.window_id,
            cache.ws_port,
            current_app.unwrap_or(current.and_then(|i| i.app_name.as_deref()).unwrap_or("?")),
            window_id,
            resolved.port
        ));
    }
    Ok(())
}

fn cache_root() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        Path::new(&home)
            .join(".cache")
            .join("tauri-connector")
            .join("refs")
    } else {
        std::env::temp_dir().join("tauri-connector").join("refs")
    }
}

fn slug(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "main".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Encode `value` as a JS string literal (JSON string syntax), preserving
/// backslashes, quotes and newlines exactly.
pub fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

/// Parse a ref string (@e1, ref=e1, e1) into a canonical ref ID.
pub fn parse_ref(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix('@') {
        return Some(rest.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("ref=") {
        return Some(rest.to_string());
    }
    if trimmed.starts_with('e')
        && trimmed[1..].chars().all(|c| c.is_ascii_digit())
        && trimmed.len() > 1
    {
        return Some(trimmed.to_string());
    }
    None
}

/// What is stored about a ref.
pub fn stored_ref<'a>(refs: &'a RefMap, ref_id: &str) -> Result<&'a RefEntry, String> {
    refs.get(ref_id).ok_or_else(|| {
        format!("ref_not_cached: no stored ref @{ref_id}; run `tauri-connector snapshot -i` first")
    })
}

/// Build JS that resolves an element by ref, then runs `action_js` on it.
/// The generated script defines `el` and expects `action_js` to use it; it
/// returns `{code, error}` when there is no such element. A ref that is not
/// stored fails here: there is nothing to look for in the page.
pub fn build_resolve_and_act_script(
    selector_or_ref: &str,
    ref_map: &RefMap,
    action_js: &str,
) -> Result<String, String> {
    let script = match parse_ref(selector_or_ref) {
        None => {
            // CSS selector path
            let selector = js_string(selector_or_ref);
            format!(
                r#"(() => {{
      const el = document.querySelector({selector});
      if (!el) return {{ code: 'target_not_found', error: 'Element not found: ' + {selector} }};
      {action_js}
    }})()"#
            )
        }
        Some(ref_id) => {
            let entry = stored_ref(ref_map, &ref_id)?;
            let ref_js = js_string(&ref_id);

            if entry.identity.is_some()
                || entry.semantic_version.is_some()
                || entry.page_epoch.is_some()
            {
                let identity = serde_json::to_string(&entry.identity).unwrap();
                let context=serde_json::json!({"semanticVersion":entry.semantic_version,"pageEpoch":entry.page_epoch}).to_string();
                return Ok(format!(
                    r#"(() => {{
                    const el=window.__CONNECTOR_SEMANTIC__?.resolveRef({identity},{context}) || null;
                    if (!el) return {{code:'stale_ref',error:'@' + {ref_js} + ' no longer matches an element; take a new snapshot'}};
                    {action_js}
                }})()"#
                ));
            }
            let selector = js_string(&entry.selector);
            let short_name: String = entry.name.chars().take(50).collect();
            let name = js_string(&short_name);
            let tag = js_string(&entry.tag);
            let role = js_string(entry.role.as_deref().unwrap_or(""));

            format!(
                r#"(() => {{
      let el = null;

      // Strategy 1: CSS selector
      el = document.querySelector({selector});

      // Strategy 2: role + accessible name matching
      if (!el) {{
        const candidates = document.querySelectorAll({tag});
        for (const c of candidates) {{
          const al = c.getAttribute('aria-label') || '';
          const t = c.textContent?.trim().substring(0, 100) || '';
          if ((al.includes({name}) || t.includes({name}))) {{
            el = c; break;
          }}
        }}
      }}

      // Strategy 3: all elements with matching role
      if (!el && {role}) {{
        const byRole = document.querySelectorAll('[role=' + JSON.stringify({role}) + ']');
        for (const c of byRole) {{
          const al = c.getAttribute('aria-label') || '';
          const t = c.textContent?.trim().substring(0, 100) || '';
          if (al.includes({name}) || t.includes({name})) {{
            el = c; break;
          }}
        }}
      }}

      if (!el) return {{ code: 'stale_ref', error: 'Could not resolve ref=' + {ref_js} + ' (' + {tag} + ' "' + {name} + '")' }};
      {action_js}
    }})()"#
            )
        }
    };
    Ok(script)
}

#[cfg(test)]
mod tests {
    use super::*;
    use connector_client::discovery::{ConnectionSource, ConnectorInstance};

    fn resolved(app_id: Option<&str>, pid: u32, port: u16) -> ResolvedConnection {
        ResolvedConnection {
            host: "127.0.0.1".to_string(),
            port,
            identity: None,
            source: ConnectionSource::PidFile,
            instance: Some(ConnectorInstance {
                pid,
                ws_port: port,
                mcp_port: Some(port + 1),
                mcp_port_source: None,
                bridge_port: Some(port - 1),
                app_name: Some("Example App".to_string()),
                app_id: app_id.map(str::to_string),
                app_instance_id: None,
                log_dir: None,
                exe: None,
                started_at: None,
                pid_file: PathBuf::from(".connector.json"),
                project_name: None,
                project_root: None,
                cargo_package: None,
                startup_error: None,
            }),
        }
    }

    #[test]
    fn ref_cache_key_includes_window_id() {
        let target = resolved(Some("com.example.app"), 123, 9555);
        let main = ref_cache_path(&target, "main");
        let settings = ref_cache_path(&target, "settings");
        assert_ne!(main.file_name(), settings.file_name());
        assert!(settings.to_string_lossy().contains("settings"));
    }

    #[test]
    fn ref_cache_key_includes_app_id_or_pid() {
        let app_a = resolved(Some("com.example.alpha"), 123, 9555);
        let app_b = resolved(Some("com.example.beta"), 123, 9555);
        let pid_only = resolved(None, 456, 9555);
        assert_ne!(
            ref_cache_path(&app_a, "main").file_name(),
            ref_cache_path(&app_b, "main").file_name()
        );
        assert!(ref_cache_path(&pid_only, "main")
            .to_string_lossy()
            .contains("pid456"));
    }
    #[test]
    fn modern_ref_cache_is_bound_to_host_instance_and_window() {
        let mut first = resolved(Some("fixture"), 42, 9555);
        first.identity = Some(connector_client::identity::AppIdentity {
            app_instance_id: "instance-a".into(),
            ..Default::default()
        });
        let mut second = first.clone();
        second.host = "127-0-0-1".into();
        assert_ne!(
            ref_cache_path(&first, "main"),
            ref_cache_path(&second, "main")
        );
        second = first.clone();
        second.identity.as_mut().unwrap().app_instance_id = "instance-b".into();
        assert_ne!(
            ref_cache_path(&first, "main"),
            ref_cache_path(&second, "main")
        );
        assert_ne!(
            ref_cache_path(&first, "main"),
            ref_cache_path(&first, "settings")
        );
    }

    #[test]
    fn modern_refs_never_fall_back_to_selector_or_first_named_element() {
        let entry:RefEntry=serde_json::from_value(serde_json::json!({"tag":"button","role":"button","name":"save","selector":"#save","identity":"opaque","semanticVersion":"1","pageEpoch":"page"})).unwrap();
        let refs = HashMap::from([("e1".into(), entry)]);
        let script = build_resolve_and_act_script("@e1", &refs, "el.click();").unwrap();
        assert!(script.contains("resolveRef"));
        assert!(script.contains("stale_ref"));
        assert!(!script.contains("querySelector"));
        assert!(!script.contains("includes("));

        let error = build_resolve_and_act_script("@e2", &refs, "el.click();").unwrap_err();
        assert!(error.starts_with("ref_not_cached: "), "{error}");
    }

    #[test]
    fn a_full_ref_file_forgets_the_snapshots_shown_longest_ago() {
        fn snapshot(numbers: impl Iterator<Item = usize>) -> RefMap {
            let entry = serde_json::json!({"tag": "a", "name": "", "selector": "#x"});
            let entry: RefEntry = serde_json::from_value(entry).unwrap();
            numbers.map(|n| (format!("e{n}"), entry.clone())).collect()
        }
        let refs = add_refs(snapshot(0..2_000), snapshot(2_000..4_000));
        let refs = add_refs(refs, snapshot(4_000..6_000));
        // The newest 5,000 reach into the first snapshot, so that stays whole.
        assert_eq!(refs.len(), 6_000);

        // Now they do not. Of the first one, only e0 has been shown again.
        let refs = add_refs(refs, snapshot((0..1).chain(6_000..7_500)));
        assert_eq!(refs.len(), 1 + 5_500);
        assert!(refs.contains_key("e0") && refs.contains_key("e2000"));

        // One snapshot is stored as a whole, however large.
        assert_eq!(add_refs(refs, snapshot(8_000..18_000)).len(), 10_000);
    }

    #[test]
    fn css_selectors_and_names_are_json_encoded_in_scripts() {
        let script =
            build_resolve_and_act_script(r".md\:flex", &HashMap::new(), "return 1;").unwrap();
        assert!(
            script.contains(r#"document.querySelector(".md\\:flex")"#),
            "{script}"
        );

        let entry: RefEntry = serde_json::from_value(serde_json::json!({
            "tag": "button",
            "role": "button",
            "name": "Say \"hi\"\n",
            "selector": r".w-1\/2"
        }))
        .unwrap();
        let refs = HashMap::from([("e2".into(), entry)]);
        let script = build_resolve_and_act_script("@e2", &refs, "return 1;").unwrap();
        assert!(script.contains(r#"querySelector(".w-1\\/2")"#), "{script}");
        assert!(script.contains(r#"includes("Say \"hi\"\n")"#), "{script}");
    }
}
