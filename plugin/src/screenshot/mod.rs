//! Screenshots of the page, for the inspection operation, the plain
//! `screenshot` command and the element picker.
//!
//! All three go through `pipeline`: `page` asks the page where everything is,
//! `app` takes a frame, and `pixels` blacks out what must not be readable
//! before anything else sees the image.

mod annotate;
mod app;
mod error;
#[cfg(test)]
#[cfg_attr(not(feature = "capture-codec"), allow(dead_code))]
mod fake;
mod geometry;
pub(crate) mod legacy;
#[cfg(all(feature = "native-screenshot", target_os = "linux"))]
mod linux;
#[cfg(all(feature = "native-screenshot", target_os = "macos"))]
mod macos;
#[cfg_attr(not(feature = "native-screenshot"), allow(dead_code))]
mod native;
mod page;
mod pipeline;
#[cfg(feature = "capture-codec")]
mod pixels;
mod service;
#[cfg_attr(any(not(feature = "xcap"), target_os = "windows"), allow(dead_code))]
mod window;
#[cfg(all(feature = "native-screenshot", target_os = "windows"))]
mod windows;

pub use geometry::{Geometry, RectCss, Viewport};
pub use service::{ScreenshotService, artifact_handle, handle};

use crate::bridge::Bridge;
use app::App;
use connector_client::inspection::MCP_IMAGE_MAX_BYTES;
use error::{CaptureError, Retry};
#[cfg(feature = "native-screenshot")]
use native::{Callback, callback_pending, finish_callback};
use page::{Host, Target};
use pipeline::{Output, Progress, Request, capture};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::future::Future;
use std::time::{Duration, Instant};

/// Output budget: every image handed out has at most this many pixels.
/// Larger viewports (a maximized window on a 6K Retina display is
/// 6016x3384) are downscaled to fit instead of failing.
pub(super) const MAX_PIXELS: u64 = 16_000_000;
/// Source budget: the largest native frame accepted for masking and
/// downscaling. Only frames beyond this (or ones no downscale can fit into
/// `MAX_PIXELS`) fail with `capture_budget_exceeded`.
#[cfg_attr(not(feature = "capture-codec"), allow(dead_code))]
pub(super) const MAX_SOURCE_PIXELS: u64 = 50_000_000;
/// Raw bytes of a source frame (`MAX_SOURCE_PIXELS` RGBA plus row padding).
#[cfg_attr(not(feature = "capture-codec"), allow(dead_code))]
pub(super) const MAX_RAW_BYTES: usize = 256 * 1024 * 1024;
pub(super) const MAX_ENCODED_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureSource {
    #[default]
    Auto,
    WebviewNative,
    WindowNative,
    DomRendering,
}

impl CaptureSource {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::WebviewNative => "webview_native",
            Self::WindowNative => "window_native",
            Self::DomRendering => "dom_rendering",
        }
    }
}

/// Why this capture came from `selected`. `auto` tries WebView-native first:
/// it is the WebView's own snapshot of exactly the CSS viewport at the device
/// pixel ratio, so it needs no Screen Recording permission, contains no title
/// bar, shadow or overlapping window, and maps 1:1 onto snapshot geometry.
/// `window_native` (OS window composite) and `dom_rendering` (snapdom) are
/// fallbacks for when it is unavailable or fails. Only the page itself can
/// draw an element that the window does not show completely.
pub(crate) fn source_selection(
    requested: CaptureSource,
    order: &[CaptureSource],
    selected: CaptureSource,
) -> Value {
    let reason = match (requested, selected) {
        (CaptureSource::Auto, CaptureSource::WebviewNative) => {
            "auto prefers webview_native: the WebView's own snapshot of exactly the CSS viewport, with no Screen Recording permission, window chrome or overlapping windows, and the same geometry as snapshot refs"
        }
        (CaptureSource::Auto, CaptureSource::DomRendering) if order[0] == selected => {
            "auto prefers dom_rendering for an element that the window does not show completely: only the page can draw the rest of it"
        }
        (CaptureSource::Auto, _) => "auto fell back because earlier sources failed; see fallbacks",
        _ => "requested explicitly; explicit sources never fall back",
    };
    json!({"requested":requested,"order":order,"selected":selected,"reason":reason})
}

