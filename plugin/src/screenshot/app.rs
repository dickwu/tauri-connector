//! The running application, as a capture needs it.

use super::page::Host;
use super::window::{ViewportCrop, WindowFrame, page_px};
use super::{CaptureError, CaptureSource, RawFrame, Viewport};
use crate::bridge::Bridge;
use serde_json::Value;
use std::time::Duration;
use tauri::Manager;

/// A native call that takes this long is not going to complete.
#[cfg_attr(
    not(any(
        feature = "native-screenshot",
        all(feature = "xcap", not(target_os = "windows"))
    )),
    allow(dead_code)
)]
const STUCK: Duration = Duration::from_secs(30);

const WEBVIEW_NATIVE: bool = cfg!(all(
    feature = "native-screenshot",
    any(
        target_os = "macos",
        target_os = "windows",
        target_os = "linux"
    )
));

/// xcap leaves out the windows of its own process on Windows.
const WINDOW_NATIVE: bool = cfg!(all(feature = "xcap", not(target_os = "windows")));

pub(super) struct App<'a> {
    pub app: &'a tauri::AppHandle,
    pub bridge: &'a Bridge,
    pub window_id: &'a str,
}

impl App<'_> {
    pub(super) fn window(&self) -> Result<tauri::WebviewWindow, CaptureError> {
        self.app.get_webview_window(self.window_id).ok_or_else(|| {
            let message = format!("this app has no window labelled '{}'", self.window_id);
            CaptureError::new("window_not_found", message)
        })
    }

    /// The window's inner size in device pixels, which a settled page fills if
    /// it is the only one there. The UI thread has to answer; a busy one is not
    /// worth waiting for.
    pub(super) async fn client_area(&self) -> Option<(u32, u32)> {
        let window = self.window().ok()?;
        let size = tokio::task::spawn_blocking(move || {
            let size = window.inner_size().ok()?;
            (size.width > 0 && size.height > 0).then_some((size.width, size.height))
        });
        let answer = tokio::time::timeout(Duration::from_millis(500), size).await;
        answer.ok()?.ok()?
    }

    /// The window as the system composes it, cut down to a page of this size
    /// as far as that can be told.
    pub(super) async fn window_frame(
        &self,
        page: Option<Viewport>,
        limit: Duration,
    ) -> Result<WindowFrame, CaptureError> {
        let window = self.window()?;
        #[cfg(all(feature = "xcap", not(target_os = "windows")))]
        {
            use super::native::{Slots, finish_callback};
            static WINDOWS: Slots<WindowFrame> = Slots::new(2, STUCK);
            WINDOWS
                .call("the window capture", limit, |callback| {
                    tokio::task::spawn_blocking(move || {
                        let taken = super::window::capture(&window, page.as_ref());
                        finish_callback(&callback, taken);
                    });
                    Ok(())
                })
                .await
        }
        #[cfg(not(all(feature = "xcap", not(target_os = "windows"))))]
        {
            let _ = (window, page, limit);
            let why = if cfg!(target_os = "windows") {
                "capture_backend_unavailable: there is no window_native on Windows, because xcap leaves out the windows of its own process; use --source webview_native"
            } else {
                "capture_backend_unavailable: window_native needs the plugin's xcap feature (enabled by default; restore default features or use --source webview_native)"
            };
            Err(why.into())
        }
    }

    async fn webview_frame(
        &self,
        viewport: &Viewport,
        limit: Duration,
    ) -> Result<RawFrame, CaptureError> {
        let window = self.window()?;
        let size = (viewport.width_css, viewport.height_css);
        #[cfg(all(
            feature = "native-screenshot",
            any(target_os = "macos", target_os = "windows", target_os = "linux")
        ))]
        {
            static SNAPSHOTS: super::native::Slots<RawFrame> = super::native::Slots::new(2, STUCK);
            SNAPSHOTS
                .call("the WebView snapshot", limit, |callback| {
                    #[cfg(target_os = "macos")]
                    return super::macos::schedule(&window, size, callback);
                    // Only WKWebView has to be told where the page is.
                    #[cfg(not(target_os = "macos"))]
                    let _ = size;
                    #[cfg(target_os = "windows")]
                    return super::windows::schedule(&window, callback);
                    #[cfg(target_os = "linux")]
                    return super::linux::schedule(&window, callback);
                })
                .await
        }
        #[cfg(not(all(
            feature = "native-screenshot",
            any(target_os = "macos", target_os = "windows", target_os = "linux")
        )))]
        {
            let _ = (window, size, limit);
            Err("capture_backend_unavailable: webview_native needs the plugin's native-screenshot feature, on macOS, Windows or Linux".into())
        }
    }
}

impl Host for App<'_> {
    async fn page(&self, question: Value, limit: Duration) -> Result<Value, CaptureError> {
        // The bridge would wait for a window that is not there yet.
        self.window()?;
        let id = uuid::Uuid::new_v4().to_string();
        let limit = limit.as_millis() as u64;
        self.bridge
            .execute_runtime(self.window_id, "geometry", question, limit, &id)
            .await
            .map_err(CaptureError::from)
    }

    fn supports(&self, source: CaptureSource) -> bool {
        match source {
            CaptureSource::WebviewNative => WEBVIEW_NATIVE,
            CaptureSource::WindowNative => WINDOW_NATIVE,
            _ => true,
        }
    }

    async fn frame(
        &self,
        source: CaptureSource,
        viewport: &Viewport,
        limit: Duration,
    ) -> Result<(RawFrame, Value), CaptureError> {
        let page = page_px(viewport);
        if source != CaptureSource::WindowNative {
            let frame = self.webview_frame(viewport, limit).await?;
            return Ok((frame, ViewportCrop::whole(page.0, page.1).report(page)));
        }
        let taken = self.window_frame(Some(viewport.clone()), limit).await?;
        if taken.crop.basis != "css_viewport" {
            // Nothing could be blacked out in the right place.
            return Err(CaptureError::new(
                "geometry_unknown",
                format!(
                    "the page ({}x{} px) could not be found in the picture of its window ({}x{} px); use --source webview_native",
                    page.0, page.1, taken.window_px.0, taken.window_px.1
                ),
            ));
        }
        Ok((taken.frame, taken.crop.report(taken.window_px)))
    }
}
