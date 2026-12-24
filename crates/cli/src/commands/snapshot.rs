//! DOM snapshots, saved snapshot files and element lookup.

use super::interact::page_command;
use super::*;
use std::collections::HashSet;

/// Longest field `dom` prints unless told otherwise, in characters.
pub const DOM_MAX_CHARS: usize = 20_000;

/// What `snapshot` asks the page for and how it prints the answer. A depth,
/// element or token limit of 0 means none.
pub struct SnapshotOptions {
    /// Assign `@eN` refs: mode `ai`, unless `mode` names another one.
    pub interactive: bool,
    /// Leave out rows that have neither a ref nor a name.
    pub compact: bool,
    pub max_depth: usize,
    pub max_elements: usize,
    pub selector: Option<String>,
    pub mode: Option<String>,
    pub react_enrich: bool,
    pub follow_portals: bool,
    pub max_tokens: usize,
    pub no_split: bool,
    /// How long the page may spend reading the DOM.
    pub time_budget_ms: Option<u64>,
}

/// Print a DOM snapshot. `save` gets the refs it assigned before the first line
/// is out: whoever reads the text may stop early, and with that end the command.
pub async fn show_snapshot(
    client: &ConnectorClient,
    options: SnapshotOptions,
    save: impl FnOnce(SnapshotRefs) -> Result<(), String>,
) -> Result<(), String> {
    let default_mode = if options.interactive {
        "ai"
    } else {
        "accessibility"
    };
    let mode = options.mode.as_deref().unwrap_or(default_mode);
    let mut cmd = json!({
        "type": "dom_snapshot",
        "mode": mode,
        "max_depth": options.max_depth,
        "max_elements": options.max_elements,
        "max_tokens": options.max_tokens,
        "no_split": options.no_split,
        "react_enrich": options.react_enrich,
        "follow_portals": options.follow_portals,
        "include_refs": mode == "ai",
        "window_id": window_id(),
    });
    if let Some(selector) = &options.selector {
        cmd["selector"] = json!(selector);
    }
    if let Some(budget) = options.time_budget_ms {
        cmd["time_budget_ms"] = json!(budget);
    }
    let result = page_command(client, cmd).await?;
    let meta = &result["meta"];
    let Some(text) = result["snapshot"].as_str() else {
        return Err(format!("the app returned no snapshot: {result}"));
    };
    // Plugins up to 0.17.12 return an empty snapshot for this, not an error.
    let unmatched = is_older_plugin(meta) && meta["elementCount"] == json!(0);
    if let (Some(selector), true) = (&options.selector, unmatched) {
        return Err(format!("target_not_found: no element matches {selector}"));
    }

    let refs = snapshot_refs(&result);
    let (inline, total) = (ref_table(&result["refs"]).len(), refs.len());
    let scoped = options.selector.is_some();
    // Plugins up to 0.17.12 start at e0 again with every snapshot. Newer ones
    // never use a number twice, and modes other than ai assign none.
    let replaces_stored = mode == "ai" && is_older_plugin(meta);
    let saved = save(SnapshotRefs {
        refs,
        snapshot_id: meta["snapshotId"].as_str().map(str::to_string),
        snapshot_mode: mode.to_string(),
        replaces_stored,
    });

    if options.compact {
        println!("{}", compact_rows(text));
    } else {
        println!("{text}");
    }
    print_omissions(meta, text, &options);
    let earlier = if !replaces_stored && (scoped || mode != "ai") {
        "; earlier refs were kept"
    } else {
        ""
    };
    eprintln!("\n{}{earlier}", ref_count(mode, inline, total));
    saved
}

/// Whether a snapshot's `meta` comes from a plugin up to 0.17.12, which does not
/// count the rows it folds.
pub(super) fn is_older_plugin(meta: &Value) -> bool {
    meta["collapsedCount"].is_null()
}

