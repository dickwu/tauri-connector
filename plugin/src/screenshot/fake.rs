//! A page of 40x30 CSS px at scale 2, and its window, for tests of a capture.

use super::page::Host;
use super::{CaptureError, CaptureSource, PixelOrder, RawFrame, RectCss, Viewport};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::Duration;

pub(super) const WHITE: [u8; 4] = [255; 4];

/// What a source does when it is asked for a frame.
pub(super) enum Taken {
    /// A picture of the page.
    Page,
    /// A picture of that size.
    Sized(u32, u32),
    Flat([u8; 4]),
    Fails(&'static str),
    Hangs,
}

type Page = dyn Fn(&Value, usize) -> Result<Value, CaptureError> + Send + Sync;

pub(super) struct Fake {
    page: Box<Page>,
    frame: Box<dyn Fn(CaptureSource) -> Taken + Send + Sync>,
    /// The capture the page knows, as `geometry.js` does: until it is verified
    /// or drawn.
    known: Mutex<Value>,
    /// The commands the page was sent, and the sources that were asked.
    log: Mutex<Vec<String>>,
    /// The time each of those sources got.
    pub limits: Mutex<Vec<Duration>>,
}

impl Default for Fake {
    /// Nothing moves, and every source works.
    fn default() -> Self {
        Self::page(|_, _| json!({}))
    }
}

impl Fake {
    /// `changes` are the fields in which the page's nth answer to a command
    /// differs from that of a still page.
    pub(super) fn page(changes: impl Fn(&str, usize) -> Value + Send + Sync + 'static) -> Self {
        let renderer = changes("prepare", 1)["renderer"] == true;
        Self::answering(move |question, nth| match question["cmd"].as_str() {
            Some("dom_capture") if !renderer => {
                Err("capture_backend_unavailable: no snapdom".into())
            }
            command => {
                let command = command.unwrap();
                Ok(changed(answer(command), changes(command, nth)))
            }
        })
    }

    pub(super) fn answering(
        page: impl Fn(&Value, usize) -> Result<Value, CaptureError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            page: Box::new(page),
            frame: Box::new(|_| Taken::Page),
            known: Mutex::default(),
            log: Mutex::default(),
            limits: Mutex::default(),
        }
    }

    pub(super) fn frames(
        self,
        frame: impl Fn(CaptureSource) -> Taken + Send + Sync + 'static,
    ) -> Self {
        Self {
            frame: Box::new(frame),
            ..self
        }
    }

    pub(super) fn asked(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn note(&self, what: &str) -> usize {
        let mut log = self.log.lock().unwrap();
        log.push(what.into());
        log.iter().filter(|known| *known == what).count()
    }
}

fn changed(mut value: Value, changes: Value) -> Value {
    for (key, change) in changes.as_object().unwrap() {
        value[key] = change.clone();
    }
    value
}

/// What a page on which nothing moves answers.
pub(super) fn answer(command: &str) -> Value {
    let context = json!({"appInstanceId": "app-1", "pageEpoch": "page-1"});
    let look = json!({
        "context": context, "regions": [], "uncoveredReasons": [], "ready": true,
        "pickerVisible": false, "target": null, "labels": [],
        "viewport": {
            "widthCss": 40, "heightCss": 30, "devicePixelRatio": 2,
            "visualScale": 1, "offsetLeft": 0, "offsetTop": 0,
        },
    });
    match command {
        "prepare" => changed(
            look,
            json!({
                "frame": true, "visibility": "visible", "settled": true, "captureId": "1",
                "renderer": false,
                "notDrawn": {
                    "stale": [], "notVisible": [], "outsideImage": [], "covered": [],
                    "sameElement": [],
                },
            }),
        ),
        "dom_capture" => json!({
            "context": context, "base64": drawing(80, 60), "mimeType": "image/png",
            "converted": false, "width": 80, "height": 60, "wholeDocument": false,
            "area": {"x": 0, "y": 0, "width": 40, "height": 30}, "after": look,
        }),
        _ => look,
    }
}

/// What a window without any scrolling containers shows of a captured element.
fn shown(answer: &Value) -> Option<Value> {
    let RectCss {
        x,
        y,
        width,
        height,
    } = RectCss::deserialize(&answer["target"]).ok()?;
    let (left, top) = (x.max(0.0), y.max(0.0));
    let (width, height) = ((x + width).min(40.0) - left, (y + height).min(30.0) - top);
    (width > 0.0 && height > 0.0)
        .then(|| json!({"x": left, "y": top, "width": width, "height": height}))
}

pub(super) fn region(tag: &str, [x, y, width, height]: [i32; 4]) -> Value {
    json!({"tag": tag, "reason": "marked_sensitive", "rect": {"x": x, "y": y, "width": width, "height": height}})
}

/// Red on the left, with a gradient, so that no two rows look alike.
fn paint(x: u32, y: u32) -> [u8; 4] {
    [255 - x as u8, (y * 2) as u8, 90, 255]
}

/// A picture of that size as the page draws it itself.
#[cfg(feature = "capture-codec")]
pub(super) fn drawing(width: u32, height: u32) -> String {
    use base64::Engine;
    let image = image::RgbaImage::from_fn(width, height, |x, y| image::Rgba(paint(x, y)));
    let mut png = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    base64::engine::general_purpose::STANDARD.encode(png)
}

#[cfg(not(feature = "capture-codec"))]
pub(super) fn drawing(_width: u32, _height: u32) -> String {
    "AAEC".into()
}

pub(super) fn picture(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> RawFrame {
    let bytes: Vec<u8> = (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .flat_map(|(x, y)| pixel(x, y))
        .collect();
    RawFrame::Bitmap {
        bytes: bytes.into(),
        width,
        height,
        stride: width as usize * 4,
        order: PixelOrder::Rgba,
        premultiplied: false,
        opaque: true,
    }
}

impl Host for Fake {
    async fn page(&self, question: Value, _limit: Duration) -> Result<Value, CaptureError> {
        let command = question["cmd"].as_str().unwrap();
        let nth = self.note(command);
        let mut known = self.known.lock().unwrap();
        if command != "prepare" && *known != question["captureId"] {
            return Err("capture_context_changed: the page no longer knows this capture".into());
        }
        let mut answer = (self.page)(&question, nth)?;
        if answer.get("shown").is_none() {
            answer["shown"] = json!(shown(&answer));
        }
        *known = match command {
            "prepare" => answer["captureId"].clone(),
            _ => Value::Null,
        };
        Ok(answer)
    }

    fn supports(&self, _source: CaptureSource) -> bool {
        true
    }

    async fn frame(
        &self,
        source: CaptureSource,
        _viewport: &Viewport,
        limit: Duration,
    ) -> Result<(RawFrame, Value), CaptureError> {
        self.note(source.name());
        self.limits.lock().unwrap().push(limit);
        let frame = match (self.frame)(source) {
            Taken::Page => picture(80, 60, paint),
            Taken::Sized(width, height) => picture(width, height, paint),
            Taken::Flat(colour) => picture(80, 60, |_, _| colour),
            Taken::Fails(error) => return Err(error.into()),
            Taken::Hangs => {
                tokio::time::sleep(limit).await;
                return Err("capture_timeout: it hangs".into());
            }
        };
        Ok((frame, json!({"basis": "css_viewport"})))
    }
}
