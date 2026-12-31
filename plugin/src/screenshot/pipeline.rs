//! One capture: ask the page where everything is, take a frame, ask again, and
//! only then make an image of it.

use super::error::Retry;
use super::page::{self, Drawing, Host, Look, NotDrawn, Prepared, Region, Target};
#[cfg(feature = "capture-codec")]
use super::pixels::{self, Rendered as Image};
use super::window::ViewportCrop;
use super::{
    CaptureError, CaptureSource, MAX_ENCODED_BYTES, Probe, RawFrame, RectCss, Viewport,
    downscale_warning, elapsed_stage, source_selection,
};
#[cfg(not(feature = "capture-codec"))]
use super::{Geometry, downscale_report};
use base64::Engine;
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::{Instant, timeout_at};

/// How often a page that changes under a capture is captured again.
const ATTEMPTS: u32 = 3;
const PAUSE: Duration = Duration::from_millis(250);
/// Regions listed by name in a warning; the rest is only counted.
const LISTED_REGIONS: usize = 20;

/// A frame of a 6K window takes 80 MB.
static CAPTURES: Semaphore = Semaphore::const_new(2);

/// The image the caller wants back.
#[derive(Clone, Debug, Default)]
pub(super) struct Output {
    pub max_width: Option<u32>,
    /// `None` when the caller named none, which leaves the choice to the byte
    /// budget.
    pub format: Option<String>,
    pub quality: Option<u8>,
    pub max_bytes: Option<u64>,
}

#[derive(Clone)]
pub(super) struct Request {
    pub source: CaptureSource,
    pub target: Target,
    /// The refs to label, as `geometry.js` takes them.
    pub labels: Option<Value>,
    pub output: Output,
    /// The page the caller is bound to; an image of any other is of no use.
    pub context: Option<Value>,
    /// Size of the window's client area in device pixels, where known.
    pub window: Option<(u32, u32)>,
    /// How long to try for a frame. Making an image of it can take longer.
    pub deadline: Instant,
    /// How long to wait for a page that is loading or does not answer.
    pub page_deadline: Instant,
}

impl Request {
    /// The time for one question to the page. One that answered before gets a
    /// moment more even when waiting for it is over.
    fn page_limit(&self) -> Duration {
        let now = Instant::now();
        let until = self.page_deadline.max(now + Duration::from_secs(1));
        until.min(self.deadline).saturating_duration_since(now)
    }
}

struct Failed {
    source: CaptureSource,
    error: CaptureError,
    timing: Value,
}

/// What a capture has found out so far, also when it fails.
#[derive(Default)]
pub(super) struct Progress {
    attempts: u32,
    error: Option<CaptureError>,
    failed: Vec<Failed>,
    /// The last viewport the page reported.
    pub viewport: Option<Viewport>,
}

/// The same fields as those of an image the plugin encodes itself.
#[cfg(not(feature = "capture-codec"))]
pub(super) struct Image {
    pub bytes: Vec<u8>,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
    pub geometry: Geometry,
    pub downscale: Value,
    pub warnings: Vec<Value>,
    pub labels: Vec<Option<[u32; 2]>>,
    pub uniform: bool,
    pub timings: Value,
}

/// A label in the image: ref, element and place of its badge.
pub(super) struct Drawn {
    pub id: String,
    pub rect: RectCss,
    pub at: [u32; 2],
}

pub(super) struct Shot {
    pub source: CaptureSource,
    pub image: Image,
    pub context: Value,
    /// Where everything was when the frame was taken.
    pub look: Look,
    pub labels: Vec<Drawn>,
    pub not_drawn: NotDrawn,
    /// How the second look at a blank image went.
    pub fallback: Option<Value>,
    pub warnings: Vec<Value>,
    report: Value,
}

/// Captures what `request` asks for, again when the page changes meanwhile.
pub(super) async fn capture(
    host: &impl Host,
    request: &Request,
    progress: &mut Progress,
) -> Result<Shot, CaptureError> {
    let shot = in_time(host, request, progress).await?;
    let suspicious = shot.image.uniform
        && request.source == CaptureSource::Auto
        && shot.source == CaptureSource::WebviewNative
        && matches!(request.target, Target::Viewport);
    if !suspicious {
        return Ok(shot);
    }
    // A blank snapshot of a page that is not: the window may still show it.
    let window = Request {
        source: CaptureSource::WindowNative,
        ..request.clone()
    };
    let second = in_time(host, &window, &mut Progress::default()).await;
    let mut fallback = json!({
        "from": CaptureSource::WebviewNative, "to": CaptureSource::WindowNative,
        "reason": "uniform_image",
    });
    let mut best = match second {
        Ok(mut second) if !second.image.uniform => {
            fallback["outcome"] = json!("used");
            second.report["sourceSelection"] = shot.report["sourceSelection"].clone();
            second.report["sourceSelection"]["selected"] = json!(second.source);
            second.report["sourceSelection"]["reason"] =
                json!("the webview_native image was a single colour; see fallback");
            second
        }
        Ok(_) => {
            fallback["outcome"] = json!("also_uniform");
            shot
        }
        Err(error) => {
            fallback["outcome"] = json!("failed");
            fallback["error"] = json!(error.to_string());
            shot
        }
    };
    best.fallback = Some(fallback);
    Ok(best)
}

async fn in_time(
    host: &impl Host,
    request: &Request,
    progress: &mut Progress,
) -> Result<Shot, CaptureError> {
    let error = loop {
        let frame = timeout_at(request.deadline, repeat(host, request, progress)).await;
        let (taken, _turn) = match frame {
            Ok(Ok(taken)) => taken,
            Ok(Err(error)) => break error,
            Err(_) => {
                break progress.error.take().unwrap_or_else(|| {
                    let tried = reasons(&progress.failed);
                    CaptureError::new("capture_timeout", format!("no image in time{tried}"))
                });
            }
        };
        let (source, timing) = (taken.frame.source, taken.frame.timing.clone());
        match finish(request, taken, &progress.failed).await {
            Ok(shot) => return Ok(shot),
            // Not a frame of this page; another source may do better.
            Err(error) => progress.failed.push(Failed {
                source,
                error,
                timing,
            }),
        }
    };
    if error.retry == Retry::No {
        return Err(error);
    }
    let attempts = progress.attempts;
    Err(CaptureError {
        message: format!(
            "{} (the page kept changing or reloading across {attempts} capture attempts; a screenshot has no side effects, so retry once it settles)",
            error.message
        ),
        attempts: Some(attempts),
        ..error
    })
}

/// The turn lasts for as long as the frame takes up memory.
async fn repeat(
    host: &impl Host,
    request: &Request,
    progress: &mut Progress,
) -> Result<(Taken, SemaphorePermit<'static>), CaptureError> {
    let turn = CAPTURES
        .acquire()
        .await
        .map_err(|_| "capture_service_closed")?;
    let mut changes = 0;
    loop {
        progress.attempts += 1;
        let error = match attempt(host, request, progress, changes + 1 == ATTEMPTS).await {
            Ok(taken) => return Ok((taken, turn)),
            Err(error) => error,
        };
        match error.retry {
            Retry::No => return Err(error),
            Retry::Changed => changes += 1,
            Retry::Loading => {}
        }
        if changes == ATTEMPTS
            || (error.retry == Retry::Loading && Instant::now() >= request.page_deadline)
        {
            return Err(error);
        }
        progress.error = Some(error);
        // The new page may do better, but not where a source just hangs.
        (progress.failed).retain(|failed| failed.error.code == "capture_timeout");
        tokio::time::sleep(PAUSE).await;
    }
}

