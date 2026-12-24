//! Native windows and app state: list, info, resize, focus, backend state.

use super::*;
use std::time::Duration;
use tauri::{LogicalSize, PhysicalSize};

pub async fn window_list(id: &str, app: Option<&tauri::AppHandle>) -> Response {
    let Some(app) = app else {
        return Response::error(id.to_string(), "App not initialized");
    };

    let mut windows = Vec::new();
    for (label, window) in app.webview_windows() {
        let url = crate::webview_url::current_async(&window, Duration::from_secs(2)).await;
        windows.push(serde_json::json!({
            "label": label,
            "title": window.title().unwrap_or_default(),
            "visible": window.is_visible().unwrap_or(false),
            "focused": window.is_focused().unwrap_or(false),
            "url": url.map(|u| u.to_string()).unwrap_or_default(),
        }));
    }

    Response::success(
        id.to_string(),
        serde_json::json!({
            "windows": windows,
            "totalCount": windows.len(),
        }),
    )
}

fn unknown_window(id: &str, window_id: &str, app: &tauri::AppHandle) -> Response {
    let mut open: Vec<String> = app.webview_windows().into_keys().collect();
    open.sort();
    Response::not_dispatched(
        id.to_string(),
        "invalid_arguments",
        format!(
            "Window '{window_id}' not found. Open windows: {}",
            open.join(", ")
        ),
    )
}

pub async fn window_info(id: &str, window_id: &str, app: Option<&tauri::AppHandle>) -> Response {
    let Some(app) = app else {
        return Response::error(id.to_string(), "App not initialized");
    };

    let Some(window) = app.get_webview_window(window_id) else {
        return unknown_window(id, window_id, app);
    };

    let size = window.inner_size().unwrap_or_default();
    let position = window.inner_position().unwrap_or_default();
    let mut info = serde_json::json!({
        "label": window_id,
        "title": window.title().unwrap_or_default(),
        // Physical pixels, unlike what `window_resize` takes.
        "width": size.width,
        "height": size.height,
        "x": position.x,
        "y": position.y,
        "visible": window.is_visible().unwrap_or(false),
        "focused": window.is_focused().unwrap_or(false),
        "minimized": window.is_minimized().unwrap_or(false),
        "maximized": window.is_maximized().unwrap_or(false),
        "fullscreen": window.is_fullscreen().unwrap_or(false),
    });
    add_sizes(&mut info, size, window.scale_factor().unwrap_or(1.0));
    Response::success(id.to_string(), info)
}

/// Report a window's content size in both units.
fn add_sizes(result: &mut serde_json::Value, size: PhysicalSize<u32>, scale_factor: f64) {
    result["scaleFactor"] = scale_factor.into();
    result["logicalSize"] = serde_json::json!(size.to_logical::<u32>(scale_factor));
    result["physicalSize"] = serde_json::json!(size);
}

pub async fn window_resize(
    id: &str,
    window_id: &str,
    width: Option<u32>,
    height: Option<u32>,
    app: Option<&tauri::AppHandle>,
) -> Response {
    let (Some(width @ 1..), Some(height @ 1..)) = (width, height) else {
        return Response::not_dispatched(
            id.to_string(),
            "invalid_arguments",
            "window resize needs both width and height, in logical pixels and above 0",
        );
    };
    let Some(app) = app else {
        return Response::error(id.to_string(), "App not initialized");
    };

    let Some(window) = app.get_webview_window(window_id) else {
        return unknown_window(id, window_id, app);
    };

    let requested = LogicalSize::new(width, height);
    if let Err(e) = window.set_size(requested) {
        return Response::error(id.to_string(), format!("Resize failed: {e}"));
    }
    // The UI thread applies the size later, and the window may refuse it.
    let scale_factor = window.scale_factor().unwrap_or(1.0);
    let mut size = PhysicalSize::default();
    poll_until(RESIZE_LIMIT, || {
        size = window.inner_size().unwrap_or_default();
        is_size(size.to_logical(scale_factor), requested)
    })
    .await;
    Response::success(id.to_string(), resize_result(requested, size, scale_factor))
}

const RESIZE_LIMIT: Duration = Duration::from_millis(500);

/// Equal apart from what rounding to physical pixels and back can change.
fn is_size(size: LogicalSize<u32>, requested: LogicalSize<u32>) -> bool {
    size.width.abs_diff(requested.width) <= 1 && size.height.abs_diff(requested.height) <= 1
}

/// `width` and `height` are the size the window has now, in the logical pixels
/// it was asked for.
fn resize_result(
    requested: LogicalSize<u32>,
    size: PhysicalSize<u32>,
    scale_factor: f64,
) -> serde_json::Value {
    let now: LogicalSize<u32> = size.to_logical(scale_factor);
    let resized = is_size(now, requested);
    let mut result = serde_json::json!({
        "resized": resized,
        "width": now.width,
        "height": now.height,
    });
    add_sizes(&mut result, size, scale_factor);
    if !resized {
        result["requested"] = serde_json::json!(requested);
        result["warnings"] = serde_json::json!([{
            "code": "size_not_applied",
            "message": format!(
                "The window is {}x{} logical pixels, not {}x{}. It may have size limits, not be resizable, or be maximized, fullscreen or tiled",
                now.width, now.height, requested.width, requested.height
            ),
        }]);
    }
    result
}

