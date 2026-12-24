//! What a capture asks the page (`geometry.js`): where everything is before
//! the frame is taken, and again after it.

use super::error::Retry;
use super::geometry::TOLERANCE;
use super::{CaptureError, RectCss, Viewport};
use crate::state::PluginState;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

/// What to capture.
#[derive(Clone, Debug)]
pub(super) enum Target {
    /// All of the page that the window shows.
    Viewport,
    /// Part of the viewport.
    Region(RectCss),
    /// The one element of a structured locator.
    Locator(Value),
    /// The first visible match.
    Selector(String),
    /// An element some snapshot showed as `@eN`, and the identity it gave it.
    Ref(String, Option<String>),
}

impl Target {
    /// The element a selector names the way every tool takes one: CSS, or an
    /// `@eN` some snapshot showed.
    pub(super) async fn by_selector(
        state: &PluginState,
        window_id: &str,
        selector: &str,
    ) -> Result<Self, CaptureError> {
        match crate::handlers::cached_ref(state, window_id, selector).await {
            Ok(Some((id, entry, ..))) => Ok(Self::Ref(id, entry.identity)),
            Ok(None) => Ok(Self::Selector(selector.into())),
            Err(message) => Err(CaptureError::new("ref_not_cached", message)),
        }
    }

    /// Whether the capture shows one element, of which the window may show only
    /// a part.
    pub(super) fn is_element(&self) -> bool {
        !matches!(self, Self::Viewport | Self::Region(_))
    }

    fn describe(&self, question: &mut Value) {
        match self {
            Self::Viewport => {}
            Self::Region(rect) => question["rect"] = json!(rect),
            Self::Locator(locator) => question["target"] = locator.clone(),
            Self::Selector(selector) => question["selector"] = json!(selector),
            Self::Ref(id, identity) => {
                question["ref"] = json!({"id": id, "identity": identity});
            }
        }
    }
}

/// A part of the page that must not be readable in the image.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub(super) struct Region {
    pub tag: String,
    pub reason: String,
    pub rect: RectCss,
}

/// Everything whose movement would make the image wrong.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Look {
    pub viewport: Viewport,
    pub regions: Vec<Region>,
    pub uncovered_reasons: Vec<String>,
    pub ready: bool,
    pub picker_visible: bool,
    /// The captured element.
    pub target: Option<RectCss>,
    /// What the window shows of it. It can be scrolled out of its container.
    pub shown: Option<RectCss>,
    /// The elements behind the refs that get a label.
    pub labels: Vec<(String, RectCss)>,
}

fn edges(rect: &RectCss) -> [f64; 4] {
    [rect.x, rect.y, rect.x + rect.width, rect.y + rect.height]
}

fn differ(a: &RectCss, b: &RectCss) -> bool {
    let mut sides = edges(a).into_iter().zip(edges(b));
    sides.any(|(a, b)| (a - b).abs() > TOLERANCE)
}

fn union(a: &RectCss, b: &RectCss) -> RectCss {
    let ([ax, ay, ar, ab], [bx, by, br, bb]) = (edges(a), edges(b));
    let (x, y) = (ax.min(bx), ay.min(by));
    RectCss {
        x,
        y,
        width: ar.max(br) - x,
        height: ab.max(bb) - y,
    }
}

impl Look {
    fn same_regions(&self, later: &Self) -> bool {
        self.regions.len() == later.regions.len()
            && (self.regions.iter().zip(&later.regions)).all(|(a, b)| a.tag == b.tag)
    }

    /// What the window shows of the captured element, if that is not all of it.
    pub(super) fn cut_off(&self) -> Option<RectCss> {
        let whole = self.target?;
        self.shown.filter(|shown| differ(&whole, shown))
    }

    /// Whether the window shows nothing of the captured element.
    pub(super) fn out_of_sight(&self) -> bool {
        self.target.is_some() && self.shown.is_none()
    }