/// `last` accepts a frame of a page that does not hold still.
async fn attempt(
    host: &impl Host,
    request: &Request,
    progress: &mut Progress,
    last: bool,
) -> Result<Taken, CaptureError> {
    let started = Instant::now();
    let mut prepared = page::prepare(
        host,
        &request.target,
        request.labels.as_ref(),
        request.context.as_ref(),
        request.window,
        request.page_limit(),
        &mut progress.viewport,
    )
    .await
    .map_err(|error| match error.retry {
        // The page the caller is bound to does not come back.
        Retry::Changed if request.context.is_some() && error.code != "capture_not_ready" => {
            error.or_retry(Retry::No)
        }
        _ => error,
    })?;
    check(request, &prepared)?;

    let order = sources(request.source, &prepared);
    let frame = take(host, request, &prepared, &order, &mut progress.failed).await?;
    let (drawn_after, limit) = match &frame.pixels {
        Pixels::Drawn(drawing) => (Some(drawing.after.clone()), Duration::ZERO),
        Pixels::Native(_) => (None, request.page_limit()),
    };
    let native = drawn_after.is_none();
    let mut look = match drawn_after {
        Some(look) => look,
        None => page::verify(host, &prepared, limit).await?,
    };
    host.confirm().await?;
    if !native {
        let NotDrawn {
            outside_image,
            moved,
            ..
        } = std::mem::take(&mut prepared.alone);
        // A label that only one of the two looks has would count as moved.
        for look in [&mut prepared.look, &mut look] {
            (look.labels).retain(|(id, _)| !outside_image.contains(id) && !moved.contains(id));
        }
        prepared.not_drawn.outside_image.extend(outside_image);
        prepared.not_drawn.moved.extend(moved);
    }
    if request.target.is_element() && (look.target.is_none() || native && look.out_of_sight()) {
        return Err(changed(
            "the captured element is gone, or the window no longer shows it",
        ));
    }
    let difference = prepared.look.difference(&look);
    if let Some(what) = difference {
        let left = request.deadline.saturating_duration_since(Instant::now());
        if !last && left > started.elapsed() * 2 + PAUSE {
            return Err(changed(&format!("{what} changed during the capture")));
        }
        look.cover(&prepared.look);
    }
    Ok(Taken {
        frame,
        order,
        prepared,
        look,
        difference,
        attempts: progress.attempts,
    })
}

fn changed(what: &str) -> CaptureError {
    CaptureError::new("capture_context_changed", what)
}

fn check(request: &Request, prepared: &Prepared) -> Result<(), CaptureError> {
    if let Some(reason) = prepared.look.uncovered_reasons.first() {
        return Err(CaptureError::new(
            "redaction_unavailable",
            format!(
                "{reason}: window.__CONNECTOR_SENSITIVE_REGIONS__ has to be an array of at most 256 {{x, y, width, height}} in CSS pixels"
            ),
        ));
    }
    // The picker takes its picture only after it has put its own marks away.
    if prepared.look.picker_visible && matches!(request.target, Target::Region(_)) {
        return Err(
            CaptureError::new("redaction_unavailable", "picker_decoration_visible")
                .or_retry(Retry::Changed),
        );
    }
    let draws_page = match request.source {
        CaptureSource::Auto => prepared.renderer,
        source => source == CaptureSource::DomRendering,
    };
    if prepared.look.out_of_sight() && !draws_page {
        let mut error = CaptureError::new(
            "not_actionable",
            "the window shows nothing of the element: it is outside the viewport, or scrolled out of its container; scroll it into view first, or have the page draw it with --source dom_rendering (needs window.snapdom)",
        );
        error.reason = Some("outside_viewport".into());
        return Err(error);
    }
    Ok(())
}

/// The sources to try, best first.
fn sources(requested: CaptureSource, prepared: &Prepared) -> Vec<CaptureSource> {
    use CaptureSource::{Auto, DomRendering, WebviewNative, WindowNative};
    match requested {
        // What a window does not show, only the page can draw.
        Auto if prepared.look.out_of_sight() => vec![DomRendering],
        Auto if prepared.look.cut_off().is_some() && prepared.renderer => {
            vec![DomRendering, WebviewNative, WindowNative]
        }
        Auto => vec![WebviewNative, WindowNative, DomRendering],
        source => vec![source],
    }
}

enum Pixels {
    Native(RawFrame),
    Drawn(Box<Drawing>),
}

struct Frame {
    source: CaptureSource,
    pixels: Pixels,
    /// How a native frame was cut out of its window.
    crop: Value,
    timing: Value,
}

/// The first frame any source delivers. Each gets a fair share of the time
/// that is left, so that one that hangs leaves the others a chance.
async fn take(
    host: &impl Host,
    request: &Request,
    prepared: &Prepared,
    order: &[CaptureSource],
    failed: &mut Vec<Failed>,
) -> Result<Frame, CaptureError> {
    let works = |source: CaptureSource| match source {
        CaptureSource::DomRendering => prepared.renderer,
        native => host.supports(native),
    };
    for (index, source) in order.iter().copied().enumerate() {
        if failed.iter().any(|failed| failed.source == source) {
            continue;
        }
        let others = order[index + 1..].iter().filter(|other| {
            works(**other) && !failed.iter().any(|failed| failed.source == **other)
        });
        let left = request.deadline.saturating_duration_since(Instant::now());
        // A fifth remains for the second look.
        let limit = left * 4 / 5 / (1 + others.count() as u32);
        let started = std::time::Instant::now();
        let taken = if source == CaptureSource::DomRendering {
            page::draw(host, prepared, drawing_options(&request.output), limit)
                .await
                .map(|drawing| (Pixels::Drawn(Box::new(drawing)), Value::Null))
        } else {
            host.frame(source, &prepared.look.viewport, limit)
                .await
                .map(|(frame, crop)| (Pixels::Native(frame), crop))
        };
        let timing = elapsed_stage(started);
        match taken {
            Ok((pixels, crop)) => {
                return Ok(Frame {
                    source,
                    pixels,
                    crop,
                    timing,
                });
            }
            // The page changed under the renderer, not the renderer failed.
            Err(error)
                if source == CaptureSource::DomRendering && error.retry == Retry::Changed =>
            {
                return Err(error);
            }
            Err(error) => failed.push(Failed {
                source,
                error,
                timing,
            }),
        }
    }
    Err(exhausted(order, failed))
}

