//! A read for tests only, and the store, clock and screen lock it runs
//! against. The read answers with whatever the test sets, and it records the
//! scope it was handed.

use std::sync::{Arc, Mutex};

use chronicle_ipc::SearchFilter;
use chronicle_storage::Storage;
use tokio::task::JoinHandle;

use super::clock::{Clock, TestClock};
use super::layer::*;
use super::protocol::LockProbe;
use super::registry::{Limits, Registry};
use super::testing::{self, NOON_MS};
use crate::session_lock::LockReading;

pub const MINUTE_MS: i64 = 60_000;
/// Where the stub's covered range starts, unless the scope starts later.
pub const FROM_MS: i64 = NOON_MS - 60 * MINUTE_MS;
pub const STUB_TOOL: &str = "stub";
pub const STUB_QUERY: &str = "stub query";

type Respond = dyn Fn(&ScopedStore) -> Result<ReadOutput, ReadError> + Send + Sync;

/// The scope one run of the stub was handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub scope: ReadScope,
    pub item_budget_bytes: usize,
}

pub struct StubRead {
    wanted: SearchFilter,
    respond: Box<Respond>,
    seen: Mutex<Vec<Seen>>,
    qos_classes: Mutex<Vec<u32>>,
    hold: Option<Hold>,
    max_tokens: Option<u32>,
}

/// The read's side of a held read.
struct Hold {
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

/// The test's side of a held read.
pub struct Gate {
    entered: tokio::sync::mpsc::UnboundedReceiver<()>,
    release: std::sync::mpsc::Sender<()>,
}

impl Gate {
    /// Waits until the held read runs inside its scope.
    pub async fn entered(&mut self) {
        self.entered.recv().await.expect("the held read runs");
    }

    /// Lets the held read return.
    pub fn release(&self) {
        self.release.send(()).expect("the held read waits");
    }
}

impl StubRead {
    pub fn new(
        wanted: SearchFilter,
        respond: impl Fn(&ScopedStore) -> Result<ReadOutput, ReadError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self::build(wanted, Box::new(respond), None, None))
    }

    /// A read that asks for `max_tokens`.
    pub fn asking(
        max_tokens: Option<u32>,
        wanted: SearchFilter,
        respond: impl Fn(&ScopedStore) -> Result<ReadOutput, ReadError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self::build(wanted, Box::new(respond), None, max_tokens))
    }

    /// A read that waits inside `run` until the test calls `Gate::release`.
    pub fn held(
        wanted: SearchFilter,
        respond: impl Fn(&ScopedStore) -> Result<ReadOutput, ReadError> + Send + Sync + 'static,
    ) -> (Arc<Self>, Gate) {
        let (entered_tx, entered) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let hold = Hold {
            entered: entered_tx,
            release: Mutex::new(release_rx),
        };
        let stub = Self::build(wanted, Box::new(respond), Some(hold), None);
        (Arc::new(stub), Gate { entered, release })
    }

    fn build(
        wanted: SearchFilter,
        respond: Box<Respond>,
        hold: Option<Hold>,
        max_tokens: Option<u32>,
    ) -> Self {
        Self {
            wanted,
            respond,
            seen: Mutex::new(Vec::new()),
            qos_classes: Mutex::new(Vec::new()),
            hold,
            max_tokens,
        }
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// The QoS class of the thread each run ran on.
    pub fn qos_classes(&self) -> Vec<u32> {
        self.qos_classes.lock().unwrap().clone()
    }
}

impl AssistRead for StubRead {
    fn tool(&self) -> &'static str {
        STUB_TOOL
    }

    fn query_for_log(&self) -> Option<&str> {
        Some(STUB_QUERY)
    }

    fn wanted(&self) -> SearchFilter {
        self.wanted
    }

    fn max_tokens(&self) -> Option<u32> {
        self.max_tokens
    }

    fn run(&self, store: &ScopedStore) -> Result<ReadOutput, ReadError> {
        self.seen.lock().unwrap().push(Seen {
            scope: *store.scope(),
            item_budget_bytes: store.item_budget_bytes(),
        });
        self.qos_classes
            .lock()
            .unwrap()
            .push(crate::qos::current() as u32);
        if let Some(hold) = &self.hold {
            let _ = hold.entered.send(());
            let _ = hold.release.lock().unwrap().recv();
        }
        (self.respond)(store)
    }
}