    /// What moved in between, so that the frame may show a third state.
    pub(super) fn difference(&self, later: &Self) -> Option<&'static str> {
        let regions = || self.regions.iter().zip(&later.regions);
        let element = [(self.target, later.target), (self.shown, later.shown)];
        if self.viewport != later.viewport {
            Some("the viewport")
        } else if !self.same_regions(later) || regions().any(|(a, b)| differ(&a.rect, &b.rect)) {
            Some("a part that is blacked out")
        } else if (element.into_iter()).any(|(a, b)| a.zip(b).is_some_and(|(a, b)| differ(&a, &b)))
        {
            Some("the captured element")
        } else if !later.unsteady(&self.labels).is_empty() {
            Some("an element with a label")
        } else {
            None
        }
    }

    /// The refs in `labels` whose elements are somewhere else now, or gone.
    pub(super) fn unsteady(&self, labels: &[(String, RectCss)]) -> Vec<String> {
        let now: HashMap<&str, &RectCss> = (self.labels.iter())
            .map(|(id, rect)| (id.as_str(), rect))
            .collect();
        labels
            .iter()
            .filter(|(id, rect)| now.get(id.as_str()).is_none_or(|now| differ(rect, now)))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Covers what must not be readable wherever it was between two looks.
    pub(super) fn cover(&mut self, earlier: &Self) {
        if earlier.same_regions(self) {
            for (region, before) in self.regions.iter_mut().zip(&earlier.regions) {
                region.rect = union(&region.rect, &before.rect);
            }
        } else {
            self.regions.extend(earlier.regions.iter().cloned());
        }
    }
}

/// The refs that got no label, by the reason.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct NotDrawn {
    pub stale: Vec<String>,
    pub not_visible: Vec<String>,
    pub outside_image: Vec<String>,
    /// Something else lies on the element, and a click would hit that.
    pub covered: Vec<String>,
    /// The element carries the label of a newer ref.
    pub same_element: Vec<String>,
    /// The element moved during the capture, or the page draws it in another
    /// place than the window.
    pub moved: Vec<String>,
}

/// The page before the frame is taken.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Prepared {
    /// Runtime, page and window this capture belongs to.
    pub context: Value,
    pub visibility: String,
    pub capture_id: String,
    pub settled: bool,
    pub match_count: Option<u64>,
    pub not_drawn: NotDrawn,
    /// The labels that would be wrong in a picture that the page draws.
    #[serde(default)]
    pub alone: NotDrawn,
    /// Where the labels go that cannot be on the corner of their element.
    #[serde(default)]
    pub badges: HashMap<String, RectCss>,
    /// Whether the application brings snapdom along.
    pub renderer: bool,
    #[serde(flatten)]
    pub look: Look,
}

/// What a capture needs from the application.
pub(super) trait Host: Sync {
    /// Runs one command of `geometry.js`.
    fn page(
        &self,
        question: Value,
        limit: Duration,
    ) -> impl Future<Output = Result<Value, CaptureError>> + Send;

    /// Whether this build can take native frames that way at all.
    fn supports(&self, source: super::CaptureSource) -> bool;

    /// Takes a frame of the page, and says how it was cut out of its window.
    fn frame(
        &self,
        source: super::CaptureSource,
        viewport: &Viewport,
        limit: Duration,
    ) -> impl Future<Output = Result<(super::RawFrame, Value), CaptureError>> + Send;

    /// Whether the frame just taken is still of any use to the caller.
    fn confirm(&self) -> impl Future<Output = Result<(), CaptureError>> + Send {
        async { Ok(()) }
    }
}

async fn ask<T: DeserializeOwned>(
    host: &impl Host,
    question: Value,
    limit: Duration,
) -> Result<T, CaptureError> {
    let started = Instant::now();
    let answer = host.page(question, limit).await.map_err(|error| {
        // No answer at all, as opposed to a reload in the middle of it.
        if error.retry == Retry::Changed && started.elapsed() >= limit {
            let message = format!("the page did not answer within {} ms", limit.as_millis());
            CaptureError::new("capture_timeout", message)
        } else {
            error
        }
    })?;
    if let Some(error) = answer.get("error").filter(|error| !error.is_null()) {
        return Err(CaptureError::from_page(error));
    }
    serde_json::from_value(answer)
        .map_err(|error| CaptureError::new("geometry_unknown", format!("from the page: {error}")))
}

/// Waits until the page is drawn and finds everything in it. `viewport` learns
/// the page's size also when nothing is drawn.
pub(super) async fn prepare(
    host: &impl Host,
    target: &Target,
    labels: Option<&Value>,
    context: Option<&Value>,
    window: Option<(u32, u32)>,
    limit: Duration,
    viewport: &mut Option<Viewport>,
) -> Result<Prepared, CaptureError> {
    let mut question = json!({
        "cmd": "prepare",
        "expectedContext": context,
        "windowPx": window.map(|(width, height)| json!({"width": width, "height": height})),
    });
    target.describe(&mut question);
    if let Some(labels) = labels {
        question["labels"] = labels.clone();
    }
    let answer: Value = ask(host, question, limit).await?;
    if let Ok(reported) = Viewport::deserialize(&answer["viewport"]) {
        *viewport = Some(reported);
    }
    if answer["frame"] == false {
        return Err(if answer["visibility"] == "hidden" {
            CaptureError::new("window_not_visible", HIDDEN)
        } else {
            // It may only be busy.
            CaptureError::new("capture_not_ready", NO_FRAME).or_retry(Retry::Changed)
        });
    }
    let prepared: Prepared = serde_json::from_value(answer).map_err(|error| {
        CaptureError::new("geometry_unknown", format!("from the page: {error}"))
    })?;
    if !prepared.look.ready {
        let message = "the document is still loading";
        return Err(CaptureError::new("capture_not_ready", message));
    }
    Ok(prepared)
}

