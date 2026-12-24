//! The picture of a window as the system composes it, cut down to the page.

use super::{RawFrame, Viewport};
use serde_json::{Value, json};

const NOT_LISTED: &str = "window_not_visible: the system does not show this window; it may be hidden, minimized or on another desktop. Native Wayland windows are never listed and need --source webview_native";

/// Left, top, right and bottom edge of a window on the screen.
#[cfg(any(test, feature = "xcap"))]
type Edges = [f64; 4];

/// How far the edges the window manager reports may be from Tauri's.
#[cfg(any(test, all(feature = "xcap", target_os = "linux")))]
const TOLERANCE: f64 = 10.0;

/// A window of this app as the system lists it.
#[cfg(any(test, all(feature = "xcap", target_os = "linux")))]
struct Listed {
    title: String,
    edges: Option<Edges>,
}

/// Which listed window is the one at one of `places`. Its place decides,
/// because titles repeat and change. The title decides between windows at the
/// same place, and when none is there.
#[cfg(any(test, all(feature = "xcap", target_os = "linux")))]
fn find(listed: &[Listed], title: &str, places: &[Edges], tolerance: f64) -> Result<usize, String> {
    let distance = |edges: &Edges, place: &Edges| {
        let sides = edges.iter().zip(place);
        sides.map(|(a, b)| (a - b).abs()).fold(0.0, f64::max)
    };
    let off = |window: &Listed| {
        let edges = window.edges.iter();
        edges
            .flat_map(|edges| places.iter().map(|place| distance(edges, place)))
            .fold(f64::INFINITY, f64::min)
    };
    let nearest = listed.iter().map(off).fold(f64::INFINITY, f64::min);
    let there = nearest <= tolerance;
    let titled = |index: &usize| listed[*index].title == title;
    let mut found: Vec<usize> = (0..listed.len())
        .filter(|index| {
            if there {
                off(&listed[*index]) <= nearest + 1.0
            } else {
                titled(index)
            }
        })
        .collect();
    if found.len() > 1 && found.iter().any(titled) {
        found.retain(titled);
    }
    match found[..] {
        [index] => Ok(index),
        [] => Err(NOT_LISTED.into()),
        _ => Err(format!(
            "capture_target_ambiguous: {} windows of this app are at the same place with the same title; use --source webview_native",
            found.len()
        )),
    }
}

/// The listed window with the number AppKit has for this one. A window that is
/// not shown is not listed, and another one can have its title and place.
#[cfg(any(test, all(feature = "xcap", target_os = "macos")))]
fn numbered<T>(listed: Vec<T>, number: isize, id: impl Fn(&T) -> Option<u32>) -> Result<T, String> {
    let mut listed = listed.into_iter();
    listed
        .find(|window| id(window).is_some_and(|id| id as isize == number))
        .ok_or_else(|| NOT_LISTED.into())
}

/// A picture of the page, or as close to it as can be told.
pub(super) struct WindowFrame {
    pub frame: RawFrame,
    pub crop: ViewportCrop,
    /// Size of the whole window in the picture.
    pub window_px: (u32, u32),
}

/// Where the system says the window is, in points on macOS and in pixels
/// elsewhere.
#[cfg(all(feature = "xcap", not(target_os = "windows")))]
fn edges(window: &xcap::Window) -> Option<Edges> {
    let (x, y) = (f64::from(window.x().ok()?), f64::from(window.y().ok()?));
    let (width, height) = (window.width().ok()?, window.height().ok()?);
    Some([x, y, x + f64::from(width), y + f64::from(height)])
}

#[cfg(all(feature = "xcap", not(target_os = "windows")))]
fn all_listed() -> Result<Vec<xcap::Window>, String> {
    xcap::Window::all().map_err(|error| format!("capture_failed: listing windows: {error}"))
}

/// The window as the system lists it: AppKit knows the number it has there.
#[cfg(all(feature = "xcap", target_os = "macos"))]
fn listed(window: &tauri::WebviewWindow) -> Result<xcap::Window, String> {
    use objc2::{msg_send, runtime::AnyObject};
    let (tell, told) = std::sync::mpsc::channel();
    window
        .with_webview(move |platform| {
            let window = platform.ns_window().cast::<AnyObject>();
            // SAFETY: the live NSWindow of this webview, on the AppKit thread.
            let number: isize = unsafe { msg_send![window, windowNumber] };
            let _ = tell.send(number);
        })
        .map_err(|_| NOT_LISTED)?;
    let number = told.recv().map_err(|_| NOT_LISTED)?;
    numbered(all_listed()?, number, |listed| listed.id().ok())
}

