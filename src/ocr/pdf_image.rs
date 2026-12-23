//! Direct page-image extraction for image-only PDF pages.
//!
//! A scanned page usually paints exactly one image over the whole page. Its
//! embedded stream *is* the page bitmap, so pdfium does not have to rasterize
//! it: reusing the stream skips the render, and for JPEG/JPX it also skips the
//! decode→encode round trip that `extract_image`-style paths pay.
//!
//! The classifier is deliberately conservative. Anything that could make the
//! embedded image differ from the rendered page — a text layer (checked by the
//! caller), several images, a form XObject, a page rotation, a rotated or
//! sheared placement, a mask, an unusual colour space or a low effective
//! resolution — returns `Err` and the caller renders the page exactly as
//! before. A fallback is always correct; a wrong direct hit is not.
//!
//! The image spans the page box, so image pixels and the rendered page share
//! one linear frame: `PageLines` can keep using pixel coordinates and the
//! native-line merge (`merge_native_into_ocr`) keeps working unchanged.

use std::collections::BTreeMap;
use std::time::Instant;

use lopdf::{Dictionary, Document, Object, ObjectId, content::Content};

use crate::ocr::OcrError;

/// Minimum effective resolution for a direct hit. Below this the embedded
/// image is visibly coarser than the 300 dpi the scanner profile assumes, and
/// re-rendering at the requested DPI is cheaper for the recognizer than
/// recognizing a blurry upscale.
const MIN_DPI: f32 = 200.0;

/// Minimum fraction of the page box the image has to cover.
const MIN_COVERAGE: f32 = 0.90;

const IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// Why a page was not taken directly. Logged only with `--timing`.
pub(crate) type Skip = &'static str;

/// Encoding of the embedded stream, which determines the decode cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectKind {
    /// `DCTDecode`: the stream is a JPEG file; copy it, let the OCR decoder
    /// read it once.
    Jpeg,
    /// `JPXDecode`: JPEG 2000. Copied too, but the decoder may not support it;
    /// `extract` then reports an error and the caller renders.
    Jpx,
    /// `FlateDecode`: raw samples after inflate, no PNG re-encode.
    Flate,
    /// No filter: raw samples already.
    Raw,
}

impl DirectKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            DirectKind::Jpeg => "jpeg",
            DirectKind::Jpx => "jpx",
            DirectKind::Flate => "flate",
            DirectKind::Raw => "raw",
        }
    }
}

/// A page that passed classification, before its pixels are decoded.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DirectPlan {
    /// The image XObject stream.
    pub image: ObjectId,
    pub width: u32,
    pub height: u32,
    /// Colour components in the stream (1 = gray, 3 = RGB).
    pub components: u8,
    pub kind: DirectKind,
    /// Page box in PDF points: `[left, bottom, right, top]`.
    pub page_rect: [f32; 4],
    /// Effective resolution of the placed image (min of both axes).
    pub dpi: f32,
    /// Fraction of the page box the image covers.
    pub coverage: f32,
    /// Placement matrix `[a b c d e f]` (axis-aligned; checked).
    pub transform: [f32; 6],
}

/// Pixels decoded from a direct page image.
pub(crate) struct DirectPixels {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub kind: DirectKind,
    pub page_rect: [f32; 4],
    pub dpi: f32,
    /// Image-to-page placement matrix `[a b c d e f]`.
    pub transform: [f32; 6],
    /// Time spent copying the code stream (JPEG/JPX) or inflating it.
    pub copy_ms: f64,
    /// Time spent turning the stream into RGB.
    pub decode_ms: f64,
}

/// A parsed PDF held next to the pdfium document for direct image extraction.
///
/// Parsing is done once per conversion; `plan` is cheap enough to call per
/// page (it decompresses only the page's content stream).
pub(crate) struct DirectDocument {
    document: Document,
    pages: BTreeMap<u32, ObjectId>,
}

impl DirectDocument {
    pub(crate) fn new(document: Document) -> Self {
        let pages = document.get_pages();
        Self { document, pages }
    }

