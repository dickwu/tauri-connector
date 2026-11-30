//! Protected screenshot pipeline. Raw frames never enter legacy artifacts.

mod geometry;
mod service;
pub use service::{ScreenshotService, artifact_handle, handle};
#[cfg(all(feature = "native-screenshot", target_os = "linux"))]
mod linux;
#[cfg(all(feature = "native-screenshot", target_os = "macos"))]
mod macos;
#[cfg(feature = "capture-codec")]
mod pixels;
#[cfg(all(feature = "native-screenshot", target_os = "windows"))]
mod windows;

use crate::bridge::Bridge;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::Manager;
use tokio::sync::oneshot;

pub use geometry::{Geometry, RectCss, Viewport};

/// Output budget: every image handed out has at most this many pixels.
/// Larger viewports (a maximized window on a 6K Retina display is
/// 6016x3384) are downscaled to fit instead of failing.
pub(super) const MAX_PIXELS: u64 = 16_000_000;
/// Source budget: the largest native frame accepted for masking and
/// downscaling. Only frames beyond this (or ones no downscale can fit into
/// `MAX_PIXELS`) fail with `capture_budget_exceeded`.
pub(super) const MAX_SOURCE_PIXELS: u64 = 50_000_000;
/// Raw bytes of a source frame (`MAX_SOURCE_PIXELS` RGBA plus row padding).
#[cfg_attr(not(feature = "capture-codec"), allow(dead_code))]
pub(super) const MAX_RAW_BYTES: usize = 256 * 1024 * 1024;
pub(super) const MAX_ENCODED_BYTES: usize = 16 * 1024 * 1024;
static CAPTURES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
static NATIVE_CALLBACKS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(2)));
#[cfg(feature = "capture-codec")]
pub(super) static CODECS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(2)));

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureSource {
    #[default]
    Auto,
    WebviewNative,
    WindowNative,
    DomRendering,
}