pub fn item(source: Source, at_ms: i64, text: &str) -> TextItem {
    TextItem {
        source,
        at_ms,
        captured_ms: None,
        text: text.to_owned(),
        app: None,
        window_title: None,
        text_cut: false,
    }
}

/// `items` as a search reply over the scope's sources. It covers from the
/// scope's earliest time or `FROM_MS`, whichever is later, to `NOON_MS`.
pub fn output_for(store: &ScopedStore, items: Vec<TextItem>) -> ReadOutput {
    ReadOutput {
        items,
        covered: (store.earliest_ms().unwrap_or(FROM_MS).max(FROM_MS), NOON_MS),
        rest: Rest::Search { next_offset: None },
        not_ready: NotReady::default(),
        sources: store.sources(),
    }
}

/// A respond function that answers with `items` through `output_for`.
pub fn answer(
    items: Vec<TextItem>,
) -> impl Fn(&ScopedStore) -> Result<ReadOutput, ReadError> + Send + Sync + 'static {
    move |store| Ok(output_for(store, items.clone()))
}

/// The `type` of a reply line.
pub fn reply_type(reply: &[u8]) -> String {
    let value: serde_json::Value = serde_json::from_slice(reply).expect("a reply is JSON");
    value["type"].as_str().unwrap_or_default().to_owned()
}

/// The error code of a reply line, or none for a read.
pub fn code(reply: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(reply).expect("a reply is JSON");
    value["code"].as_str().map(str::to_owned)
}

/// The screen lock state a test sets.
pub struct LockSwitch(Mutex<LockReading>);

impl LockSwitch {
    pub fn set(&self, reading: LockReading) {
        *self.0.lock().unwrap() = reading;
    }

    pub fn probe(self: &Arc<Self>) -> LockProbe {
        let switch = Arc::clone(self);
        Arc::new(move || *switch.0.lock().unwrap())
    }
}

/// A store in a temporary folder and a clock at `NOON_MS` on UTC, before the
/// registry loads.
pub struct Setup {
    dir: tempfile::TempDir,
    pub storage: Arc<Storage>,
    pub clock: Arc<TestClock>,
}

impl Setup {
    pub async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        Self {
            dir,
            storage,
            clock: Arc::new(TestClock::new(NOON_MS, 0)),
        }
    }

    /// Adds an assistant, added at `NOON_MS`, and returns its id.
    pub async fn add(&self, limits: Limits) -> i64 {
        self.add_at(limits, NOON_MS).await
    }

    pub async fn add_at(&self, limits: Limits, added_at_ms: i64) -> i64 {
        testing::add(&self.storage, "Stub", added_at_ms, limits)
            .await
            .0
    }

    /// Loads the registry and builds the layer, with the screen unlocked.
    pub async fn load(self) -> Harness {
        let clock: Arc<dyn Clock> = self.clock.clone();
        let registry = Registry::load(Arc::clone(&self.storage), clock)
            .await
            .unwrap();
        let lock = Arc::new(LockSwitch(Mutex::new(LockReading::Unlocked)));
        let layer = Arc::new(Layer::new(Arc::clone(&registry), lock.probe()));
        Harness {
            _dir: self.dir,
            storage: self.storage,
            clock: self.clock,
            lock,
            registry,
            layer,
        }
    }
}

/// A loaded registry and its layer, over a store in a temporary folder.
pub struct Harness {
    _dir: tempfile::TempDir,
    pub storage: Arc<Storage>,
    pub clock: Arc<TestClock>,
    pub lock: Arc<LockSwitch>,
    pub registry: Arc<Registry>,
    pub layer: Arc<Layer>,
}

impl Harness {
    /// Serves `read` on a task of its own.
    pub fn spawn_serve(&self, assistant_id: i64, read: Arc<StubRead>) -> JoinHandle<Vec<u8>> {
        let layer = Arc::clone(&self.layer);
        tokio::spawn(async move { layer.serve(assistant_id, read).await })
    }

    /// Removes an assistant: saves the removal, then publishes it, under the
    /// write lock.
    pub async fn remove(&self, assistant_id: i64) {
        let guard = self.registry.write().await;
        let at_ms = self.clock.now_ms();
        let removed = self
            .storage
            .remove_assistant(assistant_id, at_ms)
            .await
            .unwrap();
        assert!(removed, "the assistant was on the list");
        self.registry.publish(&guard, |map| {
            for entry in map.values_mut().filter(|e| e.row.id == assistant_id) {
                entry.row.removed_at_ms = Some(at_ms);
            }
        });
    }
}