    /// Classifies one page. `Err` carries the reason it must be rendered.
    pub(crate) fn plan(&self, number: u32) -> Result<DirectPlan, Skip> {
        let id = *self.pages.get(&number).ok_or("page not in lopdf")?;
        let page = self.document.get_dictionary(id).map_err(|_| "page dictionary")?;

        if inherited_rotation(&self.document, page) != 0 {
            return Err("page /Rotate");
        }
        let page_rect = page_box(&self.document, page).ok_or("page box")?;
        let page_area = (page_rect[2] - page_rect[0]) * (page_rect[3] - page_rect[1]);
        if page_area <= 0.0 {
            return Err("empty page box");
        }

        let resources = page_resources(&self.document, page).ok_or("no resources")?;
        let xobjects =
            resolve_dict(&self.document, resources.get(b"XObject").ok()).ok_or("no xobjects")?;

        let content = self.document.get_page_content(id);
        let parsed = Content::decode(&content).map_err(|_| "content stream")?;
        let mut ctm = IDENTITY;
        let mut stack: Vec<[f32; 6]> = Vec::new();
        let mut drawn: Vec<(ObjectId, [f32; 6])> = Vec::new();
        let mut forms = 0usize;
        let mut painted_after_image = false;
        for operation in &parsed.operations {
            match operation.operator.as_str() {
                "q" => stack.push(ctm),
                "Q" => ctm = stack.pop().unwrap_or(IDENTITY),
                "cm" => {
                    let matrix = matrix(&operation.operands).ok_or("cm operands")?;
                    ctm = concat(matrix, ctm);
                }
                "Do" => {
                    let Some(name) = operation.operands.first().and_then(|o| o.as_name().ok())
                    else {
                        continue;
                    };
                    let Some(object) = xobjects.get(name).ok() else {
                        continue;
                    };
                    let Object::Reference(image_id) = object else {
                        return Err("inline xobject");
                    };
                    let stream = self
                        .document
                        .get_object(*image_id)
                        .ok()
                        .and_then(|o| o.as_stream().ok())
                        .ok_or("xobject stream")?;
                    match stream.dict.get(b"Subtype").ok().and_then(|o| o.as_name().ok()) {
                        Some(b"Image") => drawn.push((*image_id, ctm)),
                        Some(b"Form") => forms += 1,
                        _ => {}
                    }
                }
                // An inline image is a different code path; do not guess.
                "BI" => return Err("inline image"),
                // A clip restricts what the image actually paints; a
                // transparency state can make it translucent. Both make the
                // embedded stream differ from the rendered page.
                "W" | "W*" => return Err("clip path"),
                "gs" => return Err("graphics state"),
                // Text painted with the image would be missing from a direct
                // extraction. The caller normally catches a text layer, but a
                // font without a ToUnicode map may not show up as items.
                "Tj" | "TJ" | "'" | "\"" => return Err("text painting"),
                // Vector paint after the image (a redaction bar, a stamp) is
                // visible in the render but absent from the embedded stream.
                "f" | "F" | "f*" | "B" | "B*" | "S" | "s" | "b" | "b*" | "sh"
                    if !drawn.is_empty() =>
                {
                    painted_after_image = true;
                }
                _ => {}
            }
        }
        if forms > 0 {
            return Err("form xobject");
        }
        if painted_after_image {
            return Err("paint after image");
        }
        let [(image, transform)] = drawn.as_slice() else {
            return Err(if drawn.is_empty() { "no image" } else { "multiple images" });
        };

        // Axis-aligned, upright placement only. `b`/`c` are the rotation and
        // shear terms; a mirrored or rotated placement would flip the OCR
        // frame relative to the page.
        let [a, b, c, d, e, f] = *transform;
        let epsilon = 0.01 * a.abs().max(d.abs()).max(1.0);
        if a <= 0.0 || d <= 0.0 || b.abs() > epsilon || c.abs() > epsilon {
            return Err("rotated/sheared placement");
        }
        let placed = [e, f, e + a, f + d];
        let coverage = overlap_area(placed, page_rect) / page_area;
        if coverage < MIN_COVERAGE {
            return Err("image does not fill the page");
        }

        let stream = self
            .document
            .get_object(*image)
            .ok()
            .and_then(|o| o.as_stream().ok())
            .ok_or("image stream")?;
        let dict = &stream.dict;
        let width = positive_u32(dict, b"Width").ok_or("image width")?;
        let height = positive_u32(dict, b"Height").ok_or("image height")?;
        let bits = dict
            .get(b"BitsPerComponent")
            .ok()
            .and_then(|o| o.as_i64().ok())
            .ok_or("bits per component")?;
        if bits != 8 {
            return Err("bits per component != 8");
        }
        if dict.get(b"SMask").is_ok() || dict.get(b"Mask").is_ok() {
            return Err("image mask");
        }
        if dict.get(b"ImageMask").ok().and_then(|o| o.as_bool().ok()) == Some(true) {
            return Err("stencil mask");
        }
        let (space, components) = dict
            .get(b"ColorSpace")
            .ok()
            .and_then(|o| color_space(&self.document, o))
            .ok_or("colour space")?;
        // An ICC profile may describe a transfer curve that is not the
        // identity. Copying the encoded samples as `r=g=b` would then shift
        // the whole page's brightness; let pdfium colour-manage it instead.
        if space == ColorSpace::IccGray {
            return Err("icc gray colour space");
        }
        if !decode_is_identity(&self.document, dict, components) {
            return Err("non-identity /Decode");
        }
        let samples = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(components as usize))
            .ok_or("image too large")?;
        if samples > (1usize << 31) {
            return Err("image too large");
        }
        let kind = direct_kind(stream).ok_or("filter")?;
        if kind == DirectKind::Raw && dict.get(b"DecodeParms").is_ok() {
            return Err("raw predictor");
        }

