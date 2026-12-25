-- When each display was being captured (CHR-246, ADR-027). `end_reason` stays
-- NULL while a span is open and after a crash.
CREATE TABLE capture_spans (
    id              INTEGER PRIMARY KEY,
    display_id      TEXT    NOT NULL,
    start_timestamp INTEGER NOT NULL,
    end_timestamp   INTEGER NOT NULL,
    end_reason      TEXT
);
CREATE INDEX idx_capture_spans_display ON capture_spans(display_id, start_timestamp);
CREATE INDEX idx_screenshots_display_time ON screenshots(display_id, timestamp);

-- Pictures from before this time have no span.
INSERT OR REPLACE INTO config (key, value)
VALUES ('spans_since', CAST(CAST(unixepoch('subsec') * 1000 AS INTEGER) AS TEXT));