pub struct CaptureRequest {
    pub window_id: String,
    pub context: Value,
    pub source: CaptureSource,
    pub target: Option<RectCss>,
    pub timeout_ms: u64,
    pub max_width: Option<u32>,
}

/// A masked image. The picker retains it within its authorized entry; it is
/// never written to disk.
pub struct ProtectedCapture {
    pub metadata: Value,
    pub png: Vec<u8>,
}

/// What the pixel code has to know about the page a frame shows.
#[cfg_attr(not(feature = "capture-codec"), allow(dead_code))]
struct Probe {
    viewport: Viewport,
    sensitive_rects: Vec<RectCss>,
}

#[cfg_attr(not(feature = "capture-codec"), allow(dead_code))]
impl Probe {
    fn new(viewport: Viewport, sensitive_rects: Vec<RectCss>) -> Self {
        Self {
            viewport,
            sensitive_rects,
        }
    }
}

#[derive(Clone, Copy)]
#[allow(dead_code)] // Channel layouts are selected by platform feature gates.
pub(super) enum PixelOrder {
    Rgba,
    Bgra,
    Argb,
    Abgr,
}

/// Pixels in whatever memory they arrived in: a frame of a 6K window is too
/// large to copy without need.
pub(super) struct FrameBytes(Box<dyn AsRef<[u8]> + Send>);

impl<T: AsRef<[u8]> + Send + 'static> From<T> for FrameBytes {
    fn from(bytes: T) -> Self {
        Self(Box::new(bytes))
    }
}

impl std::ops::Deref for FrameBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        (*self.0).as_ref()
    }
}

#[allow(dead_code)] // A base plugin has no decoder or native bitmap producer.
pub(super) enum RawFrame {
    Encoded(Vec<u8>),
    Bitmap {
        bytes: FrameBytes,
        width: u32,
        height: u32,
        stride: usize,
        order: PixelOrder,
        premultiplied: bool,
        opaque: bool,
    },
}

/// Bounds a source frame before allocating for it. Frames between
/// `MAX_PIXELS` and `MAX_SOURCE_PIXELS` are accepted and downscaled later.
#[cfg_attr(not(feature = "capture-codec"), allow(dead_code))]
fn check_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS {
        Err(format!(
            "capture_budget_exceeded: image dimensions {width}x{height} exceed the {MAX_SOURCE_PIXELS}-pixel source limit"
        ))
    } else {
        Ok(())
    }
}

/// Height of a `width`x`height` image resized to `new_width`, aspect kept.
#[cfg_attr(not(feature = "capture-codec"), allow(dead_code))]
pub(super) fn resized_height(width: u32, height: u32, new_width: u32) -> u32 {
    (f64::from(height) * f64::from(new_width) / f64::from(width))
        .round()
        .max(1.0) as u32
}

/// The largest width at which a `width`x`height` image, resized with its
/// aspect ratio kept, fits the `MAX_PIXELS` output budget. Unchanged when it
/// already fits; an error only when no downscale can fit (an extreme aspect
/// ratio) or the source itself is beyond `MAX_SOURCE_PIXELS`.
#[cfg_attr(not(feature = "capture-codec"), allow(dead_code))]
pub(super) fn budget_width(width: u32, height: u32) -> Result<u32, String> {
    check_dimensions(width, height)?;
    if u64::from(width) * u64::from(height) <= MAX_PIXELS {
        return Ok(width);
    }
    let ideal = (MAX_PIXELS as f64 * f64::from(width) / f64::from(height)).sqrt();
    let mut fitted = (ideal.floor() as u32).clamp(1, width);
    while fitted > 1
        && u64::from(fitted) * u64::from(resized_height(width, height, fitted)) > MAX_PIXELS
    {
        fitted -= 1;
    }
    if u64::from(fitted) * u64::from(resized_height(width, height, fitted)) > MAX_PIXELS {
        return Err(format!(
            "capture_budget_exceeded: image dimensions {width}x{height} cannot be downscaled into the {MAX_PIXELS}-pixel budget"
        ));
    }
    Ok(fitted)
}

