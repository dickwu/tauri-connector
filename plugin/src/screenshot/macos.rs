//! WKWebView callbacks stay on the AppKit loop; only immutable images and
//! owned bytes cross threads.
use super::{
    Callback, MAX_RAW_BYTES, PixelOrder, RawFrame, callback_pending, check_dimensions,
    finish_callback,
};
use block2::RcBlock;
use objc2::{MainThreadMarker, runtime::NSObjectProtocol, sel};
use objc2_app_kit::NSImage;
use objc2_core_graphics::{CGDataProvider, CGImage};
use objc2_foundation::NSError;
use objc2_web_kit::{WKSnapshotConfiguration, WKWebView};

pub(super) fn schedule(
    window: &tauri::WebviewWindow,
    css_viewport: (f64, f64),
    callback: Callback,
) -> Result<(), String> {
    window
        .with_webview(move |platform| {
            if !callback_pending(&callback) {
                return;
            }
            // SAFETY: with_webview invokes on the UI thread and supplies this
            // retained live WKWebView. No borrowed pointer escapes this closure.
            let webview = unsafe { &*(platform.inner() as *const WKWebView) };
            let Some(main_thread) = MainThreadMarker::new() else {
                finish_callback(
                    &callback,
                    Err("capture_failed: snapshot outside AppKit thread".into()),
                );
                return;
            };
            // Modern macOS can extend WKWebView bounds under the title bar while
            // WebKit's CSS viewport excludes its safe-area inset. Crop in native
            // view coordinates, never infer a hardcoded title-bar pixel offset.
            let bounds = webview.bounds();
            let mut region = bounds;
            // WK's snapshot raster starts at content origin, even when the
            // containing NSView extends under a title bar. Its default extent
            // still uses the larger view bounds. Preserve the content origin;
            // applying safeAreaRect's origin again would crop the first
            // content rows (native marker-tested). The extent is whichever of
            // the safe area or full bounds matches the CSS viewport, so an
            // Overlay title bar (page under the traffic lights) keeps its
            // full height.
            let safe = webview
                .respondsToSelector(sel!(safeAreaRect))
                .then(|| webview.safeAreaRect().size)
                .map(|size| (size.width, size.height));
            let (width, height) = super::webview_snapshot_extent(
                (bounds.size.width, bounds.size.height),
                safe,
                css_viewport,
            );
            region.size.width = width;
            region.size.height = height;
            // SAFETY: configuration and view are used on their owning AppKit
            // thread; safeAreaRect is a native region within these view bounds.
            let configuration = unsafe { WKSnapshotConfiguration::new(main_thread) };
            unsafe { configuration.setRect(region) };
            // A view that is still loading is not refused: it may be waiting for
            // an image that never comes. The caller has asked the document.
            let handler = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
                if !callback_pending(&callback) {
                    return;
                }
                let image = if !error.is_null() {
                    Err("capture_failed: WKWebView snapshot error")
                } else if image.is_null() {
                    Err("capture_failed: WKWebView returned no image")
                } else {
                    // SAFETY: WebKit retains its image for the callback, which
                    // runs on the AppKit thread. The null rect and absent
                    // context/hints request its intrinsic representation.
                    unsafe {
                        (*image).CGImageForProposedRect_context_hints(
                            std::ptr::null_mut(),
                            None,
                            None,
                        )
                    }
                    .ok_or("capture_failed: snapshot has no CGImage")
                };
                match image {
                    // Core Graphics may have to produce the pixels of a 6K
                    // frame first, which would stall the app. A CGImage is
                    // immutable and readable from any thread.
                    Ok(image) => {
                        let callback = callback.clone();
                        tauri::async_runtime::spawn_blocking(move || {
                            finish_callback(&callback, copy_bitmap(&image));
                        });
                    }
                    Err(error) => finish_callback(&callback, Err(error.into())),
                }
            });
            // SAFETY: WebKit copies the block until completion. Native region
            // selection does not focus, restore, resize or scroll the window.
            unsafe {
                webview
                    .takeSnapshotWithConfiguration_completionHandler(Some(&configuration), &handler)
            };
        })
        .map_err(|_| "capture_failed: scheduling WKWebView snapshot".into())
}

/// The pixels of an image, read where Core Graphics has them: a frame of a 6K
/// window is 80 MB. Generic because the crate that names the type of the data is
/// not a dependency.
struct ImagePixels<T>(T, fn(&T) -> &[u8]);

// SAFETY: only `copy_bitmap` makes one, of data that is never written to and
// whose reference count is atomic.
unsafe impl<T> Send for ImagePixels<T> {}

impl<T> AsRef<[u8]> for ImagePixels<T> {
    fn as_ref(&self) -> &[u8] {
        (self.1)(&self.0)
    }
}

fn copy_bitmap(image: &CGImage) -> Result<RawFrame, String> {
    let image = Some(image);
    let width = u32::try_from(CGImage::width(image)).map_err(|_| "capture_budget_exceeded")?;
    let height = u32::try_from(CGImage::height(image)).map_err(|_| "capture_budget_exceeded")?;
    check_dimensions(width, height)?;
    let stride = CGImage::bytes_per_row(image);
    if stride
        .checked_mul(height as usize)
        .is_none_or(|size| size > MAX_RAW_BYTES)
        || CGImage::bits_per_component(image) != 8
        || CGImage::bits_per_pixel(image) != 32
    {
        return Err("capture_format_unsupported: bounded 8-bit RGBA snapshot required".into());
    }
    let info = CGImage::bitmap_info(image).0;
    if info & 0x100 != 0 {
        return Err("capture_format_unsupported: floating components".into());
    }
    let alpha = CGImage::alpha_info(image).0;
    let order = match (info & 0x7000, alpha) {
        (0x2000, 2 | 4 | 6) => PixelOrder::Bgra,
        (0x2000, 1 | 3 | 5) => PixelOrder::Abgr,
        (0 | 0x4000, 2 | 4 | 6) => PixelOrder::Argb,
        (0 | 0x4000, 1 | 3 | 5) => PixelOrder::Rgba,
        _ => return Err("capture_format_unsupported: pixel channel order".into()),
    };
    let provider = CGImage::data_provider(image).ok_or("capture_failed: no image provider")?;
    let data = CGDataProvider::data(Some(&provider)).ok_or("capture_failed: no image data")?;
    if data.len() > MAX_RAW_BYTES {
        return Err("capture_budget_exceeded: native bytes".into());
    }
    // SAFETY: the data belongs to an immutable image, so nothing changes it.
    let pixels = ImagePixels(data, |data| unsafe { data.as_bytes_unchecked() });
    Ok(RawFrame::Bitmap {
        bytes: pixels.into(),
        width,
        height,
        stride,
        order,
        premultiplied: alpha == 1 || alpha == 2,
        opaque: alpha == 5 || alpha == 6,
    })
}
