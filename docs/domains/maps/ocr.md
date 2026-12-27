# Domain: OCR

**Status:** Decided 2026-09-16, edited 2026-09-18, revised 2026-09-21, revised 2026-12-09
**Owns:** Turning an image into text, and nothing about when that should happen.
**Code:** `chronicle-daemon/crates/ocr/src/`

## Boundary

- inside: splitting a wide picture into overlapping strips — `chronicle-daemon/crates/ocr/src/strips.rs` — `plan`
- inside: joining the lines that overlapping strips read near a seam — `chronicle-daemon/crates/ocr/src/stitch.rs` — `Line`
- inside: extracting text from image bytes — `chronicle-daemon/crates/ocr/src/lib.rs` — `extract_text_from_bytes`
- inside: reading a picture as lines with their boxes, for measuring — `chronicle-daemon/crates/ocr/src/lib.rs` — `read_with`
- inside: the vocabulary for an extraction failure — `chronicle-daemon/crates/ocr/src/lib.rs` — `OcrError`
- outside: deciding which images get extracted and when — `chronicle-daemon/src/pipeline.rs` — `ocr_loop`
- outside: running extraction in a child process and killing one that hangs — `chronicle-daemon/src/ocr_worker.rs` — `OcrClient`
- outside: storing the extracted text — `chronicle-daemon/crates/storage/src/lib.rs` — `complete_ocr`
- outside: counting what the OCR queue did, which is pipeline's bookkeeping published by IPC — `chronicle-daemon/crates/ipc/src/lib.rs` — `OcrStats`

**Placement test:** Does the file turn an image into text? Deciding when to do that, where the image came from, or what happens to the text belongs to whoever calls it.
**Document comparison:** differs — `docs/use-cases/pipeline.md` treats `ocr_loop` as a pipeline pattern. No document describes the crate's boundary. The distinction between the extraction and its scheduling is drawn here for the first time.

## Owned Files

- chronicle-daemon/crates/ocr/src/lib.rs
- chronicle-daemon/crates/ocr/src/strips.rs
- chronicle-daemon/crates/ocr/src/stitch.rs

## Depends On

- None

## Depended On By

- pipeline — `chronicle-daemon/src/ocr_worker.rs` — `extract_text_from_bytes`

## Seams

- SEAM-ocr-extraction — pipeline — a blocking synchronous call taking image bytes and returning text, made only in the OCR worker process; this domain decides the signature and the error vocabulary; pipeline decides the scheduling — owner: OCR — `chronicle-daemon/crates/ocr/src/lib.rs` — `extract_text_from_bytes`

## How The Existing Documents Saw This

| Document | Said | Verdict |
|---|---|---|
| `docs/use-cases/pipeline.md` | Named `ocr_loop` among the downstream async tasks a `CaptureRuntime` bundles, under "Drop Engine Before Joining Tasks" | went stale when CHR-212 changed it; the daemon now runs one `ocr_loop` for its whole life. The loop is outside this domain |
| `docs/use-cases/INDEX.md` | Does not name OCR; it is not one of the six candidates assigned a code location | stale by omission |
| `docs/project-description.md` | Names OCR among the daemon's components | accurate |
| `docs/guides/storage-engine.md` | Mentions OCR in the context of stored text | accurate, and describes the consumer rather than this domain |
| `docs/decisions/` | ADR-023 runs OCR in a child process. Two other ADRs mention OCR in passing | accurate |

## Offshoots Filed

- none found
