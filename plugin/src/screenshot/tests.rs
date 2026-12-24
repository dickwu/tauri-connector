use super::geometry::{RectCss, Viewport, mapping};

fn viewport() -> Viewport {
    Viewport {
        width_css: 800.0,
        height_css: 600.0,
        device_pixel_ratio: 2.0,
        visual_scale: 1.0,
        offset_left: 0.0,
        offset_top: 0.0,
    }
}

#[test]
fn measured_scale_is_used_for_one_two_and_fractional_dpr() {
    for scale in [1.0, 1.25, 1.5, 2.0] {
        let mapped = mapping(
            &viewport(),
            (800.0 * scale) as u32,
            (600.0 * scale) as u32,
            None,
            None,
        )
        .unwrap();
        assert_eq!(mapped.css_to_image, [scale, 0.0, 0.0, scale, 0.0, 0.0]);
    }
}

#[test]
fn a_zoomed_page_may_be_a_css_pixel_smaller_than_its_image() {
    // A window of 1120x788 and one of 1001x745 points on a Retina display.
    for (zoom, css, image) in [
        (3.0, (373.0, 262.0), (2240, 1576)),
        (1.75, (572.0, 425.0), (2002, 1490)),
    ] {
        let zoomed = Viewport {
            width_css: css.0,
            height_css: css.1,
            device_pixel_ratio: 2.0 * zoom,
            ..viewport()
        };
        let mapped = mapping(&zoomed, image.0, image.1, None, None).unwrap();
        assert_eq!(mapped.crop_px, [0, 0, image.0, image.1]);
        // Nor does it cut an element off that fills all of it.
        let all = RectCss {
            x: 0.0,
            y: 0.0,
            width: f64::from(image.0) / zoomed.device_pixel_ratio,
            height: f64::from(image.1) / zoomed.device_pixel_ratio,
        };
        let mapped = mapping(&zoomed, image.0, image.1, Some(all), None).unwrap();
        assert!(!mapped.clipped, "{all:?}");
        // A title bar is still no rounding.
        assert!(mapping(&zoomed, image.0, image.1 + 56, None, None).is_err());
    }
}

#[test]
fn crop_clips_negative_origin_and_composes_resize() {
    let target = RectCss {
        x: -10.0,
        y: 10.0,
        width: 110.0,
        height: 100.0,
    };
    let mapped = mapping(&viewport(), 1600, 1200, Some(target), Some(100)).unwrap();
    assert_eq!(mapped.crop_px, [0, 20, 200, 200]);
    assert!(mapped.clipped);
    assert_eq!(mapped.css_to_image, [1.0, 0.0, 0.0, 1.0, 0.0, -10.0]);
}

#[test]
fn invalid_or_unproven_geometry_fails_closed() {
    let mut vp = viewport();
    vp.visual_scale = 1.25;
    assert!(mapping(&vp, 800, 600, None, None).is_err());
    assert!(mapping(&viewport(), 800, 700, None, None).is_err());
    assert!(mapping(&viewport(), 0, 600, None, None).is_err());
    assert!(
        mapping(
            &viewport(),
            800,
            600,
            Some(RectCss {
                x: f64::NAN,
                y: 0.0,
                width: 1.0,
                height: 1.0
            }),
            None
        )
        .is_err()
    );
    assert!(
        mapping(
            &viewport(),
            800,
            600,
            Some(RectCss {
                x: 900.0,
                y: 0.0,
                width: 1.0,
                height: 1.0
            }),
            None
        )
        .is_err()
    );
}

#[test]
fn oversized_native_dimensions_are_rejected_before_allocating() {
    assert!(super::check_dimensions(u32::MAX, u32::MAX).is_err());
    assert!(super::check_dimensions(0, 4096).is_err());
    // A 6K Retina viewport is a valid source frame; it is downscaled later.
    assert!(super::check_dimensions(6016, 3384).is_ok());
    assert!(super::check_dimensions(8000, 6250).is_ok());
    let error = super::check_dimensions(8001, 6250).unwrap_err();
    assert!(error.starts_with("capture_budget_exceeded: image dimensions 8001x6250"));
}

#[test]
fn pixel_budget_uses_the_specified_sixteen_million_pixel_boundary() {
    assert_eq!(super::budget_width(4000, 4000).unwrap(), 4000);
    let fitted = super::budget_width(4001, 4000).unwrap();
    assert!(fitted < 4001);
    assert!(u64::from(fitted) * u64::from(super::resized_height(4001, 4000, fitted)) <= 16_000_000);
}

