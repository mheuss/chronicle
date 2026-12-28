//! Reads the text around a time: screen text without its repeats, and
//! transcripts.

use rusqlite::{Connection, OptionalExtension, Row, Rows, params};

use crate::assist_reader::{
    AssistError, AssistItem, AssistOutput, AssistSource, Limits, Rest, not_ready,
};
use crate::error::Result;
use crate::line_repeats::{LineRepeats, PictureText, Side};
use crate::models::SearchFilter;
use crate::screen_rows::{Now, standing_at};
use crate::screenshots::MAX_OCR_ATTEMPTS;

/// The range is not empty, and `at` is in it.
pub(crate) struct Around {
    pub from: i64,
    pub to: i64,
    pub at: i64,
    pub filter: SearchFilter,
    /// Pictures captured before this are never used.
    pub earliest: i64,
}

struct Picture {
    id: i64,
    captured: i64,
    display: String,
    app: Option<String>,
    title: Option<String>,
    text: Option<String>,
    waiting: bool,
}

struct Sound {
    id: i64,
    source: AssistSource,
    text: String,
}

enum Entry {
    Picture(Picture),
    Sound(Sound),
}

const PICTURE_COLUMNS: &str = "id, timestamp, display_id, app_name, window_title, ocr_text,
    ocr_completed_at IS NULL AND ocr_text IS NULL AND ocr_attempts < ";

fn picture(row: &Row<'_>) -> rusqlite::Result<Picture> {
    Ok(Picture {
        id: row.get(0)?,
        captured: row.get(1)?,
        display: row.get(2)?,
        app: row.get(3)?,
        title: row.get(4)?,
        text: row.get(5)?,
        waiting: row.get(6)?,
    })
}

fn picture_entry(row: &Row<'_>) -> rusqlite::Result<(i64, Entry)> {
    let picture = picture(row)?;
    Ok((picture.captured, Entry::Picture(picture)))
}

fn sound_entry(row: &Row<'_>) -> rusqlite::Result<(i64, Entry)> {
    let sound = Sound {
        id: row.get(0)?,
        source: AssistSource::of_sound(&row.get::<_, String>(2)?),
        text: row.get::<_, String>(3)?.trim().to_owned(),
    };
    Ok((row.get(1)?, Entry::Sound(sound)))
}

/// Rows in time order, read one at a time.
struct Stream<'s> {
    rows: Rows<'s>,
    load: fn(&Row<'_>) -> rusqlite::Result<(i64, Entry)>,
    head: Option<(i64, Entry)>,
}

impl<'s> Stream<'s> {
    fn new(
        rows: Rows<'s>,
        load: fn(&Row<'_>) -> rusqlite::Result<(i64, Entry)>,
    ) -> rusqlite::Result<Self> {
        let mut stream = Self {
            rows,
            load,
            head: None,
        };
        stream.advance()?;
        Ok(stream)
    }

    fn advance(&mut self) -> rusqlite::Result<()> {
        self.head = self.rows.next()?.map(self.load).transpose()?;
        Ok(())
    }

    fn time(&self) -> Option<i64> {
        self.head.as_ref().map(|h| h.0)
    }

    fn take_at(&mut self, t: i64, out: &mut Vec<Entry>) -> rusqlite::Result<()> {
        while self.time() == Some(t) {
            out.extend(self.head.take().map(|h| h.1));
            self.advance()?;
        }
        Ok(())
    }
}

/// The moments on one side of the asked time, nearest first.
struct Moments<'s> {
    streams: Vec<Stream<'s>>,
    /// The pictures that stood on screen at one time.
    standing: Option<(i64, Vec<Picture>)>,
}

impl Moments<'_> {
    fn next(&self, side: Side) -> Option<i64> {
        let times = self.streams.iter().filter_map(Stream::time);
        let times = times.chain(self.standing.as_ref().map(|s| s.0));
        match side {
            Side::Before => times.max(),
            Side::After => times.min(),
        }
    }

    fn take(&mut self, t: i64) -> rusqlite::Result<Vec<Entry>> {
        let mut out = Vec::new();
        for stream in &mut self.streams {
            stream.take_at(t, &mut out)?;
        }
        if let Some((_, pictures)) = self.standing.take_if(|s| s.0 == t) {
            out.extend(pictures.into_iter().map(Entry::Picture));
        }
        out.sort_by_key(|e| match e {
            Entry::Picture(p) => (0, p.id),
            Entry::Sound(s) => (1, s.id),
        });
        Ok(out)
    }
}

/// The pictures that stood on screen at `t`, apart from ones captured at `t`,
/// after it or before `earliest`.
fn standing(conn: &Connection, t: i64, earliest: i64, now: &Now<'_>) -> Result<Vec<Picture>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {PICTURE_COLUMNS}{MAX_OCR_ATTEMPTS} FROM screenshots WHERE id = ?1"
    ))?;
    let mut out = Vec::new();
    for id in standing_at(conn, t, now)? {
        let found = stmt.query_row([id], picture).optional()?;
        out.extend(found.filter(|p| p.captured < t && p.captured >= earliest));
    }
    Ok(out)
}

/// One thing taken by the walk.
struct Taken {
    time: i64,
    /// Orders the items of one moment.
    place: usize,
    /// The picture's number in [`LineRepeats`].
    picture: Option<usize>,
    item: AssistItem,
    /// 0 while the item has no text.
    size: usize,
}

