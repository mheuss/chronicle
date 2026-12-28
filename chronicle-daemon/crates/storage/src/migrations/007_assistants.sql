-- Approved assistants and the log of what each one read (CHR-261). Times are
-- clock milliseconds. `token_hash` is the SHA-256 of the token. A NULL
-- `max_age_days` means everything Chronicle keeps. The table caps it only at
-- the `u32` range, so the daemon's limit can change without a rebuild.
-- `AUTOINCREMENT` keeps a deleted assistant's id from being given out again.
CREATE TABLE assistants (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    name           TEXT    NOT NULL,
    token_hash     BLOB    NOT NULL UNIQUE CHECK (length(token_hash) = 32),
    added_at       INTEGER NOT NULL,
    renewed_at     INTEGER,
    last_used_at   INTEGER,
    removed_at     INTEGER,
    max_age_days   INTEGER CHECK (max_age_days IS NULL OR max_age_days BETWEEN 1 AND 4294967295),
    screen         INTEGER NOT NULL CHECK (screen IN (0, 1)),
    audio          INTEGER NOT NULL CHECK (audio IN (0, 1)),
    allow_locked   INTEGER NOT NULL CHECK (allow_locked IN (0, 1))
);
CREATE TABLE assist_reads (
    id            INTEGER PRIMARY KEY,
    assistant_id  INTEGER NOT NULL REFERENCES assistants(id),
    at            INTEGER NOT NULL,
    tool          TEXT    NOT NULL,
    query         TEXT,
    result_count  INTEGER NOT NULL CHECK (result_count >= 0),
    from_ms       INTEGER,
    to_ms         INTEGER,
    tokens        INTEGER NOT NULL CHECK (tokens >= 0)
);
CREATE INDEX idx_assist_reads_assistant_at ON assist_reads(assistant_id, at, id);