/// Every source of `order` has failed.
fn exhausted(order: &[CaptureSource], failed: &[Failed]) -> CaptureError {
    // Loading ends, and then all of them get another chance.
    if let Some(loading) = failed.iter().find(|failed| failed.error.retry != Retry::No) {
        return loading.error.clone();
    }
    if let ([_], [only]) = (order, failed) {
        return only.error.clone();
    }
    let message = format!("no source delivered an image{}", reasons(failed));
    let mut codes = failed.iter().map(|failed| failed.error.code.as_str());
    let over_budget = codes.find(|code| *code == "capture_budget_exceeded");
    CaptureError::new(over_budget.unwrap_or("capture_failed"), message)
}

fn reasons(failed: &[Failed]) -> String {
    failed
        .iter()
        .map(|failed| format!("; {}: {}", failed.source.name(), failed.error))
        .collect()
}

/// A frame, and what is known about the page it shows.
struct Taken {
    frame: Frame,
    /// The sources that were to be tried for it.
    order: Vec<CaptureSource>,
    prepared: Prepared,
    look: Look,
    /// What moved in the meantime.
    difference: Option<&'static str>,
    attempts: u32,
}

/// Makes the image of a frame.
async fn finish(request: &Request, taken: Taken, failed: &[Failed]) -> Result<Shot, CaptureError> {
    let Taken {
        frame,
        order,
        prepared,
        mut look,
        difference,
        attempts,
    } = taken;
    let mut not_drawn = prepared.not_drawn;
    let moved = look.unsteady(&prepared.look.labels);
    look.labels.retain(|(id, _)| !moved.contains(id));
    not_drawn.moved.extend(moved);

    let badges: Vec<_> = (look.labels.iter())
        .map(|(id, rect)| (id.clone(), *prepared.badges.get(id).unwrap_or(rect)))
        .collect();

    // Where the window hides part of the element, its box shows something else.
    let native = frame.source != CaptureSource::DomRendering;
    let part = look.cut_off().filter(|_| native);
    let crop = match &request.target {
        Target::Viewport => None,
        Target::Region(rect) => Some(*rect),
        _ => part.or(look.target),
    };
    let mut warnings = Vec::new();
    let (mut image, crop_report) = match frame.pixels {
        Pixels::Native(pixels) => {
            let image = from_window(pixels, &look, crop, &badges, &request.output).await?;
            (image, frame.crop)
        }
        Pixels::Drawn(drawing) => {
            if drawing.whole_document {
                warnings.push(json!({
                    "code": "renderer_outdated",
                    "message": "this app's @zumer/snapdom draws the whole page to show a part of it: slow on long pages, and what is positioned against the page itself can be misplaced while it is scrolled. Version 2.24.18 or newer draws only the visible part",
                }));
            }
            warnings.extend(left_out(&drawing.left_out));
            let image = from_page(*drawing, &look, &badges, &request.output).await?;
            let (width, height) = (image.width, image.height);
            (
                image,
                ViewportCrop::whole(width, height).report((width, height)),
            )
        }
    };
    if let Some(what) = difference {
        let mut message = format!(
            "{what} kept changing across {attempts} capture attempts; the image shows the page in between, and coordinates may be slightly off"
        );
        if prepared.look.regions != look.regions {
            message += ". What has to be black moved as well, so a part of it can be visible next to its black box";
        }
        warnings.push(json!({"code": "page_changed_during_capture", "message": message}));
    }
    let viewport = RectCss {
        x: 0.0,
        y: 0.0,
        width: look.viewport.width_css,
        height: look.viewport.height_css,
    };
    // Only the page can draw what is outside its window.
    let shown = [Some(crop.unwrap_or(viewport)), native.then_some(viewport)];
    warnings.extend(blacked_out(&look.regions, &shown));
    let matches = prepared.match_count.filter(|count| *count > 1);
    if let Some(count) = matches {
        warnings.push(json!({
            "code": "multiple_matches",
            "message": format!("{count} elements match; used the first visible one"),
            "matchCount": count,
        }));
    }
    if part.is_some() {
        image.geometry.clipped = true;
        warnings.push(json!({
            "code": "target_clipped",
            "message": "the image shows only the part of the element that the window shows; the rest is outside the viewport or scrolled out of its container. Scroll it into view, or have the page draw all of it with --source dom_rendering (needs window.snapdom)",
        }));
    }
    if look.picker_visible {
        warnings.push(json!({
            "code": "picker_visible",
            "message": "an element picker is open, and its marks are in the image",
        }));
    }
    if image.uniform && matches!(request.target, Target::Viewport) {
        warnings.extend(page::hidden_warning(Some(&prepared.visibility), true));
    }
    warnings.append(&mut image.warnings);

    let mut labels = Vec::new();
    for ((id, rect), at) in look.labels.iter().zip(&image.labels) {
        match at {
            Some(at) => labels.push(Drawn {
                id: id.clone(),
                rect: *rect,
                at: *at,
            }),
            None => not_drawn.outside_image.push(id.clone()),
        }
    }
    let captured_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "capture_clock_unavailable")?;
    let mut timings = image.timings.clone();
    timings["capture"] = frame.timing;
    let rects: Vec<RectCss> = look.regions.iter().map(|region| region.rect).collect();
    let fingerprint = serde_json::to_string(&rects).map_err(|_| "mask_serialization_failed")?;
    let mut report = json!({
        "captureSource": frame.source, "capturedAt": captured_at.as_millis() as u64,
        "context": prepared.context,
        "image": {"widthPx": image.width, "heightPx": image.height, "mimeType": image.mime_type},
        "viewport": look.viewport, "geometry": image.geometry, "viewportCrop": crop_report,
        "redaction": {
            "status": "applied", "policyVersion": "2", "policy": "required",
            "maskedRegions": rects.len(), "coverage": "declared_regions_and_field_heuristics",
            "maskFingerprint": crate::runtime::manifest::content_hash(fingerprint.as_bytes()),
            "uncoveredReasons": [],
        },
        "consistency": {
            "status": if difference.is_some() { "page_changed" } else { "stable_context" },
            "atomic": false, "viewportSettled": prepared.settled, "attempts": attempts,
        },
        "downscale": image.downscale, "sideEffects": [],
        "fallbacks": failed.iter().map(|failed| json!({
            "source": failed.source, "reason": failed.error.to_string(),
            "captureTiming": failed.timing,
        })).collect::<Vec<_>>(),
        "timings": timings,
        "sourceSelection": source_selection(request.source, &order, frame.source),
    });
    if let Some(count) = matches {
        report["matchCount"] = json!(count);
    }
    Ok(Shot {
        source: frame.source,
        image,
        context: report["context"].clone(),
        look,
        labels,
        not_drawn,
        fallback: None,
        warnings,
        report,
    })
}

impl Shot {
    /// Everything about the image but its bytes and labels.
    pub(super) fn report(&self) -> Value {
        let mut report = self.report.clone();
        report["warnings"] = json!(self.warnings);
        if let Some(fallback) = &self.fallback {
            report["fallback"] = fallback.clone();
        }
        report
    }
}

