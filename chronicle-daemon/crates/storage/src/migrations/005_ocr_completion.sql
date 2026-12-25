-- OCR completion time and failed attempts per screenshot (CHR-214). No row is
-- updated: an old row without text is pending as soon as the columns exist.
ALTER TABLE screenshots ADD COLUMN ocr_completed_at INTEGER;
ALTER TABLE screenshots ADD COLUMN ocr_attempts INTEGER NOT NULL DEFAULT 0;

CREATE INDEX idx_screenshots_ocr_pending ON screenshots(ocr_attempts, id)
    WHERE ocr_completed_at IS NULL AND ocr_text IS NULL;
