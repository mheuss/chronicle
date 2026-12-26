//! Loads the rows the screen timeline's rules need, and applies them.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{Result, StorageError};
use crate::playback_cache::{VALID_ROW_SQL, rows_overlapping};
use crate::screen_timeline::{
    Break, EndReason, Picture, Placed, Rules, Runs, Span, Stretch, breaks, coverage, frames,
    merge_spans, place, runs, starts, uncovered,
};

/// The present, as one request sees it.
pub(crate) struct Now<'a> {
    pub at: i64,
    pub capture_interval_ms: i64,
    /// Rows of `capture_spans` that the running daemon still has open.
    pub open: &'a HashSet<i64>,
}

/// One display's part of a [`ScreenTimeline`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayTimeline {
    pub display_id: String,
    /// Recorded time, cut to the range.
    pub recorded: Vec<(i64, i64)>,
    pub breaks: Vec<Break>,
    /// The newest picture stored for this display at any time.
    pub newest_picture: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenTimeline {
    pub displays: Vec<DisplayTimeline>,
    pub runs: Runs,
    /// The first and last recorded moments in the store. `None` when it holds
    /// no picture and no sound.
    pub oldest: Option<i64>,
    pub newest: Option<i64>,
    /// The answer holds up to this time: the range's end, or the later of now
    /// and `newest` if that comes first. Never before the range's start.
    pub complete_to: i64,
}

/// A stored picture and the time it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub screenshot_id: i64,
    pub path: String,
    pub shown_from: i64,
    pub shown_to: i64,
    pub captured_at: i64,
    pub app_name: Option<String>,
    pub window_title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frames {
    pub frames: Vec<Frame>,
    /// The list holds every frame up to this time.
    pub complete_to: i64,
    /// True when the list was cut at `complete_to` and the range has more.
    pub more: bool,
}

fn spans_since(conn: &Connection) -> Result<i64> {
    let value: String = conn.query_row(
        "SELECT value FROM config WHERE key = 'spans_since'",
        [],
        |r| r.get(0),
    )?;
    value
        .parse()
        .map_err(|_| StorageError::Other("spans_since is not a number".into()))
}

fn bound(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Option<i64>> {
    Ok(conn.prepare_cached(sql)?.query_row(args, |r| r.get(0))?)
}

/// The time of the oldest stored picture or sound. An empty sound row doesn't
/// count.
fn oldest(conn: &Connection) -> Result<Option<i64>> {
    let picture = bound(conn, "SELECT MIN(timestamp) FROM screenshots", [])?;
    let sound = bound(
        conn,
        &format!("SELECT MIN(start_timestamp) FROM audio_segments WHERE {VALID_ROW_SQL}"),
        [],
    )?;
    Ok(picture.into_iter().chain(sound).min())
}

/// Steps through the index one display at a time, because `DISTINCT` would
/// read all of it.
const DISPLAY_IDS_SQL: &str = "
    WITH RECURSIVE seen(id) AS (
        SELECT MIN(display_id) FROM screenshots
        UNION ALL
        SELECT (SELECT MIN(display_id) FROM screenshots WHERE display_id > seen.id)
        FROM seen WHERE seen.id IS NOT NULL
    )
    SELECT id FROM seen WHERE id IS NOT NULL
    UNION SELECT display_id FROM capture_spans
    ORDER BY 1";

fn display_ids(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(DISPLAY_IDS_SQL)?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Every span of a display, merged. All of them, because an overlapping span
/// can start at any time before the range.
fn spans_of(conn: &Connection, display: &str, now: &Now<'_>) -> Result<Vec<Stretch>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, start_timestamp, end_timestamp, end_reason FROM capture_spans \
         WHERE display_id = ?1",
    )?;
    let rows = stmt.query_map([display], |r| {
        let id: i64 = r.get(0)?;
        let end: i64 = r.get(2)?;
        let reason: Option<String> = r.get(3)?;
        // A span closed after `now.open` was read can have its reason already.
        Ok(Span {
            start: r.get(1)?,
            end: if reason.is_none() && now.open.contains(&id) {
                end.max(now.at)
            } else {
                end
            },
            reason: reason.as_deref().and_then(EndReason::from_column),
        })
    })?;
    Ok(merge_spans(&rows.collect::<rusqlite::Result<Vec<_>>>()?))
}

fn pictures_in(
    conn: &Connection,
    display: &str,
    lo: i64,
    hi: i64,
    out: &mut Vec<Picture>,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, timestamp FROM screenshots \
         WHERE display_id = ?1 AND timestamp >= ?2 AND timestamp < ?3",
    )?;
    let rows = stmt.query_map(params![display, lo, hi], |r| {
        Ok(Picture {
            id: r.get(0)?,
            at: r.get(1)?,
        })
    })?;
    for row in rows {
        out.push(row?);
    }
    Ok(())
}