pub(crate) fn read(
    conn: &Connection,
    around: &Around,
    now: &Now<'_>,
    limits: &Limits<'_>,
) -> std::result::Result<AssistOutput, AssistError> {
    let &Around { from, to, at, .. } = around;
    let screen = around.filter != SearchFilter::AudioOnly;
    let sound = around.filter != SearchFilter::ScreenOnly;

    let pictures = |range: &str, order: &str| {
        conn.prepare(&format!(
            "SELECT {PICTURE_COLUMNS}{MAX_OCR_ATTEMPTS} FROM screenshots
             WHERE {range} AND ocr_text IS NOT NULL ORDER BY timestamp {order}, id {order}"
        ))
    };
    let sounds = |range: &str, order: &str| {
        conn.prepare(&format!(
            "SELECT id, start_timestamp, source, transcript FROM audio_segments
             WHERE {range} AND transcript IS NOT NULL
             ORDER BY start_timestamp {order}, id {order}"
        ))
    };
    let mut pictures_before = pictures("timestamp >= ?1 AND timestamp < ?2", "DESC")?;
    let mut pictures_after = pictures("timestamp >= ?1 AND timestamp < ?2", "ASC")?;
    let mut sounds_before = sounds("start_timestamp >= ?1 AND start_timestamp < ?2", "DESC")?;
    let mut sounds_after = sounds("start_timestamp >= ?1 AND start_timestamp < ?2", "ASC")?;
    let mut before = Moments {
        streams: Vec::new(),
        standing: None,
    };
    let mut after = Moments {
        streams: Vec::new(),
        standing: None,
    };
    // With nothing on screen, there is no moment.
    let stood = |t| -> Result<_> {
        let pictures = standing(conn, t, around.earliest, now)?;
        Ok(Some((t, pictures)).filter(|s| !s.1.is_empty()))
    };
    if screen {
        let rows = pictures_before.query(params![from, at])?;
        before.streams.push(Stream::new(rows, picture_entry)?);
        let rows = pictures_after.query(params![at, to])?;
        after.streams.push(Stream::new(rows, picture_entry)?);
        after.standing = stood(at)?;
        if from < at {
            before.standing = stood(from)?;
        }
    }
    if sound {
        let rows = sounds_before.query(params![from, at])?;
        before.streams.push(Stream::new(rows, sound_entry)?);
        let rows = sounds_after.query(params![at, to])?;
        after.streams.push(Stream::new(rows, sound_entry)?);
    }
    let waiting_on_screen: Vec<(i64, i64, i64)> = [&before.standing, &after.standing]
        .into_iter()
        .flatten()
        .flat_map(|(t, ps)| {
            ps.iter()
                .filter(|p| p.waiting)
                .map(|p| (*t, p.id, p.captured))
        })
        .collect();

    let mut lines = LineRepeats::new();
    let mut taken: Vec<Taken> = Vec::new();
    // Where each picture of `lines` is in `taken`.
    let mut of_picture: Vec<usize> = Vec::new();
    let mut total = 0;
    let mut undone = Vec::new();
    let mut stopped = None;
    let mut walked = false;
    loop {
        if walked && limits.walk_is_over() {
            break;
        }
        walked = true;
        let next = |m: &Moments<'_>, side| m.next(side).map(|t| (t.abs_diff(at), side, t));
        let nearest = next(&before, Side::Before)
            .into_iter()
            .chain(next(&after, Side::After))
            .min_by_key(|n| n.0);
        let Some((_, side, time)) = nearest else {
            break;
        };
        let entries = match side {
            Side::Before => before.take(time)?,
            Side::After => after.take(time)?,
        };

        let had_items = total > 0;
        let first = taken.len();
        let mut changes = Vec::new();
        for (place, entry) in entries.into_iter().enumerate() {
            limits.check_time()?;
            let (picture, item) = match entry {
                Entry::Sound(s) => (None, AssistItem::sound(s.source, time, s.text)),
                Entry::Picture(p) => {
                    let Some(text) = p.text else { continue };
                    let change = lines.take(
                        PictureText {
                            display: &p.display,
                            app: p.app.as_deref().unwrap_or_default(),
                            title: p.title.as_deref().unwrap_or_default(),
                            at: time,
                            text: &text,
                        },
                        side,
                    );
                    let number = change.picture;
                    changes.push(change);
                    of_picture.push(taken.len());
                    (
                        Some(number),
                        AssistItem::screen(time, p.captured, p.app, p.title),
                    )
                }
            };
            taken.push(Taken {
                time,
                place,
                picture,
                item,
                size: 0,
            });
        }
        let changed = changes.iter().flat_map(|c| c.changed());
        let changed = changed.map(|p| of_picture[p]);
        let mut touched: Vec<usize> = changed.chain(first..taken.len()).collect();
        // A picture is in there once for each line it lost.
        touched.sort_unstable();
        touched.dedup();
        for i in touched {
            limits.check_time()?;
            let t = &mut taken[i];
            if let Some(p) = t.picture {
                t.item.text = lines.text(p).unwrap_or_default();
            }
            total -= t.size;
            t.size = if t.item.text.is_empty() {
                0
            } else {
                (limits.item_size)(&t.item)
            };
            total += t.size;
        }
        if total > limits.budget {
            if had_items {
                undone = changes;
                taken.truncate(first);
                stopped = Some((side, time));
            } else {
                let items = taken[first..].iter_mut().filter(|t| t.size > 0);
                cut(items.map(|t| &mut t.item).collect(), limits)?;
            }
            break;
        }
    }

    // The nearest moment on each side that was not taken.
    let left = |m: &Moments<'_>, side| match stopped {
        Some((s, time)) if s == side => Some(time),
        _ => m.next(side),
    };
    let left_before = left(&before, Side::Before);
    let left_after = left(&after, Side::After);
    let covered = (
        left_before.map_or(from, |t| t + 1),
        left_after.unwrap_or(to),
    );
    if !undone.is_empty() {
        let given = lines.undo(undone);
        for t in &mut taken {
            if let Some(p) = t.picture {
                t.item.text = given.text(p).unwrap_or_default();
            }
        }
    }
    let mut count = not_ready(conn, covered, &around.filter, limits)?;
    let mut waiting: Vec<i64> = waiting_on_screen
        .into_iter()
        .filter(|(t, _, captured)| covered.0 <= *t && *t < covered.1 && *captured < covered.0)
        .map(|(_, id, _)| id)
        .collect();
    waiting.sort_unstable();
    waiting.dedup();
    count.pictures += waiting.len() as u32;

    taken.sort_by_key(|t| (t.time, t.place));
    let items = taken.into_iter().map(|t| t.item);
    Ok(AssistOutput {
        items: items.filter(|i| !i.text.is_empty()).collect(),
        covered,
        sources: around.filter,
        rest: Rest::Text {
            before: left_before.is_some(),
            after: left_after.is_some(),
        },
        not_ready: count,
    })
}