/// The page once the frame is taken. It forgets the capture with that.
pub(super) async fn verify(
    host: &impl Host,
    prepared: &Prepared,
    limit: Duration,
) -> Result<Look, CaptureError> {
    let question = json!({
        "cmd": "verify", "captureId": prepared.capture_id, "expectedContext": prepared.context,
    });
    ask(host, question, limit).await
}

/// An image the page drew of itself, and the page after that.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
// A plugin with the codec decodes the image anyway.
#[cfg_attr(feature = "capture-codec", allow(dead_code))]
pub(super) struct Drawing {
    pub base64: String,
    pub mime_type: String,
    /// A PNG was over the byte budget.
    pub converted: bool,
    pub width: u32,
    pub height: u32,
    /// The part of the page it shows.
    pub area: RectCss,
    /// This snapdom cannot draw part of a page, and drew all of it first.
    pub whole_document: bool,
    /// Parts it does not show, because a declared region covers or touches them
    /// in the window.
    #[serde(default)]
    pub left_out: Vec<Region>,
    pub after: Look,
}

/// Has the page draw itself. `options` are those of `dom_capture`.
pub(super) async fn draw(
    host: &impl Host,
    prepared: &Prepared,
    mut options: Value,
    limit: Duration,
) -> Result<Drawing, CaptureError> {
    options["cmd"] = json!("dom_capture");
    options["captureId"] = json!(prepared.capture_id);
    options["expectedContext"] = prepared.context.clone();
    ask(host, options, limit).await
}

/// WebKit and WebView2 render no frames for a minimized, fully covered,
/// other-Space or screen-locked window, so waiting for one is in vain.
const HIDDEN: &str = "The window's page is hidden (minimized, on another Space or desktop, fully covered, or the screen is locked or asleep), so the webview renders no frames to capture. Bring it to the front natively with `tauri-connector windows focus` (MCP: manage_window action \"focus\"), or pass --bring-to-front (MCP: bringToFront: true), then retry; a locked or sleeping screen must be unlocked";

/// For a page that draws no frame without reporting itself hidden.
const NO_FRAME: &str = "the webview rendered no frame in time. A background, minimized, covered or screen-locked window usually stops rendering; run `tauri-connector windows focus` (MCP: manage_window action \"focus\") or pass --bring-to-front (MCP: bringToFront: true) and retry";