/// Says which parts of the image are black because nobody may read them, or
/// because they cannot be checked. The image shows what is in all of `shown`.
fn blacked_out(regions: &[Region], shown: &[Option<RectCss>]) -> Option<Value> {
    let inside = |rect: &RectCss| {
        shown.iter().flatten().all(|shown| {
            rect.x < shown.x + shown.width
                && shown.x < rect.x + rect.width
                && rect.y < shown.y + shown.height
                && shown.y < rect.y + rect.height
        })
    };
    let regions: Vec<_> = regions
        .iter()
        .filter(|region| inside(&region.rect))
        .collect();
    listing("regions_blacked_out", &regions, |kinds| {
        format!(
            "black in the image: {kinds}. Password and secret fields and elements marked data-connector-sensitive always are; frames of other origins, plugins and closed shadow roots cannot be checked"
        )
    })
}

/// Says which parts of the page are not in the image that it drew.
fn left_out(parts: &[Region]) -> Option<Value> {
    let parts: Vec<_> = parts.iter().collect();
    listing("parts_left_out", &parts, |kinds| {
        format!(
            "not in the image: {kinds}. A picture that the page draws can have parts in another place than the window, so it is without what a declared region covers, and without each text or image that it touches. If such a part, or a marked one, is a table cell that spans several, or a row that such a cell reaches into, all rows that belong together are missing. The rest can be a few pixels off. To see more, take it with a native source, or mark what is secret data-connector-sensitive instead of declaring its place"
        )
    })
}

/// A warning that counts these regions by their kind, and names the first ones.
fn listing(
    code: &str,
    regions: &[&Region],
    message: impl FnOnce(String) -> String,
) -> Option<Value> {
    if regions.is_empty() {
        return None;
    }
    let mut kinds: Vec<(String, usize)> = Vec::new();
    for region in regions {
        let kind = format!("{} <{}>", region.reason, region.tag);
        match kinds.iter_mut().find(|(known, _)| *known == kind) {
            Some((_, count)) => *count += 1,
            None => kinds.push((kind, 1)),
        }
    }
    let kinds: Vec<_> = kinds
        .iter()
        .take(LISTED_REGIONS)
        .map(|(kind, count)| format!("{count} x {kind}"))
        .collect();
    Some(json!({
        "code": code,
        "message": message(kinds.join(", ")),
        "count": regions.len(),
        "regions": regions.iter().take(LISTED_REGIONS).map(|region| json!({
            "tag": region.tag, "reason": region.reason, "rectCssPx": region.rect,
        })).collect::<Vec<_>>(),
    }))
}

/// Turns a frame of the whole viewport into the image.
async fn from_window(
    frame: RawFrame,
    look: &Look,
    crop: Option<RectCss>,
    labels: &[(String, RectCss)],
    output: &Output,
) -> Result<Image, CaptureError> {
    let masks = look.regions.iter().map(|region| region.rect).collect();
    let probe = Probe::new(look.viewport.clone(), masks);
    render(frame, probe, crop, labels, output).await
}

#[cfg(not(feature = "capture-codec"))]
pub(super) async fn render(
    _frame: RawFrame,
    _probe: Probe,
    _crop: Option<RectCss>,
    _labels: &[(String, RectCss)],
    _output: &Output,
) -> Result<Image, CaptureError> {
    Err("capture_backend_unavailable: native frames need the plugin's xcap or native-screenshot feature".into())
}

#[cfg(feature = "capture-codec")]
pub(super) async fn render(
    frame: RawFrame,
    probe: Probe,
    crop: Option<RectCss>,
    labels: &[(String, RectCss)],
    output: &Output,
) -> Result<Image, CaptureError> {
    static CODECS: Semaphore = Semaphore::const_new(2);
    let spec = pixels::OutputSpec {
        crop,
        max_width: output.max_width,
        format: output.format.as_deref().and_then(pixels::Format::parse),
        quality: output.quality,
        max_bytes: output.max_bytes.map(|bytes| bytes as usize),
        labels: labels
            .iter()
            .map(|(id, rect)| pixels::Label {
                text: id.trim_start_matches('e').into(),
                rect: *rect,
            })
            .collect(),
    };
    let turn = CODECS
        .acquire()
        .await
        .map_err(|_| "capture_service_closed")?;
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        pixels::render(frame, &probe, &spec)
    })
    .await
    .map_err(|_| "capture_worker_failed")?
    .map_err(CaptureError::from)
}

/// The plugin encodes the image itself where it can, so the page sends as much
/// as fits through the bridge. Without the codec it has to send the result.
fn drawing_options(output: &Output) -> Value {
    let mut options = json!({});
    if let Some(width) = output.max_width {
        options["maxWidth"] = json!(width);
    }
    if cfg!(feature = "capture-codec") {
        options["maxBytes"] = json!(40 * 1024 * 1024);
        options["quality"] = json!(95);
        return options;
    }
    options["maxBytes"] = json!(byte_limit(output));
    if let Some(format) = &output.format {
        options["format"] = json!(format);
    }
    if let Some(quality) = output.quality {
        options["quality"] = json!(quality);
    }
    options
}

fn byte_limit(output: &Output) -> u64 {
    let most = MAX_ENCODED_BYTES as u64;
    output.max_bytes.map_or(most, |bytes| bytes.min(most))
}

fn drawing_original(area: RectCss, ratio: f64) -> (u32, u32) {
    let pixels = |css: f64| (css * ratio).round().max(1.0) as u32;
    (pixels(area.width), pixels(area.height))
}

/// Turns a drawing of one area of the page into the image. The page has already
/// blacked out what must not be readable.
async fn from_page(
    drawing: Drawing,
    look: &Look,
    labels: &[(String, RectCss)],
    output: &Output,
) -> Result<Image, CaptureError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&drawing.base64)
        .map_err(|_| "capture_failed: malformed DOM data")?;
    let (area, ratio) = (drawing.area, look.viewport.device_pixel_ratio);
    let wanted = output
        .max_width
        .map_or(ratio, |width| ratio.min(f64::from(width) / area.width));
    let mut image = drawn_image(bytes, &drawing, look, labels, output).await?;
    // Canvas limits made the page draw below the resolution it was asked for.
    if f64::from(drawing.width) < (area.width * wanted).round() && image.width == drawing.width {
        image.downscale["applied"] = json!(true);
        image.downscale["reason"] = json!("capture_budget");
        image.warnings.extend(downscale_warning(&image.downscale));
    }
    // Coordinates count from the viewport's corner, not from the area's.
    let [sx, _, _, sy, dx, dy] = &mut image.geometry.css_to_image;
    *dx -= area.x * *sx;
    *dy -= area.y * *sy;
    Ok(image)
}

#[cfg(feature = "capture-codec")]
async fn drawn_image(
    bytes: Vec<u8>,
    drawing: &Drawing,
    look: &Look,
    labels: &[(String, RectCss)],
    output: &Output,
) -> Result<Image, CaptureError> {
    let area = drawing.area;
    let within = |rect: RectCss| RectCss {
        x: rect.x - area.x,
        y: rect.y - area.y,
        ..rect
    };
    let viewport = Viewport {
        width_css: area.width,
        height_css: area.height,
        visual_scale: 1.0,
        offset_left: 0.0,
        offset_top: 0.0,
        ..look.viewport.clone()
    };
    let masks = look.regions.iter().map(|region| within(region.rect));
    let labels: Vec<_> = (labels.iter())
        .map(|(id, rect)| (id.clone(), within(*rect)))
        .collect();
    let mut probe = Probe::new(viewport, masks.collect());
    probe.drawing_original = Some(drawing_original(area, look.viewport.device_pixel_ratio));
    render(RawFrame::Encoded(bytes), probe, None, &labels, output).await
}