#[test]
fn over_budget_retina_viewports_downscale_instead_of_failing() {
    // Inter, Hub 1.0.294: a maximized window on a 6K display, 3008x1692 CSS
    // at devicePixelRatio 2, failed with `capture_budget_exceeded`.
    for (width, height) in [(6016, 3384), (6016, 3200), (5120, 2880 * 2), (7680, 4320)] {
        let fitted = super::budget_width(width, height).unwrap();
        let fitted_height = super::resized_height(width, height, fitted);
        assert!(fitted < width, "{width}x{height}");
        assert!(u64::from(fitted) * u64::from(fitted_height) <= 16_000_000);
        // As large as the budget allows: one more column would not fit.
        let next = fitted + 1;
        assert!(
            u64::from(next) * u64::from(super::resized_height(width, height, next)) > 16_000_000
        );
        let aspect = f64::from(width) / f64::from(height);
        let kept = f64::from(fitted) / f64::from(fitted_height);
        assert!((aspect - kept).abs() * f64::from(fitted_height) <= 1.0);
    }
    assert_eq!(super::budget_width(6016, 3384).unwrap(), 5333);
    // Only frames no downscale can fit still fail.
    assert!(super::budget_width(1, 20_000_000).is_err());
    assert!(super::budget_width(10_000, 10_000).is_err());
}

#[test]
fn downscale_report_states_scale_and_original_size() {
    let retina = Viewport {
        width_css: 3008.0,
        height_css: 1692.0,
        ..viewport()
    };
    let geometry = mapping(&retina, 6016, 3384, None, Some(5333)).unwrap();
    let report = super::downscale_report(&geometry, (5333, 3000), 2.0, true);
    assert_eq!(report["applied"], true);
    assert_eq!(report["reason"], "capture_budget");
    assert_eq!(report["originalPx"]["width"], 6016.0);
    assert_eq!(report["originalPx"]["height"], 3384.0);
    assert_eq!(report["imagePx"]["width"], 5333);
    assert_eq!(report["scale"], 0.8865);
    assert_eq!(report["maxPixels"], 16_000_000);
    let warning = super::downscale_warning(&report).unwrap();
    assert_eq!(warning["code"], "capture_downscaled");
    assert!(warning["message"].as_str().unwrap().contains("6016x3384"));
    let full = mapping(&viewport(), 1600, 1200, None, None).unwrap();
    let report = super::downscale_report(&full, (1600, 1200), 2.0, false);
    assert_eq!(report["applied"], false);
    assert_eq!(report["scale"], 1.0);
    assert!(super::downscale_warning(&report).is_none());
}

#[test]
#[cfg(feature = "capture-codec")]
fn maximized_retina_frame_is_masked_then_downscaled_into_the_budget() {
    use super::pixels::{OutputSpec, render};
    let retina = Viewport {
        width_css: 3008.0,
        height_css: 1692.0,
        ..viewport()
    };
    let hidden = RectCss {
        x: 0.0,
        y: 0.0,
        width: 100.0,
        height: 50.0,
    };
    let probe = super::Probe::new(retina, vec![hidden]);
    let shot = |max_width| {
        let frame = super::RawFrame::Bitmap {
            bytes: [255, 23, 64, 255].repeat(6016 * 3384).into(),
            width: 6016,
            height: 3384,
            stride: 6016 * 4,
            order: super::PixelOrder::Rgba,
            premultiplied: false,
            opaque: true,
        };
        let spec = OutputSpec {
            max_width,
            ..Default::default()
        };
        render(frame, &probe, &spec).unwrap()
    };
    let full = shot(None);
    assert_eq!((full.width, full.height), (5333, 3000));
    assert!((full.geometry.css_to_image[0] - 5333.0 / 3008.0).abs() < 1e-9);
    assert_eq!(full.downscale["reason"], "capture_budget");
    let image = image::load_from_memory(&full.bytes).unwrap().to_rgba8();
    assert_eq!(image.dimensions(), (5333, 3000));
    // The mask survives the downscale; unmasked pixels keep their colour.
    assert_eq!(image.get_pixel(10, 10).0, [0, 0, 0, 255]);
    assert_eq!(image.get_pixel(176, 87).0, [0, 0, 0, 255]);
    assert_eq!(image.get_pixel(5000, 2900).0, [255, 23, 64, 255]);
    // A caller's smaller maxWidth still wins, and is no budget downscale.
    let small = shot(Some(1200));
    assert_eq!((small.width, small.height), (1200, 675));
    assert_eq!(small.downscale["applied"], false);
}