/// Drop the rows that are pure structure, without a ref or a name. A line that
/// stands for something the text leaves out always stays: folded rows, subtree
/// files, overlays shown elsewhere, virtual lists and the truncation note.
fn compact_rows(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let row = line.trim_start().trim_start_matches("- ");
            line.contains("ref=")
                || line.contains('"')
                || line.contains("virtual-scroll")
                || row.starts_with(['#', '['])
                || row.starts_with("...")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Say what the printed text leaves out and how to see it.
fn print_omissions(meta: &Value, text: &str, options: &SnapshotOptions) {
    let files = meta["subtreeFiles"].as_array().map(Vec::as_slice);
    let files = files.unwrap_or_default();
    if let (Some(id), false) = (meta["snapshotId"].as_str(), files.is_empty()) {
        eprintln!("\nSnapshot {id}");
    }
    for file in files {
        let tokens = match file["estimatedTokens"].as_u64() {
            None | Some(0) => String::new(),
            Some(tokens) => format!(" ({tokens} tokens)"),
        };
        eprintln!(
            "  {}{tokens} -> {}",
            file["label"].as_str().unwrap_or("?"),
            file["path"].as_str().unwrap_or("")
        );
    }

    let older_plugin = is_older_plugin(meta);
    let folded = meta["collapsedCount"]
        .as_u64()
        .unwrap_or_else(|| folded_rows(text));
    let remedy = if older_plugin && folded > 0 {
        // Plugins up to 0.17.12 fold without a budget too.
        "printing every row with --no-split needs a tauri-plugin-connector newer than 0.17.12"
    } else {
        "--no-split prints every row"
    };
    if folded > 0 {
        let place = if files.is_empty() {
            ""
        } else {
            " and written to the files above"
        };
        eprintln!("\n{folded} similar rows are folded into \"... N more\" lines{place}; {remedy}");
    }
    if older_plugin && options.time_budget_ms.is_some() {
        eprintln!("\nThe app ignored --time-budget-ms: it needs a tauri-plugin-connector newer than 0.17.12");
    }
    if meta["splitFailed"] == json!(true) {
        eprintln!("\nThe app could not write its subtree files; {remedy}");
    }
    if meta["truncated"] == json!(true) {
        let raise = match meta["truncatedReason"].as_str() {
            Some("maxElements") if options.max_elements > 0 => "raise --max-elements or ",
            Some("maxDepth") if options.max_depth > 0 => "raise --depth or ",
            Some("time") => "raise --time-budget-ms (up to 10000) or ",
            _ => "",
        };
        eprintln!(
            "\nPart of the page is missing: {raise}scope the snapshot with --selector to see it"
        );
    }
}

/// Rows behind the `... N more` lines, for plugins that do not count them.
fn folded_rows(text: &str) -> u64 {
    text.lines()
        .filter_map(|line| line.trim_start().strip_prefix("- ... ")?.split(' ').next())
        .filter_map(|count| count.parse::<u64>().ok())
        .sum()
}

/// Every ref of a `dom_snapshot` answer. Those of rows that are not in its text
/// are sent along, or written next to the subtree files.
pub(super) fn snapshot_refs(answer: &Value) -> RefMap {
    let mut refs = match answer["meta"]["allRefsPath"].as_str() {
        Some(path) if answer["allRefs"].is_null() => read_refs(path).unwrap_or_else(|error| {
            eprintln!("warning: could not read the refs of the subtree files, {path}: {error}");
            RefMap::new()
        }),
        _ => ref_table(&answer["allRefs"]),
    };
    refs.extend(ref_table(&answer["refs"]));
    refs
}

fn read_refs(path: &str) -> std::io::Result<RefMap> {
    // Plugins up to 0.17.12 write `null` if they have only folded rows.
    let refs: Option<RefMap> = serde_json::from_slice(&std::fs::read(path)?)?;
    Ok(refs.unwrap_or_default())
}

pub(super) fn ref_table(refs: &Value) -> RefMap {
    serde_json::from_value(refs.clone()).unwrap_or_default()
}

fn ref_count(mode: &str, inline: usize, total: usize) -> String {
    if mode != "ai" {
        // Only ai snapshots assign @eN refs; "0 refs captured" read like a failure.
        format!("No @eN refs: {mode} snapshots do not assign refs (use `snapshot -i` for clickable refs)")
    } else if total > inline {
        let elsewhere = total - inline;
        format!("{total} refs captured ({inline} inline, {elsewhere} in subtree files)")
    } else {
        format!("{total} refs captured")
    }
}

/// List the recent snapshot sessions in the app's snapshot directory.
pub fn list_snapshots(dir: &Path) -> Result<(), String> {
    let mut sessions: Vec<std::fs::DirEntry> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("Failed to read {}: {e}", dir.display())),
    };
    if sessions.is_empty() {
        println!("No snapshots found in {}", dir.display());
        return Ok(());
    }
    sessions.sort_by_key(|e| std::cmp::Reverse(e.metadata().ok().and_then(|m| m.modified().ok())));
    for session in sessions.iter().take(10) {
        let meta = std::fs::read(session.path().join("meta.json")).ok();
        let meta = meta.and_then(|data| serde_json::from_slice::<Value>(&data).ok());
        if let Some(meta) = meta {
            let files = meta["files"].as_array().map_or(0, Vec::len);
            let id = session.file_name();
            println!("{} -- {files} subtree files", id.to_string_lossy());
        }
    }
    Ok(())
}

