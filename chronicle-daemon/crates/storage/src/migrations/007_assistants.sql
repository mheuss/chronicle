-- Approved assistants and the log of what each one read (CHR-261). Times are
-- clock milliseconds. `token_hash` is the SHA-256 of the token. `screen`,
-- `audio` and `allow_locked` hold 0 or 1. `max_age_days` is NULL when the
-- assistant may read everything Chronicle keeps. `assistants.id` uses
-- `AUTOINCREMENT`, so an assistant's id is never given out again, even if its
-- row is deleted.
CREATE TABLE assistants (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    name           TEXT    NOT NULL,
    token_hash     BLOB    NOT NULL UNIQUE,
    added_at       INTEGER NOT NULL,
    renewed_at     INTEGER,
    last_used_at   INTEGER,
    removed_at     INTEGER,
    max_age_days   INTEGER,
    screen         INTEGER NOT NULL,
    audio          INTEGER NOT NULL,
    allow_locked   INTEGER NOT NULL
);
CREATE TABLE assist_reads (
    id            INTEGER PRIMARY KEY,
    assistant_id  INTEGER NOT NULL REFERENCES assistants(id),
    at            INTEGER NOT NULL,
    tool          TEXT    NOT NULL,
    query         TEXT,
    result_count  INTEGER NOT NULL,
    from_ms       INTEGER,
    to_ms         INTEGER,
    tokens        INTEGER NOT NULL
);
CREATE INDEX idx_assist_reads_assistant_at ON assist_reads(assistant_id, at, id);