/// Why this capture came from `selected`. `auto` tries WebView-native first:
/// it is the WebView's own snapshot of exactly the CSS viewport at the device
/// pixel ratio, so it needs no Screen Recording permission, contains no title
/// bar, shadow or overlapping window, and maps 1:1 onto snapshot geometry.
/// `window_native` (OS window composite) and `dom_rendering` (snapdom) are
/// fallbacks for when it is unavailable or fails.
pub(crate) fn source_selection(
    requested: CaptureSource,
    order: &[CaptureSource],
    selected: CaptureSource,
) -> Value {
    let reason = match (requested, selected) {
        (CaptureSource::Auto, CaptureSource::WebviewNative) => {
            "auto prefers webview_native: the WebView's own snapshot of exactly the CSS viewport, with no Screen Recording permission, window chrome or overlapping windows, and the same geometry as snapshot refs"
        }
        (CaptureSource::Auto, _) => {
            "auto fell back from webview_native because earlier sources failed; see fallbacks"
        }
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

/// This type can only be constructed by the mask pipeline. The picker retains
/// it within its authorized entry; it is never inserted into legacy artifacts.
pub struct ProtectedCapture {
    pub metadata: Value,
    pub png: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Probe {
    viewport: Viewport,
    sensitive_rects: Vec<RectCss>,
    uncovered_reasons: Vec<String>,
    ready: bool,
    document_stamp: f64,
    scroll_x: f64,
    scroll_y: f64,
    document_width: f64,
    document_height: f64,
}

#[derive(Clone, Copy)]
#[allow(dead_code)] // Channel layouts are selected by platform feature gates.
pub(super) enum PixelOrder {
    Rgba,
    Bgra,
    Argb,
    Abgr,
}

#[allow(dead_code)] // A base plugin has no decoder or native bitmap producer.
pub(super) enum RawFrame {
    Encoded(Vec<u8>),
    Bitmap {
        bytes: Vec<u8>,
        width: u32,
        height: u32,
        stride: usize,
        order: PixelOrder,
        premultiplied: bool,
        opaque: bool,
    },
}

struct CallbackSlot {
    sender: Option<oneshot::Sender<Result<RawFrame, String>>>,
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
}
type Callback = Arc<Mutex<CallbackSlot>>;

#[cfg_attr(not(feature = "native-screenshot"), allow(dead_code))]
fn callback_pending(callback: &Callback) -> bool {
    callback
        .lock()
        .ok()
        .and_then(|guard| guard.sender.as_ref().map(|tx| !tx.is_closed()))
        .unwrap_or(false)
}

#[cfg_attr(not(feature = "native-screenshot"), allow(dead_code))]
fn finish_callback(callback: &Callback, value: Result<RawFrame, String>) {
    if let Some(sender) = callback.lock().ok().and_then(|mut slot| {
        slot._permit.take();
        slot.sender.take()
    }) {
        // A dropped receiver means timeout/cancel; sending simply frees pixels.
        let _ = sender.send(value);
    }
}

/// Bounds a source frame before allocating for it. Frames between
/// `MAX_PIXELS` and `MAX_SOURCE_PIXELS` are accepted and downscaled later.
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
pub(super) fn resized_height(width: u32, height: u32, new_width: u32) -> u32 {
    (f64::from(height) * f64::from(new_width) / f64::from(width))
        .round()
        .max(1.0) as u32
}

/// The largest width at which a `width`x`height` image, resized with its
/// aspect ratio kept, fits the `MAX_PIXELS` output budget. Unchanged when it
/// already fits; an error only when no downscale can fit (an extreme aspect
/// ratio) or the source itself is beyond `MAX_SOURCE_PIXELS`.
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

/// Whether the output budget, rather than a caller's `maxWidth`, set the
/// size of a crop of `crop` source pixels.
pub(crate) fn budget_binds(crop: (u32, u32), max_width: Option<u32>) -> bool {
    match budget_width(crop.0, crop.1) {
        Ok(fitted) => fitted < crop.0 && max_width.is_none_or(|max| max > fitted),
        Err(_) => false,
    }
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

/// Captures once per selected backend, never performs business input, and
/// validates identity/authorization around every asynchronous boundary.
pub async fn capture_protected<V, F>(
    app: &tauri::AppHandle,
    bridge: &Bridge,
    request: CaptureRequest,
    validate: V,
) -> Result<ProtectedCapture, String>
where
    V: Fn() -> F,
    F: Future<Output = Result<(), String>> + Send,
{
    if request.timeout_ms == 0 || request.timeout_ms > 120_000 || request.max_width == Some(0) {
        return Err("invalid_arguments: capture timeout or maxWidth".into());
    }
    let instance = request
        .context
        .get("appInstanceId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or("capture_context_invalid: missing app instance")?
        .to_owned();
    tokio::time::timeout(Duration::from_millis(request.timeout_ms), async {
        let _permit = CAPTURES.acquire().await.map_err(|_| "capture_service_closed")?;
        validate().await?;
        let expected_viewport = logical_inner_size(app, &request.window_id)
            .map(|(width, height)| json!({"width": width, "height": height}));
        let frame = bridge.execute_runtime(&request.window_id,"geometry",
            json!({"cmd":"frame_ready","expectedContext":request.context,"expectedViewport":expected_viewport}),
            request.timeout_ms.min(2000),&uuid::Uuid::new_v4().to_string()).await.map_err(|error|error.to_string())?;
        let viewport_settled = frame.get("settled").and_then(Value::as_bool).unwrap_or(true);
        validate().await?;
        let before = probe(bridge, &request).await?;
        if !before.ready { return Err("capture_not_ready: document is loading".into()); }
        let native_width=(before.viewport.width_css*before.viewport.device_pixel_ratio).ceil();
        let native_height=(before.viewport.height_css*before.viewport.device_pixel_ratio).ceil();
        if !native_width.is_finite() || !native_height.is_finite() || native_width>f64::from(u32::MAX) || native_height>f64::from(u32::MAX) {
            return Err("capture_budget_exceeded: viewport dimensions".into());
        }
        // Over-budget viewports (a maximized Retina window) are downscaled
        // after masking; only a frame no downscale can fit fails here.
        budget_width(native_width as u32,native_height as u32)?;
        if !before.uncovered_reasons.is_empty() {
            return Err(format!("redaction_unavailable: {}", before.uncovered_reasons.join(",")));
        }
        let sources: &[CaptureSource] = match request.source {
            CaptureSource::Auto => &[CaptureSource::WebviewNative, CaptureSource::WindowNative, CaptureSource::DomRendering],
            CaptureSource::WebviewNative => &[CaptureSource::WebviewNative],
            CaptureSource::WindowNative => &[CaptureSource::WindowNative],
            CaptureSource::DomRendering => &[CaptureSource::DomRendering],
        };
        let mut fallbacks = Vec::new();
        for source in sources {
            validate().await?;
            let capture_started=Instant::now();
            // R2: every source reports how the frame relates to the page
            // viewport, not only window_native.
            let frame = capture_source(app, bridge, &request, *source, &before).await.map(|(frame, crop)| {
                let crop = crop.unwrap_or_else(|| uncropped_viewport(native_width as u32, native_height as u32));
                (frame, crop)
            });
            let capture_timing=elapsed_stage(capture_started);
            validate().await?;
            let after = probe(bridge, &request).await?;
            if before != after { return Err("capture_context_changed: viewport, page or mask changed".into()); }
            let (result, viewport_crop) = match frame {
                Ok((frame, crop)) => (process_frame(frame, before.clone(), request.target, request.max_width).await, crop),
                Err(error) => (Err(error), Value::Null),
            };
            match result {
                Ok((png, geometry, width, height, mut timings)) => {
                    let crop_px = (geometry.crop_px[2], geometry.crop_px[3]);
                    // DOM rendering applies the budget in the page (it
                    // renders below the device pixel ratio); native frames
                    // are downscaled after masking.
                    let budget_applied = budget_binds(crop_px, request.max_width)
                        || (*source == CaptureSource::DomRendering
                            && geometry.css_to_image[0] < before.viewport.device_pixel_ratio * 0.999
                            && request.max_width.is_none_or(|max| max > width));
                    let downscale = downscale_report(&geometry, (width, height), before.viewport.device_pixel_ratio, budget_applied);
                    let warnings: Vec<Value> = downscale_warning(&downscale).into_iter().collect();
                    validate().await?;
                    timings["capture"]=capture_timing;
                    timings["protectedMemoryStore"]=not_applicable_stage("caller_owned_retention");
                    timings["diskSave"]=not_applicable_stage("protected_memory_only");
                    timings["formatConversion"]=not_applicable_stage("png_output");
                    let captured_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                        .map_err(|_| "capture_clock_unavailable")?.as_millis();
                    return Ok(ProtectedCapture { png, metadata: json!({
                        "artifactId":format!("{instance}:artifact:{}", uuid::Uuid::new_v4()),
                        "captureSource":source, "capturedAt":captured_at, "context":request.context,
                        "image":{"widthPx":width,"heightPx":height,"mimeType":"image/png"},
                        "viewport":before.viewport, "geometry":geometry, "viewportCrop":viewport_crop,
                        "redaction":{"status":"applied","policyVersion":"1","policy":"required",
                            "maskedRegions":before.sensitive_rects.len(),"coverage":"declared_regions_and_field_heuristics",
                            "maskFingerprint":crate::runtime::manifest::content_hash(serde_json::to_string(&before.sensitive_rects).map_err(|_|"mask_serialization_failed")?.as_bytes()),
                            "uncoveredReasons":[]},
                        "consistency":{"status":"stable_context","atomic":false,"viewportSettled":viewport_settled},
                        "downscale":downscale,"warnings":warnings,
                        "sideEffects":[],"fallbacks":fallbacks,"timings":timings,
                        "sourceSelection":source_selection(request.source, sources, *source)
                    }) });
                }
                Err(error) => {
                    if request.source != CaptureSource::Auto { return Err(error); }
                    fallbacks.push(json!({"source":source,"reason":error,"captureTiming":capture_timing}));
                }
            }
        }
        Err(format!("capture_failed: {}", serde_json::to_string(&fallbacks).unwrap_or_default()))
    }).await.map_err(|_| "capture_timeout: late native results will be discarded".to_string())?
}

/// Redacted WebView-native PNG for the legacy screenshot path when its
/// window or DOM capture came back as a single colour. The output has passed
/// the same mask pipeline as `--source webview_native`; raw frames still never
/// leave this module.
pub async fn webview_native_png(
    app: &tauri::AppHandle,
    bridge: &Bridge,
    window_id: &str,
    timeout_ms: u64,
) -> Result<Vec<u8>, String> {
    let context = bridge
        .runtime_context(window_id, timeout_ms)
        .await
        .map_err(|e| format!("runtime_unavailable: {e}"))?;
    let context = serde_json::to_value(context).map_err(|_| "context_invalid".to_string())?;
    let expected = context.clone();
    let validate = || {
        let expected = expected.clone();
        async move {
            let current = bridge
                .runtime_context(window_id, timeout_ms)
                .await
                .map_err(|e| e.to_string())?;
            if serde_json::to_value(current).map_err(|e| e.to_string())? != expected {
                return Err("capture_context_changed".to_string());
            }
            Ok(())
        }
    };
    capture_protected(
        app,
        bridge,
        CaptureRequest {
            window_id: window_id.into(),
            context,
            source: CaptureSource::WebviewNative,
            target: None,
            timeout_ms,
            max_width: None,
        },
        validate,
    )
    .await
    .map(|capture| capture.png)
}

async fn probe(bridge: &Bridge, request: &CaptureRequest) -> Result<Probe, String> {
    let value = bridge
        .execute_runtime(
            &request.window_id,
            "geometry",
            json!({"cmd":"probe","expectedContext":request.context}),
            request.timeout_ms.min(5000),
            &uuid::Uuid::new_v4().to_string(),
        )
        .await
        .map_err(|error| error.to_string())?;
    let result: Probe =
        serde_json::from_value(value).map_err(|_| "geometry_unknown: malformed geometry probe")?;
    if result.sensitive_rects.len() > 2048 || result.uncovered_reasons.len() > 16 {
        return Err("capture_budget_exceeded: geometry probe".into());
    }
    Ok(result)
}

/// `viewportCrop` for a source that captures the page viewport itself
/// (WebView snapshot, DOM rendering): nothing was cut away.
fn uncropped_viewport(width: u32, height: u32) -> Value {
    ViewportCrop {
        x: 0,
        y: 0,
        width,
        height,
        basis: "css_viewport",
    }
    .report((width, height))
}

/// The frame, plus the `viewportCrop` report when the source cropped a
/// larger native image (window_native) down to the page viewport.
async fn capture_source(
    app: &tauri::AppHandle,
    bridge: &Bridge,
    request: &CaptureRequest,
    source: CaptureSource,
    probe: &Probe,
) -> Result<(RawFrame, Option<Value>), String> {
    match source {
        CaptureSource::WebviewNative => {
            let viewport = &probe.viewport;
            native(
                app,
                &request.window_id,
                (viewport.width_css, viewport.height_css),
            )
            .await
            .map(|frame| (frame, None))
        }
        CaptureSource::WindowNative => {
            let viewport = &probe.viewport;
            let expected = (
                (viewport.width_css * viewport.device_pixel_ratio).round() as u32,
                (viewport.height_css * viewport.device_pixel_ratio).round() as u32,
            );
            window_native(app, &request.window_id, expected)
                .await
                .map(|(frame, crop)| (frame, Some(crop)))
        }
        CaptureSource::DomRendering => {
            use base64::Engine;
            let result = bridge
                .execute_runtime(
                    &request.window_id,
                    "geometry",
                    json!({"cmd":"dom_capture","expectedContext":request.context}),
                    request.timeout_ms.min(10_000),
                    &uuid::Uuid::new_v4().to_string(),
                )
                .await
                .map_err(|error| dom_capture_error(&error.to_string()))?;
            let encoded = result
                .get("base64")
                .and_then(Value::as_str)
                .ok_or("capture_failed: missing DOM image")?;
            if encoded.len() > MAX_ENCODED_BYTES * 4 / 3 + 4 {
                return Err("capture_budget_exceeded: DOM data".into());
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|_| "capture_failed: malformed DOM data")?;
            Ok((RawFrame::Encoded(bytes), None))
        }
        CaptureSource::Auto => Err("invalid_arguments: unexpanded auto source".into()),
    }
}

async fn native(
    app: &tauri::AppHandle,
    window_id: &str,
    css_viewport: (f64, f64),
) -> Result<RawFrame, String> {
    let window = app
        .get_webview_window(window_id)
        .ok_or("window_not_found")?;
    let permit = NATIVE_CALLBACKS
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "capture_service_closed")?;
    let (tx, _rx) = oneshot::channel();
    // The native callback owns this permit after the caller times out. An OS
    // API that never completes cannot accumulate an unbounded callback queue.
    let callback = Arc::new(Mutex::new(CallbackSlot {
        sender: Some(tx),
        _permit: Some(permit),
    }));
    #[cfg(all(feature = "native-screenshot", target_os = "macos"))]
    macos::schedule(&window, css_viewport, callback)?;
    // Only the macOS backend crops to the CSS viewport.
    #[cfg(not(target_os = "macos"))]
    let _ = css_viewport;
    #[cfg(all(feature = "native-screenshot", target_os = "windows"))]
    windows::schedule(&window, callback)?;
    #[cfg(all(feature = "native-screenshot", target_os = "linux"))]
    linux::schedule(&window, callback)?;
    #[cfg(not(all(
        feature = "native-screenshot",
        any(target_os = "macos", target_os = "windows", target_os = "linux")
    )))]
    {
        let _ = (window, callback, css_viewport);
        return Err("capture_backend_unavailable: native-screenshot feature or platform".into());
    }
    #[allow(unreachable_code)]
    tokio::time::timeout(Duration::from_secs(8), _rx)
        .await
        .map_err(|_| "capture_timeout: native callback discarded".to_string())?
        .map_err(|_| "capture_callback_closed".to_string())?
}