/// Ask `done` every 20 ms until it holds or `limit` has passed. Returns whether
/// it held.
async fn poll_until(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Unminimize, show and focus a window natively, then give the compositor a
/// moment to deliver a frame. Works while the page is hidden because it never
/// touches the webview. A window that reports the focus is raised as well,
/// because the focus alone does not prove that it is in front.
///
/// On macOS `set_focus` alone only makes the window key inside an inactive
/// app, so it stayed behind the frontmost app (R2 0.17.7). The app is
/// activated and the window ordered front on the main thread, then the whole
/// raise is repeated once if the window still is not focused.
pub(crate) async fn bring_window_to_front(window: &tauri::WebviewWindow) -> Result<(), String> {
    let focused = || window.is_focused().unwrap_or(false);
    let mut focus = Ok(());
    if raise_until_focused(|| focus = raise_once(window), focused, FOCUS_LIMIT).await {
        tokio::time::sleep(FRAME_SETTLE).await;
    }
    if let Some(bridge) = crate::BRIDGE_HANDLE.get() {
        bridge.window_changed(window.label());
    }
    focus
}

const FOCUS_LIMIT: Duration = Duration::from_millis(400);
const FOCUS_ATTEMPTS: usize = 2;
const FRAME_SETTLE: Duration = Duration::from_millis(100);

/// Run `raise` and wait up to `limit` for the focus, up to `FOCUS_ATTEMPTS`
/// times. Returns whether the window got it.
async fn raise_until_focused(
    mut raise: impl FnMut(),
    focused: impl Fn() -> bool,
    limit: Duration,
) -> bool {
    for _ in 0..FOCUS_ATTEMPTS {
        raise();
        if poll_until(limit, &focused).await {
            return true;
        }
    }
    false
}

fn raise_once(window: &tauri::WebviewWindow) -> Result<(), String> {
    // A hidden application (Cmd-H, or hidden by another tool) keeps its
    // windows ordered out even after window.show(); unhide it first.
    #[cfg(target_os = "macos")]
    {
        use tauri::Manager;
        let _ = window.app_handle().show();
    }
    let _ = window.unminimize();
    let _ = window.show();
    #[cfg(target_os = "macos")]
    activate_and_order_front(window);
    window.set_focus().map_err(|e| e.to_string())
}

/// `[NSApp activateIgnoringOtherApps:YES]` plus `makeKeyAndOrderFront:` and
/// `orderFrontRegardless` on the window, on the main thread.
#[cfg(target_os = "macos")]
fn activate_and_order_front(window: &tauri::WebviewWindow) {
    let ns_window = window.ns_window().ok().map(|ptr| ptr as usize);
    let _ = window.run_on_main_thread(move || {
        use objc2::msg_send;
        use objc2::runtime::{AnyClass, AnyObject, Bool};
        // SAFETY: AppKit messages sent on the main thread to the shared
        // application and to the live NSWindow Tauri handed out.
        unsafe {
            if let Some(class) = AnyClass::get(c"NSApplication") {
                let app: *mut AnyObject = msg_send![class, sharedApplication];
                if !app.is_null() {
                    let _: () = msg_send![app, activateIgnoringOtherApps: Bool::YES];
                }
            }
            if let Some(ptr) = ns_window.filter(|ptr| *ptr != 0) {
                let ns_window = ptr as *mut AnyObject;
                let _: () =
                    msg_send![ns_window, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
                let _: () = msg_send![ns_window, orderFrontRegardless];
            }
        }
    });
}

pub async fn window_focus(id: &str, window_id: &str, app: Option<&tauri::AppHandle>) -> Response {
    let Some(app) = app else {
        return Response::error(id.to_string(), "App not initialized");
    };
    let Some(window) = app.get_webview_window(window_id) else {
        return unknown_window(id, window_id, app);
    };
    let focus = bring_window_to_front(&window).await;
    let mut result = serde_json::json!({
        "windowId": window_id,
        "focused": window.is_focused().unwrap_or(false),
        "visible": window.is_visible().unwrap_or(false),
        "minimized": window.is_minimized().unwrap_or(false),
        "focusError": focus.err(),
        "note": "A locked or sleeping screen still renders no frames until it is unlocked",
    });
    warn_without_focus(&mut result);
    Response::success(id.to_string(), result)
}

/// A window can be raised and still not get the focus: the system decides.
fn warn_without_focus(result: &mut serde_json::Value) {
    if result["focused"] == true {
        return;
    }
    let message = connector_client::screen::locked_note().unwrap_or(
        "The window did not get the focus. Another window may cover it, so a screenshot of the screen can show the wrong window and typed keys can go elsewhere. Retry, or click the window yourself",
    );
    result["warnings"] = serde_json::json!([{
        "code": "focus_not_acquired",
        "message": message,
    }]);
}

pub async fn backend_state(id: &str, app: Option<&tauri::AppHandle>) -> Response {
    let Some(app) = app else {
        return Response::error(id.to_string(), "App not initialized");
    };

    let config = app.config();
    let windows: Vec<WindowEntry> = app
        .webview_windows()
        .iter()
        .map(|(label, window)| WindowEntry {
            label: label.clone(),
            title: window.title().unwrap_or_default(),
            visible: window.is_visible().unwrap_or(false),
            focused: window.is_focused().unwrap_or(false),
        })
        .collect();

    let state = BackendState {
        app: AppInfo {
            name: config.product_name.clone().unwrap_or_default(),
            identifier: config.identifier.clone(),
            version: config.version.clone().unwrap_or_default(),
        },
        tauri: TauriInfo {
            version: tauri::VERSION.to_string(),
        },
        environment: EnvInfo {
            debug: cfg!(debug_assertions),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        },
        windows,
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
    };

    match serde_json::to_value(state) {
        Ok(v) => Response::success(id.to_string(), v),
        Err(e) => Response::error(id.to_string(), format!("Serialization error: {e}")),
    }
}

pub(super) fn backend_state_value(app: &tauri::AppHandle) -> serde_json::Value {
    let package_info = app.package_info();
    serde_json::json!({
        "app": {
            "name": package_info.name,
            "version": package_info.version.to_string(),
        },
        "env": {
            "debug": cfg!(debug_assertions),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    #[tokio::test]
    async fn a_window_that_reports_the_focus_is_raised_once_without_a_wait() {
        let hour = Duration::from_secs(3600);
        let raised = Cell::new(0);
        let started = std::time::Instant::now();
        assert!(raise_until_focused(|| raised.set(raised.get() + 1), || true, hour).await);
        assert_eq!(raised.get(), 1);
        assert!(started.elapsed() < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn focus_is_raised_again_when_the_first_attempt_does_not_take() {
        let limit = Duration::from_millis(1);
        let raised = Cell::new(0);
        let raise = || raised.set(raised.get() + 1);
        assert!(raise_until_focused(raise, || raised.get() >= 2, limit).await);
        assert_eq!(raised.get(), 2);
        assert!(!raise_until_focused(raise, || false, limit).await);
        assert_eq!(raised.get(), 2 + FOCUS_ATTEMPTS);
    }

    #[test]
    fn a_window_without_the_focus_is_reported_with_a_warning() {
        use connector_client::screen::force_screen_locked;
        force_screen_locked(Some(Some(false)));
        let mut result = json!({"focused": true});
        warn_without_focus(&mut result);
        assert_eq!(result, json!({"focused": true}));
        let mut result = json!({"focused": false});
        warn_without_focus(&mut result);
        assert_eq!(result["warnings"][0]["code"], "focus_not_acquired");
        force_screen_locked(Some(Some(true)));
        warn_without_focus(&mut result);
        let message = result["warnings"][0]["message"].as_str().unwrap();
        assert!(message.contains("locked"), "{message}");
        force_screen_locked(None);
    }

    #[test]
    fn sizes_are_reported_in_both_units() {
        let mut info = json!({});
        add_sizes(&mut info, PhysicalSize::new(1600, 1200), 2.0);
        assert_eq!(
            info,
            json!({
                "scaleFactor": 2.0,
                "logicalSize": {"width": 800, "height": 600},
                "physicalSize": {"width": 1600, "height": 1200},
            })
        );
    }

    #[test]
    fn a_resize_reports_the_size_the_window_really_has() {
        let requested = LogicalSize::new(801, 600);
        // 801 logical pixels are 1001.25 physical ones.
        let taken = resize_result(requested, PhysicalSize::new(1001, 750), 1.25);
        assert_eq!(taken["resized"], true, "{taken}");
        assert_eq!(
            (&taken["width"], &taken["height"]),
            (&json!(801), &json!(600))
        );
        assert!(taken.get("warnings").is_none());

        let refused = resize_result(requested, PhysicalSize::new(2000, 1500), 2.0);
        assert_eq!(refused["resized"], false);
        assert_eq!(refused["width"], 1000);
        assert_eq!(refused["physicalSize"]["width"], 2000);
        assert_eq!(refused["requested"], json!({"width": 801, "height": 600}));
        assert_eq!(refused["warnings"][0]["code"], "size_not_applied");
    }

    #[tokio::test]
    async fn a_resize_without_a_usable_size_is_refused() {
        for (width, height) in [(None, Some(600)), (Some(800), None), (Some(0), Some(600))] {
            let response = window_resize("r", "main", width, height, None).await;
            let error = response.outcome.unwrap().error.unwrap();
            assert_eq!(error.code, "invalid_arguments");
            assert!(error.message.contains("logical pixels"), "{error}");
        }
    }
}