        let dpi = (width as f32 * 72.0 / a).min(height as f32 * 72.0 / d);
        if dpi < MIN_DPI {
            return Err("low effective dpi");
        }

        Ok(DirectPlan {
            image: *image,
            width,
            height,
            components,
            kind,
            page_rect,
            dpi,
            coverage,
            transform: *transform,
        })
    }

    /// Decodes a classified page. `Err` means the caller must render.
    pub(crate) fn extract(&self, plan: &DirectPlan) -> Result<DirectPixels, String> {
        let stream = self
            .document
            .get_object(plan.image)
            .map_err(|error| format!("image object: {error}"))?
            .as_stream()
            .map_err(|error| format!("image stream: {error}"))?;

        let started = Instant::now();
        let (rgb, width, height, copy_ms, decode_ms) = match plan.kind {
            DirectKind::Jpeg => {
                let encoded = stream.content.clone();
                let copy_ms = millis(started.elapsed());
                let decode_started = Instant::now();
                // `qppocr::decode_bytes` applies EXIF orientation. PDF
                // decoders do not: the image is placed by the page matrix, so
                // auto-rotating here would swap width/height (or mirror the
                // page) behind every coordinate consumer. Decode the JPEG
                // sample array as-is.
                let decoded =
                    image::load_from_memory_with_format(&encoded, image::ImageFormat::Jpeg)
                        .map_err(|error| format!("jpeg decode: {error}"))?;
                let decoded = decoded.to_rgb8();
                let (width, height) = decoded.dimensions();
                let decode_ms = millis(decode_started.elapsed());
                if width != plan.width || height != plan.height {
                    return Err("decoded size does not match /Width /Height".to_string());
                }
                (decoded.into_raw(), width, height, copy_ms, decode_ms)
            }
            DirectKind::Jpx => {
                let encoded = stream.content.clone();
                let copy_ms = millis(started.elapsed());
                let decode_started = Instant::now();
                let decoded = qppocr::decode_bytes(&encoded)
                    .map_err(|error| format!("{} decode: {error}", plan.kind.label()))?;
                let decode_ms = millis(decode_started.elapsed());
                let (width, height) = (decoded.w as u32, decoded.h as u32);
                if width != plan.width || height != plan.height {
                    return Err("decoded size does not match /Width /Height".to_string());
                }
                (decoded.data, width, height, copy_ms, decode_ms)
            }
            DirectKind::Flate | DirectKind::Raw => {
                let samples = match plan.kind {
                    // A predictor (PNG/TIFF) is applied inside `decode_filters`;
                    // the limit keeps a decompression bomb bounded.
                    DirectKind::Flate => stream
                        .decompressed_content_with_limit(expected_samples(plan) * 2 + (1 << 20))
                        .map_err(|error| format!("inflate: {error}"))?,
                    _ => stream.content.clone(),
                };
                let copy_ms = millis(started.elapsed());
                let decode_started = Instant::now();
                let rgb = samples_to_rgb(samples, plan).ok_or("truncated samples")?;
                (rgb, plan.width, plan.height, copy_ms, millis(decode_started.elapsed()))
            }
        };
        Ok(DirectPixels {
            width,
            height,
            rgb,
            kind: plan.kind,
            page_rect: plan.page_rect,
            dpi: plan.dpi,
            transform: plan.transform,
            copy_ms,
            decode_ms,
        })
    }

    /// Validates that a direct page's pixels are usable and returns them, or
    /// logs the reason it fell back.
    pub(crate) fn pixels(
        &self,
        plan: &DirectPlan,
        number: u32,
        timing: bool,
    ) -> Result<DirectPixels, OcrError> {
        match self.extract(plan) {
            Ok(pixels) => {
                if timing {
                    log::info!(
                        "PDF page {number}: direct {} {}x{} copy {:.1} ms decode {:.1} ms \
                         ({:.0} dpi, {:.0}% of page)",
                        pixels.kind.label(),
                        pixels.width,
                        pixels.height,
                        pixels.copy_ms,
                        pixels.decode_ms,
                        pixels.dpi,
                        plan.coverage * 100.0,
                    );
                    log::debug!(
                        "PDF page {number}: direct placement {:?} page rect {:?}",
                        pixels.transform,
                        pixels.page_rect,
                    );
                }
                Ok(pixels)
            }
            Err(reason) => {
                if timing {
                    log::info!("PDF page {number}: direct failed ({reason}); rendering");
                }
                Err(OcrError::Engine(format!("direct image: {reason}")))
            }
        }
    }
}