/// A reply of exactly `wanted` tokens: one item of a source the scope allows,
/// padded with ASCII text.
pub fn sized(store: &ScopedStore, wanted: u32) -> ReadOutput {
    let source = match store.sources() {
        SearchFilter::AudioOnly => Source::Mic,
        SearchFilter::All | SearchFilter::ScreenOnly => Source::Screen,
    };
    let mut output = output_for(store, vec![item(source, NOON_MS, "")]);
    let padding = (wanted as usize * 4).saturating_sub(encode(&output).len());
    output.items[0].text = "a".repeat(padding);
    assert_eq!(
        tokens(&encode(&output)),
        wanted,
        "the padding reaches {wanted} tokens"
    );
    output
}

impl Harness {
    /// Changes an assistant's limits: saves them, then publishes them, under
    /// the write lock.
    pub async fn set_limits(&self, assistant_id: i64, limits: Limits) {
        let guard = self.registry.write().await;
        let Limits {
            max_age_days,
            screen,
            audio,
            allow_locked,
        } = limits;
        let saved = self
            .storage
            .set_assistant_limits(assistant_id, max_age_days, screen, audio, allow_locked)
            .await
            .unwrap();
        assert!(saved, "the assistant was on the list");
        self.registry.publish(&guard, |map| {
            for entry in map.values_mut().filter(|e| e.row.id == assistant_id) {
                entry.row.max_age_days = max_age_days;
                entry.row.screen = screen;
                entry.row.audio = audio;
                entry.row.allow_locked = allow_locked;
            }
        });
    }

    /// The read-log entries of an assistant, newest first.
    pub async fn log(&self, assistant_id: i64) -> Vec<chronicle_storage::assistants::ReadLogEntry> {
        let page = self.storage.read_log_page(Some(assistant_id), None, 200);
        page.await.unwrap()
    }

    /// Today's use of an assistant, as the map holds it.
    pub fn used_today(&self, assistant_id: i64) -> u64 {
        self.registry
            .by_id(assistant_id)
            .expect("on the map")
            .tokens_today
    }

    /// Hides the read log from the daemon, through a second connection, so
    /// every query on it fails. `show_read_log` puts it back.
    pub fn hide_read_log(&self) {
        self.read_log_sql("ALTER TABLE assist_reads RENAME TO assist_reads_hidden;");
    }

    pub fn show_read_log(&self) {
        self.read_log_sql("ALTER TABLE assist_reads_hidden RENAME TO assist_reads;");
    }

    fn read_log_sql(&self, sql: &str) {
        run_sql(&self.storage, sql);
    }

    /// Makes every read-log insert fail, through a second connection.
    pub fn fail_commits(&self) {
        run_sql(
            &self.storage,
            "CREATE TRIGGER fail_reads BEFORE INSERT ON assist_reads
             BEGIN SELECT RAISE(ABORT, 'stub'); END;",
        );
    }
}

/// A picture of display 1 at `at_ms`. `None` leaves it waiting for text.
pub async fn insert_shot(storage: &Storage, at_ms: i64, text: Option<&str>) -> i64 {
    storage
        .insert_screenshot(chronicle_storage::ScreenshotMetadata {
            timestamp: at_ms,
            display_id: "1".into(),
            app_name: Some("Notes".into()),
            app_bundle_id: None,
            window_title: Some("Notes".into()),
            image_path: format!("/made-up/{at_ms}.heif"),
            ocr_text: text.map(str::to_owned),
            phash: None,
            resolution: None,
            media_offset_ms: None,
            ocr_still_path: None,
            ocr_skipped: false,
        })
        .await
        .unwrap()
}

/// A microphone segment from `at_ms`. `None` leaves it waiting for a transcript.
pub async fn insert_sound(storage: &Storage, at_ms: i64, transcript: Option<&str>) -> i64 {
    storage
        .insert_audio_segment(chronicle_storage::AudioSegmentMetadata {
            start_timestamp: at_ms,
            end_timestamp: at_ms + 30_000,
            source: "mic".into(),
            audio_path: format!("/made-up/{at_ms}.opus"),
            transcript: transcript.map(str::to_owned),
            whisper_model: transcript.map(|_| "base".to_owned()),
            language: None,
        })
        .await
        .unwrap()
}

/// Runs `statement` on the store through a second connection.
pub fn run_sql(storage: &Storage, statement: &str) {
    let path = storage.base_dir().join("chronicle.db");
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch(statement).unwrap();
}