/// Warns that an image probably shows a hidden or unpainted page: the document
/// reports `visibilityState: hidden`, or the image is a single colour.
pub(super) fn hidden_warning(visibility: Option<&str>, uniform: bool) -> Option<Value> {
    let hidden = visibility == Some("hidden");
    if !hidden && !uniform {
        return None;
    }
    let mut reasons = Vec::new();
    if hidden {
        reasons.push("visibility_hidden");
    }
    if uniform {
        reasons.push("uniform_image");
    }
    let message = if hidden {
        "The page reports visibilityState=hidden (window minimised, occluded or on another space), so the capture may be blank or stale. Bring the app to the front and capture again."
    } else {
        "The capture is a single colour, which usually means the page was hidden or not painted yet. Bring the app to the front, wait for it to render and capture again."
    };
    Some(json!({
        "code": "page_hidden",
        "message": message,
        "reasons": reasons,
        "visibilityState": visibility,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::fake::{Fake, answer, region};
    use super::*;

    fn look(changes: Value) -> Look {
        let mut look = answer("verify");
        for (key, change) in changes.as_object().unwrap() {
            look[key] = change.clone();
        }
        serde_json::from_value(look).unwrap()
    }

    fn at(x: f64, y: f64) -> Value {
        json!({"x": x, "y": y, "width": 10, "height": 10})
    }

    #[test]
    fn only_what_the_image_depends_on_counts_as_a_change() {
        let before = look(json!({
            "regions": [region("input", [5, 5, 10, 10])], "target": at(1.0, 1.0),
            "shown": at(1.0, 1.0), "labels": [["e1", at(3.0, 3.0)]],
        }));
        let after = |changes: Value| {
            let mut same = json!({
                "regions": [region("input", [5, 5, 10, 10])], "target": at(1.0, 1.0),
                "shown": at(1.0, 1.0), "labels": [["e1", at(3.0, 3.0)]],
            });
            for (key, change) in changes.as_object().unwrap() {
                same[key] = change.clone();
            }
            before.difference(&look(same))
        };
        assert_eq!(after(json!({})), None);
        // Layout is never still to the last fraction of a pixel.
        assert_eq!(after(json!({"target": at(1.4, 0.7)})), None);
        assert_eq!(after(json!({"pickerVisible": true})), None);
        // `shown` changes alone where the list around the element shrinks.
        for place in ["target", "shown"] {
            let change = after(json!({place: at(1.0, 9.0)}));
            assert_eq!(change, Some("the captured element"), "{place}");
        }
        assert_eq!(
            after(json!({"labels": []})),
            Some("an element with a label")
        );
        for regions in [
            json!([]),
            json!([region("input", [5, 8, 10, 10])]),
            json!([region("canvas", [5, 5, 10, 10])]),
        ] {
            let change = after(json!({"regions": regions}));
            assert_eq!(change, Some("a part that is blacked out"), "{regions}");
        }
        let mut zoomed = answer("verify")["viewport"].take();
        zoomed["devicePixelRatio"] = json!(1);
        assert_eq!(after(json!({"viewport": zoomed})), Some("the viewport"));
    }

    #[test]
    fn a_region_that_moved_is_covered_from_its_old_place_to_its_new_one() {
        let one = |tag, rect| look(json!({"regions": [region(tag, rect)]}));
        let before = one("input", [5, 5, 10, 10]);
        let mut after = one("input", [5, 30, 12, 10]);
        after.cover(&before);
        let covered = after.regions[0].rect;
        assert_eq!(edges(&covered), [5.0, 5.0, 17.0, 40.0]);
        // Another element: both places, and nothing in between.
        let mut after = one("iframe", [50, 50, 9, 9]);
        after.cover(&before);
        assert_eq!(after.regions.len(), 2);
    }

    #[tokio::test]
    async fn a_page_that_does_not_answer_is_told_apart_from_one_that_reloads() {
        let ask = |limit| async move {
            let gone = "capture_context_changed: the page did not answer";
            let host = Fake::answering(move |_, _| Err(gone.into()));
            super::ask::<Value>(&host, json!({"cmd": "verify"}), limit)
                .await
                .unwrap_err()
        };
        let reload = ask(Duration::from_secs(9)).await;
        assert_eq!(reload.retry, Retry::Changed);
        let silent = ask(Duration::ZERO).await;
        assert_eq!(silent.code, "capture_timeout");
        assert_eq!(silent.retry, Retry::No);
    }

    #[tokio::test]
    async fn a_page_without_frames_names_the_remedy() {
        for (visibility, code, message) in [
            ("hidden", "window_not_visible", "page is hidden"),
            ("visible", "capture_not_ready", "rendered no frame"),
        ] {
            let host = Fake::page(move |_, _| json!({"frame": false, "visibility": visibility}));
            let mut viewport = None;
            let limit = Duration::from_secs(1);
            let error = prepare(
                &host,
                &Target::Viewport,
                None,
                None,
                None,
                limit,
                &mut viewport,
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, code);
            for part in [message, "windows focus", "--bring-to-front"] {
                assert!(error.message.contains(part), "{error}");
            }
            // The picture of the window can still be cut down to the page.
            assert_eq!(viewport.unwrap().width_css, 40.0);
        }
    }

    #[test]
    fn hidden_pages_and_uniform_captures_warn_page_hidden() {
        assert!(hidden_warning(Some("visible"), false).is_none());
        assert!(hidden_warning(None, false).is_none());

        let hidden = hidden_warning(Some("hidden"), false).unwrap();
        assert_eq!(hidden["code"], "page_hidden");
        assert_eq!(hidden["reasons"], json!(["visibility_hidden"]));
        assert_eq!(hidden["visibilityState"], "hidden");

        let blank = hidden_warning(Some("visible"), true).unwrap();
        assert_eq!(blank["reasons"], json!(["uniform_image"]));
        assert!(blank["message"].as_str().unwrap().contains("single colour"));
    }
}
