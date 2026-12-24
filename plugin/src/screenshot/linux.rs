//! WebKitGTK visible snapshots; the finished Cairo surface leaves its loop as it
//! is, without a copy of its pixels.
use super::{
    Callback, MAX_RAW_BYTES, PixelOrder, RawFrame, callback_pending, check_dimensions,
    finish_callback,
};
use webkit2gtk::{SnapshotOptions, SnapshotRegion, WebViewExt};

pub(super) fn schedule(window: &tauri::WebviewWindow, callback: Callback) -> Result<(), String> {
    window
        .with_webview(move |platform| {
            if !callback_pending(&callback) {
                return;
            }
            // A view that is still loading is not refused: it may be waiting for
            // an image that never comes. The caller has asked the document.
            platform.inner().snapshot(
                SnapshotRegion::Visible,
                SnapshotOptions::NONE,
                None::<&gio::Cancellable>,
                move |result| {
                    if !callback_pending(&callback) {
                        return;
                    }
                    let frame = result
                        .map_err(|_| "capture_failed: WebKitGTK snapshot".to_string())
                        .and_then(|surface| {
                            let surface = cairo::ImageSurface::try_from(surface).map_err(
                                |_| "capture_format_unsupported: Cairo non-image surface",
                            )?;
                            let width = u32::try_from(surface.width())
                                .map_err(|_| "capture_budget_exceeded")?;
                            let height = u32::try_from(surface.height())
                                .map_err(|_| "capture_budget_exceeded")?;
                            check_dimensions(width, height)?;
                            let stride = usize::try_from(surface.stride())
                                .map_err(|_| "capture_budget_exceeded")?;
                            if stride
                                .checked_mul(height as usize)
                                .is_none_or(|size| size > MAX_RAW_BYTES)
                            {
                                return Err("capture_budget_exceeded: Cairo bytes".into());
                            }
                            let format = surface.format();
                            if !matches!(format, cairo::Format::ARgb32 | cairo::Format::Rgb24) {
                                return Err("capture_format_unsupported: Cairo format".into());
                            }
                            let pixels = surface
                                .take_data()
                                .map_err(|_| "capture_failed: Cairo buffer borrowed")?;
                            Ok(RawFrame::Bitmap {
                                bytes: pixels.into(),
                                width,
                                height,
                                stride,
                                order: if cfg!(target_endian = "little") {
                                    PixelOrder::Bgra
                                } else {
                                    PixelOrder::Argb
                                },
                                premultiplied: format == cairo::Format::ARgb32,
                                opaque: format == cairo::Format::Rgb24,
                            })
                        });
                    finish_callback(&callback, frame);
                },
            );
        })
        .map_err(|_| "capture_failed: scheduling WebKitGTK snapshot".into())
}