fn millis(duration: std::time::Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn expected_samples(plan: &DirectPlan) -> usize {
    plan.width as usize * plan.height as usize * plan.components as usize
}

/// Expands raw samples to packed RGB, or `None` when the stream is short.
fn samples_to_rgb(mut samples: Vec<u8>, plan: &DirectPlan) -> Option<Vec<u8>> {
    let pixels = plan.width as usize * plan.height as usize;
    match plan.components {
        3 => {
            if samples.len() < pixels * 3 {
                return None;
            }
            // Reuse the buffer: the inflate output is already packed RGB.
            samples.truncate(pixels * 3);
            Some(samples)
        }
        1 => {
            if samples.len() < pixels {
                return None;
            }
            let mut rgb = Vec::with_capacity(pixels * 3);
            for &value in &samples[..pixels] {
                rgb.extend_from_slice(&[value, value, value]);
            }
            Some(rgb)
        }
        _ => None,
    }
}

fn positive_u32(dict: &Dictionary, key: &[u8]) -> Option<u32> {
    let value = dict.get(key).ok()?.as_i64().ok()?;
    u32::try_from(value).ok().filter(|value| *value > 0)
}

fn direct_kind(stream: &lopdf::Stream) -> Option<DirectKind> {
    let filters = match stream.dict.get(b"Filter") {
        Err(_) => Vec::new(),
        Ok(_) => stream
            .filters()
            .ok()?
            .into_iter()
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect::<Vec<_>>(),
    };
    match filters.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => Some(DirectKind::Raw),
        ["FlateDecode"] => Some(DirectKind::Flate),
        ["DCTDecode"] => Some(DirectKind::Jpeg),
        ["JPXDecode"] => Some(DirectKind::Jpx),
        _ => None,
    }
}

/// How the direct path has to turn one sample into RGB.
///
/// `IccGray` is kept separate because a one-channel ICC profile is not
/// necessarily DeviceGray: copying the sample is only safe for an explicit
/// gray colour space with an identity decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorSpace {
    Gray,
    Rgb,
    IccGray,
}

