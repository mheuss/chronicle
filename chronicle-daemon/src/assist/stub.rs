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
        Arc::new(Self::build(wanted, Box::new(respond), None))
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
        let stub = Self::build(wanted, Box::new(respond), Some(hold));
        (Arc::new(stub), Gate { entered, release })
    }

    fn build(wanted: SearchFilter, respond: Box<Respond>, hold: Option<Hold>) -> Self {
        Self {
            wanted,
            respond,
            seen: Mutex::new(Vec::new()),
            qos_classes: Mutex::new(Vec::new()),
            hold,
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