async fn window_native(
    app: &tauri::AppHandle,
    window_id: &str,
    expected: (u32, u32),
) -> Result<(RawFrame, Value), String> {
    #[cfg(feature = "xcap")]
    {
        let window = app
            .get_webview_window(window_id)
            .ok_or("window_not_found")?;
        let title = window.title().map_err(|_| "window_title_unavailable")?;
        let outer = window
            .outer_position()
            .map_err(|_| "window_geometry_unavailable")?;
        let outer_size = window
            .outer_size()
            .map_err(|_| "window_geometry_unavailable")?;
        let inner = window
            .inner_position()
            .map_err(|_| "window_geometry_unavailable")?;
        let inner_size = window
            .inner_size()
            .map_err(|_| "window_geometry_unavailable")?;
        let permit = CODECS
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "capture_service_closed")?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let candidates = xcap::Window::all()
                .map_err(|_| "capture_failed: xcap enumeration")?
                .into_iter()
                .filter(|w| {
                    w.pid().ok() == Some(std::process::id())
                        && w.title().ok().as_deref() == Some(&title)
                })
                .collect::<Vec<_>>();
            if candidates.len() != 1 {
                return Err(
                    "capture_target_ambiguous: xcap requires unique process and exact title".into(),
                );
            }
            let target = &candidates[0];
            if target.is_minimized().unwrap_or(true) {
                return Err("capture_not_ready: window minimized".into());
            }
            check_dimensions(
                target.width().map_err(|_| "capture_extent_unavailable")?,
                target.height().map_err(|_| "capture_extent_unavailable")?,
            )?;
            let mut image = target
                .capture_image()
                .map_err(|_| "capture_failed: xcap window")?;
            check_dimensions(image.width(), image.height())?;
            let window_px = image.dimensions();
            let mut origin = (0u32, 0u32);
            // Prove either a client-only frame or an exact outer-window frame.
            // Unsupported xcap decoration/scale semantics are rejected.
            if image.dimensions() == (outer_size.width, outer_size.height) {
                let dx = inner
                    .x
                    .checked_sub(outer.x)
                    .ok_or("geometry_unknown: window offset")?;
                let dy = inner
                    .y
                    .checked_sub(outer.y)
                    .ok_or("geometry_unknown: window offset")?;
                if dx < 0
                    || dy < 0
                    || dx as u64 + u64::from(inner_size.width) > u64::from(image.width())
                    || dy as u64 + u64::from(inner_size.height) > u64::from(image.height())
                {
                    return Err("geometry_unknown: xcap client bounds".into());
                }
                image = image::imageops::crop_imm(
                    &image,
                    dx as u32,
                    dy as u32,
                    inner_size.width,
                    inner_size.height,
                )
                .to_image();
                origin = (dx as u32, dy as u32);
            } else if image.dimensions() != (inner_size.width, inner_size.height) {
                return Err(format!(
                    "geometry_unknown: xcap extent {}x{} differs from native window bounds (outer {}x{}, inner {}x{}); use --source webview_native",
                    image.width(),
                    image.height(),
                    outer_size.width,
                    outer_size.height,
                    inner_size.width,
                    inner_size.height
                ));
            }
            if let Some(top) = title_bar_inset(image.dimensions(), expected) {
                let width = image.width();
                image = image::imageops::crop_imm(&image, 0, top, width, expected.1)
                    .to_image();
                origin.1 += top;
            }
            let crop = window_viewport_crop(window_px, origin, image.dimensions(), expected);
            Ok((RawFrame::Bitmap {
                width: image.width(),
                height: image.height(),
                stride: image.width() as usize * 4,
                bytes: image.into_raw(),
                order: PixelOrder::Rgba,
                premultiplied: false,
                opaque: false,
            }, crop))
        })
        .await
        .map_err(|_| "capture_worker_failed".to_string())?
    }
    #[cfg(not(feature = "xcap"))]
    {
        let _ = (app, window_id, expected);
        Err("capture_backend_unavailable: window_native needs the plugin's xcap feature (enabled by default; restore default features or use --source webview_native)".into())
    }
}

