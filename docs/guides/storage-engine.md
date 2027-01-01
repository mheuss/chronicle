# Storage Engine

Developer guide for the `chronicle-storage` crate.

## What it does

This crate owns all persistent data. It stores screenshot metadata and audio
segment metadata in SQLite, keeps FTS5 full-text search indexes in sync with
triggers, manages on-disk media files in a date-bucketed directory tree, and
handles retention-based cleanup.

The database file lives at `<base_dir>/chronicle.db`. Media files live under
`<base_dir>/screenshots/` and `<base_dir>/audio/`. Decoded WAV copies for
playback live under `<base_dir>/playback-cache/`. On macOS the default base
directory is the App Group container
`~/Library/Group Containers/7TJEE2YF4G.chronicle`.
`StorageConfig::from_env()` resolves it with `data_root`. `chronicle-ipc`
defines that function and storage re-exports it. An absolute
`CHRONICLE_DATA_DIR` overrides it.

Every connection of the pool sets WAL mode. That lets the UI search while the daemon
writes.

## Data flow

### Normal capture flow

1. **Allocate path.** The caller asks for a file path via
   `allocate_screenshot_path()` or `allocate_audio_path()`. The crate builds a
   date-bucketed path (`screenshots/2026/03/21/1774094400000_display1.heif`) and
   creates the parent directories. It also creates the file. The file is empty
   and owner-only. `allocate_path` refuses a path where anything exists. So no
   two callers get one path while its file exists. A stored file is never handed
   out to be written again.
2. **Caller writes the file.** The capture or audio crate writes the actual
   image or audio data over the empty file. A write that fails deletes it.
3. **Insert metadata.** The caller calls `insert_screenshot()` or
   `insert_audio_segment()` with a metadata struct. This runs an INSERT into the
   main table.
4. **FTS triggers fire.** The INSERT triggers (`screenshots_ai`, `audio_ai`)
   automatically copy text columns into the corresponding FTS5 table. The index
   is searchable immediately.

### Late-update flow (OCR / transcription)

Screenshots are often inserted before OCR finishes. Audio segments are inserted
before transcription completes. The crate handles this with update methods:

1. `complete_ocr(id, ocr_path, text)` stores the text and the completion time
   on the `screenshots` table. `ocr_path` is the file OCR read. That is
   `COALESCE(ocr_still_path, image_path)`. `pending_ocr` returns it too. The
   same write clears `ocr_still_path` and returns the still it cleared.
   `give_up_ocr` and the last failed attempt in `record_failed_ocr` clear it
   the same way. The daemon then calls `Storage::delete_ocr_still`. It deletes
   the still, unless a row still names it.
2. The `screenshots_au` trigger fires, deletes the old FTS entry, and inserts
   the new one.
3. The same pattern applies for
   `update_transcript_full(id, audio_path, transcript, model, language)` on
   `audio_segments`. It writes the transcript and the Whisper model together.
   A transcript with no model would read as both "has speech" and "needs
   transcription", so the crate gives you no way to write one.
   `insert_audio_segment()` refuses that shape with
   `StorageError::TranscriptWithoutModel`.

This means a row can be inserted with `ocr_text = NULL`, and the FTS index
updates correctly once the real text arrives.

### OCR states of a screenshot

| State | `ocr_completed_at` | `ocr_text` | `ocr_attempts` |
|---|---|---|---|
| Pending | NULL | NULL | 0 to 2 |
| Given up | NULL | NULL | 3 or more |
| Completed, no text found | Set | NULL | Any |
| Completed, with text | Set, or NULL on a row from before migration 005 | Set | Any |
| Skipped on purpose (`ocr_skipped` = 1) | Set at insert | NULL | 0 |

A skipped row is a video picture that gets no OCR. Its app and window title
stay in `screenshots_fts`. A search on them finds it.

`pending_ocr` returns the pending rows. The daemon's OCR backfill runs them.
Only a failed attempt adds to `ocr_attempts`. A job that was dropped or cancelled
does not. A row whose image file is gone is given up at once, with 3 attempts.
If the whole `screenshots` folder is missing, no row changes. The backfill skips
a row whose path is outside that folder, so the row stays pending. Paths are
absolute. Moving the data folder does that to every old row without a result.

These can give up rows whose images are fine:

- A long outage of Apple's Vision framework uses up their attempts.
- A worker or a file read that keeps failing or timing out does the same.
- Someone moves the `screenshots` folder while capture runs. Capture makes a new
  empty folder. The old images then look missing. The daemon logs a warning when
  one backfill pass gives up 10 rows or more.

If the folder was moved, first move the old images back into the current
`screenshots` folder. Keep the new images there. Then make every given-up row
pending again. Run this on `chronicle.db`:

    UPDATE screenshots SET ocr_attempts = 0
    WHERE ocr_completed_at IS NULL AND ocr_text IS NULL AND ocr_attempts >= 3
      AND media_offset_ms IS NULL;

The query can't tell a missing file from three failures. The next pass gives up
the rows whose files are still missing. It leaves video rows alone. A given-up
video row has lost its temporary still. So OCR would read the video file.

