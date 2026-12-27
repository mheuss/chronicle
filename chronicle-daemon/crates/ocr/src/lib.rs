//! OCR pipeline for Chronicle.
//!
//! Runs Apple Vision text recognition on captured screenshots and
//! feeds extracted text into the storage engine for FTS5 indexing.

pub mod stitch;
pub mod strips;

/// Errors from OCR text extraction.
#[derive(Debug, thiserror::Error)]
pub enum OcrError {
    /// The Vision framework request failed.
    #[error("vision request failed: {0}")]
    VisionError(String),
}

/// Result alias for OCR operations.
pub type Result<T> = std::result::Result<T, OcrError>;

use stitch::{Line, Rect, Rules};
use strips::{Layout, Strip};

/// How to aim a Vision request at one strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aim {
    /// One handler for the whole picture, with the request's region of interest
    /// set to the strip.
    RegionOfInterest,
    /// One cropped image and handler per strip.
    Crop,
}

/// Options for reading a picture in strips. `read_with` ignores them and
/// reads every picture as one strip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReadOptions {
    pub layout: Layout,
    pub aim: Aim,
    pub rules: Rules,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            layout: Layout {
                limit: 1900,
                overlap: 360,
            },
            aim: Aim::Crop,
            rules: Rules {
                cut_margin: 4.0,
                shortest_run: 6,
                position_tolerance: 3.0,
                height_ratio: 2.0,
            },
        }
    }
}

/// What one read found: each strip with its own lines, and the final lines.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    pub strips: Vec<(Strip, Vec<Line>)>,
    pub lines: Vec<Line>,
}

/// Extract text from raw image bytes using Apple Vision.
///
/// Supports any ImageIO-compatible format (HEIF, PNG, JPEG, etc.).
pub fn extract_text_from_bytes(image_data: &[u8]) -> Result<String> {
    let reading = read_with(image_data, &ReadOptions::default())?;
    Ok(reading
        .lines
        .into_iter()
        .map(|l| l.text)
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Reads a picture and returns its lines with their boxes.
/// `extract_text_from_bytes` returns exactly the text of these lines.
pub fn read_with(image_data: &[u8], options: &ReadOptions) -> Result<Reading> {
    objc2::rc::autoreleasepool(|_pool| read_inner(image_data, options))
}

fn read_inner(image_data: &[u8], _options: &ReadOptions) -> Result<Reading> {
    let (width, height) = picture_size(image_data).unwrap_or((0, 0));
    let whole = Strip { x: 0, width };
    let lines = recognize(&data_handler(image_data), None, whole, f64::from(height))?;
    Ok(Reading {
        strips: vec![(whole, lines.clone())],
        lines,
    })
}

fn data_handler(image_data: &[u8]) -> objc2::rc::Retained<objc2_vision::VNImageRequestHandler> {
    use objc2::AnyThread;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSData, NSDictionary, NSString};
    let data = NSData::with_bytes(image_data);
    let options: objc2::rc::Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::new();
    objc2_vision::VNImageRequestHandler::initWithData_options(
        objc2_vision::VNImageRequestHandler::alloc(),
        &data,
        &options,
    )
}

/// The picture's width and height in pixels, or `None` when ImageIO can't
/// read it.
fn picture_size(image_data: &[u8]) -> Option<(u32, u32)> {
    let image = decode(image_data)?;
    let width = objc2_core_graphics::CGImage::width(Some(&image));
    let height = objc2_core_graphics::CGImage::height(Some(&image));
    Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?))
}

fn decode(
    image_data: &[u8],
) -> Option<objc2_core_foundation::CFRetained<objc2_core_graphics::CGImage>> {
    let data = objc2_core_foundation::CFData::from_bytes(image_data);
    // SAFETY: no options dictionary is passed.
    let source = unsafe { objc2_image_io::CGImageSource::with_data(&data, None) }?;
    // SAFETY: as above.
    unsafe { source.image_at_index(0, None) }
}

