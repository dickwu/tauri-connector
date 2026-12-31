//! Turns a native frame into the image that leaves the plugin: crop, channel
//! order, masks, size and encoding.
//!
//! Host apps mostly run this unoptimized (`tauri dev`), where one function
//! call per pixel costs more than the work on it. Pixels are therefore handled
//! as whole integers, in plain index loops over slices.

use super::geometry::{mapping, rect_pixels};
use super::{
    Geometry, MAX_ENCODED_BYTES, MAX_RAW_BYTES, PixelOrder, Probe, RawFrame, RectCss, budget_width,
    check_dimensions, downscale_report, downscale_warning, elapsed_stage, not_applicable_stage,
    resized_height,
};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::codecs::webp::WebPEncoder;
use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
use serde_json::{Value, json};
use std::io::Cursor;
use std::time::{Duration, Instant};

const DEFAULT_QUALITY: u8 = 80;

/// Encodings a capture can be returned in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Format {
    Png,
    Jpeg,
    /// Lossless only: the encoder has no lossy mode.
    Webp,
}

impl Format {
    pub(super) fn parse(name: &str) -> Option<Self> {
        match name {
            "png" => Some(Self::Png),
            "jpeg" | "jpg" => Some(Self::Jpeg),
            "webp" => Some(Self::Webp),
            _ => None,
        }
    }

    pub(super) fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }
}

/// A numbered badge for the element at `rect`.
#[derive(Clone, Debug)]
pub(super) struct Label {
    pub text: String,
    pub rect: RectCss,
}

/// What the caller wants back. `max_width` is a wish; the pixel budget and
/// `max_bytes` are limits, and `Rendered::downscale` reports what they did.
#[derive(Clone, Debug, Default)]
pub(super) struct OutputSpec {
    /// Region of the viewport to keep; `None` keeps all of it.
    pub crop: Option<RectCss>,
    pub max_width: Option<u32>,
    /// `None` when the caller named none: PNG, or JPEG when the PNG is over
    /// `max_bytes`. A named format is kept, and only the size gives way.
    pub format: Option<Format>,
    /// JPEG quality; the other formats are lossless.
    pub quality: Option<u8>,
    /// Largest encoded image; never more than `MAX_ENCODED_BYTES`.
    pub max_bytes: Option<usize>,
    pub labels: Vec<Label>,
}

pub(super) struct Rendered {
    pub bytes: Vec<u8>,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
    /// Maps CSS pixels onto this image, crop and scaling included.
    pub geometry: Geometry,
    /// What the pixel and byte limits did to the image.
    pub downscale: Value,
    pub warnings: Vec<Value>,
    /// Where each label of the spec was drawn, in image pixels; `None` when
    /// its element lies outside the image.
    pub labels: Vec<Option<[u32; 2]>>,
    /// The kept region was one flat colour before masks and labels were drawn.
    pub uniform: bool,
    pub timings: Value,
}

/// Renders a frame as `spec` asks, within the pixel and byte limits.
///
/// Whether the page was ready, and what to do about regions nobody could
/// inspect, is for the caller to decide.
pub(super) fn render(
    frame: RawFrame,
    probe: &Probe,
    spec: &OutputSpec,
) -> Result<Rendered, String> {
    if spec.max_width == Some(0) {
        return Err("invalid_arguments: maxWidth must be at least 1".into());
    }
    let started = Instant::now();
    let (frame, decode_timing) = match frame {
        RawFrame::Encoded(bytes) => (decode_image(&bytes)?, elapsed_stage(started)),
        bitmap => (bitmap, not_applicable_stage("bitmap_frame")),
    };
    let source = Source::new(&frame, probe, spec.crop)?;
    let [_, _, crop_width, crop_height] = source.crop;
    let limit = spec
        .max_bytes
        .unwrap_or(MAX_ENCODED_BYTES)
        .min(MAX_ENCODED_BYTES);
    let wanted = spec.max_width.unwrap_or(crop_width).min(crop_width);
    let fitted = wanted.min(budget_width(crop_width, crop_height)?);
    let quality = spec.quality.unwrap_or(DEFAULT_QUALITY);
    let mut format = spec.format.unwrap_or(Format::Png);
    let mut width = fitted;
    let (mut composing, mut encoding) = (Duration::ZERO, Duration::ZERO);
    let (bytes, height, geometry, labels, uniform) = loop {
        let started = Instant::now();
        let height = resized_height(crop_width, crop_height, width);
        let geometry = mapping(
            &probe.viewport,
            source.width,
            source.height,
            spec.crop,
            Some(width),
        )?;
        let (mut image, uniform) = compose(&source, width, height);
        let labels = spec
            .labels
            .iter()
            .map(|label| draw_label(&mut image, &geometry, label))
            .collect();
        composing += started.elapsed();
        let started = Instant::now();
        let may_convert = spec.format.is_none() && format == Format::Png;
        if may_convert && png_is_hopeless(&image, limit)? {
            format = Format::Jpeg;
        }
        let mut bytes = encode(&mut image, format, quality)?;
        if may_convert && format == Format::Png && bytes.len() > limit {
            format = Format::Jpeg;
            bytes = encode(&mut image, format, quality)?;
        }
        encoding += started.elapsed();
        if bytes.len() <= limit {
            break (bytes, height, geometry, labels, uniform);
        }
        // The encoded size follows the pixel count, but a smaller image packs
        // more detail into each pixel: aim a little below the limit.
        let most = f64::from(width) * (limit as f64 / bytes.len() as f64).sqrt() * 0.95;
        // Fixed steps, because only images of the same size can be compared: a
        // small change on the page must not change the size.
        while f64::from(width) > most {
            width = width * 9 / 10;
        }
        if width == 0 {
            return Err(format!(
                "capture_budget_exceeded: no size of this image fits into {limit} bytes"
            ));
        }
    };

    let converted = spec.format.is_none() && format == Format::Jpeg;
    let mut downscale = downscale_report(
        probe.drawing_original.unwrap_or((crop_width, crop_height)),
        (width, height),
        width < wanted,
    );
    downscale["maxBytes"] = json!(limit);
    downscale["convertedFrom"] = if converted { json!("png") } else { Value::Null };
    let mut warnings = Vec::new();
    if converted {
        warnings.push(json!({
            "code": "capture_reencoded",
            "message": format!("a PNG of this capture is over the {limit}-byte budget, so it was encoded as JPEG; name a format to keep that format and shrink the image instead"),
        }));
    }
    if width < fitted {
        warnings.push(json!({
            "code": "capture_downscaled",
            "message": format!("the {fitted} px wide capture is over the {limit}-byte budget, so it was downscaled to {width}x{height} (scale {}); capture a smaller target for full resolution", downscale["scale"]),
        }));
    } else {
        warnings.extend(downscale_warning(&downscale));
    }
    if width < fitted || (converted && downscale["applied"] == false) {
        downscale["reason"] = json!("byte_budget");
    }
    if format == Format::Webp && spec.quality.is_some() {
        warnings.push(json!({
            "code": "quality_ignored",
            "message": "WebP output is lossless, so quality has no effect; use jpeg for a smaller file",
        }));
    }
    Ok(Rendered {
        bytes,
        mime_type: format.mime_type(),
        width,
        height,
        geometry,
        downscale,
        warnings,
        labels,
        uniform,
        timings: json!({
            "clock": "monotonic", "decode": decode_timing,
            "compose": measured(composing), "encode": measured(encoding),
        }),
    })
}