## Module structure

```text
chronicle-daemon/crates/storage/src/
├── lib.rs             Storage struct, async wrappers, connection pool setup
├── error.rs           StorageError enum (Database, Pool, Io, Join, TranscriptWithoutModel, Decode, Other)
├── models.rs          All public data types (configs, metadata, results, stats)
├── schema.rs          Connection PRAGMAs, migration runner (user_version-based)
├── files.rs           Date-bucketed path generation, directory creation
├── screenshots.rs     Insert, get, get_timeline, OCR results, pending-OCR queries
├── audio.rs           Insert, get, transcript writes, pending-transcription queries
├── capture_spans.rs   Writes when each display was being captured
├── screen_rows.rs     Loads rows for the screen timeline and applies its rules
├── screen_timeline.rs  Pure screen rules: recorded time, the picture for a moment, breaks, runs (ADR-027)
├── search.rs          Unified FTS5 search across screenshots and audio
├── assist_reader.rs   Reads for assistants: a read-only connection and time limits
├── read_text.rs       The text around a time, nearest first, up to a size budget or time limit
├── line_repeats.rs    Pure rules for which screen lines are repeats
├── media.rs           Path allocation, canonicalization, recursive walk, delete
├── retention.rs       Batch cleanup, orphan file sweep
├── trusted_clock.rs   Pure rules for the present that deletes by age may trust (ADR-032)
├── playback_cache.rs  Decoded WAV cache for playback: segments and mixed ranges, a 64 MB cap, wipe, reconcile
├── playback_timeline.rs  Pure playback rules: runs, range plans, silence, mixing, fingerprints (ADR-026)
├── assistants.rs      Rows of the assistant and read-log tables (migration 007)
└── migrations/
    ├── 001_initial_schema.sql
    ├── 002_path_indexes.sql
    ├── 003_null_marker_transcripts.sql
    ├── 004_transcribe_attempts.sql
    ├── 005_ocr_completion.sql
    ├── 006_capture_spans.sql
    ├── 007_assistants.sql
    └── 008_live_video.sql
```

`lib.rs` is the public API surface. Every method that reads or writes the database is
`async`. It uses `tokio::task::spawn_blocking` to run synchronous rusqlite calls on the
blocking thread pool. The reads behind `assist_reader()` are the exception. They block
the caller.

The inner modules (`screenshots`, `audio`, `search`, `retention`, `files`,
`schema`, `playback_cache`, `capture_spans`, `screen_rows`, `assist_reader`,
`read_text`) are all `pub(crate)`. Callers interact through the `Storage` struct.
Beside `error`, `media`, and `models`, five more modules are public.
`playback_timeline`, `screen_timeline` and `line_repeats` hold pure rules and no
I/O. The daemon reads the types of the first two when it converts a result to a
wire reply. `assistants` holds the assistant tables' types and queries.
`trusted_clock` holds the pure rules for the present that deletes by age may
trust.

Connection pooling uses `r2d2`. A `ConnectionCustomizer` runs
`setup_connection()` on every new pool connection to set PRAGMAs: `journal_mode=WAL`,
`synchronous=NORMAL`, `foreign_keys=ON`, `busy_timeout=5000`.

## How the screen timeline works

ScreenCaptureKit sends no picture while a display is unchanged. So a gap between
two rows in `screenshots` can mean "nothing changed" or "nothing was recorded".
`capture_spans` tells the two apart (ADR-027). It holds one row per display for
each stretch of capture, with its start, end and end reason.

- The daemon's `span_recorder` moves the end forward every 30 s while capture runs.
- `end_reason` is NULL while a span is open. It stays NULL after a crash.
- `Storage` remembers which rows this process has open. Those end now. A row that a
  crash left open ends where it was last extended. So does a row whose closing
  write failed, until a retry works.
- `spans_since` in the `config` table is when the table was added. A picture from
  before it covers 60 s at most. If a span starts within that time, the picture
  stands on into the span.

`Storage::screen_timeline` returns recorded time, breaks with their reasons, and
runs. `Storage::screen_frames` returns the pictures for a range and the time each
one stands for. `screen_rows.rs` loads the rows in one read transaction.
`screen_timeline.rs` applies the rules. The answer for a moment is the same from
any range. The daemon relies on that when it cuts a reply to fit 512 KB. Two tests
in `screen_rows.rs` check it against random stores.

`screen_rows.rs` reads every span of a display, because an overlapping span can
start at any time. The timeline loads three kinds of picture. They are
those in time that no span covers, the nearest one on each side of the range,
and the newest one.

Known limit: if the Mac's clock is behind when migration 006 runs, pictures newer
than that time count as taken after spans began. Old history can then show false
breaks. Nothing corrects it later.

Known limit: after the clock is set back, a display that is then unplugged can
keep its last stored reason while another display is recorded. The break then
reads `clock_changed` or `paused`, for example. It should read
`display_not_recorded`. The recorded time is right.

Three more limits need a clock change, a short sleep or a crash at the wrong moment:

- If the clock is set back and the daemon crashes soon after, up to about 30 seconds
  of real recording can show as a break.
- If the Mac wakes before the daemon has handled the sleep, one of two displays can
  read `display_not_recorded` where it should read `asleep`. The recorded time is
  right.
- A clock jump, or a sleep the daemon hasn't handled yet, can show as recorded time if
  the daemon crashes within seconds. This needs a gap of under a minute.

## How search works

Search uses external content FTS5 tables.

**FTS5 tables:**

- `screenshots_fts` indexes `ocr_text`, `app_name`, and `window_title` from the
  `screenshots` table.
- `audio_fts` indexes `transcript` from the `audio_segments` table.

Both use `content=<table>, content_rowid=id` so there is no data duplication.

**Triggers keep it in sync.** Each main table has three triggers (after insert,
after update, after delete) that mirror changes into the FTS table. The update
trigger does a delete-then-insert to replace the old entry.

**Query path (`search::search`):**

1. Split the query into terms. A term is one word or one quoted phrase. A word
   outside quotes also matches longer words that start with it. A last word
   that is one cased letter or one digit waits for a second letter or digit.
   Search leaves it out until then. If no term with a letter or digit is left,
   search returns no results and runs no query. To search for a single letter,
   put it in quotes, such as `"c"`.
2. Count the terms that have a letter or digit. With two or more, look for "words
   together" matches first. In those, the counted terms are side by side in typed
   order. Only the last can be partly typed. The other words must still match,
   in any place. A quoted phrase with no letter or digit is ignored. If there are any
   "words together" matches, "words apart" matches fill the rest of the page. If
   there are none, or fewer than two terms count, run the plain "all words" query
   and return one list with no sections. The "all words" and "words apart"
   queries leave out repeated terms, and prefix terms that another term implies.
   That changes no rows. Snippets and ranks can change.
3. For each of these queries, read the ids newest first. Screenshots are read by row id.
   Audio is sorted by `start_timestamp` because a leftover segment can be saved
   long after it started. Merge the two by time.
4. Load full rows, `snippet()` text and `rank` for the ids on the page only.

All the reads for one request share one transaction. So a cleanup can't shorten a
page halfway through.

**Blocks:** Screenshots with the same display, app and window title in one 10-minute
clock block give one result. It is the newest match, or the newest "words together" match
if the block has one. `BLOCK_MS` in `search.rs` sets the length. A block that is already
listed under "words together" is skipped under "words apart". Audio is never grouped.

**Paging:** `offset` and `limit` count results in list order, across both
sections. Every request reads the list from the top. The popover asks for 50
results at a time and loads the next 50 when the user scrolls to the end.

**Insert order matters.** Row id stands in for capture time. Reading by row id lets
the read stop early. A new code path that inserts old screenshots would break the order.
Updating the text of an old row is safe because the row keeps its id.

**Limits:**

- A one-letter last word waits for a second letter or digit. A one-letter word
  before other words can still match as a prefix and be slow. `c plan` is one
  example. FTS5 builds the whole match list for a prefix before it returns a row.
  One character from a script without upper and lower case can be slow too.
  Chinese is one example.
- A pasted paragraph with many one- and two-letter words can take a second or
  two.
- A rare symbol can put a result under the wrong header or list one that should not
  match. A circled letter is one example.
- After the clock is set back, new screenshots have earlier times but still list
  as newer.
- `offset` paging can skip a result when a cleanup deletes rows between two pages.

**Filters:** `SearchFilter::All` queries both tables. `ScreenOnly` and
`AudioOnly` query one.

**Snippets:** Generated by `snippet(fts_table, -1, '<b>', '</b>', '...', 32)`.
The caller gets an HTML-ish string with bold markers around matched terms and
ellipsis for context trimming.

## How reads for assistants work

`Storage::assist_reader()` gives an `AssistReader` with two reads. `search_at` finds
matches in a time range. `read_text_at` gives the screen text and transcripts around a
time. The caller passes the present as the last argument. It is in clock
milliseconds. Both calls block. Run them away from the async workers.

**The connection:** both reads share one read-only connection that is not in the pool.
It is opened at the first read. One read runs at a time, in one transaction. A read
stops after 5 seconds with `TooSlow`. SQLite checks the clock as it works. `read_text_at`
also checks it between moments and inside them. After 4 seconds it takes no more moments
and returns what it has.

**What the caller passes:** the earliest time that may be read, a budget, and a function
that gives the size of one item. It also passes the number of attempts after which sound
without a transcript is given up, and the time between two pictures. The sizes of all
items never add up to more than the budget. A bad request is refused before the earliest
time is applied. No read goes past the present.

**`search_at`:** one list, newest first, with plain snippets. A sound's time is its start. It
finds the same words as the app's search, except that it doesn't wait for a second
letter or digit. A last word of one letter or digit, not in closed quotes, is searched
as a prefix. It uses the same 10-minute blocks and the same merge. It has no sections.
A block always gives its newest match. The range becomes a range of row ids for
screenshots. Each row's own time is checked too. `next_offset` is set when
more matches exist. A snippet marks nothing. It looks for at most 5 terms and takes the
longest first. The time to build a snippet grows fast with the number of terms.