/// `downscale` report of a protected capture: whether the output budget
/// (not a caller's `maxWidth`) reduced the image, by how much, and the size
/// the captured region had at the device pixel ratio.
pub(crate) fn downscale_report(
    geometry: &Geometry,
    image: (u32, u32),
    device_pixel_ratio: f64,
    budget_applied: bool,
) -> Value {
    let to_image = geometry.css_to_image[0];
    let original = if to_image > 0.0 && device_pixel_ratio.is_finite() && device_pixel_ratio > 0.0 {
        let factor = device_pixel_ratio / to_image;
        (
            (f64::from(image.0) * factor).round(),
            (f64::from(image.1) * factor).round(),
        )
    } else {
        (f64::from(image.0), f64::from(image.1))
    };
    let scale = if original.0 > 0.0 {
        ((f64::from(image.0) / original.0) * 10_000.0).round() / 10_000.0
    } else {
        1.0
    };
    json!({
        "applied": budget_applied,
        "reason": if budget_applied { json!("capture_budget") } else { Value::Null },
        "scale": scale,
        "originalPx": {"width": original.0, "height": original.1},
        "imagePx": {"width": image.0, "height": image.1},
        "maxPixels": MAX_PIXELS,
    })
}

/// The `capture_downscaled` warning for a budget-driven downscale.
pub(crate) fn downscale_warning(report: &Value) -> Option<Value> {
    if report["applied"] != json!(true) {
        return None;
    }
    let px = |key: &str, axis: &str| report[key][axis].as_f64().unwrap_or(0.0);
    Some(json!({
        "code": "capture_downscaled",
        "message": format!(
            "the {}x{} px capture exceeds the {MAX_PIXELS}-pixel budget, so it was downscaled to {}x{} (scale {}); pass maxWidth for a smaller image, or capture a smaller window or target for full resolution",
            px("originalPx", "width"), px("originalPx", "height"),
            px("imagePx", "width"), px("imagePx", "height"), report["scale"]
        ),
    }))
}

/// Monotonic measurements retain sub-millisecond work without rounding it to
/// a fabricated zero. Wall-clock capture timestamps remain separate metadata.
pub(crate) fn elapsed_stage(started: Instant) -> Value {
    let elapsed = started.elapsed();
    json!({"status":"measured","elapsedNs":elapsed.as_nanos(),"elapsedMs":elapsed.as_secs_f64()*1000.0})
}

fn not_applicable_stage(reason: &str) -> Value {
    json!({"status":"not_applicable","reason":reason})
}

/// A capture for a caller that is bound to one page and may change its mind.
struct Confirmed<'a, V> {
    app: App<'a>,
    validate: V,
}

impl<V, F> Host for Confirmed<'_, V>
where
    V: Fn() -> F + Sync,
    F: Future<Output = Result<(), String>> + Send,
{
    async fn page(&self, question: Value, limit: Duration) -> Result<Value, CaptureError> {
        self.app.page(question, limit).await
    }

    fn supports(&self, source: CaptureSource) -> bool {
        self.app.supports(source)
    }

    async fn frame(
        &self,
        source: CaptureSource,
        viewport: &Viewport,
        limit: Duration,
    ) -> Result<(RawFrame, Value), CaptureError> {
        self.app.frame(source, viewport, limit).await
    }

    async fn confirm(&self) -> Result<(), CaptureError> {
        (self.validate)().await.map_err(|answer| {
            // A plain code, not prose: `cancelled`, `unauthorized`.
            let (code, message) = answer.split_once(": ").unwrap_or((&answer, ""));
            CaptureError::new(code, message).or_retry(Retry::No)
        })
    }
}