fn measured(elapsed: Duration) -> Value {
    json!({
        "status": "measured",
        "elapsedNs": elapsed.as_nanos(),
        "elapsedMs": elapsed.as_secs_f64() * 1000.0,
    })
}

fn encode(image: &mut RgbaImage, format: Format, quality: u8) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let (width, height, rgba) = (image.width(), image.height(), ExtendedColorType::Rgba8);
    match format {
        // Trying every row filter takes more than twice as long and saves a
        // few percent.
        Format::Png => {
            PngEncoder::new_with_quality(&mut bytes, CompressionType::Fast, FilterType::Paeth)
                .write_image(image, width, height, rgba)
        }
        Format::Jpeg => {
            flatten(image);
            JpegEncoder::new_with_quality(&mut bytes, quality).encode_image(image)
        }
        Format::Webp => {
            WebPEncoder::new_lossless(&mut bytes).write_image(image, width, height, rgba)
        }
    }
    .map_err(|error| format!("capture_encode_failed: {error}"))?;
    Ok(bytes)
}

/// Puts a white page behind the image. JPEG has no transparency: it would show
/// the page behind dark text as black.
fn flatten(image: &mut RgbaImage) {
    let pixels = image.as_chunks_mut::<4>().0;
    let mut x = 0;
    while x < pixels.len() {
        let [r, g, b, alpha] = pixels[x];
        if alpha != 255 {
            let alpha = u32::from(alpha);
            let over_white = |channel: u8| {
                ((u32::from(channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8
            };
            pixels[x] = [over_white(r), over_white(g), over_white(b), 255];
        }
        x += 1;
    }
}

/// Whether a PNG of the image would miss `limit` by a wide margin, judged by
/// every eighth band of rows. Encoding a whole window only to discard it takes
/// seconds in an unoptimized build.
fn png_is_hopeless(image: &RgbaImage, limit: usize) -> Result<bool, String> {
    // Hardly any page needs a byte per pixel.
    if image.len() / 4 <= limit {
        return Ok(false);
    }
    let row = image.width() as usize * 4;
    let mut rows = Vec::with_capacity(image.len() / 8 + row * 16);
    for band in image.chunks(row * 16).step_by(8) {
        rows.extend_from_slice(band);
    }
    let share = rows.len() as f64 / image.len() as f64;
    let mut sample = RgbaImage::from_raw(image.width(), (rows.len() / row) as u32, rows)
        .ok_or("capture_encode_failed: sample")?;
    let estimate = encode(&mut sample, Format::Png, DEFAULT_QUALITY)?.len() as f64 / share;
    Ok(estimate > limit as f64 * 1.25)
}

fn decode_image(bytes: &[u8]) -> Result<RawFrame, String> {
    if bytes.len() > MAX_RAW_BYTES {
        return Err("capture_budget_exceeded: encoded bytes".into());
    }
    let reader = || {
        image::ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|_| "capture_decode_failed")
    };
    let (width, height) = reader()?
        .into_dimensions()
        .map_err(|_| "capture_decode_failed: dimensions")?;
    check_dimensions(width, height)?;
    let mut reader = reader()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(MAX_RAW_BYTES as u64);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|_| "capture_decode_failed: image or allocation limit")?;
    let opaque = !image.color().has_alpha();
    Ok(RawFrame::Bitmap {
        bytes: image.into_rgba8().into_raw().into(),
        width,
        height,
        stride: width as usize * 4,
        order: PixelOrder::Rgba,
        premultiplied: false,
        opaque,
    })
}

/// An opaque black pixel. The alpha is the highest byte, so every pixel below
/// this value is translucent.
const OPAQUE: u32 = 0xff00_0000;

/// The kept region of a frame, read as rows of RGBA pixels: one `u32` each,
/// red in the lowest byte.
struct Source<'a> {
    bytes: &'a [u8],
    width: u32,
    height: u32,
    stride: usize,
    order: PixelOrder,
    premultiplied: bool,
    opaque: bool,
    /// x, y, width, height in frame pixels, like every mask.
    crop: [u32; 4],
    masks: Vec<[u32; 4]>,
}