/// `viewportCrop` for a native window frame: where the kept rectangle sat in
/// the raw window image, and whether it matches the page's CSS viewport.
#[cfg_attr(not(feature = "xcap"), allow(dead_code))]
fn window_viewport_crop(
    window_px: (u32, u32),
    origin: (u32, u32),
    kept: (u32, u32),
    expected: (u32, u32),
) -> Value {
    let cropped = origin != (0, 0) || kept != window_px;
    ViewportCrop {
        x: origin.0,
        y: origin.1,
        width: kept.0,
        height: kept.1,
        basis: if kept == expected {
            "css_viewport"
        } else if cropped {
            "client_area"
        } else {
            "uncropped"
        },
    }
    .report(window_px)
}

/// Runtime script failures arrive wrapped as `execution_failed: <reason>`;
/// surface the page's own capture code so callers see the real cause.
fn dom_capture_error(message: &str) -> String {
    message
        .strip_prefix("execution_failed: ")
        .filter(|inner| {
            inner.split(':').next().is_some_and(|code| {
                code.chars().all(|c| c.is_ascii_lowercase() || c == '_') && !code.is_empty()
            })
        })
        .unwrap_or(message)
        .to_string()
}

/// The window's logical (CSS px) inner size, which a settled single-webview
/// page's innerWidth/innerHeight match.
fn logical_inner_size(app: &tauri::AppHandle, window_id: &str) -> Option<(f64, f64)> {
    use tauri::Manager;
    let window = app.get_webview_window(window_id)?;
    let scale = window.scale_factor().ok()?;
    let size = window.inner_size().ok()?.to_logical::<f64>(scale);
    (size.width > 0.0 && size.height > 0.0).then_some((size.width, size.height))
}