#[cfg(not(feature = "capture-codec"))]
async fn drawn_image(
    bytes: Vec<u8>,
    drawing: &Drawing,
    look: &Look,
    labels: &[(String, RectCss)],
    output: &Output,
) -> Result<Image, CaptureError> {
    let (width, height) = (drawing.width, drawing.height);
    let geometry = Geometry {
        status: "known",
        css_to_image: [
            f64::from(width) / drawing.area.width,
            0.0,
            0.0,
            f64::from(height) / drawing.area.height,
            0.0,
            0.0,
        ],
        coordinate_space: "layout_viewport_css",
        clipped: false,
        crop_px: [0, 0, width, height],
    };
    let ratio = look.viewport.device_pixel_ratio;
    let mut downscale = downscale_report(
        drawing_original(drawing.area, ratio),
        (width, height),
        false,
    );
    downscale["maxBytes"] = json!(byte_limit(output));
    downscale["convertedFrom"] = if drawing.converted {
        json!("png")
    } else {
        Value::Null
    };
    Ok(Image {
        bytes,
        mime_type: match drawing.mime_type.as_str() {
            "image/jpeg" => "image/jpeg",
            "image/webp" => "image/webp",
            _ => "image/png",
        },
        width,
        height,
        geometry,
        downscale,
        warnings: Vec::new(),
        labels: vec![None; labels.len()],
        uniform: false,
        timings: json!({"clock": "monotonic"}),
    })
}

#[cfg(all(test, feature = "capture-codec"))]
mod tests {
    use super::super::fake::{Fake, Taken, WHITE, answer, drawing, region};
    use super::CaptureSource::{DomRendering, WebviewNative, WindowNative};
    use super::*;

    const BLACK: [u8; 4] = [0, 0, 0, 255];

    fn request(target: Target) -> Request {
        let until = Instant::now() + Duration::from_secs(20);
        Request {
            source: CaptureSource::Auto,
            target,
            labels: None,
            output: Output::default(),
            context: None,
            window: None,
            deadline: until,
            page_deadline: until,
        }
    }

    fn element() -> Target {
        Target::Selector("#t".into())
    }

    async fn shoot(host: &Fake, request: &Request) -> Result<Shot, CaptureError> {
        capture(host, request, &mut Progress::default()).await
    }

    async fn refusal(host: &Fake, request: &Request) -> CaptureError {
        shoot(host, request).await.err().expect("no image")
    }

    fn codes(shot: &Shot) -> Vec<&str> {
        let codes = shot.warnings.iter().map(|warning| &warning["code"]);
        codes.map(|code| code.as_str().unwrap()).collect()
    }

    fn pixel(shot: &Shot, x: u32, y: u32) -> [u8; 4] {
        let image = image::load_from_memory(&shot.image.bytes).unwrap();
        image.to_rgba8().get_pixel(x, y).0
    }

    #[tokio::test]
    async fn a_still_page_is_asked_once_before_and_once_after_the_frame() {
        let host = Fake::default();
        let shot = shoot(&host, &request(Target::Viewport)).await.unwrap();
        assert_eq!(host.asked(), ["prepare", "webview_native", "verify"]);
        assert_eq!((shot.image.width, shot.image.height), (80, 60));
        let report = shot.report();
        assert_eq!(report["consistency"]["status"], "stable_context");
        assert_eq!(report["consistency"]["attempts"], 1);
        assert_eq!(report["redaction"]["status"], "applied");
        assert_eq!(report["fallbacks"], json!([]));
        assert_eq!(report["warnings"], json!([]));
        assert!(report["timings"]["compose"]["elapsedNs"].as_u64() > Some(0));
    }

    #[tokio::test]
    async fn a_page_that_changes_once_is_captured_again() {
        let host = Fake::page(|command, nth| match (command, nth) {
            ("verify", 1) => json!({"regions": [region("input", [1, 1, 4, 4])]}),
            _ => json!({}),
        });
        let shot = shoot(&host, &request(Target::Viewport)).await.unwrap();
        assert_eq!(host.asked().len(), 6);
        assert!(codes(&shot).is_empty());
        let consistency = &shot.report()["consistency"];
        assert_eq!(consistency["status"], "stable_context");
        assert_eq!(consistency["attempts"], 2);
    }

    #[tokio::test]
    async fn a_page_that_never_holds_still_is_shown_with_a_warning_and_covered_everywhere() {
        // A password field travels down the page.
        let field = |y: usize| json!({"regions": [region("input", [10, y as i32, 4, 2])]});
        let host = Fake::page(move |command, nth| match command {
            "prepare" => field(4 * nth),
            _ => field(4 * nth + 2),
        });
        let shot = shoot(&host, &request(Target::Viewport)).await.unwrap();
        assert_eq!(host.asked().len(), 9, "three attempts");
        assert_eq!(
            codes(&shot),
            ["page_changed_during_capture", "regions_blacked_out"]
        );
        let consistency = &shot.report()["consistency"];
        assert_eq!(consistency["status"], "page_changed");
        assert_eq!(consistency["attempts"], 3);
        // Nobody knows where it was when the frame was taken.
        assert_eq!(pixel(&shot, 22, 25), BLACK);
        assert_eq!(pixel(&shot, 22, 31), BLACK);
        assert_ne!(pixel(&shot, 22, 36), BLACK);
        let message = shot.warnings[0]["message"].as_str().unwrap();
        assert!(message.contains("can be visible next to"), "{message}");
    }

    #[tokio::test]
    async fn a_loading_page_is_waited_for_and_an_endless_one_reports_the_attempts() {
        let loading = "page_navigating: the document is navigating";
        let host = Fake::answering(move |question, nth| match question["cmd"].as_str() {
            Some("prepare") if nth < 3 => Err(loading.into()),
            command => Ok(answer(command.unwrap())),
        });
        let shot = shoot(&host, &request(Target::Viewport)).await.unwrap();
        assert_eq!(shot.report()["consistency"]["attempts"], 3);

        let host = Fake::answering(move |_, _| Err(loading.into()));
        let mut impatient = request(Target::Viewport);
        impatient.page_deadline = Instant::now() + Duration::from_millis(400);
        let error = refusal(&host, &impatient).await;
        assert_eq!(error.code, "page_navigating");
        assert_eq!(error.attempts, Some(host.asked().len() as u32));
        assert!(error.message.contains("no side effects"), "{error}");
    }