fn time_before(conn: &Connection, display: &str, t: i64) -> Result<Option<i64>> {
    let sql = "SELECT MAX(timestamp) FROM screenshots WHERE display_id = ?1 AND timestamp < ?2";
    bound(conn, sql, params![display, t])
}

fn time_from(conn: &Connection, display: &str, t: i64) -> Result<Option<i64>> {
    let sql = "SELECT MIN(timestamp) FROM screenshots WHERE display_id = ?1 AND timestamp >= ?2";
    bound(conn, sql, params![display, t])
}

/// The pictures in the parts of `[lo, hi)` that no span covers, the nearest one
/// on each side, and the newest one.
fn loose_pictures(
    conn: &Connection,
    display: &str,
    spans: &[Stretch],
    newest: Option<i64>,
    lo: i64,
    hi: i64,
) -> Result<Vec<Picture>> {
    let mut out = Vec::new();
    for (a, b) in uncovered(spans, lo, hi) {
        pictures_in(conn, display, a, b, &mut out)?;
    }
    let sides = [
        time_before(conn, display, lo)?,
        time_from(conn, display, hi)?,
        newest,
    ];
    for t in sides.into_iter().flatten() {
        pictures_in(conn, display, t, t.saturating_add(1), &mut out)?;
    }
    Ok(out)
}