/// The window as the window manager lists it, which GTK does not tell.
#[cfg(all(feature = "xcap", target_os = "linux"))]
fn listed(window: &tauri::WebviewWindow) -> Result<xcap::Window, String> {
    use tauri::{PhysicalPosition, PhysicalSize};
    // Another window can have the place and the title of one that is not shown.
    if matches!(window.is_visible(), Ok(false)) || matches!(window.is_minimized(), Ok(true)) {
        return Err(NOT_LISTED.into());
    }
    let place = |at: tauri::Result<PhysicalPosition<i32>>,
                 size: tauri::Result<PhysicalSize<u32>>| {
        let (at, size) = (at.ok()?.cast::<f64>(), size.ok()?.cast::<f64>());
        Some([at.x, at.y, at.x + size.width, at.y + size.height])
    };
    let places = [
        place(window.outer_position(), window.outer_size()),
        place(window.inner_position(), window.inner_size()),
    ];
    let places: Vec<Edges> = places.into_iter().flatten().collect();
    let mut own = all_listed()?;
    own.retain(|window| {
        let pid = window.pid();
        pid.is_ok_and(|pid| pid == std::process::id()) && !window.is_minimized().unwrap_or(false)
    });
    let described: Vec<Listed> = own
        .iter()
        .map(|window| Listed {
            title: window.title().unwrap_or_default(),
            edges: edges(window),
        })
        .collect();
    let tolerance = TOLERANCE * window.scale_factor().unwrap_or(1.0);
    let title = window.title().unwrap_or_default();
    find(&described, &title, &places, tolerance).map(|index| own.swap_remove(index))
}

/// Pixels of a window from its first kept one on.
#[cfg(all(feature = "xcap", not(target_os = "windows")))]
struct Rest(Vec<u8>, usize);

#[cfg(all(feature = "xcap", not(target_os = "windows")))]
impl AsRef<[u8]> for Rest {
    fn as_ref(&self) -> &[u8] {
        &self.0[self.1..]
    }
}

/// Takes the picture. Every question here goes to the UI thread or the window
/// server, so it runs on a thread that may block.
#[cfg(all(feature = "xcap", not(target_os = "windows")))]
pub(super) fn capture(
    window: &tauri::WebviewWindow,
    page: Option<&Viewport>,
) -> Result<WindowFrame, String> {
    use super::{PixelOrder, check_dimensions};
    use tauri::{PhysicalPosition, PhysicalSize};
    let unknown = |what: &str| format!("geometry_unknown: the {what} of the window");
    let scale = window.scale_factor().map_err(|_| unknown("scale"))?;
    let inner_size = window.inner_size().map_err(|_| unknown("size"))?;
    let listed = listed(window)?;

    let image = listed
        .capture_image()
        .map_err(|error| format!("capture_failed: {error}"))?;
    let window_px = image.dimensions();
    check_dimensions(window_px.0, window_px.1)?;
    // The picture covers the window as Tauri knows it or as it is listed.
    let outer = window.outer_position().ok().zip(window.outer_size().ok());
    let unit = if cfg!(target_os = "macos") {
        scale
    } else {
        1.0
    };
    let as_listed = edges(&listed).map(|edges| {
        let [left, top, right, bottom] = edges.map(|edge| (edge * unit).round() as i32);
        let size = PhysicalSize::new(left.abs_diff(right), top.abs_diff(bottom));
        (PhysicalPosition::new(left, top), size)
    });
    let offset = [outer, as_listed]
        .into_iter()
        .flatten()
        .find(|(_, size)| (size.width, size.height) == window_px)
        .zip(window.inner_position().ok())
        .map(|((frame, _), inner)| (inner.x - frame.x, inner.y - frame.y));
    let crop = viewport_crop(
        window_px,
        offset,
        (inner_size.width, inner_size.height),
        page,
    );

    let stride = window_px.0 as usize * 4;
    let start = crop.y as usize * stride + crop.x as usize * 4;
    let mut bytes = image.into_raw();
    // Every row has the full stride, also the last one.
    bytes.resize(bytes.len() + crop.x as usize * 4, 0);
    Ok(WindowFrame {
        frame: RawFrame::Bitmap {
            bytes: Rest(bytes, start).into(),
            width: crop.width,
            height: crop.height,
            stride,
            order: PixelOrder::Rgba,
            premultiplied: false,
            opaque: false,
        },
        crop,
        window_px,
    })
}

