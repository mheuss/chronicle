# Domain: storage

**Status:** Decided 2026-09-17, revised 2026-09-21
**Owns:** Persisting captures and querying them back — the SQLite schema, the rows, the FTS5 indexes, and the media tree on disk.
**Code:** `chronicle-daemon/crates/storage/src/`

## Boundary

- inside: the single handle every caller gets, and the async-over-`spawn_blocking` discipline behind it — `chronicle-daemon/crates/storage/src/lib.rs` — `Storage`
- inside: the schema and the ordered migration runner that applies it — `chronicle-daemon/crates/storage/src/schema.rs` — `migrate`
- inside: the tables of approved assistants and of the log of their reads — `chronicle-daemon/crates/storage/src/migrations/007_assistants.sql` — `assist_reads`
- inside: the public data types every caller speaks in — `chronicle-daemon/crates/storage/src/models.rs` — `ScreenshotMetadata`
- inside: the media tree under the base dir, and the only path that deletes from it — `chronicle-daemon/crates/storage/src/media.rs` — `MediaManager`
- inside: decoded WAV copies of audio segments for playback, and their cleanup — `chronicle-daemon/crates/storage/src/playback_cache.rs` — `PlaybackCache`
- inside: the rules for playing stored audio on one clock timeline: runs, range plans, silence, and mixing — `chronicle-daemon/crates/storage/src/playback_timeline.rs` — `plan_range`
- inside: where a captured file lands, bucketed by date — `chronicle-daemon/crates/storage/src/files.rs` — `screenshot_path`
- inside: row access for each capture kind — `chronicle-daemon/crates/storage/src/screenshots.rs` — `complete_ocr`
- inside: deleting rows past the cutoff, in batches, interruptibly — `chronicle-daemon/crates/storage/src/retention.rs` — `run_cleanup_interruptible`
- inside: the present that paths deleting by age may trust, from a clock reading and a saved state — `chronicle-daemon/crates/storage/src/trusted_clock.rs` — `assess`
- inside: the error vocabulary every caller matches on — `chronicle-daemon/crates/storage/src/error.rs` — `StorageError`
- inside: absorbed from the `search` candidate on 2026-09-17 — FTS5 queries over both index tables, user-input sanitization and snippet extraction — `chronicle-daemon/crates/storage/src/search.rs` — `sanitize_fts5_query`
- inside: the rules for what was on each display when: recorded time, the picture for a moment, breaks and runs — `chronicle-daemon/crates/storage/src/screen_timeline.rs` — `coverage`
- inside: writing when each display was being captured — `chronicle-daemon/crates/storage/src/capture_spans.rs` — `SpanWrite`
- inside: loading the rows the screen timeline's rules need — `chronicle-daemon/crates/storage/src/screen_rows.rs` — `frames_in`
- inside: the rules for which screen lines repeat what was already given — `chronicle-daemon/crates/storage/src/line_repeats.rs` — `same_line`
- inside: reads for assistants, on a read-only connection of their own — `chronicle-daemon/crates/storage/src/assist_reader.rs` — `AssistReader`
- inside: the text around a time, nearest first, up to a size budget or time limit — `chronicle-daemon/crates/storage/src/read_text.rs` — `Around`
- inside: the rows of approved assistants and of the log of their reads — `chronicle-daemon/crates/storage/src/assistants.rs` — `AssistantRow`
- outside: rendering results and turning FTS5's snippet markup into styled text — `chronicle-ui/Sources/ChronicleUI/SnippetAttributedString.swift` — `snippetAttributedString`
- outside: deciding when cleanup runs and whether it is due after a restart — `chronicle-daemon/src/retention_task.rs` — `run_cleanup_loop`
- outside: what a configured retention value means — `chronicle-daemon/crates/ipc/src/retention.rs` — `Retention`
- outside: the status shape that crosses the wire — `chronicle-daemon/crates/ipc/src/lib.rs` — `StorageStats`