impl<'a> Source<'a> {
    fn new(frame: &'a RawFrame, probe: &Probe, crop: Option<RectCss>) -> Result<Self, String> {
        let RawFrame::Bitmap {
            bytes,
            width,
            height,
            stride,
            order,
            premultiplied,
            opaque,
        } = frame
        else {
            return Err("capture_decode_failed: frame is still encoded".into());
        };
        let (width, height, stride) = (*width, *height, *stride);
        check_dimensions(width, height)?;
        if bytes.len() > MAX_RAW_BYTES
            || stride < width as usize * 4
            || stride
                .checked_mul(height as usize)
                .is_none_or(|size| size > bytes.len())
        {
            return Err("capture_budget_exceeded: invalid bitmap stride/buffer".into());
        }
        let viewport = &probe.viewport;
        let crop = mapping(viewport, width, height, crop, None)?.crop_px;
        let sx = f64::from(width) / viewport.width_css;
        let sy = f64::from(height) / viewport.height_css;
        let masks = probe
            .sensitive_rects
            .iter()
            .map(|rect| rect_pixels(*rect, sx, sy, width, height).map(|(pixels, _)| pixels))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            bytes: &bytes[..],
            width,
            height,
            stride,
            order: *order,
            premultiplied: *premultiplied,
            opaque: *opaque,
            crop,
            masks,
        })
    }

    /// Row `y` of the crop, two pixels at a time, without its masks.
    fn read(&self, y: usize, row: &mut [u32]) {
        let start = (self.crop[1] as usize + y) * self.stride + self.crop[0] as usize * 4;
        let (pairs, last) = self.bytes[start..start + row.len() * 4].as_chunks::<8>();
        let mut pair = 0;
        while pair < pairs.len() {
            let two = self.to_rgba(u64::from_le_bytes(pairs[pair]));
            row[pair * 2] = two as u32;
            row[pair * 2 + 1] = (two >> 32) as u32;
            pair += 1;
        }
        if let Some(last) = last.first_chunk() {
            row[pair * 2] = self.to_rgba(u64::from(u32::from_le_bytes(*last))) as u32;
        }
    }

    /// Reorders the channels of the pixels in the low and high half.
    fn to_rgba(&self, two: u64) -> u64 {
        const FIRST: u64 = 0x0000_00ff_0000_00ff;
        let two = match self.order {
            PixelOrder::Rgba => two,
            PixelOrder::Bgra => {
                (two & 0xff00_ff00_ff00_ff00) | ((two >> 16) & FIRST) | ((two & FIRST) << 16)
            }
            PixelOrder::Argb => ((two >> 8) & 0x00ff_ffff_00ff_ffff) | ((two & FIRST) << 24),
            PixelOrder::Abgr => two.swap_bytes().rotate_left(32),
        };
        if self.opaque {
            two | 0xff00_0000_ff00_0000
        } else {
            two
        }
    }

    /// Blacks out the sensitive regions that cross row `y` of the crop.
    fn mask(&self, y: usize, row: &mut [u32]) {
        let [crop_x, crop_y, crop_width, _] = self.crop;
        let y = crop_y + y as u32;
        for [x, top, width, height] in &self.masks {
            if *top <= y && y < top + height {
                let inside = |at: u32| (at.clamp(crop_x, crop_x + crop_width) - crop_x) as usize;
                row[inside(*x)..inside(x + width)].fill(OPAQUE);
            }
        }
    }
}

/// Weighs the colours by the alpha. Only such pixels can be mixed: a
/// transparent one then adds no colour to its neighbours.
fn premultiply(pixel: u32) -> u32 {
    let [r, g, b, alpha] = pixel.to_le_bytes();
    let weigh = |channel: u8| ((u32::from(channel) * u32::from(alpha) + 127) / 255) as u8;
    u32::from_le_bytes([weigh(r), weigh(g), weigh(b), alpha])
}

/// Final bytes of a premultiplied pixel.
fn straighten(pixel: u32) -> [u8; 4] {
    let [r, g, b, alpha] = pixel.to_le_bytes();
    if alpha == 255 {
        return [r, g, b, alpha];
    }
    let full = u32::from(alpha);
    let divide = |channel: u8| {
        (u32::from(channel) * 255 + full / 2)
            .checked_div(full)
            .unwrap_or(0)
            .min(255) as u8
    };
    [divide(r), divide(g), divide(b), alpha]
}

/// Equal within what a lossy or colour-managed source wobbles by.
fn same_colour(a: u32, b: u32) -> bool {
    a == b || (a.to_le_bytes().iter().zip(b.to_le_bytes())).all(|(a, b)| a.abs_diff(b) <= 2)
}

/// Crops, reorders, masks and scales in one pass over the rows that are kept.
///
/// Masks are painted on the source rows, before the filter mixes neighbouring
/// pixels, so nothing under a mask can reach the result. Returns the image and
/// whether the crop was one flat colour before that.
fn compose(source: &Source, width: u32, height: u32) -> (RgbaImage, bool) {
    let mut image = RgbaImage::new(width, height);
    let [_, _, crop_width, crop_height] = source.crop;
    let unscaled = (width, height) == (crop_width, crop_height);
    let row_length = crop_width as usize;
    let (mut first, mut uniform) = (None, true);
    let mut load = |y: usize, row: &mut [u32]| {
        source.read(y, row);
        if uniform {
            let first = *first.get_or_insert(row[0]);
            uniform = row.iter().all(|pixel| same_colour(*pixel, first));
        }
        if !unscaled && !source.premultiplied && !source.opaque {
            let mut x = 0;
            while x < row.len() {
                if row[x] < OPAQUE {
                    row[x] = premultiply(row[x]);
                }
                x += 1;
            }
        }
        source.mask(y, row);
    };
    let rows = image.chunks_exact_mut(width as usize * 4);
    if unscaled {
        let row = &mut vec![0; row_length][..];
        for (y, out) in rows.enumerate() {
            load(y, row);
            let (out, _) = out.as_chunks_mut::<4>();
            let mut x = 0;
            while x < out.len() {
                out[x] = if source.premultiplied {
                    straighten(row[x])
                } else {
                    row[x].to_le_bytes()
                };
                x += 1;
            }
        }
        return (image, uniform);
    }
    let down = Taps::triangle(crop_height, height);
    let across = Taps::triangle(crop_width, width);
    // The source rows under the filter, reused in turn.
    let mut window = vec![0; down.longest * row_length];
    let mut mixed = vec![0; row_length];
    let mut loaded = 0;
    for (y, out) in rows.enumerate() {
        let (start, weights) = down.at(y);
        while loaded < start + weights.len() {
            let slot = loaded % down.longest * row_length;
            load(loaded, &mut window[slot..slot + row_length]);
            loaded += 1;
        }
        mixed.fill(HALF);
        for (row, weight) in (start..).zip(weights) {
            let slot = row % down.longest * row_length;
            add_row(&mut mixed, &window[slot..slot + row_length], *weight);
        }
        across.write_row(&mixed, out.as_chunks_mut::<4>().0);
    }
    (image, uniform)
}