**`read_text_at`:** starts at `at_ms`. It takes the nearest moment on either side. It stops
when the next one doesn't fit or the 4 seconds are over. A moment is everything with the
same millisecond. A still screen stores no new pictures. So `read_text_at` also reads the
picture that stood on each display at `at_ms`. It does the same for the start of the range.
`captured_ms` says when such a picture was captured.

**A first moment that is too large:** its texts are shortened until it fits. The text with
the most bytes loses its last line. A text of one line loses at most half of its characters
at a time. `text_cut` marks each item that lost text. When one character of each text is
still too much, the read returns `BudgetTooSmall`.

**Repeated lines (`line_repeats.rs`):** a picture gives nothing only if its lines already
stood on screen as one unbroken block. The exception is a half-typed line, as below. Each
new picture is lined up with pictures that were already taken, the way a text diff does it.
A run of lines is left out when two things are true. It matches one of those pictures
without a gap. It was also gone from that place for at most a minute. When one run starts
right after another, its first line is given.

A new picture is first compared with the nearest one of its display. If at least half of
the lines of the larger of the two match, all pictures of that display count. Otherwise
only the ones with the same app and title do. So a title that changes by itself gives
nothing again. The same is true for a window that comes back unchanged. A window that was
not taken before is compared with all pictures of the display.

Each run of new lines comes with the line above it, even when that one is a repeat. "…"
marks lines that are left out after a run. A half-typed line of 10 or more letters and
digits is replaced by its longer version. It can stay when it was taken first and the
longer version is a repeat itself. A number that got longer is a new value. Both lines are
given. A half-typed line can still show as the line above a new one.

**Asking for the rest:** `covered` is the stretch that was read. When `before` or `after` is
true, ask again from that edge of `covered`.

**`not_ready`** counts the rows in `covered` that still wait for text. Rows that were given
up or that finished without text are not counted. `read_text_at` also looks at the pictures
that stood on a display at `at_ms` and at the start of the range. One that still waits is
counted when that time is in `covered`, even if it was captured before `covered`. Don't add
up the counts of several replies. Two of them can count the same picture. Sound on its last
attempt is not counted while it is being transcribed. The picture count names its index.
Without it, SQLite reads every picture of the range.

**Limits:**

- Near the present, up to about the last 30 seconds of sound can be missing. Nothing in the
  reply shows it. A sound segment gets its row only when it ends, after up to 30 seconds
  (`AudioConfig::segment_duration_secs`). To get it, ask again later from about 30 seconds
  before the end of `covered`. Items can then come twice. The row can come much later after
  sleep or when the microphone stops by itself. Asking again this way doesn't catch that.
- Take a first moment that is far over the budget and has a text of about 20,000 lines. It
  ends as `TooSlow`. Cutting it line by line takes over 5 seconds.
- A capture span that opened at the moment of the read can look like one that a crash left,
  for that one reply.
- A value that changes and is back within a minute may not be given again. When lines only
  disappear at the top or the bottom of a screen, the reply does not show it. When a value
  keeps flipping, the last state given may not be the last one on screen. A read with
  `at_ms` at the moment in question gives the whole screen, unless the item is marked as cut.
  A line that was still being typed can be missing there too. Its longer version is then in
  a later item.
- Say a window comes back right after a different screen. It gives nothing if it looks as
  it did when it was last in front. This holds even if the pictures in between showed
  another state.
- When text recognition reads the parts of a screen in another order, the moved lines are
  given again.
- `search_at` finds a screen only by its capture time. A still screen that was captured
  before the range is not found.
- A screen captured before the earliest time is left out, even if it was still on
  display.
- After the clock was set back, the list of a search can be out of time order. A block may
  then not give its newest match.
- Text that arrives late can shift the list between two pages of a search. A match can
  then come twice or be skipped. After the clock was set back, a cleanup can shift it
  too.

## How to add a new column

Say you want to add `browser_url` to screenshots.

1. **Create a new migration file.** Add
   `migrations/NNN_add_browser_url.sql` with the `ALTER TABLE` statement. Do not
   modify a migration that already shipped — existing databases have run it.
   For `NNN`, use the next number after the highest file already in
   `migrations/`.
2. **Register the migration.** In `schema.rs`, append the new file to the
   `MIGRATIONS` array: `include_str!("migrations/NNN_add_browser_url.sql")`.
   Order matters — the runner uses the array index plus one as the version
   number and tracks progress in `PRAGMA user_version`, so append, never insert.
   It will run the new one automatically on next open, inside a transaction with
   its version stamp.
3. **Update the model structs.** Add the field to `ScreenshotMetadata` and
   `Screenshot` in `models.rs`.
4. **Update queries.** Add the column to the INSERT in `screenshots::insert`,
   the SELECT in `screenshots::get` and `screenshots::get_timeline`, and the
   `row_to_screenshot` mapper.