/// Print a file of a snapshot session, `layout.txt` unless named.
pub fn read_snapshot(dir: &Path, uuid: &str, file: Option<&str>) -> Result<(), String> {
    let session = dir.join(uuid);
    if !session.exists() {
        return Err(format!("Snapshot {uuid} not found in {}", dir.display()));
    }
    // Canonical path verification (prevent traversal)
    let canonical = session
        .join(file.unwrap_or("layout.txt"))
        .canonicalize()
        .map_err(|e| format!("File not found: {e}"))?;
    let canonical_dir = session.canonicalize().map_err(|e| e.to_string())?;
    if !canonical.starts_with(&canonical_dir) {
        return Err("Invalid path".to_string());
    }
    let content = std::fs::read_to_string(canonical).map_err(|e| e.to_string())?;
    println!("{content}");
    Ok(())
}

/// Print the page's text and its latest snapshot, at most `max_chars`
/// characters of each (0 = everything). `html` adds the page source. `save`
/// gets the refs that the output shows, as in [`show_snapshot`].
pub async fn show_dom(
    client: &ConnectorClient,
    window_id: &str,
    max_chars: usize,
    html: bool,
    save: impl FnOnce(SnapshotRefs) -> Result<(), String>,
) -> Result<(), String> {
    let limit = if max_chars == 0 {
        u32::MAX as usize
    } else {
        max_chars
    };
    let command = json!({
        "type": "get_cached_dom",
        "window_id": window_id,
        "max_chars": limit,
        "include_html": html,
    });
    let result = page_command(client, command).await?;
    let mut refs = ref_table(&result["refs"]);
    let result = bounded_dom(result, limit, html);
    // Plugins up to 0.17.12 number every snapshot from e0, and this one may be
    // another program's. A ref that is not shown may be known as something else.
    let printed = [&result["snapshot"], &result["html"]];
    let printed = printed.into_iter().filter_map(Value::as_str);
    let shown: HashSet<&str> = printed.flat_map(refs_in_text).collect();
    refs.retain(|id, _| shown.contains(id.as_str()));
    let saved = save(SnapshotRefs {
        refs,
        snapshot_id: None,
        snapshot_mode: "ai".to_string(),
        replaces_stored: false,
    });
    if max_chars > 0 && result["truncated"] == json!(true) {
        eprintln!("Cut to {max_chars} characters per field (`lengths` has the full sizes); --max-chars 0 lifts the limit");
    }
    print_json_result(Ok(result))?;
    saved
}