/// Sound in `[lo, hi)`, the nearest segment on each side, and the newest one.
fn sound(conn: &Connection, lo: i64, hi: i64) -> Result<Vec<(i64, i64)>> {
    let mut out: Vec<(i64, i64)> = rows_overlapping(conn, lo, hi)?
        .into_iter()
        .map(|(r, _)| (r.start, r.end))
        .collect();
    let nearest = |filter: &str, order: &str, t: i64| -> Result<Option<(i64, i64)>> {
        let sql = format!(
            "SELECT start_timestamp, end_timestamp FROM audio_segments \
             WHERE {filter} AND {VALID_ROW_SQL} ORDER BY {order} LIMIT 1"
        );
        Ok(conn
            .prepare_cached(&sql)?
            .query_row([t], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    };
    // Segments last 30 s at most, so the last one to start before `lo` can end
    // before an earlier one does. The overlap query finds that one.
    for t in [Some(lo), None] {
        let last = nearest(
            "start_timestamp < ?1",
            "start_timestamp DESC",
            t.unwrap_or(i64::MAX),
        )?;
        if let Some((start, end)) = last {
            let late = rows_overlapping(conn, start, end)?;
            out.extend(late.into_iter().map(|(r, _)| (r.start, r.end)));
        }
    }
    out.extend(nearest("start_timestamp >= ?1", "start_timestamp", hi)?);
    Ok(out)
}

pub(crate) fn timeline(
    conn: &Connection,
    from: i64,
    to: i64,
    now: &Now<'_>,
) -> Result<ScreenTimeline> {
    let snapshot = conn.unchecked_transaction()?;
    let Some(oldest) = oldest(&snapshot)? else {
        return Ok(ScreenTimeline {
            displays: Vec::new(),
            runs: runs([], from, to),
            oldest: None,
            newest: None,
            complete_to: to.min(now.at).max(from),
        });
    };
    let rules = Rules {
        spans_since: spans_since(&snapshot)?,
        capture_interval_ms: now.capture_interval_ms,
    };

    struct Loaded {
        id: String,
        spans: Vec<Stretch>,
        covered: Vec<Stretch>,
        newest: Option<i64>,
    }
    let mut loaded = Vec::new();
    for id in display_ids(&snapshot)? {
        let spans = spans_of(&snapshot, &id, now)?;
        let newest = time_before(&snapshot, &id, i64::MAX)?;
        let pictures = loose_pictures(&snapshot, &id, &spans, newest, from, to)?;
        loaded.push(Loaded {
            covered: coverage(&spans, &pictures, rules, oldest),
            spans,
            newest,
            id,
        });
    }
    let sound = sound(&snapshot, from, to)?;
    drop(snapshot);

    let recorded: Vec<(i64, i64)> = loaded
        .iter()
        .flat_map(|d| d.covered.iter().map(|s| (s.start, s.end)))
        .chain(sound)
        .collect();
    let newest = recorded.iter().map(|r| r.1).max();
    let lo = from.max(oldest);
    let hi = to.min(newest.unwrap_or(oldest).max(now.at));
    let displays = loaded
        .iter()
        .map(|d| {
            let others = || loaded.iter().filter(|o| o.id != d.id);
            let covered: Vec<Span> = others()
                .flat_map(|o| &o.covered)
                .map(|s| Span {
                    start: s.start,
                    end: s.end,
                    reason: None,
                })
                .collect();
            DisplayTimeline {
                display_id: d.id.clone(),
                recorded: d
                    .covered
                    .iter()
                    .map(|s| (s.start.max(from), s.end.min(to)))
                    .filter(|(a, b)| a < b)
                    .collect(),
                breaks: if lo < hi {
                    breaks(
                        &d.covered,
                        &d.spans,
                        &merge_spans(&covered),
                        &starts(others().flat_map(|o| &o.spans)),
                        lo,
                        hi,
                    )
                } else {
                    Vec::new()
                },
                newest_picture: d.newest,
            }
        })
        .collect();
    Ok(ScreenTimeline {
        displays,
        runs: runs(recorded, from, to),
        oldest: Some(oldest),
        newest,
        complete_to: hi.max(from),
    })
}

/// The recorded time of a display around `[lo, hi)`, and every picture that
/// stands anywhere in it with the time it stands for. The list can also hold
/// pictures outside the range, and their times can be wrong.
fn placed_around(
    conn: &Connection,
    display: &str,
    mut lo: i64,
    mut hi: i64,
    now: &Now<'_>,
    oldest: i64,
) -> Result<(Vec<Stretch>, Vec<Placed>)> {
    let rules = Rules {
        spans_since: spans_since(conn)?,
        capture_interval_ms: now.capture_interval_ms,
    };
    let spans = spans_of(conn, display, now)?;
    // Two picture times on each side. The nearer one can stand inside the
    // range, and the time it stands for depends on the farther one.
    for _ in 0..2 {
        lo = time_before(conn, display, lo)?.unwrap_or(lo);
        hi = time_from(conn, display, hi)?.map_or(hi, |t| t.saturating_add(1));
    }
    let mut pictures = Vec::new();
    pictures_in(conn, display, lo, hi, &mut pictures)?;
    let covered = coverage(&spans, &pictures, rules, oldest);
    let placed = place(&covered, &pictures);
    Ok((covered, placed))
}

/// The row id of the picture that stood on each display at `t`. It can be one
/// captured shortly after `t`, as in the timeline. The caller holds the
/// transaction.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no read asks what stood on screen")
)]
pub(crate) fn standing_at(conn: &Connection, t: i64, now: &Now<'_>) -> Result<Vec<i64>> {
    let Some(oldest) = oldest(conn)? else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    for display in display_ids(conn)? {
        let (_, placed) = placed_around(conn, &display, t, t + 1, now, oldest)?;
        ids.extend(
            placed
                .iter()
                .find(|p| p.from <= t && t < p.to)
                .map(|p| p.id),
        );
    }
    Ok(ids)
}