#[test]
fn stage_timings_use_elapsed_monotonic_time_and_do_not_invent_skipped_durations() {
    let measured =
        super::elapsed_stage(std::time::Instant::now() - std::time::Duration::from_millis(2));
    assert_eq!(measured["status"], "measured");
    let nanos = measured["elapsedNs"].as_u64().unwrap();
    assert!(nanos >= 2_000_000);
    assert!((measured["elapsedMs"].as_f64().unwrap() - nanos as f64 / 1_000_000.0).abs() < 1e-9);
    let skipped = super::not_applicable_stage("protected_memory_only");
    assert_eq!(skipped["status"], "not_applicable");
    assert!(skipped.get("elapsedNs").is_none());
    assert!(skipped.get("elapsedMs").is_none());
}

#[test]
fn webview_snapshot_extent_follows_the_css_viewport() {
    use super::webview_snapshot_extent as extent;
    // Default title bar: the view extends under it, the CSS viewport doesn't.
    assert_eq!(
        extent((1200.0, 828.0), Some((1200.0, 800.0)), (1200.0, 800.0)),
        (1200.0, 800.0)
    );
    // Overlay title bar: page content spans the full view; the safe area
    // still excludes the 32pt traffic-light band.
    assert_eq!(
        extent((1200.0, 800.0), Some((1200.0, 768.0)), (1200.0, 800.0)),
        (1200.0, 800.0)
    );
    // No safe-area API: full bounds.
    assert_eq!(extent((900.0, 600.0), None, (900.0, 600.0)), (900.0, 600.0));
    // A zoomed page counts fewer pixels than its view has points, and only
    // whole ones: 1120x820 at 1.5 is 746.67x546.67.
    assert_eq!(
        extent((1200.0, 828.0), Some((1200.0, 800.0)), (960.0, 640.0)),
        (1200.0, 800.0)
    );
    assert_eq!(
        extent((1120.0, 820.0), Some((1120.0, 788.0)), (746.0, 525.0)),
        (1120.0, 788.0)
    );
    assert_eq!(
        extent((1120.0, 820.0), Some((1120.0, 788.0)), (746.0, 546.0)),
        (1120.0, 820.0)
    );
}

#[test]
fn capture_reports_why_its_source_was_selected() {
    use super::{CaptureSource as S, source_selection};
    let order = [S::WebviewNative, S::WindowNative, S::DomRendering];
    let auto = source_selection(S::Auto, &order, S::WebviewNative);
    assert_eq!(auto["requested"], "auto");
    assert_eq!(auto["selected"], "webview_native");
    assert_eq!(auto["order"][1], "window_native");
    assert!(auto["reason"].as_str().unwrap().contains("CSS viewport"));
    let fell_back = source_selection(S::Auto, &order, S::DomRendering);
    assert!(fell_back["reason"].as_str().unwrap().contains("fallbacks"));
    let element = [S::DomRendering, S::WebviewNative, S::WindowNative];
    let drawn = source_selection(S::Auto, &element, S::DomRendering);
    assert!(
        drawn["reason"]
            .as_str()
            .unwrap()
            .contains("not show completely")
    );
    let explicit = source_selection(S::WindowNative, &[S::WindowNative], S::WindowNative);
    assert!(explicit["reason"].as_str().unwrap().contains("explicitly"));
}