/// Plugins up to 0.17.12 ignore the limits and return every field in full, so
/// apply them here. The ref table is what `snapshot` stores, not reading matter.
fn bounded_dom(mut dom: Value, max_chars: usize, html: bool) -> Value {
    let Some(fields) = dom.as_object_mut() else {
        return dom;
    };
    fields.remove("refs");
    if fields.contains_key("lengths") {
        return dom;
    }
    let mut lengths = json!({});
    let mut truncated = false;
    for name in ["snapshot", "text_content", "html"] {
        let Some(Value::String(text)) = fields.get_mut(name) else {
            continue;
        };
        lengths[name] = json!(text.chars().count());
        if name == "html" && !html {
            fields.remove(name);
        } else if let Some((end, _)) = text.char_indices().nth(max_chars) {
            let end = if name == "snapshot" {
                // `[ref=e27]` cut to `[ref=e2` would be another element.
                text[..end].rfind('\n').unwrap_or(0)
            } else {
                end
            };
            text.truncate(end);
            truncated = true;
        }
    }
    fields.insert("lengths".into(), lengths);
    fields.insert("truncated".into(), json!(truncated));
    dom
}

/// The refs in the rows of a snapshot, or in the marks it leaves in the page's
/// source. A number that nothing follows was cut and may be another ref's.
pub(super) fn refs_in_text(text: &str) -> impl Iterator<Item = &str> {
    text.split("ref=").skip(1).filter_map(|rest| {
        let rest = rest.strip_prefix('"').unwrap_or(rest);
        let end = rest.find(|c: char| !c.is_ascii_alphanumeric())?;
        Some(&rest[..end])
    })
}

/// Find elements by CSS selector, XPath, text or regex and print at most
/// `limit` of them (the plugin's default is 20). `save` gets the refs they were
/// given before that, as in [`show_snapshot`].
pub async fn show_matches(
    client: &ConnectorClient,
    selector: &str,
    strategy: &str,
    limit: Option<usize>,
    save: impl FnOnce(SnapshotRefs) -> Result<(), String>,
) -> Result<(), String> {
    let mut command = json!({
        "type": "find_element",
        "selector": selector,
        "strategy": strategy,
        "window_id": window_id(),
    });
    if let Some(limit) = limit {
        command["limit"] = json!(limit);
    }
    let mut result = page_command(client, command).await?;
    let mut refs = RefMap::new();
    if let Some(found) = result.as_object_mut() {
        if let Some(table) = found.remove("refs") {
            refs = ref_table(&table);
        }
        // Plugins up to 0.17.12 return every match; `count` is still the total.
        if let (Some(limit), Some(Value::Array(elements))) = (limit, found.get_mut("elements")) {
            if elements.len() > limit {
                elements.truncate(limit);
                found.insert("truncated".into(), json!(true));
            }
        }
    }
    let saved = save(SnapshotRefs {
        refs,
        snapshot_id: None,
        snapshot_mode: "ai".to_string(),
        replaces_stored: false,
    });
    print_json_result(Ok(result))?;
    saved
}

/// Get element metadata from Alt+Shift+Click picker.
pub async fn pointed(client: &ConnectorClient) -> Result<(), String> {
    let command = json!({ "type": "get_pointed_element" });
    let result = page_command(client, command).await;
    print_json_result(result.map_err(String::from))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_summary_counts_every_ref() {
        let summary = super::ref_count;
        assert_eq!(
            summary("ai", 1, 3),
            "3 refs captured (1 inline, 2 in subtree files)"
        );
        assert_eq!(summary("ai", 4, 4), "4 refs captured");
        assert_eq!(summary("ai", 0, 0), "0 refs captured");
        let plain = summary("accessibility", 0, 0);
        assert!(
            plain.starts_with("No @eN refs: accessibility snapshots"),
            "{plain}"
        );
        assert!(plain.contains("snapshot -i"), "{plain}");
    }

    #[test]
    fn saved_snapshots_are_read_from_their_own_session_only() {
        let dir = std::env::temp_dir().join(format!("connector-saved-{}", std::process::id()));
        assert_eq!(super::list_snapshots(&dir), Ok(()));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("a/layout.txt"), "- main").unwrap();
        std::fs::write(dir.join("other.txt"), "outside").unwrap();
        assert_eq!(super::list_snapshots(&dir), Ok(()));
        assert_eq!(super::read_snapshot(&dir, "a", None), Ok(()));
        for (id, file) in [("a", "../other.txt"), ("a", "subtree-0.txt"), ("b", "x")] {
            assert!(super::read_snapshot(&dir, id, Some(file)).is_err());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