/// Size of the page in device pixels.
pub(super) fn page_px(viewport: &Viewport) -> (u32, u32) {
    let px = |css: f64| (css * viewport.device_pixel_ratio).round() as u32;
    (px(viewport.width_css), px(viewport.height_css))
}

/// macOS windows with a full-size content view report identical inner and
/// outer bounds while WKWebView insets its layout viewport below the title
/// bar. The page then occupies the bottom of the client frame at full width;
/// the top band is window chrome, never page pixels. Other platforms report a
/// client area that already excludes decorations.
fn title_bar_inset(image_height: u32, page_height: u32) -> Option<u32> {
    const MAX_TITLE_BAR_PX: u32 = 160;
    let inset = image_height.checked_sub(page_height)?;
    (cfg!(target_os = "macos") && inset <= MAX_TITLE_BAR_PX).then_some(inset)
}

/// The part of a captured window that was kept, in pixels of its picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ViewportCrop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// `css_viewport` (proved against the page's CSS viewport),
    /// `client_area` (window decorations removed, viewport unverified) or
    /// `uncropped` (the whole window, possibly with its title bar).
    pub basis: &'static str,
}

impl ViewportCrop {
    /// What a source reports that captures the page itself.
    pub(super) fn whole(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
            basis: "css_viewport",
        }
    }

    fn cropped(&self, image: (u32, u32)) -> bool {
        (self.x, self.y, self.width, self.height) != (0, 0, image.0, image.1)
    }

    pub(super) fn report(&self, image: (u32, u32)) -> Value {
        json!({
            "cropped": self.cropped(image),
            "basis": self.basis,
            "rectPx": {"x": self.x, "y": self.y, "width": self.width, "height": self.height},
            "windowPx": {"width": image.0, "height": image.1},
        })
    }

    /// A warning unless the crop was proved against the page viewport. A
    /// page still loading cannot report its viewport, so a window whose
    /// client area is the whole frame (Inter: a full-size content view
    /// during load) comes back uncropped and the warning says so plainly.
    pub(super) fn warning(&self, image: (u32, u32)) -> Option<Value> {
        let cropped = self.cropped(image);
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

/// Where the page is in the picture of a window. `offset` is the client area's
/// place in it when the picture shows the window with its decorations. Then a
/// macOS title-bar band goes when the page's CSS viewport proves one. It never
/// fails: a crop that cannot be proved keeps more pixels and says so in
/// `basis`.
fn viewport_crop(
    image: (u32, u32),
    offset: Option<(i32, i32)>,
    inner_size: (u32, u32),
    page: Option<&Viewport>,
) -> ViewportCrop {
    let mut crop = ViewportCrop {
        basis: "uncropped",
        ..ViewportCrop::whole(image.0, image.1)
    };
    let inside = |at: i32, size: u32, whole: u32| {
        size > 0 && at >= 0 && at as u64 + u64::from(size) <= u64::from(whole)
    };
    if let Some((dx, dy)) = offset
        && inside(dx, inner_size.0, image.0)
        && inside(dy, inner_size.1, image.1)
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
    let Some(page) = page else {
        return crop;
    };
    let (width, height) = page_px(page);
    // The page counts whole CSS pixels, which are several of these if zoomed.
    let rounding = page.device_pixel_ratio.max(1.0) + 0.5;
    let fits = |kept: u32, page: u32| f64::from(kept.abs_diff(page)) <= rounding;
    if !fits(crop.width, width) {
        return crop;
    }
    if fits(crop.height, height) {
        crop.basis = "css_viewport";
    } else if let Some(top) = title_bar_inset(crop.height, height) {
        crop.y += top;
        crop.height = height;
        crop.basis = "css_viewport";
    }
    crop
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(title: &str, edges: [i32; 4]) -> Listed {
        Listed {
            title: title.into(),
            edges: Some(edges.map(f64::from)),
        }
    }

    #[test]
    fn a_window_is_known_by_its_place_and_not_by_its_title() {
        let place = |edges: [i32; 4]| [edges.map(f64::from)];
        let listed = [
            window("Notes", [0, 0, 800, 600]),
            // The page has changed its title since Tauri set it.
            window("Notes (3 unread)", [100, 100, 900, 700]),
            window("Notes", [100, 100, 900, 728]),
        ];
        let find = |place: [Edges; 1]| find(&listed, "Notes", &place, TOLERANCE);
        assert_eq!(find(place([100, 100, 900, 700])), Ok(1));
        assert_eq!(find(place([100, 100, 900, 728])), Ok(2));
        // The window manager may count a border that Tauri leaves out.
        assert_eq!(find(place([-8, 0, 808, 608])), Ok(0));
        // Two windows of that title, and none of them is where it should be.
        let error = find(place([500, 0, 900, 90])).unwrap_err();
        assert!(error.starts_with("capture_target_ambiguous"), "{error}");
    }

    #[test]
    fn the_title_decides_where_the_place_does_not() {
        let stacked = [window("A", [0, 0, 9, 9]), window("B", [0, 0, 9, 9])];
        let there = [[0.0, 0.0, 9.0, 9.0]];
        assert_eq!(find(&stacked, "B", &there, 1.0), Ok(1));
        let error = find(&stacked, "C", &there, 1.0).unwrap_err();
        assert!(error.starts_with("capture_target_ambiguous"), "{error}");
        // The compositor does not tell where windows are.
        let elsewhere = [[50.0, 50.0, 90.0, 90.0]];
        assert_eq!(find(&stacked, "A", &elsewhere, 1.0), Ok(0));
        assert_eq!(find(&stacked, "A", &[], 1.0), Ok(0));
        for nothing in [
            find(&stacked, "C", &elsewhere, 1.0),
            find(&[], "A", &there, 1.0),
        ] {
            let error = nothing.unwrap_err();
            assert!(error.starts_with("window_not_visible"), "{error}");
        }
    }

    #[test]
    fn a_window_that_is_not_shown_is_not_mistaken_for_one_like_it() {
        let listed = vec![(41, "Notes"), (42, "Notes")];
        let find = |number| numbered(listed.clone(), number, |window| Some(window.0));
        assert_eq!(find(42), Ok((42, "Notes")));
        // AppKit has no number for a window that was never shown, and one that
        // is not listed for a hidden or minimized window.
        for number in [-1, 0, 43] {
            let error = find(number).unwrap_err();
            assert!(error.starts_with("window_not_visible"), "{error}");
        }
        // xcap may fail to tell what a window is.
        assert!(numbered(listed.clone(), 42, |_| None).is_err());
    }

    fn page(width_css: u32, height_css: u32, device_pixel_ratio: f64) -> Viewport {
        Viewport {
            width_css: width_css.into(),
            height_css: height_css.into(),
            device_pixel_ratio,
            visual_scale: 1.0,
            offset_left: 0.0,
            offset_top: 0.0,
        }
    }

    fn rect(crop: &ViewportCrop) -> (u32, u32, u32, u32, &'static str) {
        (crop.x, crop.y, crop.width, crop.height, crop.basis)
    }

    #[test]
    fn macos_title_bar_band_is_cropped_from_full_size_content_frames() {
        let crop = |window, page| rect(&viewport_crop(window, Some((0, 0)), window, Some(&page)));
        // tao reported inner == outer (1120x690) while the WKWebView viewport
        // was 1120x658 below a 32 px title bar.
        let below = crop((1120, 690), page(1120, 658, 1.0));
        if cfg!(target_os = "macos") {
            assert_eq!(below, (0, 32, 1120, 658, "css_viewport"));
            let below = crop((2241, 1380), page(1120, 658, 2.0));
            assert_eq!(below, (0, 64, 2241, 1316, "css_viewport"));
        } else {
            assert_eq!(below, (0, 0, 1120, 690, "client_area"));
        }
        // Too narrow for this page, and too high for any title bar.
        for window in [(1000, 690), (1120, 1200)] {
            assert_eq!(crop(window, page(1120, 658, 1.0)).4, "client_area");
        }
    }

    #[test]
    fn a_zoomed_page_is_found_although_it_counts_whole_css_pixels() {
        // Zoom 1.5 and 3 on a Retina display: 1120x788 points are 746.67x525.33
        // and 373.33x262.67 CSS pixels.
        let window = (2240, 1640);
        let crop = |page| rect(&viewport_crop(window, Some((0, 0)), window, Some(&page)));
        if cfg!(target_os = "macos") {
            let below = crop(page(746, 525, 3.0));
            assert_eq!(below, (0, 65, 2240, 1575, "css_viewport"));
            let below = crop(page(373, 262, 6.0));
            assert_eq!(below, (0, 68, 2240, 1572, "css_viewport"));
        }
        // It fills the window under an Overlay title bar. What is missing is
        // rounding and no title bar.
        for page in [page(746, 546, 3.0), page(373, 273, 6.0)] {
            assert_eq!(crop(page), (0, 0, 2240, 1640, "css_viewport"));
        }
        assert_eq!(crop(page(745, 546, 3.0)).4, "client_area");
    }

    #[test]
    fn a_window_is_cropped_to_the_webview_viewport_or_says_it_is_not() {
        let crop = |image, offset, inner, page: Option<Viewport>| {
            viewport_crop(image, offset, inner, page.as_ref())
        };
        // Inter: protected capture timed out and the xcap fallback returned the
        // full 3840x2100 window, title bar included. With the page viewport
        // (3840x2036 device px) the 64 px title band is cut.
        let window = (3840, 2100);
        let inter = crop(window, Some((0, 0)), window, Some(page(1920, 1018, 2.0)));
        if cfg!(target_os = "macos") {
            assert_eq!(rect(&inter), (0, 64, 3840, 2036, "css_viewport"));
            assert!(inter.warning(window).is_none());
            assert_eq!(inter.report(window)["cropped"], true);
        }
        // An outer frame with a known client offset drops the decorations.
        let whole = Some(page(1000, 700, 1.0));
        let decorated = crop((1000, 740), Some((0, 40)), (1000, 700), whole.clone());
        assert_eq!(rect(&decorated), (0, 40, 1000, 700, "css_viewport"));
        // A picture of the client area alone needs no offset.
        let client = crop((1000, 700), None, (1000, 700), whole);
        assert_eq!(client, ViewportCrop::whole(1000, 700));
        // Page viewport unreadable (still compiling): client area only, warned.
        let unread = crop(window, Some((0, 0)), window, None);
        assert_eq!(unread.basis, "client_area");
        assert_eq!(unread.report(window)["cropped"], false);
        // Nothing was cut, so the warning must not claim a crop (Inter: protected
        // capture timed out mid-load and the full window came back).
        let message = |crop: &ViewportCrop, image| {
            let warning = crop.warning(image).unwrap();
            assert_eq!(warning["code"], "viewport_crop_unverified");
            assert_eq!(warning["cropped"], crop.cropped(image));
            warning["message"].as_str().unwrap().to_owned()
        };
        assert!(message(&unread, window).contains("NOT cropped"));
        assert!(message(&unread, window).contains("still loading"));
        // A real client-area crop that the page could not confirm says so.
        let client = crop((1000, 740), Some((0, 40)), (1000, 700), None);
        assert_eq!(rect(&client), (0, 40, 1000, 700, "client_area"));
        assert!(message(&client, (1000, 740)).contains("client area"));
        // Unprovable geometry keeps the whole frame and says it is not cropped.
        let unknown = crop((3900, 2200), None, window, Some(page(1920, 1018, 2.0)));
        assert_eq!(rect(&unknown), (0, 0, 3900, 2200, "uncropped"));
        assert!(message(&unknown, (3900, 2200)).contains("NOT cropped"));
        // An Overlay title bar whose page fills the window is already the viewport.
        let full = (2400, 1600);
        let overlay = crop(full, Some((0, 0)), full, Some(page(1200, 800, 2.0)));
        assert_eq!(overlay.basis, "css_viewport");
        assert_eq!(overlay.report((2400, 1600))["cropped"], false);
    }

    /// `viewportCrop` is reported for every source, in one shape.
    #[test]
    fn every_source_reports_viewport_crop_in_one_shape() {
        let whole = ViewportCrop::whole(2800, 1736).report((2800, 1736));
        let window = (2800, 1820);
        let page = page(1400, 868, 2.0);
        let part = viewport_crop(window, Some((0, 84)), (2800, 1736), Some(&page));
        let part = part.report(window);
        assert_eq!(part["cropped"], true);
        assert_eq!(part["basis"], "css_viewport");
        assert_eq!(part["rectPx"]["y"], 84);
        assert_eq!(part["windowPx"]["height"], 1820);
        assert_eq!(whole["cropped"], false);
        assert_eq!(whole["basis"], "css_viewport");
        let keys = |report: &Value| -> Vec<String> {
            report.as_object().unwrap().keys().cloned().collect()
        };
        assert_eq!(keys(&whole), keys(&part));
    }
}