5. **If the column is searchable,** update the FTS5 table definition and its
   triggers. This likely means a second migration that recreates the FTS table
   and triggers (FTS5 virtual tables don't support `ALTER TABLE`).
6. **Add tests.** At minimum, test that insert round-trips the new field and
   that search picks it up (if it's indexed).

## How cleanup works

Retention cleanup and orphan sweeping are two independent operations in
`retention.rs`, with different callers. They are not two phases of one pass.

### Scheduled cleanup (`run_cleanup_interruptible`)

A background task runs this at least 3 minutes after startup, then every 6
hours after each run finishes. The last completed run's time is stored in the
`config` table as `last_cleanup_ms`, so a restarted daemon resumes the schedule
rather than restarting it.

1. Read `retention_days` from the `config` table and classify it with
   `Retention::from_stored`. That function delegates to `Retention::classify`
   for the rules. It supplies the fallback when the key is absent. The key is
   seeded at 30, and an absent key also falls back to 30. `0` disables cleanup
   entirely.
   An accepted value gives the cutoff: the trusted present minus
   `retention_days * 86400 * 1000`. The arithmetic is checked, so a large value
   cannot wrap the cutoff into the future. The trusted present comes from
   `trusted_clock` (ADR-032). It is usually the wall clock. It differs after a
   clock jump, or after the Mac was off for over 24 hours. This lasts until the
   time can be confirmed.
2. A value that is not a number, is negative, or is above 36,500 days is
   *refused*, not treated as an error. The run reports
   `CleanupOutcome::ConfigInvalid`, deletes nothing, writes no checkpoint, and
   logs the offending value at `warn`. The next scheduled run retries. Grep the
   log for `retention_days is not a usable value`. There is no error-level
   line.
3. For screenshots: take the write lock and pick up to 500 rows older than the
   cutoff, oldest first. A file with any row at or after the cutoff is skipped.
   So a video goes only once its newest row has expired. The batch rounds up to
   whole files. For each file, delete it and the temporary stills of its rows
   from disk. Then DELETE all the rows that name it and its `video_files` entry,
   and commit. A still row is its own file. So for stills this is one file per
   row, as before. Repeat until no file is left whose rows have all expired, or
   until the daemon begins shutting down. A run cut short reports
   `CleanupOutcome::StopObserved` and leaves `last_cleanup_ms` alone. That makes
   the next boot clean early instead of waiting out a full period. Once it has
   the lock, each batch works out the cutoff again from the current setting and
   the trusted time. It uses the earliest cutoff the run has seen. A longer
   period therefore applies from the next batch. "Keep forever" or an invalid
   value ends the run. Such a run still counts as completed and writes
   `last_cleanup_ms`. For an invalid value it also logs `retention_days became
   unusable during a cleanup run`. A shorter period waits for the next run.
   Before every batch except its first, the run sleeps for 170 ms and holds no
   lock. That includes the first audio batch and the first span batch. See
   "Changing the period" below for why.
4. Same loop for audio segments, and then for `capture_spans`. If one pass
   stopped, the run returns without touching the next table. Spans go by end time.
   They have no files. A span that crosses the cutoff stays.
5. After the batches, the run reads the setting once more. It then drops its
   connection and reconciles the playback cache. This happens whatever the
   batches return. The reconcile uses the earliest cutoff the run has seen.
   "Keep forever" or an invalid value leaves no cutoff. The reconcile then
   deletes nothing for its age. It still removes cached files whose rows are gone
   or changed, and files whose names it doesn't recognize. A failed WAV delete is
   logged and retried by the next run.

Batching at 500 rows keeps SQLite transactions short, and the DELETE triggers
clean up FTS entries automatically. It also bounds how much work a shutdown
leaves in flight. A screenshot batch picks 500 rows and rounds up to whole
files. So a batch over long videos deletes more. Rows are picked oldest first.
So only the files that straddle the 500th row add rows. That is at most one file
per display. A batch is bounded by about 500 plus displays × rows per file.
Capture's file rotation sets rows per file. Storage does not cap it.
`measure_one_video_batch` times the case of two displays with 600 rows each.
After `cancel.cancel()`, a run can still take one batch and one pause. It can
also take one connection checkout, one `busy_timeout` and the reconcile. Those
terms are small in the ordinary case, but a run blocked in `pool.get()` waits
r2d2's 30 second default. The reconcile waits for the playback cache lock. A
prepare holds that lock through its decode. A range prepare also holds it
through its resume scan, which can take over a second. The reconcile then walks
the cache folder. `CLEANUP_GRACE` in the daemon is derived from a measured batch
of 500 rows. Changing the batch size means re-measuring it.

**Files are deleted before rows.** The two
ways a batch can fail leave different wreckage, and it is worth being precise
about which:

- **An unlink fails and the rows are deleted anyway** — the file survives with
  no row pointing at it. That is a plain orphan. The startup sweep below
  reclaims it, unless there are more than 20.
- **The unlinks succeed and the transaction then fails, or the process dies** —
  the rows survive with no files behind them. There is no dedicated reverse
  sweep — the orphan sweep only walks the filesystem looking for untracked
  files, never rows looking for missing ones — but these rows are not
  permanent. See "Stranded rows repair themselves" below.

A video keeps the same order. Its file and stills go first, then all its rows
in the same transaction. A crash in between leaves rows that name a missing
file until the next run. It never leaves an orphan file.

A batch that can't get the lock fails before it deletes a file.

So files-first does not make a batch atomic, and calling it "crash-safe" would
overstate it. What it buys is that the *common* failure — one bad unlink — lands
in the recoverable direction instead of the permanent one.

### The trusted present

Before it deletes anything, a cleanup run reads the saved `trusted_clock` row
and a clock reading from the daemon. The reading holds the wall clock,
`CLOCK_MONOTONIC` and the boot session id. The run takes it under its write
lock. A checkpoint refresh therefore can't commit a newer reading while the
run waits. The run saves the new state and commits before its first batch. Keep
Forever and an invalid setting read no clock state and save none.

- Within one boot, the wall clock may drift from the monotonic clock by a
  minute plus 0.1% of the time since the checkpoint. A wall clock that moves
  ahead by more is doubted by the amount it moved. A step back shrinks the
  doubt.
- After a reboot, a gap over 24 hours from the saved checkpoint is doubted
  past 24 hours. With no saved state, or a corrupt one, the gap is measured
  from the newest screenshot, audio segment or capture span. The daemon
  takes that first assessment at startup, before capture starts, under any
  setting. The newest row therefore predates any row stamped by this start's
  clock. The daemon keeps the assessment in memory when its clock read
  succeeds. It saves it when a period is set. The assessment deletes nothing.
- A cleanup run or orphan sweep that finds no usable saved state measures
  from the kept assessment. It treats that assessment as a checkpoint in this
  boot. A cleanup run that measures from the kept assessment holds a jump
  that the seed measured at startup, until 24 hours of agreement accept it.
  The kept assessment lasts until the next restart. With no kept assessment,
  the run measures from the newest row.
- The run deletes by the wall clock minus the doubt. Once the clock has
  agreed with the monotonic clock for 24 hours, the doubt is dropped. Those
  hours are measured within a boot, at each cleanup run and each agreeing
  refresh. They add up across reboots that add no doubt. The next cleanup run
  drops the old doubt, though a reboot gap over 24 hours starts a new one.
- The daemon refreshes the checkpoint every hour of running time. It tries
  once more at an orderly shutdown. It writes only when the clock agrees.
- The read-log prune and the orphan sweep use the same present. The sweep's
  limit of 20 files still counts by the wall clock. With no retention period,
  the sweep ignores the saved state. It measures from the kept assessment,
  or from the newest row when none is kept.

Known limits:

- A jump of up to 24 hours across a reboot is not caught. It can delete up to
  a day early at the retention edge.
- A clock that stays wrong is accepted after 24 hours.
- If the `trusted_clock` row is corrupt during a hold, the startup seed
  restores only what it saw. That is a jump it measured at startup, or one
  since. A hold from an earlier start is lost when rows stamped by the jumped
  clock already existed at startup.
- With a period set, a clock already ahead and no usable `trusted_clock` row
  saved, a cleanup run can still delete by the wall clock when the row it
  measures from already carries the jumped clock. `retention::begin_run` and
  `retention::seed_clock_state` decide which row that is.
- A Mac used only a few hours a week rarely gets 24 hours of agreement
  between power-offs of over a day. At 3 hours once a week, its doubt grows
  by about 141 hours a week. Data then stays well past its period.
- Steady forward steps under the tolerance add up undetected. A refresh
  allows 5 s plus 0.1%. A cleanup run allows 60 s plus 0.1%. With a refresh
  every hour and a run every 6 hours, that is at most about 7 minutes a day.
  Each extra refresh or run adds its own allowance.

The checkpoint can be more than an hour old. Causes include:

- Sleep during the hour. The refresh counts running time.
- A refused refresh.
- A new boot that hasn't had its first cleanup run yet.
- Keep Forever or an invalid setting, under which nothing moves it.
- The daemon not running while the Mac is on.

A later reboot gap then reads long. That starts or extends a hold. A refused
step back is the exception. It leaves the saved wall time ahead. A later gap can
then read a little short.

### Changing the period (`Storage::set_retention`)

Settings changes the period through the `set_retention` request. The method
compares the new period with the stored one and writes it in one immediate
transaction. A shorter period is stored only when the caller says the user
confirmed it. Otherwise nothing is stored. The reply counts the screenshots and
audio segments older than the new cutoff. It does not count capture spans. "Keep forever" ranks as the longest period. So does a refused
stored value. Nothing is deleted under it.

A change never starts a run. The daemon holds one lock while it stores the
period and updates the cached Status. The 30-second Status refresher takes
the same lock. An old period therefore can't be published over a new one.

A purge runs while capture goes on. Both need SQLite's one write lock. A capture
write that can't get it for 5 seconds fails. The pipeline then deletes the
captured file. SQLite doesn't queue a waiting write. The write sleeps and tries
again, up to 100 ms later. Without a pause, a run took the lock back almost at
once. A write could then miss every gap. That is why the run sleeps for 170 ms
between batches.

A change of period needs the same lock. It waits for a running batch to commit.
A longer period then applies from the next batch. A shorter one waits for the
next run. The pause matters here too. A change that missed the gap would wait
through another batch. That batch would still use the old period.

Deleting a screenshot also removes its text from the search index. More text
makes a batch hold the lock for longer. A test program purged synthetic
screenshots with 2,500 words each while other tasks wrote rows. It purged 20,000
with 1 KB files, or 8,000 with 350 KB files:

| Image files | Writers | Pause | Writes | Failed | Longest wait |
|---|---|---|---|---|---|
| 1 KB | 16 audio writers, 50 ms apart | none | 478 | 3 | 5,396 ms |
| 1 KB | 16 audio writers, 50 ms apart | 170 ms | 6,982 | 0 | 1,887 ms |
| 350 KB | 16 audio writers, 50 ms apart | 170 ms | 2,116 | 0 | 1,568 ms |
| 1 KB | 3 capture writers, 1 s apart, and 1 audio writer | none | 314 | 0 | 2,098 ms |
| 1 KB | 3 capture writers, 1 s apart, and 1 audio writer | 170 ms | 760 | 0 | 539 ms |
| 350 KB | 3 capture writers, 1 s apart, and 1 audio writer | 170 ms | 408 | 0 | 496 ms |

The rows with no pause are from an earlier version that also deleted the files
before it took the lock. These numbers hold for this data on one Mac. They are
not limits. Purging the 20,000 screenshots took 19 to 20 seconds, up from 12.

### Stranded rows repair themselves

Audio cleanup (`cleanup_media`) selects `WHERE {timestamp_col} < cutoff`.
Screenshot cleanup (`cleanup_screenshots`) picks a file again once all its rows
are older than the cutoff. A row stranded by a crash is expired by definition.
So are the other rows of its file. That is how they were picked in the first
place. The next scheduled run picks them again. `delete_file` returns `Ok(0)`
for the already-missing file without erroring. Then the `DELETE` commits.
So the crash window costs at most one cleanup period of stale rows, not
permanent ones.

The exceptions are settings where cleanup never re-selects the row:

- `retention_days = 0` ("keep forever") — `Storage::run_cleanup_interruptible`
  classifies the stored value and returns `Disabled` without examining anything.
  The inner `retention::RunWindow::at` has its own `<= 0` guard.
  That guard has been unreachable from production since CHR-33. It exists as
  defence against a caller that skips the public boundary.
- `retention_days > MAX_RETENTION_DAYS` (36,500), negative, or unparseable —
  the public boundary reports `CleanupOutcome::ConfigInvalid` and no cleanup
  runs until the config is corrected. The bound is enforced by
  `Retention::classify`. The inner `Err` for the same case is unreachable from
  production.
- **Raising `retention_days` after a row is stranded.** This is the one you are
  most likely to hit. The cutoff is the trusted present minus
  `retention_days * 86_400 * 1000`. So a larger window moves it *earlier*.
  For example, a row stranded at 31 days old under a 30-day policy is newer
  than a 365-day cutoff. It is not re-selected until it is 365 days old.

This is why CHR-34 ships a counter rather than a repair. On the one database
anyone had measured at the time — a single developer machine on 2026-08-26,
13,028 rows — none were missing their file. That is a single observation, not a
property of the system, which is precisely why the daemon now counts rather than
repairs: the question gets answered with data from real installs before anything
destructive is built on top of it.

`StorageStats.media_served` and `media_absent` carry the ongoing signal, and
Settings renders it — but note it counts a different population from the
one-off measurement above. `count_media_presence` increments once per media path actually served
over IPC, and `PipelineCounters` resets every process start. So the denominator
is serve events in one process lifetime, sampled by whatever the user happened
to search, and the same missing file served twice counts twice. It is not a
database-wide scan and should not be read as one.

Within one daemon lifetime the counter also cannot distinguish a benign hit
from a persistent fault — it only increments, and resets at process start. So
compare readings across restarts rather than treating any non-zero value as a
problem. Note a transient non-zero reading is normal rather than an alarm — a
search served during a cleanup batch sees rows whose files are already gone. A
*persistently* non-zero value across restarts is the one to investigate. That is
a reason to look, not a conclusion on its own.

### Startup orphan sweep (`sweep_orphans`)

The sweep deletes media files that no database row names. A crash leaves them
behind. So does a cleanup that can't delete a file. So does a temporary still
that OCR is done with but couldn't delete. It runs once per start, in the
background, while capture runs.

`sweep_orphans` lists the files under `screenshots/` and `audio/`, then reads
every path a row names, one query per source. The sources are `image_path`,
every non-NULL `ocr_still_path`, every `video_files` path and `audio_path`.
Indexes on those columns (migrations 002 and 008) keep the queries off the
tables themselves. All of that comes before the first delete. The sweep fails
with an error in the log, and deletes nothing, in these cases:

- A folder can't be listed, or a file with no row can't be read.
- There is a symlink in a media folder. A row may name a file through it.
- A row can't be read, its path has no plain ASCII file name, or its path can't
  be looked up. A path with no file is fine.

A file is deleted only if all of these hold:

- **No known path has its file name.** Names are compared and not paths,
  so a row whose path is written another way still protects its file. ASCII case
  is ignored. A name that isn't plain ASCII is kept, because the daemon never
  writes one. So is `.DS_Store`.
- **No row's path opens it.** Every row's path is looked up on disk, and the file
  it opens is kept, by device and inode. This covers a row that goes through a
  link outside the media folders.
- **This process has not captured into its folder.** `MediaManager::allocate_path`
  records the day folder before it creates the file at a new path. Every
  media file is written to such a path. `delete_orphan` holds the same lock while it checks
  the folder and deletes the file. So capture can't start writing there in
  between. The check is on the folder and not the name, because ImageIO writes a
  hidden file with another name first.
- **It was last written before the sweep began.** This is a second guard. The
  folder rule doesn't need it.
- **It was last written before the trusted present (ADR-032).** The sweep
  reads the saved clock state and assesses the clock the way a cleanup run
  does. It saves nothing. During a hold, a file newer than the trusted time is
  kept. With retention set to keep everything, or to a value that isn't valid,
  the sweep ignores the saved state. No cleanup run moves the state then.
  Reading it would hold back every newer orphan after a reboot.

In any other folder, the file is from an earlier process. That process has
ended, because each daemon locks `chronicle.lock` before it opens storage. So no
row for the file can still arrive. The cost is that an orphan in today's folder
can stay until a start on a later day.

**A sweep that finds more than 20 such files deletes none.** It logs an error
with the count and one path instead, at every start. A crash leaves a few files.
More than that has another cause. It may be a power cut that lost rows, or a
cleanup that couldn't delete its files. It may be temporary stills that OCR
couldn't delete. Or the rows may be wrong, such as after a restored database.
The sweep can't tell which, so someone has to look
and remove the files by hand. The limit is a fixed number. A share of the store
would let new captures dilute the count, and the old files would go at a later
start. The count uses every file that passes the other rules, before the
trusted-time check. So a hold can only keep files. It can't turn a refused sweep
into one that deletes.

A cleanup can run at the same time. It only removes files and rows, and no row is
ever added for an old file. So an old file with no row never gets one.

### Assistant read log (`prune_assist`)

`Storage::prune_assist` deletes read-log entries older than the retention cutoff.
It measures that cutoff from the smaller of `now_ms` and `trusted_ms`, the
cleanup run's trusted time (ADR-032). The daemon skips the prune when the run
reports no trusted time.
It never deletes an entry from the current local day, even when the cutoff is
later than the day's start. The caller passes that start in `day_start_ms`.
Then it deletes each removed assistant that has no entries left, with its token
hash. It returns those assistants' ids. With retention set to keep everything,
or to a value that isn't valid, it deletes nothing.

## How disk use is counted

`Storage::status()` reports the size of the database plus a running total of the
media folders. Measuring that total means reading the size of every stored file,
so a walk is rare.

- **A still row adds the size of its file when it is inserted.** A temporary
  still made for OCR adds its own size with its row. A row that names a video
  adds nothing. That is because many rows name one video. A video's growth is counted
  through `Storage::add_media_bytes`. Nothing calls it yet. A file that can't be
  read adds nothing, and the insert still succeeds.
- **Some deletes are subtracted.** A temporary still that OCR is done with is
  subtracted when it is deleted. A cleanup run that succeeds subtracts the
  bytes it freed. A walk may have counted a deleted file, or left it out. So the
  subtraction marks the total stale after any walk that overlapped the delete.
  That is one under way just before the delete, or one that began after it. The
  total is still stale when the daemon starts. Every cleanup run also marks it
  stale again. So does an orphan sweep that deleted something. The next
  `Storage::refresh_media_total()` walks the folders and replaces it. Cleanup
  runs every six hours, even with retention off. The daemon calls the refresh
  every 30 seconds. The refresh does nothing when the total isn't stale.
- **A file stored during a walk is added to the result.** The walk may have
  passed its folder already. If it hadn't, the file counts twice until the next
  walk.
- **A failed walk keeps the last total.** The next try is at least ten minutes
  later. The failure is logged once.

A walk that works saves its total in the `config` table as `media_bytes`. A new
process reports that number until its first walk ends. With no number saved, or
a saved 0, it walks before it reports anything.

## How to run tests

Unit tests use in-memory SQLite (no disk I/O, no cleanup needed). File-related
tests use `tempfile::tempdir()` which auto-cleans on drop.

```sh
# Run all storage tests
cargo test -p chronicle-storage

# Run a specific test
cargo test -p chronicle-storage -- search_finds_both_with_shared_term

# Run the integration test (full async workflow)
cargo test -p chronicle-storage --test integration
```

The integration test in `tests/integration.rs` exercises the full async API
end-to-end: path allocation, file writes, metadata inserts, OCR/transcript
updates, search, timeline queries, config, status, and cleanup.
