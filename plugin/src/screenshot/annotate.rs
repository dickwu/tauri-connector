//! Numbered labels on the elements behind the `@eN` refs of a window.

use super::CaptureError;
use super::page::NotDrawn;
use super::pipeline::Shot;
use crate::artifacts::uuid8;
use crate::bridge::Bridge;
use crate::handlers::dom_snapshot;
use crate::protocol::ResponsePayload;
use crate::state::{DomEntry, PluginState};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tokio::time::{Instant, timeout_at};

pub(super) struct Refs {
    dom: DomEntry,
    /// The snapshot taken for the labels ended before all elements had a ref.
    incomplete: bool,
    /// File with everything known about the latest refs.
    path: Option<PathBuf>,
}

fn number(id: &str) -> u64 {
    id.trim_start_matches('e').parse().unwrap_or(u64::MAX)
}

impl Refs {
    /// The refs a caller works with now, or those of a new snapshot when there
    /// are none. That one has until `deadline`.
    pub(super) async fn load(
        window_id: &str,
        deadline: Instant,
        bridge: &Bridge,
        state: &PluginState,
    ) -> Result<Self, CaptureError> {
        if !cfg!(feature = "capture-codec") {
            return Err(CaptureError::new(
                "unsupported_feature",
                "annotate needs the plugin's xcap or native-screenshot feature (both enabled by default)",
            ));
        }
        let mut dom = state.get_dom(window_id).await.unwrap_or_default();
        let mut incomplete = false;
        if dom.latest_refs().next().is_none() {
            let snapshot = dom_snapshot(
                "annotate", "ai", None, None, None, None, false, true, false, false, None,
                window_id, bridge, state,
            );
            let snapshot = timeout_at(deadline, snapshot).await.map_err(|_| {
                let message = "the page did not answer the snapshot that numbers its elements";
                CaptureError::new("capture_timeout", message)
            })?;
            if let ResponsePayload::Error { error } = snapshot.payload {
                let failure = snapshot.outcome.and_then(|outcome| outcome.error);
                let code = failure.map_or("capture_failed".into(), |error| error.code);
                let message = format!("the snapshot that numbers the elements failed: {error}");
                return Err(CaptureError::new(code, message));
            }
            dom = state.get_dom(window_id).await.unwrap_or_default();
            incomplete = dom.meta.truncated;
        }
        let path = if dom.latest_refs().next().is_none() {
            None
        } else {
            Some(refs_file(state, &dom)?)
        };
        Ok(Self {
            dom,
            incomplete,
            path,
        })
    }

    /// The refs as `geometry.js` takes them: lowest number first.
    pub(super) fn question(&self) -> Value {
        let refs = self.dom.latest_refs();
        let mut refs: Vec<_> = refs.map(|(id, entry)| (id, &entry.identity)).collect();
        refs.sort_by_key(|(id, _)| number(id));
        json!(refs)
    }

    pub(super) fn report(&self, shot: &Shot, result: &mut Value) {
        let mut labels: Vec<_> = shot.labels.iter().collect();
        labels.sort_by_key(|label| number(&label.id));
        let annotations: Vec<Value> = labels
            .iter()
            .filter_map(|label| {
                let entry = self.dom.refs.get(&label.id)?;
                Some(json!({
                    "ref": label.id, "label": label.id.trim_start_matches('e'),
                    "selector": entry.selector, "tag": entry.tag,
                    "role": entry.role, "name": entry.name,
                    "rectCssPx": label.rect, "rectPx": {"x": label.at[0], "y": label.at[1]},
                }))
            })
            .collect();
        result["annotated"] = json!(!annotations.is_empty());
        result["annotations"] = json!(annotations);
        result["notAnnotated"] = not_annotated(&shot.not_drawn);
        result["snapshotId"] = json!(self.dom.snapshot_id.as_deref().unwrap_or("inline"));
        result["refsPath"] = json!(self.path);
        if self.incomplete
            && let Some(warnings) = result["warnings"].as_array_mut()
        {
            warnings.push(json!({
                "code": "labels_incomplete",
                "message": "the page is too large to number all of its elements in the usual time; those without a ref have no label and are not in notAnnotated. Take a snapshot with more time first (--time-budget-ms, MCP: timeBudgetMs)",
            }));
        }
    }
}

/// The refs without a label, as ranges: a long page has thousands below its
/// visible part.
fn not_annotated(refs: &NotDrawn) -> Value {
    let reasons = [
        ("stale", &refs.stale),
        ("notVisible", &refs.not_visible),
        ("outsideImage", &refs.outside_image),
        ("covered", &refs.covered),
        ("sameElement", &refs.same_element),
        ("moved", &refs.moved),
    ];
    let count: usize = reasons.iter().map(|(_, refs)| refs.len()).sum();
    let mut report = json!({"count": count});
    for (reason, refs) in reasons.iter().filter(|(_, refs)| !refs.is_empty()) {
        report[*reason] = json!(ranges(refs));
    }
    report
}

/// `e1, e2, e3, e7` as `e1-e3, e7`.
fn ranges(refs: &[String]) -> Vec<String> {
    let mut numbers: Vec<u64> = refs.iter().map(|id| number(id)).collect();
    numbers.sort_unstable();
    let runs = numbers.chunk_by(|a, b| a + 1 == *b);
    runs.map(|run| match run {
        [only] => format!("e{only}"),
        _ => format!("e{}-e{}", run[0], run[run.len() - 1]),
    })
    .collect()
}

/// The snapshot's own file, or a new one when the refs come from several reads.
fn refs_file(state: &PluginState, dom: &DomEntry) -> Result<PathBuf, String> {
    let of_snapshot = dom.snapshot_id.as_deref().map(|id| {
        let session = state.log_dir.join("snapshots").join(id);
        session.join("refs.json")
    });
    if let Some(path) = of_snapshot.filter(|path| path.exists()) {
        return Ok(path);
    }
    let directory = state.artifacts_dir().join("refs");
    let name = dom.snapshot_id.as_deref().unwrap_or("inline");
    let path = directory.join(format!("{name}-{}-refs.json", uuid8()));
    let refs: BTreeMap<_, _> = dom.latest_refs().collect();
    let write = || {
        std::fs::create_dir_all(&directory)?;
        std::fs::write(&path, serde_json::to_string_pretty(&refs)?)
    };
    write().map_err(|error| format!("artifact_save_failed: {}: {error}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_without_a_label_are_counted_and_listed_as_ranges() {
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let report = not_annotated(&NotDrawn {
            stale: ids(&["e4"]),
            outside_image: ids(&["e12", "e10", "e11", "e30"]),
            covered: ids(&["e6", "e5"]),
            ..Default::default()
        });
        assert_eq!(
            report,
            json!({
                "count": 7, "stale": ["e4"], "outsideImage": ["e10-e12", "e30"],
                "covered": ["e5-e6"],
            })
        );
        assert_eq!(not_annotated(&NotDrawn::default()), json!({"count": 0}));
    }
}