    #[tokio::test]
    async fn only_what_another_attempt_can_cure_is_repeated() {
        let replaced = || Fake::answering(|_, _| Err("capture_context_changed: gone".into()));
        let error = refusal(&replaced(), &request(Target::Viewport)).await;
        assert_eq!(error.attempts, Some(3));

        // The page the caller is bound to does not come back.
        let host = replaced();
        let mut bound = request(Target::Viewport);
        bound.context = Some(json!({"pageEpoch": "page-0"}));
        assert_eq!(refusal(&host, &bound).await.attempts, None);
        assert_eq!(host.asked().len(), 1);

        // A hidden page draws nothing, however often it is asked.
        let host = Fake::page(|_, _| json!({"frame": false, "visibility": "hidden"}));
        let mut progress = Progress::default();
        let error = capture(&host, &request(Target::Viewport), &mut progress).await;
        assert_eq!(error.err().unwrap().code, "window_not_visible");
        assert_eq!(host.asked().len(), 1);
        assert_eq!(progress.viewport.unwrap().height_css, 30.0);
    }

    #[tokio::test]
    async fn a_source_that_hangs_leaves_time_for_the_next_one() {
        let host = Fake::default().frames(|source| match source {
            WebviewNative => Taken::Fails("capture_timeout: it hangs"),
            _ => Taken::Page,
        });
        let shot = shoot(&host, &request(Target::Viewport)).await.unwrap();
        assert_eq!(shot.source, WindowNative);
        // Out of 20 seconds, with some of them kept for the encoding.
        let limits = host.limits.lock().unwrap().clone();
        let [first, second] = limits[..] else {
            panic!("{limits:?}")
        };
        assert!(first <= Duration::from_secs(8), "{first:?}");
        assert!(first > Duration::from_secs(4), "{first:?}");
        assert!(second > first && second <= Duration::from_secs(16));
        let report = shot.report();
        assert_eq!(report["fallbacks"][0]["source"], "webview_native");
        assert_eq!(
            report["fallbacks"][0]["reason"],
            "capture_timeout: it hangs"
        );
        assert_eq!(report["sourceSelection"]["selected"], "window_native");
    }

    #[tokio::test]
    async fn a_failed_source_is_named_and_the_only_one_keeps_its_own_code() {
        let host = Fake::default().frames(|source| match source {
            // Not a picture of this page: a title bar is in it.
            WebviewNative => Taken::Sized(80, 90),
            _ => Taken::Fails("window_not_visible: elsewhere"),
        });
        let error = refusal(&host, &request(Target::Viewport)).await;
        assert_eq!(error.code, "capture_failed");
        for reason in [
            "webview_native: geometry_unknown",
            "window_native: window_not_visible",
        ] {
            assert!(error.message.contains(reason), "{error}");
        }
        let mut explicit = request(Target::Viewport);
        explicit.source = WindowNative;
        assert_eq!(refusal(&host, &explicit).await.code, "window_not_visible");

        // Nothing is wrong with the sources: no image is that small.
        let mut tiny = request(Target::Viewport);
        tiny.output.max_bytes = Some(10);
        let error = refusal(&Fake::default(), &tiny).await;
        assert_eq!(error.code, "capture_budget_exceeded");
        assert!(error.message.contains("; dom_rendering: "), "{error}");
    }

    #[tokio::test]
    async fn a_blank_snapshot_is_compared_with_the_window() {
        type Window = fn() -> Taken;
        let cases: [(Window, CaptureSource, &str); 3] = [
            (|| Taken::Page, WindowNative, "used"),
            (|| Taken::Flat(WHITE), WebviewNative, "also_uniform"),
            (
                || Taken::Fails("window_not_visible: x"),
                WebviewNative,
                "failed",
            ),
        ];
        for (window, source, outcome) in cases {
            let host = Fake::default().frames(move |source| match source {
                WebviewNative => Taken::Flat(WHITE),
                _ => window(),
            });
            let shot = shoot(&host, &request(Target::Viewport)).await.unwrap();
            assert_eq!(shot.source, source, "{outcome}");
            let report = shot.report();
            assert_eq!(report["fallback"]["reason"], "uniform_image");
            assert_eq!(report["fallback"]["outcome"], outcome);
            let warned = codes(&shot).contains(&"page_hidden");
            assert_eq!(warned, outcome != "used", "{outcome}");
        }
    }

    /// A page with one element at that place.
    fn with_element(rect: [i32; 4], renderer: bool) -> Fake {
        let [x, y, width, height] = rect;
        let target = json!({"x": x, "y": y, "width": width, "height": height});
        Fake::page(move |command, _| match command {
            "prepare" => json!({"target": target, "renderer": renderer, "matchCount": 1}),
            "dom_capture" => {
                let mut after = answer("verify");
                after["target"] = target.clone();
                let (width, height) = (width as u32 * 2, height as u32 * 2);
                json!({
                    "area": target, "after": after, "base64": drawing(width, height),
                    "width": width, "height": height,
                })
            }
            _ => json!({"target": target}),
        })
    }

    #[tokio::test]
    async fn an_element_comes_from_the_window_only_where_that_shows_it() {
        let inside = with_element([10, 5, 20, 10], true);
        let shot = shoot(&inside, &request(element())).await.unwrap();
        assert_eq!(shot.source, WebviewNative);
        assert_eq!((shot.image.width, shot.image.height), (40, 20));
        assert_eq!(
            shot.image.geometry.css_to_image,
            [2.0, 0.0, 0.0, 2.0, -20.0, -10.0]
        );

        let cut_off = with_element([30, 5, 20, 10], true);
        let shot = shoot(&cut_off, &request(element())).await.unwrap();
        assert_eq!(shot.source, DomRendering);
        assert_eq!((shot.image.width, shot.image.height), (40, 20));
        assert!(codes(&shot).is_empty());

        // Without snapdom a part of it is better than nothing.
        let cut_off = with_element([30, 5, 20, 10], false);
        let shot = shoot(&cut_off, &request(element())).await.unwrap();
        assert_eq!((shot.source, shot.image.width), (WebviewNative, 20));
        assert!(shot.image.geometry.clipped);
        assert_eq!(codes(&shot), ["target_clipped"]);

        let below = with_element([10, 40, 20, 10], false);
        let error = refusal(&below, &request(element())).await;
        assert_eq!(error.code, "not_actionable");
        assert_eq!(error.reason.as_deref(), Some("outside_viewport"));
        assert_eq!(below.asked(), ["prepare"], "no frame can show it");
    }

    #[tokio::test]
    async fn an_image_from_the_window_ends_where_the_list_around_its_element_does() {
        let row = json!({
            "target": {"x": 10, "y": 5, "width": 20, "height": 10},
            "shown": {"x": 10, "y": 5, "width": 20, "height": 4},
        });
        let host = Fake::page(move |_, _| row.clone());
        let shot = shoot(&host, &request(element())).await.unwrap();
        assert_eq!((shot.image.width, shot.image.height), (40, 8));
        assert!(shot.image.geometry.clipped);
        assert_eq!(codes(&shot), ["target_clipped"]);
    }