/// Size of the WKWebView snapshot rect, in view points. WebKit's CSS
/// viewport is the authority: with the default title bar it excludes the
/// safe-area inset (use the safe-area size), while an Overlay title bar puts
/// page content under the traffic lights, so the CSS viewport spans the whole
/// view (use the full bounds). Picking the safe-area size there cropped the
/// bottom inset off a full-height page (1200x800 viewport -> 2400x1536).
#[cfg_attr(
    not(all(feature = "native-screenshot", target_os = "macos")),
    allow(dead_code)
)]
pub(crate) fn webview_snapshot_extent(
    bounds: (f64, f64),
    safe_area: Option<(f64, f64)>,
    css_viewport: (f64, f64),
) -> (f64, f64) {
    let fits = |size: (f64, f64)| {
        (size.0 - css_viewport.0).abs() <= 1.0 && (size.1 - css_viewport.1).abs() <= 1.0
    };
    match safe_area {
        Some(safe) if fits(safe) => safe,
        _ if fits(bounds) => bounds,
        Some(safe) => safe,
        None => bounds,
    }
}

/// macOS windows with a full-size content view report identical inner and
/// outer bounds while WKWebView insets its layout viewport below the title
/// bar. The page then occupies the bottom of the client frame at full width;
/// the top band is window chrome, never page pixels. Other platforms report a
/// client area that already excludes decorations.
#[cfg_attr(not(feature = "xcap"), allow(dead_code))]
fn title_bar_inset(image: (u32, u32), expected: (u32, u32)) -> Option<u32> {
    const MAX_TITLE_BAR_PX: u32 = 160;
    if !cfg!(target_os = "macos") || image.0.abs_diff(expected.0) > 1 || image.1 <= expected.1 {
        return None;
    }
    let inset = image.1 - expected.1;
    (inset <= MAX_TITLE_BAR_PX).then_some(inset)
}