/// Captures a region for the element picker as PNG, bound to the page of
/// `request.context`. `validate` runs once a frame is taken: the frame is only
/// used if the caller still wants it and its element is still where it was.
/// Errors start with their code.
pub async fn capture_protected<V, F>(
    app: &tauri::AppHandle,
    bridge: &Bridge,
    request: CaptureRequest,
    validate: V,
) -> Result<ProtectedCapture, String>
where
    V: Fn() -> F + Sync,
    F: Future<Output = Result<(), String>> + Send,
{
    if request.timeout_ms == 0 || request.timeout_ms > 120_000 || request.max_width == Some(0) {
        return Err("invalid_arguments: capture timeout or maxWidth".into());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(request.timeout_ms);
    let host = Confirmed {
        app: App {
            app,
            bridge,
            window_id: &request.window_id,
        },
        validate,
    };
    let window = host.app.client_area().await;
    protect(&host, &request, window, deadline).await
}

/// [`capture_protected`] for the page behind `host`.
async fn protect(
    host: &impl Host,
    request: &CaptureRequest,
    window: Option<(u32, u32)>,
    deadline: tokio::time::Instant,
) -> Result<ProtectedCapture, String> {
    let wanted = Request {
        source: request.source,
        target: request.target.map_or(Target::Viewport, Target::Region),
        labels: None,
        output: Output {
            max_width: request.max_width,
            format: Some("png".into()),
            // The CLI and the MCP servers leave a larger one out.
            max_bytes: Some(MCP_IMAGE_MAX_BYTES),
            ..Default::default()
        },
        context: Some(request.context.clone()),
        window,
        deadline,
        page_deadline: deadline,
    };
    let shot = capture(host, &wanted, &mut Progress::default())
        .await
        .map_err(|error| error.to_string())?;
    let mut metadata = shot.report();
    metadata["artifactId"] = json!(artifact_id(&shot.context));
    metadata["timings"]["protectedMemoryStore"] = not_applicable_stage("caller_owned_retention");
    metadata["timings"]["diskSave"] = not_applicable_stage("protected_memory_only");
    Ok(ProtectedCapture {
        metadata,
        png: shot.image.bytes,
    })
}

/// The formats an image can be asked for.
fn known_format(name: String) -> Result<String, String> {
    if ["png", "jpeg", "jpg", "webp"].contains(&name.as_str()) {
        Ok(name)
    } else {
        Err(format!("format must be png, jpeg or webp, not '{name}'"))
    }
}

/// Names an image in memory, by the app instance that holds it.
fn artifact_id(context: &Value) -> String {
    let instance = context["appInstanceId"].as_str().unwrap_or("app");
    format!("{instance}:artifact:{}", uuid::Uuid::new_v4())
}

/// Size of the WKWebView snapshot rect, in view points. WebKit's CSS
/// viewport is the authority: with the default title bar it excludes the
/// safe-area inset (use the safe-area size), while an Overlay title bar puts
/// page content under the traffic lights, so the CSS viewport spans the whole
/// view (use the full bounds). Picking the safe-area size there cropped the
/// bottom inset off a full-height page (1200x800 viewport -> 2400x1536).
/// The page is always as wide as its view, which tells how far it is zoomed.
#[cfg_attr(
    not(all(feature = "native-screenshot", target_os = "macos")),
    allow(dead_code)
)]
pub(crate) fn webview_snapshot_extent(
    bounds: (f64, f64),
    safe_area: Option<(f64, f64)>,
    css_viewport: (f64, f64),
) -> (f64, f64) {
    let page_height = css_viewport.1 * bounds.0 / css_viewport.0;
    let off = |size: (f64, f64)| (size.1 - page_height).abs();
    match safe_area {
        Some(safe) if off(bounds) < off(safe) => bounds,
        Some(safe) => safe,
        None => bounds,
    }
}

#[cfg(test)]
mod tests;
