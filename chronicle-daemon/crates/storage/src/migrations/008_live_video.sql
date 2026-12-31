-- Live video rows beside still rows (CHR-315, ADR-033). No row is updated: an
-- old row stays a still row, with every new column at its default.
--
-- `media_offset_ms` is NULL for a still row and the picture's place in its
-- video, in ms, otherwise. `ocr_still_path` names a temporary HEIF still that
-- OCR reads, until OCR is done with it. `ocr_skipped` is 1 for a row that gets
-- no OCR on purpose.
ALTER TABLE screenshots ADD COLUMN media_offset_ms INTEGER;
ALTER TABLE screenshots ADD COLUMN ocr_still_path TEXT;
ALTER TABLE screenshots ADD COLUMN ocr_skipped INTEGER NOT NULL DEFAULT 0
    CHECK (ocr_skipped IN (0, 1));

-- Every video file. `closed_at` stays NULL until the file finishes cleanly.
CREATE TABLE video_files (
    path       TEXT    PRIMARY KEY,
    display_id TEXT    NOT NULL,
    opened_at  INTEGER NOT NULL,
    closed_at  INTEGER
);

-- The leading column serves every lookup by path, so the old index goes.
DROP INDEX idx_screenshots_image_path;
CREATE INDEX idx_screenshots_path_time ON screenshots(image_path, timestamp);
CREATE INDEX idx_screenshots_ocr_still ON screenshots(ocr_still_path)
    WHERE ocr_still_path IS NOT NULL;

-- A video row needs a still for OCR or the skip mark. This binds inserts only:
-- a row may lose its still later, once OCR is done with it. An older build
-- inserts only still rows, so this never fires on its inserts.
CREATE TRIGGER screenshots_video_needs_ocr_choice BEFORE INSERT ON screenshots
WHEN new.media_offset_ms IS NOT NULL AND new.ocr_still_path IS NULL AND new.ocr_skipped = 0
BEGIN
    SELECT RAISE(ABORT, 'a video row needs a temporary still or the skip mark');
END;