pub(crate) fn frames_in(
    conn: &Connection,
    display: &str,
    from: i64,
    to: i64,
    step: i64,
    now: &Now<'_>,
) -> Result<Frames> {
    let snapshot = conn.unchecked_transaction()?;
    let Some(oldest) = oldest(&snapshot)? else {
        return Ok(Frames {
            frames: Vec::new(),
            complete_to: to.min(now.at).max(from),
            more: false,
        });
    };
    // Whole steps, so a step's picture doesn't depend on the range.
    let (mut lo, mut hi) = (from, to);
    if step > 0 {
        lo = from.div_euclid(step) * step;
        hi = (to - 1).div_euclid(step) * step + step;
    }
    let (covered, placed) = placed_around(&snapshot, display, lo, hi, now, oldest)?;
    let (chosen, complete_to) = frames(&covered, &placed, from, to, step);
    // Later pictures can still come, so the list stops at now, or at the end
    // of coverage if that is later.
    let present = covered.last().map_or(now.at, |s| s.end.max(now.at));
    let mut stmt = snapshot.prepare_cached(
        "SELECT image_path, timestamp, app_name, window_title FROM screenshots WHERE id = ?1",
    )?;
    let frames = chosen
        .into_iter()
        .map(|p| {
            stmt.query_row([p.id], |r| {
                Ok(Frame {
                    screenshot_id: p.id,
                    path: r.get(0)?,
                    shown_from: p.from,
                    shown_to: p.to,
                    captured_at: r.get(1)?,
                    app_name: r.get(2)?,
                    window_title: r.get(3)?,
                })
            })
        })
        .collect::<rusqlite::Result<_>>()?;
    Ok(Frames {
        frames,
        complete_to: complete_to.min(present).max(from),
        more: complete_to < to,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_spans::{SpanWrite, write};
    use crate::schema;
    use crate::screen_timeline::{BreakPart, BreakReason, MAX_FRAMES};

    const SINCE: i64 = 1_700_000_000_000;

    fn setup_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        schema::setup_connection(&conn).unwrap();
        schema::migrate(&conn).unwrap();
        conn.execute(
            "UPDATE config SET value = ?1 WHERE key = 'spans_since'",
            [SINCE.to_string()],
        )
        .unwrap();
        conn
    }

    fn picture(conn: &Connection, display: &str, at: i64) -> i64 {
        conn.execute(
            "INSERT INTO screenshots (timestamp, display_id, app_name, window_title, image_path)
             VALUES (?1, ?2, 'App', 'Window', '/p/' || ?2 || '/' || ?1)",
            params![at, display],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn sound_at(conn: &Connection, start: i64, end: i64) {
        conn.execute(
            "INSERT INTO audio_segments (start_timestamp, end_timestamp, source, audio_path)
             VALUES (?1, ?2, 'system', '/a')",
            [start, end],
        )
        .unwrap();
    }

    fn span(conn: &Connection, display: &str, start: i64, end: i64, r: Option<EndReason>) -> i64 {
        let row = SpanWrite {
            id: None,
            display_id: display.into(),
            start,
            end,
            reason: r,
        };
        write(conn, &[row]).unwrap()[0]
    }

    fn at(now: i64, open: &HashSet<i64>) -> Now<'_> {
        Now {
            at: now,
            capture_interval_ms: 2_000,
            open,
        }
    }

    #[test]
    fn an_empty_store_has_no_displays_and_no_frames() {
        let conn = setup_db();
        span(&conn, "1", SINCE, SINCE + 1_000, None);
        let none = HashSet::new();
        let now = at(SINCE + 5_000, &none);
        let t = timeline(&conn, SINCE, SINCE + 9_000, &now).unwrap();
        assert!(t.displays.is_empty() && t.runs.runs.is_empty());
        assert_eq!((t.oldest, t.newest), (None, None));
        assert_eq!(t.complete_to, SINCE + 5_000);
        let f = frames_in(&conn, "1", SINCE, SINCE + 9_000, 0, &now).unwrap();
        assert_eq!((f.frames, f.complete_to), (vec![], SINCE + 5_000));
    }

    #[test]
    fn finding_the_displays_never_reads_every_picture() {
        let conn = setup_db();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {DISPLAY_IDS_SQL}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let reads: Vec<_> = plan.iter().filter(|l| l.contains("screenshots")).collect();
        assert_eq!(reads.len(), 2, "{plan:?}");
        for line in reads {
            assert!(line.starts_with("SEARCH"), "{plan:?}");
            assert!(line.contains("idx_screenshots_display_time"), "{plan:?}");
        }
    }

    #[test]
    fn an_open_span_ends_now_and_a_crashed_one_where_it_was_left() {
        let conn = setup_db();
        picture(&conn, "1", SINCE);
        let id = span(&conn, "1", SINCE, SINCE + 30_000, None);
        let recorded = |open: &HashSet<i64>| {
            let now = at(SINCE + 50_000, open);
            let t = timeline(&conn, SINCE, SINCE + 100_000, &now).unwrap();
            assert_eq!(t.complete_to, SINCE + 50_000, "nothing is known past now");
            (t.displays[0].recorded.clone(), t.displays[0].breaks.clone())
        };
        assert_eq!(
            recorded(&HashSet::from([id])),
            (vec![(SINCE, SINCE + 50_000)], vec![])
        );
        let (crashed, breaks) = recorded(&HashSet::new());
        assert_eq!(crashed, [(SINCE, SINCE + 30_000)]);
        assert_eq!(
            (breaks[0].start, breaks[0].end),
            (Some(SINCE + 30_000), None)
        );
    }

    #[test]
    fn a_span_closed_just_before_the_read_ends_where_it_was_closed() {
        let conn = setup_db();
        picture(&conn, "1", SINCE);
        let end = SINCE + 30_000;
        let id = span(&conn, "1", SINCE, end, Some(EndReason::Paused));
        let still_listed = HashSet::from([id]);
        let now = at(SINCE + 50_000, &still_listed);
        let t = timeline(&conn, SINCE, SINCE + 50_000, &now).unwrap();
        assert_eq!(t.displays[0].recorded, [(SINCE, end)]);
    }

    #[test]
    fn a_breaks_true_edges_lie_outside_the_range() {
        let conn = setup_db();
        picture(&conn, "1", SINCE);
        span(&conn, "1", SINCE, SINCE + 1_000, Some(EndReason::Locked));
        span(&conn, "1", SINCE + 900_000, SINCE + 901_000, None);
        let none = HashSet::new();
        let t = timeline(
            &conn,
            SINCE + 100_000,
            SINCE + 200_000,
            &at(SINCE + 901_000, &none),
        )
        .unwrap();
        assert_eq!(
            t.displays[0].breaks,
            [Break {
                start: Some(SINCE + 1_000),
                end: Some(SINCE + 900_000),
                parts: vec![BreakPart {
                    from: SINCE + 100_000,
                    to: SINCE + 200_000,
                    reason: Some(BreakReason::Ended(EndReason::Locked)),
                }],
            }]
        );
        assert_eq!(t.runs.previous_end, Some(SINCE + 1_000));
        assert_eq!(t.runs.next_start, Some(SINCE + 900_000));
        assert_eq!((t.oldest, t.newest), (Some(SINCE), Some(SINCE + 901_000)));
        assert_eq!(t.complete_to, SINCE + 200_000);
    }

    #[test]
    fn a_late_picture_does_not_hide_a_restart_of_another_display() {
        let conn = setup_db();
        picture(&conn, "1", SINCE);
        picture(&conn, "1", SINCE + 100_300);
        for display in ["1", "2"] {
            let fault = Some(EndReason::Fault);
            span(&conn, display, SINCE, SINCE + 100_000, fault);
        }
        span(&conn, "2", SINCE + 101_000, SINCE + 900_000, None);
        let none = HashSet::new();
        let now = at(SINCE + 900_000, &none);
        let t = timeline(&conn, SINCE, SINCE + 900_000, &now).unwrap();
        assert_eq!(
            t.displays[0].breaks,
            [Break {
                start: Some(SINCE + 102_300),
                end: None,
                parts: vec![BreakPart {
                    from: SINCE + 102_300,
                    to: SINCE + 900_000,
                    reason: Some(BreakReason::NotRecorded),
                }],
            }]
        );
    }

    #[test]
    fn every_display_is_listed_with_its_newest_picture() {
        let conn = setup_db();
        for (display, time) in [("2", 5), ("2", 9), ("10", 7)] {
            picture(&conn, display, SINCE + time);
        }
        span(&conn, "3", SINCE, SINCE + 1, None);
        let none = HashSet::new();
        let t = timeline(&conn, SINCE - 500, SINCE - 400, &at(SINCE + 10, &none)).unwrap();
        let found: Vec<_> = t
            .displays
            .iter()
            .map(|d| (d.display_id.as_str(), d.newest_picture))
            .collect();
        assert_eq!(
            found,
            [("10", Some(SINCE + 7)), ("2", Some(SINCE + 9)), ("3", None)]
        );
    }

    #[test]
    fn frames_carry_the_row_and_only_their_own_display() {
        let conn = setup_db();
        span(&conn, "1", SINCE, SINCE + 10_000, None);
        picture(&conn, "1", SINCE);
        let id = picture(&conn, "1", SINCE + 4_000);
        picture(&conn, "2", SINCE + 5_000);
        let none = HashSet::new();
        let now = at(SINCE + 60_000, &none);
        let f = frames_in(&conn, "1", SINCE + 6_000, SINCE + 7_000, 0, &now).unwrap();
        assert_eq!(
            f.frames,
            [Frame {
                screenshot_id: id,
                path: format!("/p/1/{}", SINCE + 4_000),
                shown_from: SINCE + 4_000,
                shown_to: SINCE + 10_000,
                captured_at: SINCE + 4_000,
                app_name: Some("App".into()),
                window_title: Some("Window".into()),
            }]
        );
        assert_eq!(f.complete_to, SINCE + 7_000);
        let unknown = frames_in(&conn, "9", SINCE, SINCE + 7_000, 0, &now).unwrap();
        assert!(unknown.frames.is_empty());
    }

    #[test]
    fn frames_are_not_complete_past_now() {
        let conn = setup_db();
        let id = span(&conn, "1", SINCE, SINCE, None);
        picture(&conn, "1", SINCE);
        let open = HashSet::from([id]);
        let now = at(SINCE + 3_000, &open);
        for step in [0, 60_000] {
            let f = frames_in(&conn, "1", SINCE, SINCE + 60_000, step, &now).unwrap();
            assert_eq!(f.complete_to, SINCE + 3_000);
            assert!(!f.more, "nothing was cut");
            assert_eq!(f.frames[0].shown_to, SINCE + 3_000);
        }
    }

    #[test]
    fn a_list_cut_at_the_frame_limit_says_there_is_more() {
        let conn = setup_db();
        let count = MAX_FRAMES as i64 + 50;
        let end = SINCE + count * 1_000;
        span(&conn, "1", SINCE, end, None);
        for i in 0..count {
            picture(&conn, "1", SINCE + i * 1_000);
        }
        let none = HashSet::new();
        let now = at(end, &none);
        for step in [0, 1_000] {
            let first = frames_in(&conn, "1", SINCE, end, step, &now).unwrap();
            assert_eq!(first.frames.len(), MAX_FRAMES, "step {step}");
            assert_eq!(first.complete_to, SINCE + MAX_FRAMES as i64 * 1_000);
            assert!(first.more, "step {step}");
            let rest = frames_in(&conn, "1", first.complete_to, end, step, &now).unwrap();
            assert_eq!((rest.frames.len(), rest.more), (50, false), "step {step}");
        }
    }

    #[test]
    fn an_empty_sound_row_is_not_the_oldest_moment() {
        let conn = setup_db();
        sound_at(&conn, SINCE, SINCE);
        let none = HashSet::new();
        let now = at(SINCE + 50_000, &none);
        let oldest = || timeline(&conn, SINCE, SINCE + 50_000, &now).unwrap().oldest;
        assert_eq!(oldest(), None);
        sound_at(&conn, SINCE + 10_000, SINCE + 12_000);
        assert_eq!(oldest(), Some(SINCE + 10_000));
    }

    #[test]
    fn a_later_segment_that_ends_first_does_not_hide_the_sound_before_the_range() {
        let conn = setup_db();
        sound_at(&conn, SINCE, SINCE + 30_000);
        sound_at(&conn, SINCE + 10_000, SINCE + 12_000);
        let none = HashSet::new();
        let far = SINCE + 500_000;
        let t = timeline(&conn, far, far + 1, &at(far, &none)).unwrap();
        assert_eq!(t.runs.previous_end, Some(SINCE + 30_000));
        assert_eq!(t.newest, Some(SINCE + 30_000));
    }

    /// Xorshift64, so a failure repeats from its seed.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: i64) -> i64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as i64
        }
    }

    const FROM: i64 = SINCE - 400_000;
    const TO: i64 = SINCE + 700_000;

    /// Two displays and sound over about 17 minutes around `SINCE`.
    fn random_store(r: &mut Random) -> Connection {
        let conn = setup_db();
        for display in ["1", "2"] {
            for _ in 0..r.below(5) {
                let start = SINCE - 100_000 + r.below(600) * 1_000;
                let reason = EndReason::ALL.get(r.below(9) as usize).copied();
                span(&conn, display, start, start + r.below(90) * 1_000, reason);
            }
            for _ in 0..r.below(5) {
                let start = FROM + 50_000 + r.below(900) * 1_000;
                let gap = [2_000, 50_000][r.below(2) as usize];
                for i in 0..r.below(60).min(100_000 / gap) {
                    picture(&conn, display, start + i * gap);
                }
            }
        }
        for _ in 0..r.below(6) {
            let start = FROM + 50_000 + r.below(900_000);
            sound_at(&conn, start, start + 1 + r.below(30_000));
        }
        conn
    }

    /// Half of the ranges start and end on whole seconds, as the pictures and
    /// spans do.
    fn random_range(r: &mut Random, longest: i64) -> (i64, i64) {
        let from = FROM + r.below(TO - FROM - 1);
        let to = from + 1 + r.below((TO - from).min(longest));
        if r.below(2) == 0 {
            (from, to)
        } else {
            (
                from.div_euclid(1_000) * 1_000,
                (to + 999).div_euclid(1_000) * 1_000,
            )
        }
    }

    type Moment = (
        bool,
        Option<(Option<i64>, Option<i64>, Option<BreakReason>)>,
    );

    fn moment(d: &DisplayTimeline, t: i64) -> Moment {
        let holds = |a: i64, b: i64| a <= t && t < b;
        let recorded = d.recorded.iter().any(|&(a, b)| holds(a, b));
        let found = d.breaks.iter().find_map(|b| {
            let part = b.parts.iter().find(|p| holds(p.from, p.to))?;
            Some((b.start, b.end, part.reason))
        });
        (recorded, found)
    }

    #[test]
    fn a_moment_reads_the_same_from_any_timeline() {
        let none = HashSet::new();
        let now = at(TO, &none);
        for seed in 1..=300 {
            let mut r = Random(seed);
            let conn = random_store(&mut r);
            let whole = timeline(&conn, FROM, TO, &now).unwrap();
            for _ in 0..4 {
                let (from, to) = random_range(&mut r, 200_000);
                let what = format!("seed {seed} [{from}, {to})");
                let part = timeline(&conn, from, to, &now).unwrap();
                assert_eq!(
                    (part.oldest, part.newest),
                    (whole.oldest, whole.newest),
                    "{what}"
                );
                for (p, w) in part.displays.iter().zip(&whole.displays) {
                    assert_eq!(p.newest_picture, w.newest_picture, "{what}");
                    for _ in 0..40 {
                        let t = from + r.below(to - from);
                        let (found, expected) = (moment(p, t), moment(w, t));
                        assert_eq!(found, expected, "{what} at {t}");
                        let stored = part.oldest.is_some_and(|o| t >= o);
                        assert_eq!(found.0 || found.1.is_some(), stored, "{what} at {t}");
                    }
                }
                let clipped: Vec<_> = whole
                    .runs
                    .runs
                    .iter()
                    .map(|&(a, b)| (a.max(from), b.min(to)))
                    .filter(|(a, b)| a < b)
                    .collect();
                assert_eq!(part.runs.runs, clipped, "{what}");
                let holds = |t: i64| whole.runs.runs.iter().any(|&(a, b)| a <= t && t < b);
                let before = whole.runs.runs.iter().map(|r| r.1).filter(|&e| e <= from);
                assert_eq!(
                    part.runs.previous_end,
                    before.max().filter(|_| !holds(from)),
                    "{what}"
                );
                let after = whole.runs.runs.iter().map(|r| r.0).filter(|&s| s >= to);
                assert_eq!(
                    part.runs.next_start,
                    after.min().filter(|_| !holds(to - 1) || !holds(to)),
                    "{what}"
                );
            }
        }
    }

    #[test]
    fn a_moments_picture_is_the_same_from_any_request() {
        let none = HashSet::new();
        let now = at(TO, &none);
        for seed in 1..=300 {
            let mut r = Random(seed);
            let conn = random_store(&mut r);
            for step in [0, 7_000, 60_000] {
                let whole = frames_in(&conn, "1", FROM, TO, step, &now).unwrap();
                assert!(whole.frames.len() < MAX_FRAMES);
                for _ in 0..3 {
                    let (from, to) = random_range(&mut r, 100_000);
                    let part = frames_in(&conn, "1", from, to, step, &now).unwrap();
                    let expected: Vec<Frame> = whole
                        .frames
                        .iter()
                        .filter(|f| f.shown_from < to && f.shown_to > from)
                        .cloned()
                        .collect();
                    assert_eq!(
                        part.frames, expected,
                        "seed {seed} step {step} [{from}, {to})"
                    );
                }
            }
        }
    }

    #[test]
    fn what_stood_on_screen_is_what_the_player_shows() {
        let none = HashSet::new();
        let now = at(TO, &none);
        let mut found = 0;
        for seed in 1..=300 {
            let mut r = Random(seed);
            let conn = random_store(&mut r);
            let mut shown = Vec::new();
            for display in display_ids(&conn).unwrap() {
                let whole = frames_in(&conn, &display, FROM, TO, 0, &now).unwrap();
                assert!(!whole.more);
                shown.push(whole.frames);
            }
            let starts = shown.iter().filter_map(|frames| frames.first());
            let mut times: Vec<i64> = starts
                .flat_map(|f| [f.shown_from - 1, f.shown_from])
                .collect();
            times.extend((0..20).map(|_| random_range(&mut r, 100_000).0));
            for t in times {
                let expected: Vec<i64> = shown
                    .iter()
                    .filter_map(|frames| {
                        frames.iter().find(|f| f.shown_from <= t && t < f.shown_to)
                    })
                    .map(|f| f.screenshot_id)
                    .collect();
                found += expected.len();
                assert_eq!(
                    standing_at(&conn, t, &now).unwrap(),
                    expected,
                    "seed {seed} at {t}"
                );
            }
        }
        assert!(found > 500, "{found}");
    }

    #[test]
    fn recorded_time_and_frames_agree() {
        let none = HashSet::new();
        let now = at(TO, &none);
        for seed in 1..=100 {
            let conn = random_store(&mut Random(seed));
            let t = timeline(&conn, FROM, TO, &now).unwrap();
            for d in &t.displays {
                let f = frames_in(&conn, &d.display_id, FROM, TO, 0, &now).unwrap();
                for frame in f.frames {
                    assert!(
                        d.recorded
                            .iter()
                            .any(|&(a, b)| a <= frame.shown_from && frame.shown_to <= b),
                        "seed {seed}: {frame:?} is outside recorded time"
                    );
                }
            }
        }
    }

    #[test]
    fn the_plans_of_a_frames_request() {
        let mut conn = setup_db();
        span(&conn, "1", SINCE, SINCE + 60_000, None);
        picture(&conn, "1", SINCE);
        let none = HashSet::new();
        let seen = schema::trace(&mut conn);
        frames_in(&conn, "1", SINCE, SINCE + 9_000, 0, &at(SINCE, &none)).unwrap();
        let ran = seen.lock().unwrap().clone();
        let plans = schema::plans(&conn, &ran);
        assert_eq!(
            plans,
            [
                "SEARCH screenshots USING COVERING INDEX idx_screenshots_timestamp",
                "SEARCH audio_segments USING INDEX idx_audio_timestamp",
                "SEARCH screenshots USING COVERING INDEX idx_screenshots_display_time (display_id=? AND timestamp<?)",
                "SEARCH screenshots USING COVERING INDEX idx_screenshots_display_time (display_id=? AND timestamp>?)",
                "SEARCH screenshots USING COVERING INDEX idx_screenshots_display_time (display_id=? AND timestamp<?)",
                "SEARCH screenshots USING COVERING INDEX idx_screenshots_display_time (display_id=? AND timestamp>?)",
                "SEARCH screenshots USING COVERING INDEX idx_screenshots_display_time (display_id=? AND timestamp>? AND timestamp<?)",
                "SEARCH screenshots USING INTEGER PRIMARY KEY (rowid=?)",
            ]
        );
    }

    #[test]
    fn a_picture_stands_until_the_next_one_or_a_break() {
        let conn = setup_db();
        span(&conn, "1", SINCE, SINCE + 60_000, Some(EndReason::Paused));
        span(&conn, "2", SINCE, SINCE + 90_000, None);
        let one = picture(&conn, "1", SINCE + 1_000);
        let two = picture(&conn, "2", SINCE + 1_000);
        let next = picture(&conn, "1", SINCE + 30_000);
        let none = HashSet::new();
        let now = at(SINCE + 600_000, &none);
        for (t, ids) in [
            (1_000, vec![one, two]),
            (29_999, vec![one, two]),
            (30_000, vec![next, two]),
            (59_999, vec![next, two]),
            (60_000, vec![two]),
            (90_000, vec![]),
        ] {
            assert_eq!(standing_at(&conn, SINCE + t, &now).unwrap(), ids, "{t}");
        }
        assert!(standing_at(&setup_db(), SINCE, &now).unwrap().is_empty());
    }
}