**Placement test:** Does the file put a capture on disk, get it back, or define the shape it is stored in? Deciding *when* to do that, and showing the user what came back, belong elsewhere.
**Document comparison:** deliberately matches — `docs/guides/storage-engine.md:149-157` already draws this line. It states that the inner modules are `pub(crate)` and "Callers interact through the `Storage` struct". Those modules are `screenshots`, `audio`, `search`, `retention`, `files`, `schema`, `playback_cache`, `capture_spans`, `screen_rows`, `assist_reader` and `read_text`. It names five added public modules. `playback_timeline`, `screen_timeline` and `line_repeats` have no I/O. `assistants` holds the assistant tables' types and queries. `trusted_clock` holds the pure rules for the trusted present. In the daemon, `src/ipc_handler.rs` converts the two timeline modules' types to wire replies. `src/span_recorder.rs` and `src/capture_supervisor.rs` name `EndReason`. Measured 2026-09-17 and re-measured 2026-09-21: all seven importers reach the crate through `Storage` or a `models` type. Re-measured 2026-12-24: fifteen files outside `crates/storage/` import the crate. Ten are in `src/`, three are integration tests under `chronicle-daemon/tests/`, and two are in `crates/transcription/`, one of them an example. None names a `pub(crate)` module.

## Owned Files

- chronicle-daemon/crates/storage/src/assist_reader.rs
- chronicle-daemon/crates/storage/src/assistants.rs
- chronicle-daemon/crates/storage/src/audio.rs
- chronicle-daemon/crates/storage/src/capture_spans.rs
- chronicle-daemon/crates/storage/src/error.rs
- chronicle-daemon/crates/storage/src/files.rs
- chronicle-daemon/crates/storage/src/lib.rs
- chronicle-daemon/crates/storage/src/line_repeats.rs
- chronicle-daemon/crates/storage/src/media.rs
- chronicle-daemon/crates/storage/src/migrations/001_initial_schema.sql
- chronicle-daemon/crates/storage/src/migrations/002_path_indexes.sql
- chronicle-daemon/crates/storage/src/migrations/003_null_marker_transcripts.sql
- chronicle-daemon/crates/storage/src/migrations/004_transcribe_attempts.sql
- chronicle-daemon/crates/storage/src/migrations/005_ocr_completion.sql
- chronicle-daemon/crates/storage/src/migrations/006_capture_spans.sql
- chronicle-daemon/crates/storage/src/migrations/007_assistants.sql
- chronicle-daemon/crates/storage/src/migrations/008_live_video.sql
- chronicle-daemon/crates/storage/src/models.rs
- chronicle-daemon/crates/storage/src/playback_cache.rs
- chronicle-daemon/crates/storage/src/playback_timeline.rs
- chronicle-daemon/crates/storage/src/read_text.rs
- chronicle-daemon/crates/storage/src/retention.rs
- chronicle-daemon/crates/storage/src/schema.rs
- chronicle-daemon/crates/storage/src/screen_rows.rs
- chronicle-daemon/crates/storage/src/screen_timeline.rs
- chronicle-daemon/crates/storage/src/screenshots.rs
- chronicle-daemon/crates/storage/src/search.rs
- chronicle-daemon/crates/storage/src/trusted_clock.rs

## Depends On

- IPC — `chronicle-daemon/crates/storage/src/lib.rs` — `Retention`

## Depended On By

- pipeline — `chronicle-daemon/src/pipeline.rs` — `AudioSegmentMetadata`
- pipeline — `chronicle-daemon/src/main.rs` — `StorageConfig`
- capture — `chronicle-daemon/src/capture_runtime.rs` — `Storage`
- background-work — `chronicle-daemon/src/retention_task.rs` — `CleanupStats`
- IPC — `chronicle-daemon/src/ipc_handler.rs` — `Storage`

## Seams

- SEAM-cleanup-schedule-key — background-work — the `last_cleanup_ms` row in this domain's `config` table, written and read only by the scheduler, which decides the key's name and its units; this domain owns the table the row sits in — owner: background-work — `chronicle-daemon/crates/storage/src/lib.rs` — `set_config`
- SEAM-storage-status-wire — IPC — `models.rs` declares `StorageStatus` and `crates/ipc/src/lib.rs` declares `StorageStats` independently, neither importing the other, and the daemon converts between them at `src/ipc_handler.rs`; this domain decides what a status can report — owner: storage — `chronicle-daemon/crates/storage/src/models.rs` — `StorageStatus`