/// Shorten the longest text, again and again, until the items fit the budget.
fn cut(
    mut items: Vec<&mut AssistItem>,
    limits: &Limits<'_>,
) -> std::result::Result<(), AssistError> {
    let mut sizes: Vec<usize> = items.iter().map(|i| (limits.item_size)(i)).collect();
    loop {
        limits.check_time()?;
        let total: usize = sizes.iter().sum();
        if total <= limits.budget {
            return Ok(());
        }
        let longest = (0..items.len())
            .filter(|&i| items[i].text.chars().nth(1).is_some())
            .max_by_key(|&i| (items[i].text.len(), std::cmp::Reverse(i)));
        let Some(i) = longest else {
            return Err(AssistError::BudgetTooSmall);
        };
        let item = &mut *items[i];
        item.text_cut = true;
        if let Some(end) = item.text.rfind('\n') {
            item.text.truncate(end);
        } else {
            // The most characters that fit. At least half stay, so that no text
            // pays for the others alone.
            let room = limits.budget.saturating_sub(total - sizes[i]);
            let whole = item.text.clone();
            let ends: Vec<usize> = whole.char_indices().skip(1).map(|c| c.0).collect();
            let fits = ends.partition_point(|&end| {
                item.text = whole[..end].to_owned();
                (limits.item_size)(item) <= room
            });
            let keep = fits.max(ends.len() / 2 + 1);
            item.text = whole[..ends[keep - 1]].to_owned();
        }
        sizes[i] = (limits.item_size)(item);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::assist_reader::testing::*;
    use crate::assist_reader::{AssistScope, AssistSearch, AssistText, NotReady};

    const HOUR: i64 = 60 * MINUTE;
    const PLENTY: usize = 1_000_000;

    fn around(from: i64, to: i64, at: i64) -> AssistText {
        AssistText {
            from_ms: T0 + from,
            to_ms: T0 + to,
            at_ms: T0 + at,
            filter: SearchFilter::All,
        }
    }

    /// Each item's time after `T0`, its capture time after `T0` and its text.
    fn items(read: &AssistOutput) -> Vec<(i64, Option<i64>, &str)> {
        let items = read.items.iter();
        items
            .map(|i| (i.at_ms - T0, i.captured_ms.map(|c| c - T0), i.text.as_str()))
            .collect()
    }

    fn left(read: &AssistOutput) -> (bool, bool) {
        let Rest::Text { before, after } = read.rest else {
            panic!("{:?}", read.rest)
        };
        (before, after)
    }

    #[test]
    fn screen_text_and_sound_come_in_time_order() {
        let s = Store::new();
        s.span("2", T0 - HOUR, NOW);
        s.sound("system", T0 + 4 * SECOND, Some(" they spoke "));
        s.sound("mic", T0 + 2 * SECOND, Some("I spoke"));
        s.shot("1", T0 + 2 * SECOND, "w", Some("one"));
        s.shot("2", T0 + 3 * SECOND, "w", Some("two"));
        s.shot("1", T0 + 6 * SECOND, "w", Some("one\nmore"));
        let read = s
            .reader
            .read_text_at(&around(0, MINUTE, 5 * SECOND), &scope(PLENTY), NOW)
            .unwrap();
        let got: Vec<_> = read
            .items
            .iter()
            .map(|i| (i.source, i.text.as_str()))
            .collect();
        use AssistSource::*;
        // At 5 s both displays show what they showed before.
        assert_eq!(
            got,
            [
                (Mic, "I spoke"),
                (System, "they spoke"),
                (Screen, "one"),
                (Screen, "two"),
                (Screen, "one\nmore"),
            ]
        );
        assert_eq!(read.items[2].captured_ms, Some(T0 + 2 * SECOND));
        let times: Vec<_> = read.items.iter().map(|i| i.at_ms - T0).collect();
        assert_eq!(times, [2, 4, 5, 5, 6].map(|s| s * SECOND));
        assert_eq!(
            (read.covered, left(&read)),
            ((T0, T0 + MINUTE), (false, false))
        );
    }

    #[test]
    fn a_text_read_gives_only_the_sources_it_asks_for() {
        use AssistSource::{Mic, Screen};
        let s = Store::new();
        s.shot("1", T0, "w", Some("a page"));
        s.sound("mic", T0 + 3 * MINUTE, Some("words"));
        s.shot("1", T0 + 4 * MINUTE, "w", Some("the next page"));
        for (filter, sources) in [
            (SearchFilter::All, vec![Screen, Mic, Screen]),
            (SearchFilter::ScreenOnly, vec![Screen, Screen]),
            (SearchFilter::AudioOnly, vec![Mic]),
        ] {
            let request = AssistText {
                filter,
                ..around(MINUTE, 5 * MINUTE, 2 * MINUTE)
            };
            let read = s
                .reader
                .read_text_at(&request, &scope(PLENTY), NOW)
                .unwrap();
            let given: Vec<_> = read.items.iter().map(|i| i.source).collect();
            assert_eq!((given, read.sources), (sources, filter));
        }
    }

    #[test]
    fn a_finished_line_takes_the_place_of_a_half_typed_one() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("send the rep"));
        s.shot("1", T0 + SECOND, "w", Some("send the report"));
        // A budget of 16 holds only the finished line.
        for budget in [PLENTY, 16] {
            let read = s
                .reader
                .read_text_at(&around(0, MINUTE, 0), &scope(budget), NOW)
                .unwrap();
            assert_eq!(items(&read), [(SECOND, None, "send the report")]);
        }
    }

    #[test]
    fn a_picture_that_loses_many_lines_is_measured_once() {
        let s = Store::new();
        let half = "Notes\nsend the rep\nread the let\ncall the plum";
        s.shot("1", T0, "w", Some(half));
        let whole = "Notes\nsend the report\nread the letter\ncall the plumber";
        s.shot("1", T0 + SECOND, "w", Some(whole));
        let sizes = Cell::new(0);
        let size = |item: &AssistItem| {
            sizes.set(sizes.get() + 1);
            text_size(item)
        };
        let counted = AssistScope {
            item_size: &size,
            ..scope(PLENTY)
        };
        let read = s.reader.read_text_at(&around(0, MINUTE, 0), &counted, NOW);
        assert_eq!(read.unwrap().items.len(), 2);
        // The first picture alone, then both.
        assert_eq!(sizes.get(), 3);
    }

    #[test]
    fn a_moment_with_many_pictures_is_stopped_in_between() {
        let s = Store::new().with_limit(Duration::from_millis(100));
        for shot in 0..60 {
            let lines = (0..600).map(|i| format!("line {}", (i * 7 + shot * 11) % 601));
            let text = lines.collect::<Vec<_>>().join("\n");
            s.shot("1", T0, "w", Some(&text));
        }
        let started = Instant::now();
        let read = s
            .reader
            .read_text_at(&around(0, MINUTE, 0), &scope(PLENTY), NOW);
        assert!(matches!(read, Err(AssistError::TooSlow)));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn items_that_take_long_to_measure_are_stopped_in_between() {
        let s = Store::new().with_limit(Duration::from_millis(100));
        for i in 0..40 {
            s.sound("mic", T0, Some(&format!("words {i}")));
        }
        let sizes = Cell::new(0);
        let size = |_: &AssistItem| {
            sizes.set(sizes.get() + 1);
            std::thread::sleep(Duration::from_millis(10));
            1
        };
        let slow = AssistScope {
            item_size: &size,
            ..scope(PLENTY)
        };
        let read = s.reader.read_text_at(&around(0, MINUTE, 0), &slow, NOW);
        assert!(matches!(read, Err(AssistError::TooSlow)));
        assert!(sizes.get() < 40, "every item was measured");
    }

    #[test]
    fn a_still_screen_is_in_a_later_range() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("a page"));
        s.shot("1", T0 + 30 * MINUTE, "w", Some("the next page"));
        let at = |at| {
            let request = around(10 * MINUTE, 20 * MINUTE, at);
            let read = s.reader.read_text_at(&request, &scope(PLENTY), NOW);
            read.unwrap()
        };
        let read = at(15 * MINUTE);
        assert_eq!(items(&read), [(15 * MINUTE, Some(0), "a page")]);
        // The last moment of the range, when the asked time is its end.
        let read = at(20 * MINUTE);
        assert_eq!(items(&read), [(20 * MINUTE - 1, Some(0), "a page")]);
    }

    #[test]
    fn a_picture_without_text_changes_nothing() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("a page"));
        s.shot("1", T0 + 2 * SECOND, "w", None);
        s.shot("1", T0 + 90 * SECOND, "w", Some("a page"));
        for (at, given) in [(0, 0), (90 * SECOND, 90 * SECOND)] {
            let request = around(0, 2 * MINUTE, at);
            let read = s
                .reader
                .read_text_at(&request, &scope(PLENTY), NOW)
                .unwrap();
            assert_eq!(items(&read), [(given, None, "a page")]);
        }
    }

    #[test]
    fn the_screen_at_the_start_of_the_range_is_given() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("a page"));
        s.shot("1", T0 + 12 * MINUTE, "w", Some("the next page"));
        let request = around(10 * MINUTE, 20 * MINUTE, 15 * MINUTE);
        let read = s
            .reader
            .read_text_at(&request, &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(
            items(&read),
            [
                (10 * MINUTE, Some(0), "a page"),
                (15 * MINUTE, Some(12 * MINUTE), "the next page"),
            ]
        );
    }

    #[test]
    fn a_screen_from_before_a_break_or_the_earliest_time_is_not_given() {
        let s = Store::without_spans();
        s.span("1", T0, T0 + 5 * MINUTE);
        s.span("1", T0 + 9 * MINUTE, NOW);
        s.shot("1", T0, "w", Some("a page"));
        let request = around(10 * MINUTE, 20 * MINUTE, 15 * MINUTE);
        let read = s
            .reader
            .read_text_at(&request, &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(items(&read), []);

        let s = Store::new();
        s.shot("1", T0, "w", Some("a page"));
        for (earliest, count) in [(T0, 1), (T0 + 1, 0)] {
            let scope = AssistScope {
                earliest_ms: Some(earliest),
                ..scope(PLENTY)
            };
            let read = s.reader.read_text_at(&request, &scope, NOW).unwrap();
            assert_eq!(read.items.len(), count, "earliest {}", earliest - T0);
        }
    }

    #[test]
    fn an_asked_time_before_the_earliest_time_moves_up_to_it() {
        let s = Store::new();
        s.sound("mic", T0 + MINUTE, Some("old"));
        s.shot("1", T0 + 3 * MINUTE, "w", Some("an old page"));
        s.sound("mic", T0 + 4 * MINUTE, Some("still old"));
        s.sound("mic", T0 + 6 * MINUTE, Some("new"));
        s.shot("1", T0 + 7 * MINUTE, "w", Some("a new page"));
        let scope = AssistScope {
            earliest_ms: Some(T0 + 5 * MINUTE),
            ..scope(PLENTY)
        };
        let request = around(0, 10 * MINUTE, 2 * MINUTE);
        let read = s.reader.read_text_at(&request, &scope, NOW).unwrap();
        assert_eq!(
            items(&read),
            [(6 * MINUTE, None, "new"), (7 * MINUTE, None, "a new page")]
        );
        assert_eq!(read.covered, (T0 + 5 * MINUTE, T0 + 10 * MINUTE));
    }

    #[test]
    fn a_picture_does_not_stand_before_its_capture() {
        let s = Store::new();
        // Something older, so the recorded time starts before the picture.
        s.sound("mic", T0, Some("words"));
        s.shot("1", T0 + 15 * MINUTE + 1, "w", Some("a page"));
        let request = around(10 * MINUTE, 20 * MINUTE, 15 * MINUTE);
        let read = s
            .reader
            .read_text_at(&request, &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(items(&read), [(15 * MINUTE + 1, None, "a page")]);
    }

    #[test]
    fn a_time_after_the_present_reads_the_present() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("a page"));
        let now = T0 + 12 * MINUTE;
        let request = around(10 * MINUTE, 20 * MINUTE, 15 * MINUTE);
        let read = s
            .reader
            .read_text_at(&request, &scope(PLENTY), now)
            .unwrap();
        assert_eq!(items(&read), [(12 * MINUTE, Some(0), "a page")]);
        assert_eq!(read.covered, (T0 + 10 * MINUTE, now + 1));
    }

    #[test]
    fn the_nearest_text_stays_and_the_rest_can_be_asked_for() {
        let s = Store::new();
        for i in 0..10 {
            s.sound("mic", T0 + i * MINUTE, Some(&format!("part {i}")));
        }
        let request = around(0, 10 * MINUTE, 5 * MINUTE);
        // Each part takes 7.
        let read = s.reader.read_text_at(&request, &scope(21), NOW).unwrap();
        let parts: Vec<_> = items(&read).iter().map(|i| i.2).collect();
        assert_eq!(parts, ["part 4", "part 5", "part 6"]);
        assert_eq!(read.covered, (T0 + 3 * MINUTE + 1, T0 + 7 * MINUTE));
        assert_eq!(left(&read), (true, true));
        // On a tie, the earlier one comes first.
        let read = s.reader.read_text_at(&request, &scope(14), NOW).unwrap();
        let parts: Vec<_> = items(&read).iter().map(|i| i.2).collect();
        assert_eq!(parts, ["part 4", "part 5"]);
    }

    /// The `covered` of every read of `request`, asking again from each edge.
    fn all_moments(s: &Store, request: AssistText, budget: usize) -> Vec<(i64, i64)> {
        let mut covered = Vec::new();
        let mut open = vec![request];
        while let Some(r) = open.pop() {
            let read = s.reader.read_text_at(&r, &scope(budget), NOW).unwrap();
            let (start, end) = read.covered;
            assert!(start < end, "a read that covers nothing");
            assert!(covered.len() < 200, "asking again never ends");
            let (before, after) = left(&read);
            covered.push(read.covered);
            if after {
                open.push(AssistText {
                    from_ms: end,
                    at_ms: end,
                    ..r
                });
            }
            if before {
                open.push(AssistText {
                    to_ms: start,
                    at_ms: start,
                    ..r
                });
            }
        }
        covered.sort_unstable();
        covered
    }

    #[test]
    fn a_small_budget_still_moves_on_past_a_still_screen() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("a page"));
        s.shot("1", T0 + 9 * MINUTE, "w", Some("the next page"));
        // A budget of 2 holds one letter.
        for budget in [2, 3, 7, 14] {
            for at in [0, 5 * MINUTE, 8 * MINUTE, 10 * MINUTE] {
                let covered = all_moments(&s, around(0, 10 * MINUTE, at), budget);
                // The two captures, and the screen at the asked time.
                assert!(covered.len() <= 3, "budget {budget}, {at}: {covered:?}");
                assert_eq!(covered[0].0, T0);
                assert_eq!(covered.last().unwrap().1, T0 + 10 * MINUTE);
                assert!(covered.windows(2).all(|w| w[0].1 == w[1].0), "{covered:?}");
            }
        }
    }

    #[test]
    fn an_empty_start_of_the_range_is_not_left_over() {
        let s = Store::new();
        s.sound("mic", T0 + MINUTE, Some("part"));
        s.sound("mic", T0 + 3 * MINUTE, Some("part"));
        let request = around(0, 5 * MINUTE, MINUTE);
        let read = s.reader.read_text_at(&request, &scope(5), NOW).unwrap();
        assert_eq!(left(&read), (false, true));
        assert_eq!(read.covered, (T0, T0 + 3 * MINUTE));
    }

    #[test]
    fn covered_reaches_up_to_the_moments_that_were_left() {
        let s = Store::new();
        for i in 0..5 {
            s.sound("mic", T0 + i * MINUTE, Some("part"));
        }
        let request = around(0, 5 * MINUTE, 2 * MINUTE);
        let read = s.reader.read_text_at(&request, &scope(5), NOW).unwrap();
        assert_eq!(items(&read), [(2 * MINUTE, None, "part")]);
        assert_eq!(read.covered, (T0 + MINUTE + 1, T0 + 3 * MINUTE));
        assert_eq!(left(&read), (true, true));
    }

    #[test]
    fn asking_again_from_each_edge_covers_every_moment_once() {
        let s = Store::new();
        s.span("2", T0 - HOUR, NOW);
        let mut times = Vec::new();
        for i in 0..40 {
            let at = i * 7 * SECOND;
            s.shot("1", T0 + at, "w", Some(&format!("clock {i}\nsame line")));
            s.shot("2", T0 + at, "w", Some(&format!("other {}", i / 5)));
            s.sound("mic", T0 + at + 1, Some(&format!("part {i}")));
            times.extend([T0 + at, T0 + at + 1]);
        }
        let request = around(0, 5 * MINUTE, 2 * MINUTE);
        for budget in [30, 60, 200, PLENTY] {
            let covered = all_moments(&s, request, budget);
            for t in &times {
                let holds = covered.iter().filter(|c| c.0 <= *t && *t < c.1);
                assert_eq!(holds.count(), 1, "budget {budget}, {}", t - T0);
            }
            assert_eq!(covered[0].0, T0);
            assert_eq!(covered.last().unwrap().1, T0 + 5 * MINUTE);
        }
    }

    #[test]
    fn a_moment_that_does_not_fit_brings_back_what_it_replaced() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("send the rep"));
        s.shot(
            "1",
            T0 + SECOND,
            "w",
            Some("send the report\nand a much longer line"),
        );
        let read = s
            .reader
            .read_text_at(&around(0, MINUTE, 0), &scope(20), NOW)
            .unwrap();
        assert_eq!(items(&read), [(0, None, "send the rep")]);
        assert_eq!(
            (read.covered, left(&read)),
            ((T0, T0 + SECOND), (false, true))
        );
    }

    #[test]
    fn a_moment_that_is_too_large_loses_its_last_lines() {
        let s = Store::new();
        s.shot("1", T0, "w", Some("first line\nsecond line\nthird line"));
        s.sound("mic", T0, Some("short"));
        let request = around(0, MINUTE, 0);
        let cut = |budget| s.reader.read_text_at(&request, &scope(budget), NOW);
        let read = cut(30).unwrap();
        assert_eq!(
            items(&read),
            [(0, None, "first line\nsecond line"), (0, None, "short")]
        );
        let marks: Vec<_> = read.items.iter().map(|i| i.text_cut).collect();
        assert_eq!(marks, [true, false]);
        // One line alone loses its end.
        let read = cut(10).unwrap();
        assert_eq!(items(&read), [(0, None, "fir"), (0, None, "short")]);
        assert_eq!(items(&cut(4).unwrap()), [(0, None, "f"), (0, None, "s")]);
        assert!(matches!(cut(3), Err(AssistError::BudgetTooSmall)));
    }

    /// The texts of the sounds `texts`, all of one time, with `budget`.
    fn cut_sounds(texts: &[&str], budget: usize) -> Vec<String> {
        let s = Store::new();
        for text in texts {
            s.sound("mic", T0, Some(text));
        }
        let request = around(0, MINUTE, 0);
        let read = s.reader.read_text_at(&request, &scope(budget), NOW);
        read.unwrap().items.into_iter().map(|i| i.text).collect()
    }

    #[test]
    fn the_text_with_the_most_bytes_is_cut_first() {
        assert_eq!(cut_sounds(&["abcde", "語語語"], 15), ["abcde", "語語"]);
        assert_eq!(cut_sounds(&["abcd", "wxyz"], 9), ["abc", "wxyz"]);
    }

    #[test]
    fn two_long_lines_share_the_budget() {
        let cut = cut_sounds(&[&"a".repeat(40), &"b".repeat(38)], 40);
        assert_eq!([cut[0].len(), cut[1].len()], [19, 19]);
    }

    #[test]
    fn an_item_without_text_takes_no_room_in_a_cut() {
        let s = Store::new();
        s.shot("1", T0, "w", Some(""));
        s.sound("mic", T0, Some("abcdefgh"));
        let ten_more = |item: &AssistItem| item.text.len() + 10;
        let scope = AssistScope {
            item_size: &ten_more,
            ..scope(17)
        };
        let read = s.reader.read_text_at(&around(0, MINUTE, 0), &scope, NOW);
        assert_eq!(items(&read.unwrap()), [(0, None, "abcdefg")]);
    }

    #[test]
    fn the_mark_of_a_cut_counts_too() {
        let s = Store::new();
        s.sound("mic", T0, Some("abcdefghij"));
        let marked = |item: &AssistItem| item.text.len() + if item.text_cut { 5 } else { 0 };
        let scope = AssistScope {
            item_size: &marked,
            ..scope(9)
        };
        let read = s.reader.read_text_at(&around(0, MINUTE, 0), &scope, NOW);
        assert_eq!(items(&read.unwrap()), [(0, None, "abcd")]);
    }

    #[test]
    fn a_cut_that_takes_long_is_stopped() {
        let s = Store::new().with_limit(Duration::from_millis(100));
        s.shot("1", T0, "w", Some(&"line\n".repeat(200)));
        let sizes = Cell::new(0);
        let size = |item: &AssistItem| {
            sizes.set(sizes.get() + 1);
            std::thread::sleep(Duration::from_millis(5));
            item.text.len()
        };
        let slow = AssistScope {
            item_size: &size,
            ..scope(10)
        };
        let read = s.reader.read_text_at(&around(0, MINUTE, 0), &slow, NOW);
        assert!(matches!(read, Err(AssistError::TooSlow)));
        assert!(sizes.get() < 100, "{} sizes", sizes.get());
    }

    #[test]
    fn a_cut_never_splits_a_character() {
        let s = Store::new();
        s.sound("mic", T0, Some("語語語"));
        let request = around(0, MINUTE, 0);
        let read = s.reader.read_text_at(&request, &scope(9), NOW).unwrap();
        assert_eq!(items(&read), [(0, None, "語語")]);
        let read = s.reader.read_text_at(&request, &scope(3), NOW);
        assert!(matches!(read, Err(AssistError::BudgetTooSmall)));
    }

    #[test]
    fn a_single_character_that_does_not_fit_is_an_error() {
        let s = Store::new();
        s.sound("mic", T0, Some("語"));
        let read = s.reader.read_text_at(&around(0, MINUTE, 0), &scope(3), NOW);
        assert!(matches!(read, Err(AssistError::BudgetTooSmall)));
    }

    #[test]
    fn a_waiting_picture_that_stood_on_screen_is_counted_once() {
        let s = Store::new();
        s.shot("1", T0, "w", None);
        let request = around(10 * MINUTE, 20 * MINUTE, 15 * MINUTE);
        let read = s
            .reader
            .read_text_at(&request, &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!((read.not_ready.pictures, read.items.len()), (1, 0));
        let request = around(0, 20 * MINUTE, 15 * MINUTE);
        let read = s
            .reader
            .read_text_at(&request, &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(read.not_ready.pictures, 1);
    }

    #[test]
    fn a_waiting_picture_found_outside_covered_is_not_counted() {
        let s = Store::new();
        s.shot("1", T0, "w", None);
        s.sound("mic", T0 + 11 * MINUTE, Some("too long for the budget"));
        s.shot("1", T0 + 12 * MINUTE, "w", Some("a page"));
        let request = around(10 * MINUTE, 20 * MINUTE, 18 * MINUTE);
        let read = s.reader.read_text_at(&request, &scope(10), NOW).unwrap();
        assert_eq!(read.covered.0, T0 + 11 * MINUTE + 1);
        assert_eq!(read.not_ready.pictures, 0);
        // The start of the range is in `covered` here.
        let read = s
            .reader
            .read_text_at(&request, &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!(read.not_ready.pictures, 1);
    }

    #[test]
    fn text_that_arrives_during_a_read_is_still_counted() {
        let s = Store::new();
        s.sound("mic", T0, Some("first"));
        let waiting = s.shot("1", T0 + SECOND, "w", None);
        let written = Cell::new(false);
        let size = |item: &AssistItem| {
            if !written.replace(true) {
                let sql = "UPDATE screenshots SET ocr_text = 'late', ocr_completed_at = 1
                           WHERE id = ?1";
                assert_eq!(s.db.execute(sql, [waiting]).unwrap(), 1);
            }
            item.text.len()
        };
        let during = AssistScope {
            item_size: &size,
            ..scope(PLENTY)
        };
        let request = around(0, MINUTE, 0);
        let read = s.reader.read_text_at(&request, &during, NOW).unwrap();
        assert!(written.get());
        assert_eq!(items(&read), [(0, None, "first")]);
        assert_eq!(
            read.not_ready,
            NotReady {
                pictures: 1,
                sound: 0
            }
        );
        let read = s
            .reader
            .read_text_at(&request, &scope(PLENTY), NOW)
            .unwrap();
        assert_eq!((read.items.len(), read.not_ready.pictures), (2, 0));
    }

    /// A small random number generator, so a failure repeats.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) % n
        }

        fn text(&mut self) -> String {
            const PARTS: [&str; 10] = [
                "word ",
                "\"",
                "\\",
                "\u{1}",
                "🚀",
                "会議",
                "\n",
                "é",
                "42 ",
                "a longer part ",
            ];
            let count = 1 + self.below(30);
            (0..count).map(|_| PARTS[self.below(10) as usize]).collect()
        }
    }

    fn json(item: &AssistItem) -> serde_json::Value {
        serde_json::json!({
            "source": format!("{:?}", item.source).to_lowercase(),
            "at_ms": item.at_ms,
            "captured_ms": item.captured_ms,
            "text": item.text,
            "app": item.app,
            "window_title": item.window_title,
            "text_cut": item.text_cut,
        })
    }

    /// A whole reply as JSON, to compare its size with the budget.
    fn encode(read: &AssistOutput) -> String {
        let items: Vec<_> = read.items.iter().map(json).collect();
        let (next, before, after) = match read.rest {
            Rest::Search { next_offset } => (next_offset, None, None),
            Rest::Text { before, after } => (None, Some(before), Some(after)),
        };
        serde_json::json!({
            "covered": [read.covered.0, read.covered.1],
            "sources": read.sources,
            "next_offset": next,
            "before": before,
            "after": after,
            "not_ready": [read.not_ready.pictures, read.not_ready.sound],
            "items": items,
        })
        .to_string()
    }

    /// The most that everything outside `items` takes in [`encode`].
    const ALLOWANCE: usize = 300;

    fn json_size(item: &AssistItem) -> usize {
        json(item).to_string().len() + 1
    }

    #[test]
    fn no_reply_is_over_its_budget() {
        let mut random = Random(7);
        let mut cut = 0;
        for round in 0..40 {
            let s = Store::new();
            let mut typed = String::from("send the rep");
            for i in 0..30 {
                // Only 12 times, so that some moments hold several rows.
                let at = T0 + random.below(12) as i64 * 50 * SECOND;
                let mut text = random.text();
                if random.below(4) == 0 {
                    text = text.repeat(1 + random.below(20) as usize);
                }
                let title = format!("w{}", random.below(3));
                match random.below(4) {
                    0 => s.sound("mic", at, Some(&text)),
                    1 => s.shot("1", at, &title, Some(&text)),
                    2 => {
                        typed += "ab ";
                        let at = T0 + i * 20 * SECOND;
                        s.shot("1", at, "typing", Some(&format!("top\n{typed}")))
                    }
                    _ => s.shot("1", at, &text, Some(&format!("{text}\nline {i}"))),
                };
            }
            for n in 0..10 {
                let budget = match n % 2 {
                    0 => 120 + random.below(500) as usize,
                    _ => 200 + random.below(8_000) as usize,
                };
                let scope = AssistScope {
                    item_size: &json_size,
                    ..scope(budget)
                };
                let request = around(0, 10 * MINUTE, random.below(601) as i64 * SECOND);
                let search = AssistSearch {
                    query: "word",
                    from_ms: T0,
                    to_ms: T0 + HOUR,
                    filter: SearchFilter::All,
                    limit: 50,
                    offset: 0,
                };
                for read in [
                    s.reader.read_text_at(&request, &scope, NOW),
                    s.reader.search_at(&search, &scope, NOW),
                ] {
                    let read = match read {
                        Ok(read) => read,
                        Err(AssistError::BudgetTooSmall) => continue,
                        Err(e) => panic!("round {round}: {e}"),
                    };
                    cut += usize::from(read.items.iter().any(|i| i.text_cut));
                    let items: usize = read.items.iter().map(json_size).sum();
                    assert!(items <= budget, "round {round}: {items} > {budget}");
                    let (size, most) = (encode(&read).len(), budget + ALLOWANCE);
                    assert!(size <= most, "round {round}: {size} > {most}");
                }
            }
        }
        assert!(cut > 30, "only {cut} replies were cut");
    }

    #[test]
    fn a_still_screen_with_a_clock_costs_at_most_2500_tokens() {
        let s = Store::new();
        let page: Vec<String> = (0..67)
            .map(|i| format!("line {i} of a page that is about sixty letters long, ok"))
            .collect();
        let page = page.join("\n");
        for i in 0..450 {
            let at = i * 2 * SECOND;
            let text = format!("File Edit View Fri 25 Dec 10:{:02}\n{page}", at / MINUTE);
            assert!((3_650..3_750).contains(&text.len()), "{}", text.len());
            s.shot("1", T0 + at, "w", Some(&text));
        }
        let scope = AssistScope {
            item_size: &json_size,
            ..scope(80_000)
        };
        let request = around(0, 15 * MINUTE, 7 * MINUTE + 30 * SECOND);
        let read = s.reader.read_text_at(&request, &scope, NOW).unwrap();
        let clocks = read.items.iter().filter(|i| i.text.contains("Dec 10:"));
        assert_eq!(clocks.count(), 15, "each minute of the clock is given");
        let pages = read.items.iter().filter(|i| i.text.contains("line 30 of"));
        assert_eq!(pages.count(), 1, "the page is given once");
        let tokens = encode(&read).len().div_ceil(4);
        println!("{tokens} tokens");
        assert!(tokens <= 2_500, "{tokens} tokens");
    }
}