/// The CLI and the MCP servers leave a larger one out.
#[cfg(feature = "capture-codec")]
#[tokio::test]
async fn an_image_for_the_picker_has_to_fit_into_an_answer() {
    let request = super::CaptureRequest {
        window_id: "main".into(),
        context: serde_json::json!({}),
        source: super::CaptureSource::Auto,
        target: None,
        timeout_ms: 20_000,
        max_width: None,
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    let host = super::fake::Fake::default();
    let image = super::protect(&host, &request, None, deadline).await;
    let limit = &image.unwrap().metadata["downscale"]["maxBytes"];
    assert_eq!(*limit, connector_client::inspection::MCP_IMAGE_MAX_BYTES);
}

/// A page behind the real bridge and runtime. Frames come from elsewhere.
#[cfg(feature = "capture-codec")]
struct Wired {
    bridge: crate::bridge::Bridge,
    runtime: crate::runtime::RuntimeManager,
    target: crate::runtime::RuntimeTarget,
    frames: super::fake::Fake,
}

#[cfg(feature = "capture-codec")]
impl super::page::Host for Wired {
    async fn page(
        &self,
        question: serde_json::Value,
        limit: std::time::Duration,
    ) -> Result<serde_json::Value, super::CaptureError> {
        let id = uuid::Uuid::new_v4().to_string();
        let limit = limit.as_millis() as u64;
        self.runtime
            .execute(&self.bridge, &self.target, "geometry", question, limit, &id)
            .await
            .map_err(Into::into)
    }

    fn supports(&self, _source: super::CaptureSource) -> bool {
        true
    }

    async fn frame(
        &self,
        source: super::CaptureSource,
        viewport: &Viewport,
        limit: std::time::Duration,
    ) -> Result<(super::RawFrame, serde_json::Value), super::CaptureError> {
        self.frames.frame(source, viewport, limit).await
    }
}

/// A capture used to take 12 round trips to the page, and 26 of an element.
#[cfg(feature = "capture-codec")]
#[tokio::test]
async fn a_capture_asks_the_page_twice_whatever_it_shows() {
    use super::page::Target;
    use super::pipeline::{Output, Progress, Request, capture};
    use crate::bridge::{test_page_message, test_queued_bridge};
    use crate::identity::{ExecutionContext, app_instance_id, bridge_key, window_instance_id};
    use crate::runtime::{RuntimeManager, RuntimeTarget, manifest};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    use tokio::time::{Duration, Instant};

    let (bridge, mut requests) = test_queued_bridge().await;
    // Other tests navigate `main`.
    let window = format!("shot-{}", uuid::Uuid::new_v4());
    let hello = json!({"type": "hello", "windowId": window, "bridgeKey": bridge_key(&window)});
    test_page_message(&bridge, hello).await;
    let target = RuntimeTarget {
        app_id: "app".into(),
        window_id: window.clone(),
        window_instance_id: window_instance_id(&window),
        origin: "http://localhost".into(),
        url: "http://localhost/".into(),
    };
    let context = ExecutionContext {
        app_id: target.app_id.clone(),
        app_instance_id: app_instance_id().into(),
        window_id: window.clone(),
        window_instance_id: target.window_instance_id.clone(),
        page_epoch: "page-1".into(),
        runtime_id: "runtime-1".into(),
        runtime_version: manifest::RUNTIME_VERSION.into(),
        semantic_version: manifest::SEMANTIC_VERSION.into(),
        bundle_hash: manifest::bundle_hash(),
        origin: target.origin.clone(),
    };
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (log, transport) = (asked.clone(), bridge.clone());
    let page = tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            let request: Value = serde_json::from_str(&request).unwrap();
            let script = request["script"].as_str().unwrap();
            let commands = ["prepare", "verify"];
            let command = commands
                .into_iter()
                .find(|name| script.contains(&format!(r#"\"cmd\":\"{name}\""#)));
            let result = match command {
                Some(command) => {
                    let mut answer = super::fake::answer(command);
                    answer["context"] = json!(context);
                    answer["target"] = json!({"x": 10, "y": 5, "width": 20, "height": 10});
                    answer["shown"] = answer["target"].clone();
                    answer["labels"] = json!([["e1", answer["target"]]]);
                    answer
                }
                None => json!({
                    "available": true, "suspended": false, "pageEpoch": "page-1",
                    "origin": "http://localhost", "url": "http://localhost/",
                    "runtime": {"ready": true, "context": context, "runtimeProtocolVersion": 1},
                }),
            };
            log.lock().unwrap().push(command.unwrap_or("probe"));
            let answer = json!({"id": request["id"], "result": result});
            test_page_message(&transport, answer).await;
        }
    });
    let host = Wired {
        bridge,
        runtime: RuntimeManager::default(),
        target,
        frames: Default::default(),
    };

    for (nth, target) in [
        Target::Viewport,
        Target::Selector("a".into()),
        Target::Locator(json!({"role": "link"})),
        Target::Ref("e1".into(), Some("id-1".into())),
    ]
    .into_iter()
    .enumerate()
    {
        let until = Instant::now() + Duration::from_secs(20);
        let request = Request {
            source: super::CaptureSource::Auto,
            target,
            labels: Some(json!([])),
            output: Output::default(),
            context: None,
            window: None,
            deadline: until,
            page_deadline: until,
        };
        let shot = capture(&host, &request, &mut Progress::default()).await;
        assert_eq!(shot.unwrap().labels.len(), 1);
        // The first capture of a page asks for its runtime as well.
        let expected: &[_] = match nth {
            0 => &["probe", "prepare", "verify"],
            _ => &["prepare", "verify"],
        };
        assert_eq!(std::mem::take(&mut *asked.lock().unwrap()), expected);
    }
    page.abort();
    crate::identity::window_destroyed(&window);
}