fn color_space(document: &Document, object: &Object) -> Option<(ColorSpace, u8)> {
    let object = resolve(document, object);
    match object {
        Object::Name(name) => match name.as_slice() {
            b"DeviceRGB" | b"CalRGB" => Some((ColorSpace::Rgb, 3)),
            b"DeviceGray" | b"CalGray" => Some((ColorSpace::Gray, 1)),
            _ => None,
        },
        Object::Array(items) => {
            let first = items.first().and_then(|o| o.as_name().ok())?;
            if first != b"ICCBased" {
                return None;
            }
            let stream = items
                .get(1)
                .map(|object| resolve(document, object))
                .and_then(|object| object.as_stream().ok())?;
            let count = stream.dict.get(b"N").ok()?.as_i64().ok()?;
            match count {
                1 => Some((ColorSpace::IccGray, 1)),
                3 => Some((ColorSpace::Rgb, 3)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn decode_is_identity(document: &Document, dict: &Dictionary, components: u8) -> bool {
    let Ok(object) = dict.get(b"Decode") else {
        return true;
    };
    let Some(values) = resolve_array(document, object) else {
        return false;
    };
    if values.len() != components as usize * 2 {
        return false;
    }
    values.chunks(2).all(|pair| {
        let low = pair[0].as_float().ok().or_else(|| pair[0].as_i64().ok().map(|v| v as f32));
        let high = pair[1].as_float().ok().or_else(|| pair[1].as_i64().ok().map(|v| v as f32));
        low == Some(0.0) && high == Some(1.0)
    })
}

fn resolve<'a>(document: &'a Document, object: &'a Object) -> &'a Object {
    match object {
        Object::Reference(id) => document.get_object(*id).unwrap_or(object),
        other => other,
    }
}

fn resolve_array<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Vec<Object>> {
    resolve(document, object).as_array().ok()
}

fn resolve_dict<'a>(document: &'a Document, object: Option<&'a Object>) -> Option<&'a Dictionary> {
    match object? {
        Object::Dictionary(dict) => Some(dict),
        Object::Reference(id) => document.get_dictionary(*id).ok(),
        _ => None,
    }
}

/// Resources can be inherited from an ancestor `/Pages` node.
fn page_resources<'a>(document: &'a Document, page: &'a Dictionary) -> Option<&'a Dictionary> {
    let mut current = Some(page);
    for _ in 0..32 {
        let node = current?;
        if let Some(resources) = resolve_dict(document, node.get(b"Resources").ok()) {
            return Some(resources);
        }
        current = resolve_dict(document, node.get(b"Parent").ok());
    }
    None
}

/// `/Rotate` is inheritable; normalise to 0/90/180/270.
fn inherited_rotation(document: &Document, page: &Dictionary) -> i64 {
    let mut current = Some(page);
    for _ in 0..32 {
        let Some(node) = current else { break };
        if let Ok(value) = node.get(b"Rotate")
            && let Some(angle) =
                value.as_i64().ok().or_else(|| value.as_float().ok().map(|v| v as i64))
        {
            let normalised = angle.rem_euclid(360);
            return if normalised == 0 { 0 } else { normalised };
        }
        current = resolve_dict(document, node.get(b"Parent").ok());
    }
    0
}

/// CropBox wins over MediaBox, like the renderer.
fn page_box(document: &Document, page: &Dictionary) -> Option<[f32; 4]> {
    let mut current = Some(page);
    for _ in 0..32 {
        let node = current?;
        for key in [b"CropBox".as_slice(), b"MediaBox".as_slice()] {
            if let Some(rect) = rect(document, node.get(key).ok()) {
                return Some(rect);
            }
        }
        current = resolve_dict(document, node.get(b"Parent").ok());
    }
    None
}

fn rect(document: &Document, object: Option<&Object>) -> Option<[f32; 4]> {
    let values = resolve_array(document, object?)?;
    if values.len() != 4 {
        return None;
    }
    let mut rect = [0.0f32; 4];
    for (index, value) in values.iter().enumerate() {
        rect[index] = value.as_float().ok().or_else(|| value.as_i64().ok().map(|v| v as f32))?;
    }
    // PDF rectangles may be written in either corner order.
    if rect[0] > rect[2] {
        rect.swap(0, 2);
    }
    if rect[1] > rect[3] {
        rect.swap(1, 3);
    }
    Some(rect)
}

fn matrix(operands: &[Object]) -> Option<[f32; 6]> {
    if operands.len() < 6 {
        return None;
    }
    let mut matrix = [0.0f32; 6];
    for (index, operand) in operands.iter().take(6).enumerate() {
        matrix[index] =
            operand.as_float().ok().or_else(|| operand.as_i64().ok().map(|v| v as f32))?;
    }
    Some(matrix)
}

/// `cm` concatenation: the new CTM is the existing CTM applied after the new
/// matrix (`CTM_new = CTM * M`), because user coordinates flow through the
/// newly set matrix first.
fn concat(matrix: [f32; 6], ctm: [f32; 6]) -> [f32; 6] {
    let [a, b, c, d, e, f] = matrix;
    let [ca, cb, cc, cd, ce, cf] = ctm;
    [
        ca * a + cc * b,
        cb * a + cd * b,
        ca * c + cc * d,
        cb * c + cd * d,
        ca * e + cc * f + ce,
        cb * e + cd * f + cf,
    ]
}

fn overlap_area(left: [f32; 4], right: [f32; 4]) -> f32 {
    let width = left[2].min(right[2]) - left[0].max(right[0]);
    let height = left[3].min(right[3]) - left[1].max(right[1]);
    if width <= 0.0 || height <= 0.0 { 0.0 } else { width * height }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    /// Builds a one-page PDF whose content paints `image` over `rect`.
    fn pdf(
        page_rect: [f32; 4],
        image: lopdf::Stream,
        image_extra: Dictionary,
        content: &str,
        page_extra: Dictionary,
    ) -> Document {
        pdf_with_image(page_rect, image, image_extra, content, page_extra).0
    }

    /// Like [`pdf`], but also returns the image object id so a test can add
    /// an indirect object (an ICC profile stream) after the document exists.
    fn pdf_with_image(
        page_rect: [f32; 4],
        mut image: lopdf::Stream,
        image_extra: Dictionary,
        content: &str,
        page_extra: Dictionary,
    ) -> (Document, lopdf::ObjectId) {
        let mut document = Document::with_version("1.4");
        let pages_id = document.new_object_id();
        let page_id = document.new_object_id();
        for (key, value) in image_extra.iter() {
            image.dict.set(key.clone(), value.clone());
        }
        let image_id = document.add_object(image);
        let content_id =
            document.add_object(lopdf::Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let resources = dictionary! {
            "XObject" => dictionary! {
                "Im0" => Object::Reference(image_id),
            },
        };
        let mut page = dictionary! {
            "Type" => "Page",
            "Parent" => Object::Reference(pages_id),
            "MediaBox" => vec![page_rect[0].into(), page_rect[1].into(), page_rect[2].into(), page_rect[3].into()],
            "Resources" => resources,
            "Contents" => Object::Reference(content_id),
        };
        for (key, value) in page_extra.iter() {
            page.set(key.clone(), value.clone());
        }
        document.objects.insert(page_id, Object::Dictionary(page));
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => Object::Reference(pages_id),
        });
        document.trailer.set("Root", Object::Reference(catalog_id));
        (document, image_id)
    }

    fn rgb_stream(width: u32, height: u32, value: u8) -> lopdf::Stream {
        let mut stream = lopdf::Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => i64::from(width),
                "Height" => i64::from(height),
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
            },
            vec![value; width as usize * height as usize * 3],
        );
        stream.compress().unwrap();
        stream
    }

    fn gray_stream(width: u32, height: u32, value: u8) -> lopdf::Stream {
        let mut stream = lopdf::Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => i64::from(width),
                "Height" => i64::from(height),
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceGray",
            },
            vec![value; width as usize * height as usize],
        );
        stream.compress().unwrap();
        stream
    }

    /// A two-tone JPEG carrying an EXIF orientation tag. Left is red, right
    /// blue, so a 90° auto-rotation would move blue into the first row.
    fn jpeg_with_exif_orientation(width: u32, height: u32, orientation: u16) -> Vec<u8> {
        let mut raw = Vec::with_capacity(width as usize * height as usize * 3);
        for _y in 0..height {
            for x in 0..width {
                if x < width / 2 {
                    raw.extend_from_slice(&[220, 20, 20]);
                } else {
                    raw.extend_from_slice(&[20, 20, 220]);
                }
            }
        }
        let rgb = image::RgbImage::from_raw(width, height, raw).unwrap();
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
            .encode_image(&rgb)
            .unwrap();

        // Minimal big-endian TIFF header + one IFD entry (0x0112).
        let mut app1 = Vec::new();
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(b"MM\0\x2a\0\0\0\x08");
        app1.extend_from_slice(&1u16.to_be_bytes());
        app1.extend_from_slice(&0x0112u16.to_be_bytes());
        app1.extend_from_slice(&3u16.to_be_bytes());
        app1.extend_from_slice(&1u32.to_be_bytes());
        app1.extend_from_slice(&orientation.to_be_bytes());
        app1.extend_from_slice(&[0, 0]);
        app1.extend_from_slice(&0u32.to_be_bytes());

        let mut out = Vec::with_capacity(jpeg.len() + app1.len() + 4);
        out.extend_from_slice(&jpeg[..2]);
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&u16::try_from(app1.len() + 2).unwrap().to_be_bytes());
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    fn full_page_pdf(width: u32, height: u32) -> Document {
        pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(width, height, 200),
            dictionary! {},
            "q 595 0 0 842 0 0 cm /Im0 Do Q",
            dictionary! {},
        )
    }

    #[test]
    fn full_page_flate_image_is_direct() {
        let document = DirectDocument::new(full_page_pdf(2480, 3509));
        let plan = document.plan(1).expect("full page image should classify");
        assert_eq!(plan.kind, DirectKind::Flate);
        assert_eq!((plan.width, plan.height), (2480, 3509));
        assert!((plan.dpi - 300.2).abs() < 1.0, "dpi {}", plan.dpi);
        assert!(plan.coverage > 0.99);
        let pixels = document.extract(&plan).unwrap();
        assert_eq!(pixels.rgb.len(), 2480 * 3509 * 3);
        assert_eq!(pixels.rgb[0], 200);
    }

    #[test]
    fn page_box_offset_and_oversized_placement_still_direct() {
        // The sample corpus places the image a hair outside the box.
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(2480, 3509, 7),
            dictionary! {},
            "q 595.0016 0 0 841.8793 0 0.0593 cm /Im0 Do Q",
            dictionary! {},
        );
        let plan = DirectDocument::new(document).plan(1).unwrap();
        assert!(plan.coverage > 0.99);
    }

    #[test]
    fn half_page_image_falls_back() {
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(2480, 1755, 0),
            dictionary! {},
            "q 595 0 0 421 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("image does not fill the page"));
    }

    #[test]
    fn low_resolution_image_falls_back() {
        // 595×842 points at ~24 dpi.
        let document = full_page_pdf(200, 283);
        assert_eq!(DirectDocument::new(document).plan(1), Err("low effective dpi"));
    }

    #[test]
    fn rotated_placement_falls_back() {
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(2480, 3509, 0),
            dictionary! {},
            "q 0 595 -842 0 842 0 cm /Im0 Do Q",
            dictionary! {},
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("rotated/sheared placement"));
    }

    #[test]
    fn multiple_image_draws_fall_back() {
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(2480, 3509, 0),
            dictionary! {},
            "q 595 0 0 842 0 0 cm /Im0 Do Q q 595 0 0 842 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("multiple images"));
    }

    #[test]
    fn page_rotation_falls_back() {
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(2480, 3509, 0),
            dictionary! {},
            "q 595 0 0 842 0 0 cm /Im0 Do Q",
            dictionary! { "Rotate" => 90 },
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("page /Rotate"));
    }

    #[test]
    fn nested_cm_translation_is_composed() {
        // Outer translate + inner inverse translate: the image still fills the
        // page. Multiplying the matrices in the wrong order would move it far
        // outside the page box and lose the direct hit.
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(2480, 3509, 0),
            dictionary! {},
            "q 1 0 0 1 5 10 cm q 595 0 0 842 -5 -10 cm /Im0 Do Q Q",
            dictionary! {},
        );
        let plan = DirectDocument::new(document).plan(1).unwrap();
        assert_eq!(plan.transform, [595.0, 0.0, 0.0, 842.0, 0.0, 0.0]);
        assert!(plan.coverage > 0.99);
    }

    #[test]
    fn clip_path_falls_back() {
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(2480, 3509, 0),
            dictionary! {},
            "q 0 0 297.5 842 re W n 595 0 0 842 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("clip path"));
    }

    #[test]
    fn gray_flate_image_expands_to_rgb() {
        let raw = vec![128u8; 2480 * 3509];
        let mut stream = lopdf::Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2480,
                "Height" => 3509,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceGray",
            },
            raw,
        );
        stream.compress().unwrap();
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            stream,
            dictionary! {},
            "q 595 0 0 842 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        let document = DirectDocument::new(document);
        let plan = document.plan(1).unwrap();
        assert_eq!(plan.components, 1);
        let pixels = document.extract(&plan).unwrap();
        assert_eq!(pixels.rgb.len(), 2480 * 3509 * 3);
        assert_eq!(&pixels.rgb[..3], &[128, 128, 128]);
    }

    #[test]
    fn non_identity_decode_falls_back() {
        // Inverted samples cannot be fed to OCR as-is.
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(2480, 3509, 0),
            dictionary! { "Decode" => vec![1.into(), 0.into(), 1.into(), 0.into(), 1.into(), 0.into()] },
            "q 595 0 0 842 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("non-identity /Decode"));
    }

    #[test]
    fn soft_mask_falls_back() {
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(2480, 3509, 0),
            dictionary! { "SMask" => 9 },
            "q 595 0 0 842 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("image mask"));
    }

    #[test]
    fn paint_after_image_falls_back() {
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            rgb_stream(2480, 3509, 0),
            dictionary! {},
            "q 595 0 0 842 0 0 cm /Im0 Do Q 0 0 100 20 re f",
            dictionary! {},
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("paint after image"));
    }

    #[test]
    fn jpeg_stream_is_copied_not_reencoded() {
        // A 1×1 JPEG (big-endian SOI..EOI) — enough to prove the code path.
        let jpeg = [
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00,
            0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00,
            0x01, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9,
        ];
        let stream = lopdf::Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 2480,
                "Height" => 3509,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
                "Filter" => "DCTDecode",
            },
            jpeg.to_vec(),
        );
        let document = pdf(
            [0.0, 0.0, 595.0, 842.0],
            stream,
            dictionary! {},
            "q 595 0 0 842 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        let plan = DirectDocument::new(document).plan(1).unwrap();
        assert_eq!(plan.kind, DirectKind::Jpeg);
    }

    #[test]
    fn exif_oriented_jpeg_keeps_the_placed_pixel_grid() {
        let jpeg = jpeg_with_exif_orientation(220, 264, 6);
        // The fixture really is orientation 6: qppocr's decoder rotates it.
        let auto = qppocr::decode_bytes(&jpeg).unwrap();
        assert_eq!((auto.w, auto.h), (264, 220));

        let stream = lopdf::Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 220,
                "Height" => 264,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
                "Filter" => "DCTDecode",
            },
            jpeg,
        );
        let document = pdf(
            [0.0, 0.0, 72.0, 72.0],
            stream,
            dictionary! {},
            "q 72 0 0 72 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        let document = DirectDocument::new(document);
        let plan = document.plan(1).unwrap();
        assert_eq!(plan.kind, DirectKind::Jpeg);
        assert_eq!((plan.width, plan.height), (220, 264));
        let pixels = document.extract(&plan).expect("EXIF must not make the JPEG undecodable");
        assert_eq!((pixels.width, pixels.height), (220, 264));
        let first = &pixels.rgb[..3];
        let last = &pixels.rgb[pixels.rgb.len() - 3..];
        assert!(first[0] > 150 && first[2] < 100, "top-left is not red: {first:?}");
        assert!(last[2] > 150 && last[0] < 100, "bottom-right is not blue: {last:?}");
    }

    #[test]
    fn icc_based_gray_falls_back() {
        let (mut document, image_id) = pdf_with_image(
            [0.0, 0.0, 72.0, 72.0],
            gray_stream(220, 264, 128),
            dictionary! {},
            "q 72 0 0 72 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        let profile = document.add_object(lopdf::Stream::new(
            dictionary! { "N" => 1, "Alternate" => "DeviceGray" },
            vec![0u8; 128],
        ));
        document.get_object_mut(image_id).unwrap().as_stream_mut().unwrap().dict.set(
            "ColorSpace",
            vec![Object::Name(b"ICCBased".to_vec()), Object::Reference(profile)],
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("icc gray colour space"));
    }

    #[test]
    fn icc_based_gray_with_non_identity_decode_falls_back() {
        let (mut document, image_id) = pdf_with_image(
            [0.0, 0.0, 72.0, 72.0],
            gray_stream(220, 264, 128),
            dictionary! { "Decode" => vec![1.into(), 0.into()] },
            "q 72 0 0 72 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        let profile = document.add_object(lopdf::Stream::new(
            dictionary! { "N" => 1, "Alternate" => "DeviceGray" },
            vec![0u8; 128],
        ));
        document.get_object_mut(image_id).unwrap().as_stream_mut().unwrap().dict.set(
            "ColorSpace",
            vec![Object::Name(b"ICCBased".to_vec()), Object::Reference(profile)],
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("icc gray colour space"));
    }

    #[test]
    fn jpx_page_is_classified_but_an_undecodable_stream_falls_back() {
        // JP2 signature box; qppocr's decoder has no JPEG2000 codec.
        let jp2 =
            b"\x00\x00\x00\x0cjP  \r\n\x87\n\x00\x00\x00\x14ftypjp2 \x00\x00\x00\x00jp2 ".to_vec();
        let stream = lopdf::Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 220,
                "Height" => 264,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceRGB",
                "Filter" => "JPXDecode",
            },
            jp2,
        );
        let document = pdf(
            [0.0, 0.0, 72.0, 72.0],
            stream,
            dictionary! {},
            "q 72 0 0 72 0 0 cm /Im0 Do Q",
            dictionary! {},
        );
        let document = DirectDocument::new(document);
        let plan = document.plan(1).expect("JPX should classify");
        assert_eq!(plan.kind, DirectKind::Jpx);
        let error = match document.extract(&plan) {
            Ok(_) => panic!("JPX must fall back when the decoder is unavailable"),
            Err(error) => error,
        };
        assert!(error.contains("jpx decode"), "unexpected error: {error}");
    }

    #[test]
    fn half_page_image_with_a_text_layer_falls_back() {
        let document = pdf(
            [0.0, 0.0, 200.0, 200.0],
            rgb_stream(600, 300, 0),
            dictionary! {},
            "q 200 0 0 100 0 100 cm /Im0 Do Q \
             BT /F1 8 Tf 3 Tr 3 3 Td (hidden) Tj ET",
            dictionary! {},
        );
        assert_eq!(DirectDocument::new(document).plan(1), Err("text painting"));
    }

    #[test]
    fn direct_fixtures_classify_with_the_expected_reason() {
        fn kind(name: &str) -> Result<DirectKind, Skip> {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("direct-fixtures")
                .join(name);
            let document = Document::load(path).unwrap();
            DirectDocument::new(document).plan(1).map(|plan| plan.kind)
        }

        let cases = [
            ("jpeg-exif6.pdf", Ok(DirectKind::Jpeg)),
            ("jpx.pdf", Ok(DirectKind::Jpx)),
            ("jpx-corrupt.pdf", Ok(DirectKind::Jpx)),
            ("gray-flate.pdf", Ok(DirectKind::Flate)),
            ("gray-decode.pdf", Err("non-identity /Decode")),
            ("icc-gray.pdf", Err("icc gray colour space")),
            ("half-page-text.pdf", Err("text painting")),
            ("multi-image.pdf", Err("multiple images")),
            ("low-dpi.pdf", Err("low effective dpi")),
        ];
        for (name, expected) in cases {
            assert_eq!(kind(name), expected, "{name}");
        }
    }
}
