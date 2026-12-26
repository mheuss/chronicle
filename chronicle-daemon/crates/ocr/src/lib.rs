//! OCR pipeline for Chronicle.
//!
//! Runs Apple Vision text recognition on captured screenshots and
//! feeds extracted text into the storage engine for FTS5 indexing.

#![allow(
    clippy::disallowed_macros,
    reason = "the guard covers the daemon only; a library crate limits its own per-item lines (ADR-029)"
)]

/// Errors from OCR text extraction.
#[derive(Debug, thiserror::Error)]
pub enum OcrError {
    /// The Vision framework request failed.
    #[error("vision request failed: {0}")]
    VisionError(String),
}

/// Result alias for OCR operations.
pub type Result<T> = std::result::Result<T, OcrError>;

/// Extract text from raw image bytes using Apple Vision.
///
/// Supports any ImageIO-compatible format (HEIF, PNG, JPEG, etc.).
pub fn extract_text_from_bytes(image_data: &[u8]) -> Result<String> {
    objc2::rc::autoreleasepool(|_pool| extract_text_from_bytes_inner(image_data))
}

fn extract_text_from_bytes_inner(image_data: &[u8]) -> Result<String> {
    use objc2::AnyThread;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};
    use objc2_vision::{
        VNImageRequestHandler, VNRecognizeTextRequest, VNRequestTextRecognitionLevel,
    };

    let data = NSData::with_bytes(image_data);
    let options: objc2::rc::Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::new();
    let handler = VNImageRequestHandler::initWithData_options(
        VNImageRequestHandler::alloc(),
        &data,
        &options,
    );

    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);

    let request_as_vn =
        objc2::rc::Retained::into_super(objc2::rc::Retained::into_super(request.clone()));
    let requests = NSArray::from_retained_slice(&[request_as_vn]);
    handler
        .performRequests_error(&requests)
        .map_err(|e| OcrError::VisionError(e.localizedDescription().to_string()))?;

    let mut texts: Vec<String> = Vec::new();
    if let Some(observations) = request.results() {
        for i in 0..observations.len() {
            let observation = observations.objectAtIndex(i);
            let candidates = observation.topCandidates(1);
            if !candidates.is_empty() {
                let recognized = candidates.objectAtIndex(0);
                let s = recognized.string().to_string();
                if !s.is_empty() {
                    texts.push(s);
                }
            }
        }
    }
    Ok(texts.join("\n"))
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
}
