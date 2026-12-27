//! OCR pipeline for Chronicle.
//!
//! Runs Apple Vision text recognition on captured screenshots and
//! feeds extracted text into the storage engine for FTS5 indexing.

#![allow(
    clippy::disallowed_macros,
    reason = "the guard covers the daemon only; a library crate limits its own per-item lines (ADR-029)"
)]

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

/// How `read_with` reads a picture.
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

fn read_inner(image_data: &[u8], options: &ReadOptions) -> Result<Reading> {
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};

    let Some(image) = decode(image_data) else {
        let whole = Strip { x: 0, width: 0 };
        let lines = recognize(&data_handler(image_data), None, whole, 0.0)?;
        return Ok(Reading {
            strips: vec![(whole, lines.clone())],
            lines,
        });
    };
    let width =
        u32::try_from(objc2_core_graphics::CGImage::width(Some(&image))).unwrap_or(u32::MAX);
    let height = objc2_core_graphics::CGImage::height(Some(&image)) as f64;
    let strips = strips::plan(width, options.layout);
    if let [whole] = strips[..] {
        let lines = recognize(&data_handler(image_data), None, whole, height)?;
        return Ok(Reading {
            strips: vec![(whole, lines.clone())],
            lines,
        });
    }
    let handler = (options.aim == Aim::RegionOfInterest).then(|| data_handler(image_data));
    let read_one = |strip: Strip| match &handler {
        Some(handler) => recognize(handler, Some(region_of(strip, width)), strip, height),
        None => {
            let rect = CGRect::new(
                CGPoint::new(f64::from(strip.x), 0.0),
                CGSize::new(f64::from(strip.width), height),
            );
            let crop = objc2_core_graphics::CGImage::with_image_in_rect(Some(&image), rect)
                .ok_or_else(|| OcrError::VisionError("could not crop a strip".into()))?;
            recognize(&image_handler(&crop), None, strip, height)
        }
    };
    read_strips(&strips, read_one, &options.rules)
}

/// Reads each strip in order with `read`, then stitches. The first strip that
/// fails fails the picture.
fn read_strips(
    strips: &[Strip],
    mut read: impl FnMut(Strip) -> Result<Vec<Line>>,
    rules: &Rules,
) -> Result<Reading> {
    let mut reads = Vec::with_capacity(strips.len());
    for strip in strips {
        reads.push(read(*strip)?);
    }
    let lines = stitch::stitch(strips, reads.clone(), rules);
    Ok(Reading {
        strips: strips.iter().copied().zip(reads).collect(),
        lines,
    })
}

fn image_handler(
    image: &objc2_core_graphics::CGImage,
) -> objc2::rc::Retained<objc2_vision::VNImageRequestHandler> {
    use objc2::AnyThread;
    use objc2::runtime::AnyObject;
    use objc2_foundation::NSDictionary;
    let options: objc2::rc::Retained<NSDictionary<objc2_vision::VNImageOption, AnyObject>> =
        NSDictionary::new();
    // SAFETY: the options dictionary is empty.
    unsafe {
        objc2_vision::VNImageRequestHandler::initWithCGImage_options(
            objc2_vision::VNImageRequestHandler::alloc(),
            image,
            &options,
        )
    }
}

/// The strip as a region of interest: unit coordinates, origin at the bottom
/// left.
fn region_of(strip: Strip, width: u32) -> objc2_core_foundation::CGRect {
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    let w = f64::from(width);
    CGRect::new(
        CGPoint::new(f64::from(strip.x) / w, 0.0),
        CGSize::new(f64::from(strip.width) / w, 1.0),
    )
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

fn decode(
    image_data: &[u8],
) -> Option<objc2_core_foundation::CFRetained<objc2_core_graphics::CGImage>> {
    let data = objc2_core_foundation::CFData::from_bytes(image_data);
    // SAFETY: no options dictionary is passed.
    let source = unsafe { objc2_image_io::CGImageSource::with_data(&data, None) }?;
    // SAFETY: as above.
    unsafe { source.image_at_index(0, None) }
}

/// Runs one text request on `handler`, aimed at `region` when there is one.
/// `strip` is where the part that was read sits in the picture. The boxes
/// come back in picture pixels.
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
        // SAFETY: the region is a plain rect. One outside the unit square
        // makes the request fail, not misbehave (VNRequest.h).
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

    #[test]
    fn strips_are_read_in_order_and_stitched() {
        let options = ReadOptions::default();
        let strips = strips::plan(3440, options.layout);
        let mut seen = Vec::new();
        let reading = read_strips(
            &strips,
            |s| {
                seen.push(s);
                let rect = stitch::Rect {
                    x: f64::from(s.x) + 10.0,
                    y: 0.0,
                    width: 100.0,
                    height: 14.0,
                };
                Ok(vec![stitch::Line {
                    text: format!("strip at {}", s.x),
                    rect,
                }])
            },
            &options.rules,
        )
        .unwrap();
        assert_eq!(seen, strips);
        assert_eq!(reading.strips.len(), strips.len());
        assert_eq!(reading.lines.len(), strips.len());
    }

    #[test]
    fn a_later_strip_that_fails_fails_the_picture() {
        let options = ReadOptions::default();
        let strips = strips::plan(3440, options.layout);
        let result = read_strips(
            &strips,
            |s| {
                if s.x == 0 {
                    Ok(Vec::new())
                } else {
                    Err(OcrError::VisionError("strip failed".into()))
                }
            },
            &options.rules,
        );
        assert!(matches!(result, Err(OcrError::VisionError(m)) if m == "strip failed"));
    }

    #[test]
    fn a_wide_picture_read_with_either_aim_does_not_panic() {
        let bytes = std::fs::read(fixtures_dir().join("blank-wide.png")).unwrap();
        for aim in [Aim::RegionOfInterest, Aim::Crop] {
            let options = ReadOptions {
                aim,
                ..ReadOptions::default()
            };
            // Vision fails in CI and in VMs, so an error is skipped. A read
            // that works always holds the planned strips, so this only shows
            // that neither aim panics. It is no proof that either aim reads.
            if let Ok(reading) = read_with(&bytes, &options) {
                let strips: Vec<_> = reading.strips.iter().map(|(s, _)| *s).collect();
                assert_eq!(strips, strips::plan(3440, options.layout), "{aim:?}");
            }
        }
    }

    #[test]
    fn region_of_interest_is_the_strip_in_unit_coordinates() {
        let r = region_of(
            strips::Strip {
                x: 1540,
                width: 1900,
            },
            3440,
        );
        assert!((r.origin.x - 1540.0 / 3440.0).abs() < 1e-12);
        assert_eq!((r.origin.y, r.size.height), (0.0, 1.0));
        assert!((r.size.width - 1900.0 / 3440.0).abs() < 1e-12);
    }

    #[test]
    fn a_narrow_picture_keeps_one_strip_and_vision_order() {
        let bytes = std::fs::read(fixtures_dir().join("sample-text.png")).unwrap();
        // An error is skipped, and a one-strip read's lines are its strip's
        // lines by construction. So this is no proof of Vision's order.
        if let Ok(reading) = read_with(&bytes, &ReadOptions::default()) {
            assert_eq!(reading.strips.len(), 1);
            assert_eq!(reading.lines, reading.strips[0].1);
        }
    }
}