    #[tokio::test]
    async fn an_element_out_of_sight_never_yields_an_image_of_something_else() {
        let scrolled_away = |when: fn(&str, usize) -> bool| {
            Fake::page(move |command, nth| {
                let mut row = json!({"target": {"x": 10, "y": 5, "width": 20, "height": 10}});
                if when(command, nth) {
                    row["shown"] = Value::Null;
                }
                row
            })
        };
        let host = scrolled_away(|_, _| true);
        let error = refusal(&host, &request(element())).await;
        assert_eq!(error.code, "not_actionable");
        assert_eq!(error.reason.as_deref(), Some("outside_viewport"));
        assert_eq!(host.asked(), ["prepare"]);

        // It can also disappear while the frame is taken, and come back or not.
        let host = scrolled_away(|command, nth| (command, nth) == ("verify", 1));
        let shot = shoot(&host, &request(element())).await.unwrap();
        assert_eq!(shot.report()["consistency"]["attempts"], 2);
        assert!(codes(&shot).is_empty());
        let host = scrolled_away(|command, _| command == "verify");
        let error = refusal(&host, &request(element())).await;
        assert_eq!(error.code, "capture_context_changed");
        assert_eq!(error.attempts, Some(3));
    }

    #[tokio::test]
    async fn the_window_steps_in_where_snapdom_fails() {
        let host = Fake::answering(|question, _| match question["cmd"].as_str() {
            Some("dom_capture") => Err("capture_failed: it drew an empty picture".into()),
            command => {
                let mut answer = answer(command.unwrap());
                answer["renderer"] = json!(true);
                answer["target"] = json!({"x": 30, "y": 5, "width": 20, "height": 10});
                Ok(answer)
            }
        });
        let shot = shoot(&host, &request(element())).await.unwrap();
        assert_eq!(
            host.asked(),
            ["prepare", "dom_capture", "webview_native", "verify"]
        );
        assert_eq!(codes(&shot), ["target_clipped"]);
        assert_eq!(shot.report()["fallbacks"][0]["source"], "dom_rendering");
    }

    #[tokio::test]
    async fn an_image_of_a_frame_is_finished_although_the_time_is_over() {
        let host = Fake::default();
        let mut late = request(Target::Viewport);
        late.deadline = Instant::now();
        loop {
            let mut progress = Progress::default();
            let shot = capture(&host, &late, &mut progress).await;
            // Other tests can hold every turn, and it does not wait for one.
            if progress.attempts > 0 {
                assert_eq!(shot.unwrap().image.width, 80);
                break;
            }
            tokio::time::sleep(PAUSE).await;
        }
    }

    #[tokio::test]
    async fn a_drawing_maps_page_coordinates_onto_its_own_corner() {
        let below = with_element([10, 40, 20, 10], true);
        let shot = shoot(&below, &request(element())).await.unwrap();
        assert_eq!(below.asked(), ["prepare", "dom_capture"]);
        assert_eq!(
            shot.image.geometry.css_to_image,
            [2.0, 0.0, 0.0, 2.0, -20.0, -80.0]
        );
        assert_eq!(shot.image.downscale["applied"], false);

        // Canvas limits left the page only half the resolution.
        let host = Fake::page(|command, _| match command {
            "prepare" => json!({"renderer": true}),
            "dom_capture" => {
                json!({"base64": drawing(40, 30), "width": 40, "height": 30, "wholeDocument": true})
            }
            _ => json!({}),
        });
        let mut drawn = request(Target::Viewport);
        drawn.source = DomRendering;
        let shot = shoot(&host, &drawn).await.unwrap();
        assert_eq!(shot.image.downscale["applied"], true);
        assert_eq!(shot.image.downscale["reason"], "capture_budget");
        assert_eq!(shot.image.downscale["originalPx"]["width"], 80.0);
        assert_eq!(codes(&shot), ["renderer_outdated", "capture_downscaled"]);

        drawn.output.max_width = Some(40);
        let shot = shoot(&host, &drawn).await.unwrap();
        assert_eq!(shot.image.downscale["applied"], true);
        assert_eq!(shot.image.downscale["reason"], "max_width");
        assert_eq!(shot.image.downscale["originalPx"]["height"], 60.0);
        assert_eq!(codes(&shot), ["renderer_outdated"]);
    }

    #[tokio::test]
    async fn every_black_part_of_the_image_is_named() {
        let fields = |count: i32| (0..count).map(|n| region("input", [n, 0, 1, 1]));
        let mut regions: Vec<Value> = fields(25).collect();
        let mut frame = region("iframe", [0, 20, 10, 5]);
        frame["reason"] = json!("cross_origin_frame");
        regions.push(frame);
        let target = json!({"x": 0, "y": 0, "width": 40, "height": 10});
        let host = Fake::page(move |_, _| json!({"regions": regions, "target": target}));

        let shot = shoot(&host, &request(Target::Viewport)).await.unwrap();
        assert_eq!(codes(&shot), ["regions_blacked_out"]);
        let warning = &shot.warnings[0];
        assert_eq!(warning["count"], 26);
        assert_eq!(warning["regions"].as_array().unwrap().len(), LISTED_REGIONS);
        assert_eq!(warning["regions"][3]["rectCssPx"]["x"], 3.0);
        let message = warning["message"].as_str().unwrap();
        assert!(
            message.contains("25 x marked_sensitive <input>, 1 x cross_origin_frame <iframe>"),
            "{message}"
        );
        assert_eq!(shot.report()["redaction"]["maskedRegions"], 26);
        assert_eq!(pixel(&shot, 5, 45), BLACK);

        // The frame is not in a picture of the element.
        let shot = shoot(&host, &request(element())).await.unwrap();
        assert_eq!(shot.warnings[0]["count"], 25);
    }

    #[tokio::test]
    async fn a_drawn_picture_says_what_a_declared_region_kept_out_of_it() {
        let declared = |tag: &str, rect| {
            let mut region = region(tag, rect);
            region["reason"] = json!("declared_region");
            region
        };
        let regions = json!([declared("*", [0, 0, 20, 10])]);
        let mut after = answer("verify");
        after["regions"] = regions.clone();
        let page = json!({
            "regions": regions, "renderer": true, "after": after,
            "leftOut": [declared("header", [0, 5, 30, 10])],
        });
        let host = Fake::page(move |_, _| page.clone());
        let mut drawn = request(Target::Viewport);
        drawn.source = DomRendering;
        let shot = shoot(&host, &drawn).await.unwrap();
        assert_eq!(codes(&shot), ["parts_left_out", "regions_blacked_out"]);
        let part = json!({
            "tag": "header", "reason": "declared_region",
            "rectCssPx": {"x": 0.0, "y": 5.0, "width": 30.0, "height": 10.0},
        });
        assert_eq!(shot.warnings[0]["count"], 1);
        assert_eq!(shot.warnings[0]["regions"], json!([part]));
        let message = shot.warnings[0]["message"].as_str().unwrap();
        assert!(message.starts_with("not in the image: 1 x declared_region <header>."));

        // A frame of the window shows all of it but the region.
        drawn.source = WebviewNative;
        let shot = shoot(&host, &drawn).await.unwrap();
        assert_eq!(codes(&shot), ["regions_blacked_out"]);
    }