/// The channels of a pixel, spread over four 16-bit lanes. Weights are 256ths
/// that add up to 256, so a lane holds at most 255 * 256 + 128 and one
/// multiplication weighs a whole pixel.
const LANES: u64 = 0x00ff_00ff_00ff_00ff;
/// Rounds a weighted sum to the nearest value.
const HALF: u64 = 0x0080_0080_0080_0080;

fn add_row(sums: &mut [u64], row: &[u32], weight: u64) {
    let mut x = 0;
    while x < row.len() {
        let pixel = row[x] as u64;
        sums[x] += ((pixel & 0x00ff_00ff) | ((pixel & 0xff00_ff00) << 24)) * weight;
        x += 1;
    }
}

/// Triangle filter along one axis: which source pixels make up each output
/// pixel, and how much each of them counts.
struct Taps {
    /// First source pixel and first weight of every output pixel, with one
    /// more entry to mark the end of the weights.
    spans: Vec<(usize, usize)>,
    weights: Vec<u64>,
    /// Most source pixels any output pixel needs.
    longest: usize,
}

impl Taps {
    /// For shrinking `source` pixels to `output`; the filter widens with the
    /// ratio, so every source pixel counts however small the result.
    fn triangle(source: u32, output: u32) -> Self {
        let ratio = f64::from(source) / f64::from(output);
        let mut taps = Self {
            spans: Vec::with_capacity(output as usize + 1),
            weights: Vec::new(),
            longest: 1,
        };
        for index in 0..output {
            let centre = (f64::from(index) + 0.5) * ratio - 0.5;
            let from = (centre - ratio).ceil().max(0.0) as u32;
            let to = ((centre + ratio).floor() as u32).min(source - 1);
            let share = |at: u32| 1.0 - (f64::from(at) - centre).abs() / ratio;
            let total: f64 = (from..=to).map(share).sum();
            let start = taps.weights.len();
            let mut first = from as usize;
            let (mut sum, mut given) = (0.0, 0);
            for at in from..=to {
                sum += share(at) / total;
                // Rounding the running sum keeps the total at exactly 256, so
                // a flat area keeps its colour.
                let upto = (sum * 256.0).round() as u64;
                if upto > given || taps.weights.len() > start {
                    taps.weights.push(upto - given);
                } else {
                    first += 1;
                }
                given = upto;
            }
            taps.longest = taps.longest.max(taps.weights.len() - start);
            taps.spans.push((first, start));
        }
        taps.spans.push((0, taps.weights.len()));
        taps
    }

    fn at(&self, index: usize) -> (usize, &[u64]) {
        let (first, start) = self.spans[index];
        (first, &self.weights[start..self.spans[index + 1].1])
    }

    /// Filters one row of vertical sums across and stores the pixels.
    fn write_row(&self, sums: &[u64], out: &mut [[u8; 4]]) {
        let (spans, weights) = (&self.spans[..], &self.weights[..]);
        let mut x = 0;
        while x < out.len() {
            let (mut at, mut tap) = spans[x];
            let end = spans[x + 1].1;
            let mut sum = HALF;
            while tap < end {
                sum += ((sums[at] >> 8) & LANES) * weights[tap];
                at += 1;
                tap += 1;
            }
            let lanes = (sum >> 8) & LANES;
            out[x] = straighten((lanes | (lanes >> 24)) as u32);
            x += 1;
        }
    }
}

/// Draws the label's badge at the top left corner of its element, moved inside
/// the image where it would stick out. `None` when the element is outside.
fn draw_label(image: &mut RgbaImage, geometry: &Geometry, label: &Label) -> Option<[u32; 2]> {
    /// 3x5 pixel digits, one row per entry, leftmost pixel in the highest bit.
    const DIGITS: [[u8; 5]; 10] = [
        [0b111, 0b101, 0b101, 0b101, 0b111],
        [0b010, 0b110, 0b010, 0b010, 0b111],
        [0b111, 0b001, 0b111, 0b100, 0b111],
        [0b111, 0b001, 0b111, 0b001, 0b111],
        [0b101, 0b101, 0b111, 0b001, 0b001],
        [0b111, 0b100, 0b111, 0b001, 0b111],
        [0b111, 0b100, 0b111, 0b101, 0b111],
        [0b111, 0b001, 0b010, 0b010, 0b010],
        [0b111, 0b101, 0b111, 0b101, 0b111],
        [0b111, 0b101, 0b111, 0b001, 0b111],
    ];
    const WHITE: Rgba<u8> = Rgba([255, 255, 255, 255]);
    const BLUE: Rgba<u8> = Rgba([24, 88, 255, 255]);

    let [sx, _, _, sy, dx, dy] = geometry.css_to_image;
    let (left, top) = (label.rect.x * sx + dx, label.rect.y * sy + dy);
    let right = left + label.rect.width * sx;
    let bottom = top + label.rect.height * sy;
    let (width, height) = image.dimensions();
    if !(right > 0.0 && bottom > 0.0 && left < f64::from(width) && top < f64::from(height)) {
        return None;
    }
    // As large on a dense screen as on any other, and readable in a small image.
    let border = sx.round().clamp(1.0, 4.0) as u32;
    let (dot, pad) = (3 * border, 4 * border);
    let digits: Vec<u32> = label.text.chars().filter_map(|c| c.to_digit(10)).collect();
    let badge_width = pad * 2 + (4 * dot * digits.len() as u32).saturating_sub(dot);
    let badge_height = pad * 2 + 5 * dot;
    let x = (left.round().max(0.0) as u32).min(width.saturating_sub(badge_width));
    let y = (top.round().max(0.0) as u32).min(height.saturating_sub(badge_height));
    fill(image, [x, y, badge_width, badge_height], WHITE);
    fill(
        image,
        [
            x + border,
            y + border,
            badge_width - 2 * border,
            badge_height - 2 * border,
        ],
        BLUE,
    );
    for (index, digit) in (0..).zip(digits) {
        let digit_x = x + pad + index * 4 * dot;
        for (row, bits) in (0..).zip(DIGITS[digit as usize]) {
            for column in (0..3).filter(|column| bits & (0b100 >> column) != 0) {
                let at = [digit_x + column * dot, y + pad + row * dot];
                fill(image, [at[0], at[1], dot, dot], WHITE);
            }
        }
    }
    Some([x, y])
}