## How The Existing Documents Saw This

| Document | Said | Verdict |
|---|---|---|
| `docs/guides/storage-engine.md:149-157` | "The inner modules (`screenshots`, `audio`, `search`, `retention`, `files`, `schema`, `playback_cache`, `capture_spans`, `screen_rows`, `assist_reader`, `read_text`) are all `pub(crate)`. Callers interact through the `Storage` struct." It adds `playback_timeline`, `screen_timeline` and `line_repeats` as public modules with no I/O. The daemon reads the types of the first two. It also adds `assistants`, with the assistant tables' types, and `trusted_clock`, with the rules for the trusted present | accurate — verified against `lib.rs:20-40` on 2027-01-01. The earlier modules were also checked against all thirteen importers on 2026-12-18 |
| `docs/guides/storage-engine.md:133-141` | Its `migrations/` listing shows `001_initial_schema.sql` through `008_live_video.sql` | accurate (was stale: the CHR-38 omission of `003_null_marker_transcripts.sql`, which is 123 lines and embedded at `schema.rs:8`). CHR-15 added 004, CHR-214 added 005, CHR-246 added 006, CHR-261 added 007 and CHR-315 added 008 |
| `docs/guides/storage-engine.md:415-416` | "Retention cleanup and orphan sweeping are two independent operations in `retention.rs`, with different callers. They are not two phases of one pass." | accurate |
| `docs/use-cases/storage.md` | Nine solutions, located in `migrations/001`, `schema.rs`, `media.rs`, `search.rs`, `lib.rs`, and the daemon's `main.rs` | accurate — including its `search.rs` entry, which the sitting-10 merge confirmed belongs here. The `main.rs` entry, on creating the app group container, was added for CHR-169 |
| `docs/use-cases/INDEX.md:9` | Code Location `chronicle-daemon/crates/storage/` | accurate — the whole crate, which after the sitting-10 merge is what this domain owns. The column is superseded regardless; see CHR-151 |
| `docs/use-cases/INDEX.md` | Has **no** `search` row; its six domains are `pipeline`, `background-work`, `storage`, `audio-encoding`, `transcription`, `ipc-compat` | accurate as an absence, and evidence for the merge. Control: the file's only match for "search\|fts5\|snippet" is the literal `FTS5` at `:9`, so the search would have matched had a row existed |
| `docs/guides/storage-engine.md:123, 210-285` | Lists `search.rs` in the storage module table as "Unified FTS5 search across screenshots and audio", and documents "How search works" as a section of the storage guide | accurate — no document anywhere treats search as a domain of its own |
| `docs/decisions/015-shared-value-types-live-in-the-ipc-crate.md` | This crate depends on `chronicle-ipc` so `Retention` can be shared, and the backwards arrow is deliberate | accurate — `crates/storage/Cargo.toml` carries `chronicle-ipc`, and it is this domain's only workspace dependency |
| `docs/decisions/011-chronicle-ui-sandbox-approach.md:26-27` | The daemon writes the database, screenshots and settings under `~/Library/Application Support/Chronicle/`, and sandboxing moves all of it | superseded — CHR-169 moved the root to the app group container `~/Library/Group Containers/7TJEE2YF4G.chronicle` without the sandbox. The ADR's CHR-169 amendment records this. `MediaManager` still moves with the root |
| `.claude/audit/security.md:18-19` | Capture history is persisted unencrypted and FTS5 duplicates the sensitive text in searchable form | accurate — still true, and untracked. CHR-90 closed 2026-04-06 as an audit-sweep umbrella without addressing it. Re-filed as CHR-156 |

Counted 2026-09-17 and re-counted 2026-09-21: `crates/storage/src/` carries zero `design §` citations. So CHR-36
does not reach this domain. Control: the same pattern returns nine hits in
`src/provisioning.rs`.

## Offshoots Filed

- CHR-156 — capture history is unencrypted at rest and the CHR-90 that was said to track it is closed