/// Where the legacy full-window capture was cropped to, in image pixels.
#[cfg_attr(not(feature = "xcap"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ViewportCrop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// `css_viewport` (proved against the page's CSS viewport),
    /// `client_area` (window decorations removed, viewport unverified) or
    /// `uncropped` (the whole window, possibly with its title bar).
    pub basis: &'static str,
}

#[cfg_attr(not(feature = "xcap"), allow(dead_code))]
impl ViewportCrop {
    pub(crate) fn report(&self, image: (u32, u32)) -> Value {
        let cropped = (self.x, self.y, self.width, self.height) != (0, 0, image.0, image.1);
        json!({
            "cropped": cropped,
            "basis": self.basis,
            "rectPx": {"x": self.x, "y": self.y, "width": self.width, "height": self.height},
            "windowPx": {"width": image.0, "height": image.1},
        })
    }

    /// A warning unless the crop was proved against the page viewport. A
    /// page still loading cannot report its viewport, so a window whose
    /// client area is the whole frame (Inter: a full-size content view
    /// during load) comes back uncropped and the warning says so plainly.
    pub(crate) fn warning(&self, image: (u32, u32)) -> Option<Value> {
        let cropped = (self.x, self.y, self.width, self.height) != (0, 0, image.0, image.1);
        let message = match (self.basis, cropped) {
            ("css_viewport", _) => return None,
            ("client_area", true) => {
                "native window capture was cropped to the window's client area, but the page viewport could not be read (the page may still be loading), so a title bar band may remain; retake after the page loads for a viewport-cropped image"
            }
            _ => {
                "native window capture is NOT cropped to the webview viewport (the page viewport could not be read or did not match, e.g. while the page is still loading); it is the whole window and may include the title bar; retake after the page loads for a viewport-cropped image"
            }
        };
        Some(json!({
            "code": "viewport_crop_unverified",
            "message": message,
            "basis": self.basis,
            "cropped": cropped,
        }))
    }
}