    #[tokio::test]
    async fn a_region_below_the_window_is_not_reported_as_black() {
        let half_seen = json!({
            "target": {"x": 0, "y": 20, "width": 10, "height": 30},
            "regions": [region("input", [0, 22, 5, 5]), region("input", [0, 40, 5, 5])],
        });
        let host = Fake::page(move |_, _| half_seen.clone());
        let shot = shoot(&host, &request(element())).await.unwrap();
        assert_eq!(codes(&shot), ["regions_blacked_out", "target_clipped"]);
        assert_eq!(shot.warnings[0]["count"], 1);
        assert_eq!(shot.warnings[0]["regions"][0]["rectCssPx"]["y"], 22.0);
    }

    #[tokio::test]
    async fn regions_nobody_can_read_stop_the_capture_before_a_frame_is_taken() {
        let host = Fake::page(|_, _| json!({"uncoveredReasons": ["invalid_declared_regions"]}));
        let error = refusal(&host, &request(Target::Viewport)).await;
        assert_eq!(error.code, "redaction_unavailable");
        assert!(error.message.contains("__CONNECTOR_SENSITIVE_REGIONS__"));
        assert_eq!(host.asked(), ["prepare"]);
    }

    #[tokio::test]
    async fn the_marks_of_an_open_picker_are_reported_or_waited_out() {
        let host = Fake::page(|_, _| json!({"pickerVisible": true}));
        let shot = shoot(&host, &request(Target::Viewport)).await.unwrap();
        assert_eq!(codes(&shot), ["picker_visible"]);
        // The picker's own picture must not show them.
        let host = Fake::page(|_, nth| json!({"pickerVisible": nth == 1}));
        let part = Target::Region(RectCss {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        });
        let shot = shoot(&host, &request(part)).await.unwrap();
        assert_eq!(shot.report()["consistency"]["attempts"], 2);
    }

    #[tokio::test]
    async fn a_label_is_only_drawn_on_an_element_that_stays_in_the_image() {
        let label = |id: &str, x: usize| json!([id, {"x": x, "y": 2, "width": 5, "height": 5}]);
        let target = json!({"x": 0, "y": 0, "width": 30, "height": 30});
        let host = Fake::page(move |command, nth| {
            let moving = if command == "verify" {
                10 + 3 * nth
            } else {
                10
            };
            let labels = json!([label("e1", 1), label("e2", moving), label("e3", 34)]);
            json!({"labels": labels, "target": target, "matchCount": 2})
        });
        let shot = shoot(&host, &request(element())).await.unwrap();
        let drawn: Vec<_> = shot.labels.iter().map(|label| label.id.as_str()).collect();
        assert_eq!(drawn, ["e1"]);
        assert_eq!(shot.not_drawn.moved, ["e2"]);
        assert_eq!(shot.not_drawn.outside_image, ["e3"]);
        assert_eq!(
            codes(&shot),
            ["page_changed_during_capture", "multiple_matches"]
        );
        assert_eq!(shot.report()["matchCount"], 2);
    }

    #[tokio::test]
    async fn a_label_goes_where_the_page_found_a_place_for_it() {
        let label = |id: &str, x: u32| json!([id, {"x": x, "y": 2, "width": 10, "height": 10}]);
        let labels = json!([label("e1", 2), label("e2", 10)]);
        let badges = json!({"e2": {"x": 15, "y": 7, "width": 5, "height": 5}});
        let mut after = answer("verify");
        after["labels"] = labels.clone();
        let page = json!({"labels": labels, "badges": badges, "renderer": true, "after": after});
        let host = Fake::page(move |_, _| page.clone());
        for source in [WebviewNative, DomRendering] {
            let mut labelled = request(Target::Viewport);
            labelled.source = source;
            let shot = shoot(&host, &labelled).await.unwrap();
            let drawn = shot.labels.iter().map(|label| (label.at, label.rect.x));
            let expected = [([4, 4], 2.0), ([30, 14], 10.0)];
            assert_eq!(drawn.collect::<Vec<_>>(), expected, "{source:?}");
        }
    }

    #[tokio::test]
    async fn an_image_of_an_element_alone_has_no_label_of_anything_else() {
        let label = |id: &str, x: u32| json!([id, {"x": x, "y": 2, "width": 5, "height": 5}]);
        let labels = move |bar: u32| json!([label("e1", 2), label("e2", bar), label("e3", 20)]);
        let target = json!({"x": 0, "y": 0, "width": 40, "height": 30});
        let mut after = answer("verify");
        after["target"] = target.clone();
        // A bar that lies on the element, and is not part of it, moves.
        after["labels"] = labels(12);
        let page = json!({
            "target": target, "labels": labels(10), "renderer": true, "after": after,
            "alone": {"outsideImage": ["e2"], "moved": ["e3"]},
        });
        let host = Fake::page(move |_, _| page.clone());
        for (source, drawn) in [(WebviewNative, "e1 e2 e3"), (DomRendering, "e1")] {
            let mut labelled = request(element());
            labelled.source = source;
            let shot = shoot(&host, &labelled).await.unwrap();
            let ids: Vec<_> = shot.labels.iter().map(|label| label.id.as_str()).collect();
            assert_eq!(ids.join(" "), drawn, "{source:?}");
            assert_eq!(shot.report()["consistency"]["attempts"], 1, "{source:?}");
            if source == DomRendering {
                assert_eq!(shot.not_drawn.outside_image, ["e2"]);
                assert_eq!(shot.not_drawn.moved, ["e3"]);
            }
        }
    }

    #[tokio::test]
    async fn an_image_over_the_byte_budget_shrinks_and_says_so() {
        let host = Fake::default();
        let mut small = request(Target::Viewport);
        small.output.format = Some("png".into());
        let size = shoot(&host, &small).await.unwrap().image.bytes.len();
        small.output.max_bytes = Some(size as u64 - 1);
        let shot = shoot(&host, &small).await.unwrap();
        assert!(shot.image.bytes.len() < size && shot.image.width < 80);
        let report = shot.report();
        assert_eq!(report["downscale"]["reason"], "byte_budget");
        assert_eq!(codes(&shot), ["capture_downscaled"]);
    }
}

#[cfg(all(test, not(feature = "capture-codec")))]
mod tests {
    use super::super::fake::Fake;
    use super::*;

    #[tokio::test]
    async fn without_the_codec_the_page_sends_the_finished_image() {
        let host = Fake::page(|_, _| json!({"renderer": true}));
        let until = Instant::now() + Duration::from_secs(5);
        let request = Request {
            source: CaptureSource::Auto,
            target: Target::Viewport,
            labels: None,
            output: Output {
                format: Some("jpeg".into()),
                max_bytes: Some(1000),
                ..Default::default()
            },
            context: None,
            window: None,
            deadline: until,
            page_deadline: until,
        };
        let shot = capture(&host, &request, &mut Progress::default())
            .await
            .unwrap();
        assert_eq!(shot.source, CaptureSource::DomRendering);
        assert_eq!(shot.image.bytes, [0, 1, 2]);
        let options = drawing_options(&request.output);
        assert_eq!(options, json!({"maxBytes": 1000, "format": "jpeg"}));
        let report = shot.report();
        assert_eq!(report["downscale"]["maxBytes"], 1000);
        assert_eq!(report["geometry"]["cssToImage"][0], 2.0);
        assert_eq!(report["fallbacks"].as_array().unwrap().len(), 2);
    }
}