fn fill(image: &mut RgbaImage, [x, y, width, height]: [u32; 4], colour: Rgba<u8>) {
    for y in y..(y + height).min(image.height()) {
        for x in x..(x + width).min(image.width()) {
            image.put_pixel(x, y, colour);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Viewport;
    use super::*;

    const WHITE: [u8; 4] = [255; 4];
    const BLACK: [u8; 4] = [0, 0, 0, 255];

    fn css([x, y, width, height]: [f64; 4]) -> RectCss {
        RectCss {
            x,
            y,
            width,
            height,
        }
    }

    /// One CSS pixel per frame pixel.
    fn probe(width: u32, height: u32, sensitive: &[[f64; 4]]) -> Probe {
        let viewport = Viewport {
            width_css: width.into(),
            height_css: height.into(),
            device_pixel_ratio: 1.0,
            visual_scale: 1.0,
            offset_left: 0.0,
            offset_top: 0.0,
        };
        Probe::new(viewport, sensitive.iter().copied().map(css).collect())
    }

    fn frame(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> RawFrame {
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
            opaque: false,
        }
    }

    /// Repeatable, incompressible content.
    fn noise(x: u32, y: u32) -> [u8; 4] {
        let mixed = (x ^ y.rotate_left(16)).wrapping_mul(0x9e37_79b1);
        let [r, g, b, _] = (mixed ^ (mixed >> 15))
            .wrapping_mul(0x85eb_ca77)
            .to_be_bytes();
        [r, g, b, 255]
    }

    fn image(rendered: &Rendered) -> RgbaImage {
        image::load_from_memory(&rendered.bytes)
            .unwrap()
            .into_rgba8()
    }

    fn codes(rendered: &Rendered) -> Vec<&str> {
        rendered
            .warnings
            .iter()
            .map(|warning| warning["code"].as_str().unwrap())
            .collect()
    }

    /// A 6016 px wide frame at the width the pixel budget leaves for it.
    fn reduced(height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> RgbaImage {
        let spec = OutputSpec {
            max_width: Some(5333),
            ..Default::default()
        };
        let rendered =
            render(frame(6016, height, pixel), &probe(6016, height, &[]), &spec).unwrap();
        assert_eq!(rendered.width, 5333);
        image(&rendered)
    }

    #[test]
    fn one_pixel_lines_survive_the_reduction_of_a_6k_frame() {
        let line = |on: bool| if on { BLACK } else { WHITE };
        let columns = reduced(16, |x, _| line(x % 13 == 6));
        let rows = reduced(416, |_, y| line(y % 13 == 6));
        let ratio = 6016.0 / 5333.0;
        for (count, dark) in [
            (
                6016,
                &(|at| 255 - columns.get_pixel(at, 8)[0]) as &dyn Fn(u32) -> u8,
            ),
            (416, &|at| 255 - rows.get_pixel(2000, at)[0]),
        ] {
            for source in (6..count).step_by(13) {
                let at = (f64::from(source) + 0.5) / ratio;
                let near = at as u32 - 2..=at as u32 + 2;
                let ink: u32 = near.clone().map(|at| u32::from(dark(at))).sum();
                // Every line keeps about its share of the width, 255 / ratio,
                // and is still a dark line rather than a grey blur.
                assert!((205..=232).contains(&ink), "line {source}: {ink}");
                assert!(near.map(dark).max().unwrap() > 110, "line {source}");
            }
        }
    }

    #[test]
    fn small_text_survives_the_reduction_of_a_6k_frame() {
        // 3x5 digits with one-pixel strokes. Some differ in a single pixel,
        // so a filter that skips pixels turns one digit into another.
        const DIGITS: [u16; 10] = [
            0b111_101_101_101_111,
            0b010_110_010_010_111,
            0b111_001_111_100_111,
            0b111_001_111_001_111,
            0b101_101_111_001_001,
            0b111_100_111_001_111,
            0b111_100_111_101_111,
            0b111_001_010_010_010,
            0b111_101_111_101_111,
            0b111_101_111_001_111,
        ];
        let lines = DIGITS.map(|digit| {
            reduced(8, |x, y| {
                let inked = x % 4 < 3 && y < 5 && digit >> (14 - y * 3 - x % 4) & 1 == 1;
                if inked { BLACK } else { WHITE }
            })
        });
        for a in 0..10 {
            for b in 0..a {
                for cell in 0..6016 / 4 {
                    let from = cell * 4 * 5333 / 6016;
                    let contrast = (from..=(from + 3).min(5332))
                        .flat_map(|x| (0..5).map(move |y| (x, y)))
                        .map(|(x, y)| {
                            lines[a].get_pixel(x, y)[0].abs_diff(lines[b].get_pixel(x, y)[0])
                        })
                        .max();
                    assert!(
                        contrast > Some(40),
                        "{a} and {b} look alike in cell {cell}: {contrast:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn hidden_pixels_never_reach_the_image() {
        let hidden = [10.3, 7.6, 20.2, 12.9];
        let probe = probe(97, 61, &[hidden]);
        let secret = |x: u32, y: u32| (10..31).contains(&x) && (7..21).contains(&y);
        for (crop, max_width) in [
            (None, None),
            (None, Some(61)),
            (None, Some(9)),
            (Some([15.0, 0.0, 40.0, 40.0]), None),
            (Some([15.0, 10.0, 40.0, 40.0]), Some(33)),
        ] {
            let spec = OutputSpec {
                crop: crop.map(css),
                max_width,
                ..Default::default()
            };
            let [blank, secret] = [
                frame(
                    97,
                    61,
                    |x, y| if secret(x, y) { WHITE } else { noise(x, y) },
                ),
                frame(97, 61, |x, y| {
                    if secret(x, y) {
                        noise(y, x)
                    } else {
                        noise(x, y)
                    }
                }),
            ]
            .map(|frame| render(frame, &probe, &spec).unwrap());
            assert_eq!(blank.bytes, secret.bytes, "{crop:?} at {max_width:?}");
            let [sx, _, _, sy, dx, dy] = blank.geometry.css_to_image;
            let centre = ((20.0 * sx + dx) as u32, (13.0 * sy + dy) as u32);
            if max_width != Some(9) {
                assert_eq!(image(&blank).get_pixel(centre.0, centre.1).0, BLACK);
            }
        }
    }

    #[test]
    fn every_channel_layout_reads_the_same_pixels() {
        let colour = |x: u32, y: u32| {
            let [r, g, b, a] = noise(x + 1, y + 1);
            [r, g, b, a ^ (r / 2)]
        };
        let (width, height) = (13, 7);
        for order in [
            PixelOrder::Rgba,
            PixelOrder::Bgra,
            PixelOrder::Argb,
            PixelOrder::Abgr,
        ] {
            for (premultiplied, opaque) in [(false, false), (true, false), (false, true)] {
                let mut bytes = Vec::new();
                for y in 0..height {
                    for x in 0..width {
                        let [mut r, mut g, mut b, a] = colour(x, y);
                        if premultiplied {
                            [r, g, b] = [r, g, b]
                                .map(|channel| (u32::from(channel) * u32::from(a) / 255) as u8);
                        }
                        bytes.extend(match order {
                            PixelOrder::Rgba => [r, g, b, a],
                            PixelOrder::Bgra => [b, g, r, a],
                            PixelOrder::Argb => [a, r, g, b],
                            PixelOrder::Abgr => [a, b, g, r],
                        });
                    }
                    // Rows are padded; the padding is never a pixel.
                    bytes.extend([0xee; 12]);
                }
                let frame = RawFrame::Bitmap {
                    bytes: bytes.into(),
                    width,
                    height,
                    stride: width as usize * 4 + 12,
                    order,
                    premultiplied,
                    opaque,
                };
                for crop in [[0.0, 0.0, 13.0, 7.0], [3.0, 2.0, 7.0, 4.0]] {
                    let spec = OutputSpec {
                        crop: Some(css(crop)),
                        ..Default::default()
                    };
                    let rendered =
                        render(clone(&frame), &probe(width, height, &[]), &spec).unwrap();
                    for (x, y, pixel) in image(&rendered).enumerate_pixels() {
                        let [r, g, b, a] = colour(x + crop[0] as u32, y + crop[1] as u32);
                        let expected = [r, g, b, if opaque { 255 } else { a }];
                        // Dividing the alpha back out costs some precision.
                        let off = if premultiplied { 255 / a.max(1) + 1 } else { 0 };
                        assert!(
                            pixel
                                .0
                                .iter()
                                .zip(expected)
                                .all(|(a, b)| a.abs_diff(b) <= off),
                            "{x},{y}: {:?} is not {expected:?}",
                            pixel.0
                        );
                    }
                }
            }
        }
    }

    fn clone(frame: &RawFrame) -> RawFrame {
        match frame {
            RawFrame::Encoded(bytes) => RawFrame::Encoded(bytes.clone()),
            RawFrame::Bitmap {
                bytes,
                width,
                height,
                stride,
                order,
                premultiplied,
                opaque,
            } => RawFrame::Bitmap {
                bytes: bytes[..].to_vec().into(),
                width: *width,
                height: *height,
                stride: *stride,
                order: *order,
                premultiplied: *premultiplied,
                opaque: *opaque,
            },
        }
    }

    #[test]
    fn reduction_is_a_triangle_filter_over_every_source_pixel() {
        let source = RgbaImage::from_fn(301, 203, |x, y| Rgba(noise(x / 3, y / 2)));
        for width in [300, 187, 64, 7, 1] {
            let spec = OutputSpec {
                max_width: Some(width),
                ..Default::default()
            };
            let rendered = render(
                frame(301, 203, |x, y| source.get_pixel(x, y).0),
                &probe(301, 203, &[]),
                &spec,
            )
            .unwrap();
            assert_eq!(
                (rendered.width, rendered.height),
                image(&rendered).dimensions()
            );
            let expected = image::imageops::resize(
                &source,
                width,
                rendered.height,
                image::imageops::FilterType::Triangle,
            );
            for (ours, theirs) in image(&rendered).pixels().zip(expected.pixels()) {
                assert!(
                    ours.0.iter().zip(theirs.0).all(|(a, b)| a.abs_diff(b) <= 2),
                    "at width {width}: {ours:?} is not {theirs:?}"
                );
            }
        }
    }

    #[test]
    fn transparent_pixels_lend_no_colour_to_their_neighbours() {
        let glass = |x: u32, _: u32| {
            if x < 50 {
                [200, 0, 0, 255]
            } else {
                [0, 255, 0, 0]
            }
        };
        let spec = OutputSpec {
            max_width: Some(37),
            ..Default::default()
        };
        let rendered = render(frame(100, 20, glass), &probe(100, 20, &[]), &spec).unwrap();
        let image = image(&rendered);
        assert!(image.pixels().any(|pixel| (1..255).contains(&pixel[3])));
        for pixel in image.pixels().filter(|pixel| pixel[3] > 0) {
            assert!(pixel[0] >= 199 && pixel[1] == 0, "{pixel:?}");
        }
    }

    #[test]
    fn jpeg_shows_transparent_areas_as_white() {
        // Dark text on a page without a background.
        let page = |x: u32, _: u32| match x / 16 {
            0 => [0, 0, 0, 0],
            1 => [0, 0, 0, 128],
            _ => BLACK,
        };
        let spec = OutputSpec {
            format: Some(Format::Jpeg),
            quality: Some(100),
            ..Default::default()
        };
        let rendered = render(frame(48, 16, page), &probe(48, 16, &[]), &spec).unwrap();
        let image = image(&rendered);
        for (x, grey) in [(8, 255), (24, 127), (40, 0)] {
            assert!(image.get_pixel(x, 8)[0].abs_diff(grey) <= 2, "at {x}");
        }
    }

    #[test]
    fn requested_resize_reports_the_actual_source_and_encoded_size() {
        for (format, width, height) in [
            (Format::Png, 700, 434),
            (Format::Jpeg, 400, 248),
            (Format::Png, 333, 206),
        ] {
            let spec = OutputSpec {
                format: Some(format),
                max_width: Some(width),
                ..Default::default()
            };
            let shot = render(
                frame(2800, 1736, |_, _| BLACK),
                &probe(2800, 1736, &[]),
                &spec,
            )
            .unwrap();
            assert_eq!(image(&shot).dimensions(), (width, height));
            assert_eq!(shot.downscale["applied"], true);
            assert_eq!(shot.downscale["reason"], "max_width");
            assert_eq!(
                shot.downscale["originalPx"],
                json!({"width":2800.0,"height":1736.0})
            );
            assert_eq!(
                shot.downscale["imagePx"],
                json!({"width":width,"height":height})
            );
            assert!(shot.warnings.is_empty());
        }
    }

    #[test]
    fn an_image_over_the_byte_budget_becomes_jpeg_and_then_shrinks() {
        let shot = |format, max_bytes| {
            let spec = OutputSpec {
                format,
                max_bytes: Some(max_bytes),
                ..Default::default()
            };
            render(frame(300, 200, noise), &probe(300, 200, &[]), &spec)
        };
        let fits = shot(None, 1_000_000).unwrap();
        assert_eq!((fits.mime_type, fits.width), ("image/png", 300));
        assert_eq!(fits.downscale["applied"], false);
        assert_eq!(fits.downscale["reason"], Value::Null);
        assert_eq!(fits.downscale["maxBytes"], 1_000_000);
        assert!(fits.warnings.is_empty());

        let converted = shot(None, 100_000).unwrap();
        assert_eq!((converted.mime_type, converted.width), ("image/jpeg", 300));
        assert_eq!(converted.downscale["applied"], false);
        assert_eq!(converted.downscale["reason"], "byte_budget");
        assert_eq!(converted.downscale["convertedFrom"], "png");
        assert_eq!(codes(&converted), ["capture_reencoded"]);

        let shrunk = shot(None, 10_000).unwrap();
        assert_eq!(shrunk.mime_type, "image/jpeg");
        assert_eq!(shrunk.downscale["applied"], true);
        assert_eq!(shrunk.downscale["reason"], "byte_budget");
        assert_eq!(shrunk.downscale["originalPx"]["width"], 300.0);
        assert_eq!(shrunk.downscale["imagePx"]["width"], shrunk.width);
        assert_eq!(codes(&shrunk), ["capture_reencoded", "capture_downscaled"]);

        // A named format is an answer to what the caller can read.
        let png = shot(Some(Format::Png), 100_000).unwrap();
        assert_eq!(png.mime_type, "image/png");
        assert_eq!(png.downscale["convertedFrom"], Value::Null);
        assert_eq!(codes(&png), ["capture_downscaled"]);

        for (rendered, limit) in [(converted, 100_000), (shrunk, 10_000), (png, 100_000)] {
            // Within the limit, and not needlessly small.
            let used = rendered.bytes.len();
            assert!(used <= limit);
            assert!(rendered.width == 300 || used > limit / 4, "{used}");
            let size = image(&rendered).dimensions();
            assert_eq!(size, (rendered.width, rendered.height));
            let scale = f64::from(rendered.width) / 300.0;
            assert!((rendered.geometry.css_to_image[0] - scale).abs() < 1e-9);
        }
        let error = shot(None, 10).err().unwrap();
        assert!(error.starts_with("capture_budget_exceeded"), "{error}");
    }

    #[test]
    fn a_small_change_on_the_page_does_not_change_the_size_of_the_image() {
        // From picture to picture, one more of 200 rows has changed.
        let width = |changed: u32| {
            let page = |x, y| if y < changed { WHITE } else { noise(x, y) };
            let spec = OutputSpec {
                format: Some(Format::Jpeg),
                max_bytes: Some(20_000),
                ..Default::default()
            };
            let rendered = render(frame(300, 200, page), &probe(300, 200, &[]), &spec);
            rendered.unwrap().width
        };
        let mut widths: Vec<u32> = (0..20).map(width).collect();
        widths.dedup();
        // The 20 rows together may be worth one step.
        assert!(widths.len() <= 2, "{widths:?}");
    }

    #[test]
    fn a_png_is_only_skipped_when_it_would_be_over_the_budget() {
        let page = |x: u32, y: u32| {
            if (x / 2 * y / 3).is_multiple_of(7) {
                BLACK
            } else {
                WHITE
            }
        };
        let half = |x: u32, y: u32| if y < 100 { WHITE } else { noise(x, y) };
        for pixel in [&page as &dyn Fn(u32, u32) -> [u8; 4], &half, &noise] {
            let mut image = RgbaImage::from_fn(200, 300, |x, y| Rgba(pixel(x, y)));
            let size = encode(&mut image, Format::Png, 80).unwrap().len();
            assert!(!png_is_hopeless(&image, size).unwrap());
            assert!(png_is_hopeless(&image, size / 5).unwrap());
        }
    }

    #[test]
    fn quality_only_counts_for_jpeg_and_webp_says_so() {
        let shot = |format, quality| {
            let spec = OutputSpec {
                format: Some(format),
                quality,
                ..Default::default()
            };
            render(frame(64, 64, noise), &probe(64, 64, &[]), &spec).unwrap()
        };
        let (low, high) = (shot(Format::Jpeg, Some(10)), shot(Format::Jpeg, Some(95)));
        assert!(low.bytes.len() < high.bytes.len());
        assert!(low.warnings.is_empty());
        let webp = shot(Format::Webp, Some(10));
        assert_eq!(codes(&webp), ["quality_ignored"]);
        assert_eq!(webp.bytes, shot(Format::Webp, None).bytes);
        assert!(shot(Format::Webp, None).warnings.is_empty());
        assert!(
            image(&webp)
                .enumerate_pixels()
                .all(|(x, y, p)| p.0 == noise(x, y))
        );
        for (name, format) in [("jpg", Format::Jpeg), ("webp", Format::Webp)] {
            assert_eq!(Format::parse(name), Some(format));
        }
        assert_eq!(Format::parse("gif"), None);
    }

    #[test]
    fn labels_mark_their_elements_in_the_final_image() {
        let label = |text: &str, rect| Label {
            text: text.into(),
            rect: css(rect),
        };
        let spec = OutputSpec {
            crop: Some(css([100.0, 50.0, 200.0, 100.0])),
            max_width: Some(100),
            labels: vec![
                label("1", [120.0, 60.0, 30.0, 10.0]),
                label("12", [280.0, 140.0, 90.0, 90.0]),
                label("3", [90.0, 130.0, 20.0, 40.0]),
                label("4", [10.0, 10.0, 20.0, 20.0]),
            ],
            ..Default::default()
        };
        let rendered = render(frame(400, 200, |_, _| WHITE), &probe(400, 200, &[]), &spec).unwrap();
        // Half size, minus the crop; inside the image; nothing for an element
        // outside of it.
        assert_eq!(
            rendered.labels,
            [Some([10, 5]), Some([71, 27]), Some([0, 27]), None]
        );
        let image = image(&rendered);
        for [x, y] in rendered.labels.iter().flatten() {
            assert_eq!(image.get_pixel(x + 2, y + 2).0, [24, 88, 255, 255]);
        }
        assert_eq!(image.get_pixel(60, 10).0, WHITE);
    }

    #[test]
    fn labels_are_as_large_on_a_dense_screen_as_on_any_other() {
        // Size of the badge of an element at 10,10 of a 100x60 px page.
        let badge = |density: u32, max_width| {
            let mut probe = probe(100, 60, &[]);
            probe.viewport.device_pixel_ratio = density.into();
            let spec = OutputSpec {
                max_width,
                labels: vec![Label {
                    text: "12".into(),
                    rect: css([10.0, 10.0, 30.0, 30.0]),
                }],
                ..Default::default()
            };
            let frame = frame(100 * density, 60 * density, |_, _| BLACK);
            let image = image(&render(frame, &probe, &spec).unwrap());
            let drawn = |along: &dyn Fn(u32) -> [u8; 4], length| {
                (0..length).filter(|at| along(*at) != BLACK).count()
            };
            let at = 10 * image.width() / 100;
            (
                drawn(&|x| image.get_pixel(x, at).0, image.width()),
                drawn(&|y| image.get_pixel(at, y).0, image.height()),
            )
        };
        assert_eq!(badge(1, None), (29, 23));
        assert_eq!(badge(2, None), (58, 46));
        assert_eq!(badge(3, None), (87, 69));
        // A smaller picture keeps them readable.
        assert_eq!(badge(2, Some(100)), (29, 23));
        assert_eq!(badge(2, Some(60)), (29, 23));
    }

    #[test]
    fn a_blank_frame_is_recognised_whatever_is_drawn_on_it() {
        let uniform = |pixel: &dyn Fn(u32, u32) -> [u8; 4], max_width| {
            let spec = OutputSpec {
                crop: Some(css([0.0, 0.0, 80.0, 60.0])),
                max_width,
                labels: vec![Label {
                    text: "1".into(),
                    rect: css([5.0, 5.0, 10.0, 10.0]),
                }],
                ..Default::default()
            };
            let probe = probe(100, 60, &[[20.0, 20.0, 10.0, 10.0]]);
            render(frame(100, 60, pixel), &probe, &spec)
                .unwrap()
                .uniform
        };
        for max_width in [None, Some(31)] {
            assert!(uniform(&|_, _| WHITE, max_width));
            assert!(uniform(
                &|x, _| if x < 80 { WHITE } else { BLACK },
                max_width
            ));
            assert!(uniform(
                &|x, _| [254 + (x % 2) as u8, 255, 254, 255],
                max_width
            ));
            for dot in [(0, 1), (79, 59)] {
                let dotted = |x, y| if (x, y) == dot { BLACK } else { WHITE };
                assert!(!uniform(&dotted, max_width));
            }
        }
    }

    #[test]
    fn encoded_frames_are_limited_by_their_pixels_not_the_output_budget() {
        let mut png = Vec::new();
        let source = RgbaImage::from_fn(8, 8, |x, y| Rgba(noise(x, y)));
        PngEncoder::new(&mut png)
            .write_image(&source, 8, 8, ExtendedColorType::Rgba8)
            .unwrap();
        // Bytes after the image's end do not count as pixels.
        png.resize(MAX_ENCODED_BYTES + 1, 0);
        let rendered = render(
            RawFrame::Encoded(png),
            &probe(8, 8, &[]),
            &OutputSpec::default(),
        )
        .unwrap();
        assert_eq!(image(&rendered), source);
        assert_eq!(rendered.timings["decode"]["status"], "measured");
        let error = |frame, width| {
            let spec = OutputSpec {
                max_width: Some(width),
                ..Default::default()
            };
            render(frame, &probe(8, 8, &[]), &spec).err().unwrap()
        };
        assert!(error(RawFrame::Encoded(vec![1, 2, 3, 4]), 8).starts_with("capture_decode_failed"));
        assert!(error(frame(8, 8, noise), 0).starts_with("invalid_arguments"));
        let mut short = frame(8, 8, noise);
        if let RawFrame::Bitmap { stride, .. } = &mut short {
            *stride += 1;
        }
        assert!(error(short, 8).starts_with("capture_budget_exceeded"));
    }
}