/// Crop for a legacy whole-window (xcap) frame: strip the window
/// decorations when the frame is the outer window, then a macOS title-bar
/// band when the page's CSS viewport (`expected`, device px) proves one. It
/// never fails: an unprovable crop keeps more pixels and says so in `basis`.
#[cfg_attr(not(feature = "xcap"), allow(dead_code))]
pub(crate) fn legacy_viewport_crop(
    image: (u32, u32),
    outer_size: (u32, u32),
    client_offset: Option<(i32, i32)>,
    inner_size: (u32, u32),
    expected: Option<(u32, u32)>,
) -> ViewportCrop {
    let mut crop = ViewportCrop {
        x: 0,
        y: 0,
        width: image.0,
        height: image.1,
        basis: "uncropped",
    };
    if image == outer_size
        && let Some((dx, dy)) = client_offset
        && dx >= 0
        && dy >= 0
        && dx as u64 + u64::from(inner_size.0) <= u64::from(image.0)
        && dy as u64 + u64::from(inner_size.1) <= u64::from(image.1)
        && inner_size.0 > 0
        && inner_size.1 > 0
    {
        crop = ViewportCrop {
            x: dx as u32,
            y: dy as u32,
            width: inner_size.0,
            height: inner_size.1,
            basis: "client_area",
        };
    } else if image == inner_size {
        crop.basis = "client_area";
    }
    if crop.basis != "client_area" {
        return crop;
    }
    let Some(expected) = expected else {
        return crop;
    };
    if let Some(top) = title_bar_inset((crop.width, crop.height), expected) {
        crop.y += top;
        crop.height = expected.1;
        crop.basis = "css_viewport";
    } else if crop.width.abs_diff(expected.0) <= 1 && crop.height.abs_diff(expected.1) <= 1 {
        crop.basis = "css_viewport";
    }
    crop
}

async fn process_frame(
    frame: RawFrame,
    probe: Probe,
    target: Option<RectCss>,
    max_width: Option<u32>,
) -> Result<(Vec<u8>, Geometry, u32, u32, Value), String> {
    #[cfg(feature = "capture-codec")]
    {
        let permit = CODECS
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "capture_service_closed")?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            pixels::protect(frame, &probe, target, max_width)
        })
        .await
        .map_err(|_| "capture_worker_failed".to_string())?
    }
    #[cfg(not(feature = "capture-codec"))]
    {
        let _ = (frame, probe, target, max_width);
        Err("capture_backend_unavailable: capture-codec feature".into())
    }
}

#[cfg(test)]
mod tests;