/// Runs one text request on `handler`. `strip` is the region the request
/// reads. The boxes come back in picture pixels.
fn recognize(
    handler: &objc2_vision::VNImageRequestHandler,
    region: Option<objc2_core_foundation::CGRect>,
    strip: Strip,
    height: f64,
) -> Result<Vec<Line>> {
    use objc2_foundation::NSArray;
    use objc2_vision::{VNRecognizeTextRequest, VNRequestTextRecognitionLevel};

    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
    if let Some(region) = region {
        // SAFETY: the region is inside the unit square.
        unsafe { request.setRegionOfInterest(region) };
    }
    let request_as_vn =
        objc2::rc::Retained::into_super(objc2::rc::Retained::into_super(request.clone()));
    let requests = NSArray::from_retained_slice(&[request_as_vn]);
    handler
        .performRequests_error(&requests)
        .map_err(|e| OcrError::VisionError(e.localizedDescription().to_string()))?;

    let mut lines = Vec::new();
    if let Some(observations) = request.results() {
        for i in 0..observations.len() {
            let observation = observations.objectAtIndex(i);
            let candidates = observation.topCandidates(1);
            if candidates.is_empty() {
                continue;
            }
            let text = candidates.objectAtIndex(0).string().to_string();
            if text.is_empty() {
                continue;
            }
            // SAFETY: a finished observation always has a box.
            let rect = to_pixels(unsafe { observation.boundingBox() }, strip, height);
            lines.push(Line { text, rect });
        }
    }
    Ok(lines)
}

/// Turns Vision's box into picture pixels with the origin at the top left.
/// Vision's box is normalized to `strip`, with the origin at the bottom left.
fn to_pixels(normalized: objc2_core_foundation::CGRect, strip: Strip, height: f64) -> Rect {
    let width = f64::from(strip.width);
    Rect {
        x: f64::from(strip.x) + normalized.origin.x * width,
        y: (1.0 - normalized.origin.y - normalized.size.height) * height,
        width: normalized.size.width * width,
        height: normalized.size.height * height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixtures_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
    }

    #[test]
    #[ignore = "needs Vision text recognition; run manually on the host"]
    fn extract_text_from_bytes_reads_known_text() {
        let bytes = std::fs::read(fixtures_dir().join("sample-text.png")).unwrap();
        let text = extract_text_from_bytes(&bytes).unwrap().to_lowercase();
        assert!(
            text.contains("hello") || text.contains("chronicle") || text.contains("ocr"),
            "got: '{text}'"
        );
    }

    #[test]
    #[ignore = "needs Vision text recognition; run manually on the host"]
    fn extract_text_from_bytes_reads_known_text_from_heif() {
        let bytes = std::fs::read(fixtures_dir().join("sample-text.heic")).unwrap();
        let text = extract_text_from_bytes(&bytes).unwrap().to_lowercase();
        assert!(
            text.contains("hello") || text.contains("chronicle") || text.contains("ocr"),
            "got: '{text}'"
        );
    }

    #[test]
    #[ignore = "needs Vision text recognition; run manually on the host"]
    fn extract_text_from_bytes_returns_empty_for_blank_image() {
        let bytes = std::fs::read(fixtures_dir().join("blank.png")).unwrap();
        assert!(extract_text_from_bytes(&bytes).unwrap().trim().is_empty());
    }

    #[test]
    fn extract_text_from_bytes_never_panics() {
        let png = std::fs::read(fixtures_dir().join("sample-text.png")).unwrap();
        for bytes in [&b""[..], b"not an image", &png[..png.len() / 2]] {
            let _ = extract_text_from_bytes(bytes);
        }
        // Call 50 times rapidly, to catch autorelease pool issues.
        for _ in 0..50 {
            let _ = extract_text_from_bytes(&png);
        }
    }

    #[test]
    fn vision_boxes_become_top_left_picture_pixels() {
        use objc2_core_foundation::{CGPoint, CGRect, CGSize};
        let strip = strips::Strip {
            x: 1540,
            width: 1900,
        };
        let normalized = CGRect::new(CGPoint::new(0.5, 0.25), CGSize::new(0.25, 0.1));
        let rect = to_pixels(normalized, strip, 1440.0);
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(rect.x, 2490.0) && close(rect.y, 936.0), "{rect:?}");
        assert!(
            close(rect.width, 475.0) && close(rect.height, 144.0),
            "{rect:?}"
        );
    }
}
