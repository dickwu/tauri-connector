//! The plain `screenshot` command. It needs no token, keeps nothing in memory,
//! and where the pipeline delivers no image it still takes a bare picture of
//! the window.

use super::annotate::Refs;
use super::app::App;
use super::page::{Host, Target, hidden_warning};
use super::pipeline::{Output, Progress, Request, Shot, capture, render};
use super::window::WindowFrame;
use super::{CaptureError, CaptureSource, Probe, Viewport, known_format};
use crate::artifacts::save_screenshot_file;
use crate::bridge::Bridge;
use crate::protocol::Response;
use crate::state::PluginState;
use base64::Engine;
use connector_client::screen::{SCREEN_LOCKED, locked_note, while_unlocked};
use serde_json::{Value, json};
use std::future::Future;
use std::time::Duration;
use tokio::time::Instant;

const TIMEOUT: Duration = Duration::from_secs(15);
/// A page that is loading, or does not answer, for longer than this gets a
/// bare picture of its window instead.
const PAGE_WAIT: Duration = Duration::from_secs(5);
const WINDOW_WAIT: Duration = Duration::from_secs(5);
/// What the wire format fills in for a client that names no quality.
const DEFAULT_QUALITY: u8 = 80;

/// The caller holds the window's lease.
#[allow(clippy::too_many_arguments)]
pub async fn screenshot(
    id: &str,
    format: &str,
    quality: u8,
    max_width: Option<u32>,
    window_id: &str,
    bridge: &Bridge,
    app: Option<&tauri::AppHandle>,
    state: &PluginState,
    save: bool,
    output_dir: Option<&str>,
    name_hint: Option<&str>,
    _overwrite: bool,
    selector: Option<&str>,
    annotate: bool,
    max_bytes: Option<u64>,
) -> Response {
    if let Some(note) = locked_note() {
        return Response::not_dispatched(id.into(), SCREEN_LOCKED, note);
    }
    let work = async {
        let output = output(format, quality, max_width, max_bytes)?;
        let target = match selector {
            Some(selector) if selector.trim().is_empty() => {
                return Err(CaptureError::invalid("selector must not be empty"));
            }
            Some(selector) => Target::by_selector(state, window_id, selector).await?,
            None => Target::Viewport,
        };
        let app = app.ok_or_else(|| {
            CaptureError::new("app_unavailable", "the application handle is unavailable")
        })?;
        let host = App {
            app,
            bridge,
            window_id,
        };
        host.window()?;
        let refs = if annotate {
            let until = Instant::now() + PAGE_WAIT;
            Some(Refs::load(window_id, until, bridge, state).await?)
        } else {
            None
        };
        let window = host.client_area().await;
        let now = Instant::now();
        let request = Request {
            source: CaptureSource::Auto,
            target,
            labels: refs.as_ref().map(Refs::question),
            output,
            context: None,
            window,
            deadline: now + TIMEOUT,
            page_deadline: now + PAGE_WAIT,
        };
        take(&host, &request, selector, refs.as_ref(), |page| {
            host.window_frame(page, WINDOW_WAIT)
        })
        .await
    };
    // On the heap: the future of every command has room for the largest one.
    let (mut result, bytes) = match unlocked(Box::pin(work)).await {
        Ok(taken) => taken,
        Err(error) => return Response::outcome_error(id.into(), error.into_outcome()),
    };
    if save {
        let saved = save_screenshot_file(
            &bytes, &result, output_dir, name_hint, selector, window_id, state,
        )
        .await;
        match saved {
            Ok(artifact) => result["artifact"] = artifact,
            Err(message) => {
                result["saveWarning"] = json!({"code": "artifact_save_failed", "message": message});
            }
        }
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    result["base64"] = Value::String(encoded);
    Response::success(id.into(), result)
}

/// Runs a capture only for as long as the screen shows anything.
async fn unlocked<T>(
    work: impl Future<Output = Result<T, CaptureError>>,
) -> Result<T, CaptureError> {
    let done = while_unlocked(work).await;
    done.unwrap_or_else(|note| Err(CaptureError::new(SCREEN_LOCKED, note)))
}

fn output(
    format: &str,
    quality: u8,
    max_width: Option<u32>,
    max_bytes: Option<u64>,
) -> Result<Output, CaptureError> {
    let format = known_format(format.into()).map_err(CaptureError::invalid)?;
    if max_bytes == Some(0) {
        return Err(CaptureError::invalid("max_bytes must be at least 1"));
    }
    Ok(Output {
        max_width: max_width.filter(|width| *width > 0),
        // Only JPEG has a quality; a default is nothing to warn about.
        quality: Some(quality.clamp(1, 100))
            .filter(|quality| format != "webp" || *quality != DEFAULT_QUALITY),
        format: Some(format),
        max_bytes,
    })
}

/// The image and what is known about it. `window` takes the bare picture, cut
/// down to a page of the given size.
async fn take<F>(
    host: &impl Host,
    request: &Request,
    selector: Option<&str>,
    refs: Option<&Refs>,
    window: impl FnOnce(Option<Viewport>) -> F,
) -> Result<(Value, Vec<u8>), CaptureError>
where
    F: Future<Output = Result<WindowFrame, CaptureError>>,
{
    let mut progress = Progress::default();
    let error = match capture(host, request, &mut progress).await {
        Ok(shot) => {
            let mut result = describe(&shot, selector);
            if let Some(refs) = refs {
                refs.report(&shot, &mut result);
            }
            return Ok((result, shot.image.bytes));
        }
        Err(error) => error,
    };
    // A picture of the window shows neither one element nor any labels.
    let whole = matches!(request.target, Target::Viewport) && request.labels.is_none();
    if !whole
        || error.refuses_request()
        || matches!(error.code.as_str(), SCREEN_LOCKED | "redaction_unavailable")
    {
        return Err(error);
    }
    let page = progress.viewport.take();
    let bare = async { bare(window(page).await?, &request.output, &error).await };
    bare.await.map_err(|second| CaptureError {
        message: format!(
            "{}; a picture of the whole window failed as well: {second}",
            error.message
        ),
        ..error
    })
}

/// The keys released clients read, and what the pipeline found out.
fn describe(shot: &Shot, selector: Option<&str>) -> Value {
    let mut result = json!({
        "mimeType": shot.image.mime_type, "width": shot.image.width, "height": shot.image.height,
        "method": match shot.source {
            CaptureSource::WindowNative => "xcap",
            CaptureSource::DomRendering => "snapdom",
            _ => "webview_native",
        },
        "captureSource": shot.source,
        "devicePixelRatio": shot.look.viewport.device_pixel_ratio,
        "pipeline": "inspection", "pipelineReason": null,
    });
    let mut report = shot.report();
    for key in [
        "viewport",
        "geometry",
        "viewportCrop",
        "redaction",
        "consistency",
        "downscale",
        "fallbacks",
        "fallback",
        "warnings",
        "matchCount",
    ] {
        if !report[key].is_null() {
            result[key] = report[key].take();
        }
    }
    if let Some(selector) = selector {
        result["captureKind"] = json!("element");
        result["selector"] = json!(selector);
        result["rectCssPx"] = json!(shot.look.target);
    }
    result
}

/// A picture of the window in which nothing is blacked out, because the page
/// did not say where.
async fn bare(
    window: WindowFrame,
    output: &Output,
    why: &CaptureError,
) -> Result<(Value, Vec<u8>), CaptureError> {
    let WindowFrame {
        frame,
        crop,
        window_px,
    } = window;
    let viewport = Viewport {
        width_css: crop.width.into(),
        height_css: crop.height.into(),
        device_pixel_ratio: 1.0,
        visual_scale: 1.0,
        offset_left: 0.0,
        offset_top: 0.0,
    };
    let probe = Probe::new(viewport, Vec::new());
    let mut image = render(frame, probe, None, &[], output).await?;
    let mut warnings = vec![json!({
        "code": "legacy_renderer",
        "message": format!("the page could not be captured the usual way ({why}); this is a plain picture of its window, in which password fields and marked elements are not blacked out"),
    })];
    warnings.extend(crop.warning(window_px));
    let hidden = (why.code == "window_not_visible").then_some("hidden");
    warnings.extend(hidden_warning(hidden, image.uniform));
    warnings.append(&mut image.warnings);
    let result = json!({
        "mimeType": image.mime_type, "width": image.width, "height": image.height,
        "method": "xcap", "captureSource": "window_native",
        "viewportCrop": crop.report(window_px), "downscale": image.downscale,
        "warnings": warnings,
        "pipeline": "legacy", "pipelineReason": why.to_string(),
    });
    Ok((result, image.bytes))
}

#[cfg(test)]
mod tests {
    use super::super::fake::{Fake, Taken};
    use super::*;
    use connector_client::screen::force_screen_locked;

    fn request(target: Target) -> Request {
        let now = Instant::now();
        Request {
            source: CaptureSource::Auto,
            target,
            labels: None,
            output: output("png", 80, None, None).unwrap(),
            context: None,
            window: None,
            deadline: now + Duration::from_secs(5),
            page_deadline: now + Duration::from_millis(300),
        }
    }

    fn element() -> Target {
        Target::Selector("#t".into())
    }

    async fn no_window(_page: Option<Viewport>) -> Result<WindowFrame, CaptureError> {
        panic!("a picture of the window is of no use here");
    }

    /// The reply to a request that is over before an application is needed.
    async fn reply(locked: bool, format: &str, selector: Option<&str>) -> Value {
        let (bridge, mut page) = crate::bridge::test_queued_bridge().await;
        let dir = std::env::temp_dir().join(format!("connector-shot-{}", uuid::Uuid::new_v4()));
        let state = PluginState::new(dir.clone()).unwrap();
        force_screen_locked(Some(Some(locked)));
        let response = screenshot(
            "shot", format, 80, None, "main", &bridge, None, &state, false, None, None, false,
            selector, false, None,
        );
        let response = tokio::time::timeout(Duration::from_millis(500), response).await;
        force_screen_locked(None);
        let response = response.expect("there is nothing to wait for");
        assert!(!response.requires_quarantine());
        assert!(page.try_recv().is_err(), "the page was asked");
        drop(state);
        let _ = std::fs::remove_dir_all(dir);
        serde_json::to_value(&response).unwrap()
    }

    #[tokio::test]
    async fn screen_locked_refuses_legacy_screenshots_before_capture() {
        let reply = reply(true, "png", None).await;
        assert_eq!(reply["outcome"]["error"]["code"], "screen_locked");
        assert_eq!(reply["outcome"]["execution"], "not_dispatched");
        let text = reply["error"].as_str().unwrap();
        assert!(text.starts_with("screen_locked:"), "{text}");
    }

    #[tokio::test]
    async fn screen_locked_interrupts_a_pending_read_only_capture() {
        force_screen_locked(Some(Some(false)));
        let host = Fake::default().frames(|_| Taken::Hangs);
        let request = request(Target::Viewport);
        let capture = unlocked(take(&host, &request, None, None, no_window));
        let capture = tokio::time::timeout(Duration::from_millis(500), capture);
        let lock = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            force_screen_locked(Some(Some(true)));
        };
        let (result, ()) = tokio::join!(capture, lock);
        force_screen_locked(None);
        let error = result.expect("do not wait for a suspended screenshot");
        let outcome = error.unwrap_err().into_outcome();
        let response = Response::outcome_error("shot".into(), outcome);
        assert!(!response.requires_quarantine());
        let reply = serde_json::to_value(&response).unwrap();
        assert_eq!(reply["outcome"]["error"]["code"], "screen_locked");
        assert_eq!(reply["outcome"]["effect"], "none");
    }

    #[tokio::test]
    async fn a_request_that_cannot_work_is_refused_before_the_page_is_asked() {
        for (format, selector, code, execution) in [
            ("gif", None, "invalid_arguments", "not_dispatched"),
            ("png", Some(" "), "invalid_arguments", "not_dispatched"),
            ("png", Some("@e9"), "ref_not_cached", "not_dispatched"),
            ("png", Some("#a"), "app_unavailable", "failed"),
        ] {
            let reply = reply(false, format, selector).await;
            let outcome = &reply["outcome"];
            assert_eq!(outcome["error"]["code"], code, "{reply}");
            assert_eq!(outcome["execution"], execution, "{reply}");
        }
        assert!(output("png", 80, None, Some(0)).is_err());
        assert_eq!(output("png", 80, Some(0), None).unwrap().max_width, None);
        // Every request has a quality, but only a chosen one is a wish.
        let quality = |quality| output("webp", quality, None, None).unwrap().quality;
        assert_eq!((quality(80), quality(90)), (None, Some(90)));
    }

    #[tokio::test]
    async fn an_error_about_the_request_is_not_covered_up_by_a_picture_of_the_window() {
        let answering = |code: &'static str| {
            Fake::page(move |_, _| json!({"error": {"code": code, "message": "no"}}))
        };
        let labelled = || {
            let labels = Some(json!([]));
            let target = Target::Viewport;
            Request {
                labels,
                ..request(target)
            }
        };
        for (request, code) in [
            (request(element()), "page_not_ready"),
            (request(element()), "stale_ref"),
            (request(element()), "target_not_found"),
            (labelled(), "page_not_ready"),
            (request(Target::Viewport), "redaction_unavailable"),
        ] {
            let error = take(&answering(code), &request, None, None, no_window).await;
            assert_eq!(error.unwrap_err().code, code);
        }
    }

    #[cfg(feature = "capture-codec")]
    #[tokio::test]
    async fn the_result_has_the_keys_released_clients_read() {
        for (source, method) in [
            (CaptureSource::WebviewNative, "webview_native"),
            (CaptureSource::WindowNative, "xcap"),
            (CaptureSource::DomRendering, "snapdom"),
        ] {
            let host = Fake::page(|_, _| json!({"renderer": true})).frames(move |asked| {
                if asked == source {
                    Taken::Page
                } else {
                    Taken::Fails("capture_failed: not this one")
                }
            });
            let request = request(Target::Viewport);
            let taken = take(&host, &request, None, None, no_window).await;
            let (result, bytes) = taken.unwrap();
            assert!(bytes.starts_with(b"\x89PNG"));
            let expected = json!({
                "mimeType": "image/png", "width": 80, "height": 60, "devicePixelRatio": 2.0,
                "method": method, "captureSource": source.name(),
                "pipeline": "inspection", "pipelineReason": null,
            });
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(result.get(key), Some(value), "{key} of {method}");
            }
            for key in [
                "viewport",
                "geometry",
                "viewportCrop",
                "redaction",
                "warnings",
            ] {
                assert!(result.get(key).is_some(), "{key} of {method}");
            }
            assert!(result.get("captureKind").is_none());
        }

        let rect = json!({"x": 10, "y": 5, "width": 20, "height": 10});
        let place = rect.clone();
        let host = Fake::page(move |_, _| json!({"target": place, "matchCount": 3}));
        let taken = take(&host, &request(element()), Some("#t"), None, no_window).await;
        let (result, _) = taken.unwrap();
        assert_eq!(result["captureKind"], "element");
        assert_eq!(result["selector"], "#t");
        assert_eq!(result["rectCssPx"]["width"], 20.0);
        assert_eq!(
            (&result["width"], &result["matchCount"]),
            (&json!(40), &json!(3))
        );
    }

    #[cfg(feature = "capture-codec")]
    #[tokio::test]
    async fn a_page_that_cannot_be_captured_leaves_a_bare_picture_of_its_window() {
        use super::super::fake::picture;
        use super::super::window::ViewportCrop;
        // The title bar goes when the page has told its size.
        let window = |page: Option<Viewport>| async move {
            let (y, height, basis) = match page {
                Some(_) => (30, 60, "css_viewport"),
                None => (0, 90, "client_area"),
            };
            let crop = ViewportCrop {
                y,
                basis,
                ..ViewportCrop::whole(80, height)
            };
            Ok(WindowFrame {
                frame: picture(80, height, |x, _| [x as u8, 0, 0, 255]),
                crop,
                window_px: (80, 90),
            })
        };
        let hidden = || Fake::page(|_, _| json!({"frame": false, "visibility": "hidden"}));
        let loading = Fake::answering(|_, _| Err("page_navigating: elsewhere soon".into()));
        for (host, height, reason, warnings) in [
            (
                hidden(),
                60,
                "window_not_visible: ",
                ["legacy_renderer", "page_hidden"],
            ),
            (
                loading,
                90,
                "page_navigating: ",
                ["legacy_renderer", "viewport_crop_unverified"],
            ),
        ] {
            let request = request(Target::Viewport);
            let (result, bytes) = take(&host, &request, None, None, window).await.unwrap();
            assert!(bytes.starts_with(b"\x89PNG"));
            assert_eq!(result["pipeline"], "legacy");
            let why = result["pipelineReason"].as_str().unwrap();
            assert!(why.starts_with(reason), "{why}");
            assert_eq!(result["method"], "xcap");
            assert_eq!(result["captureSource"], "window_native");
            assert_eq!(
                (&result["width"], &result["height"]),
                (&json!(80), &json!(height))
            );
            let codes = result["warnings"].as_array().unwrap().iter();
            let codes: Vec<_> = codes.map(|warning| &warning["code"]).collect();
            assert_eq!(codes, warnings);
            // Nothing was blacked out, so nothing may say so.
            assert!(result.get("redaction").is_none());
        }

        let minimized = |_| async { Err("window_not_visible: minimized".into()) };
        let request = request(Target::Viewport);
        let error = take(&hidden(), &request, None, None, minimized).await;
        let error = error.unwrap_err();
        assert_eq!(error.code, "window_not_visible");
        for part in [
            "windows focus",
            "failed as well: window_not_visible: minimized",
        ] {
            assert!(error.message.contains(part), "{error}");
        }
    }
}
