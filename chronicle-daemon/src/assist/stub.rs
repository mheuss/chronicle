//! A read for tests only. It answers with whatever the test sets, and it
//! records the scope it was handed.

use std::sync::{Arc, Mutex};

use chronicle_ipc::SearchFilter;

use super::layer::*;
use super::testing::NOON_MS;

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
}

impl StubRead {
    pub fn new(
        wanted: SearchFilter,
        respond: impl Fn(&ScopedStore) -> Result<ReadOutput, ReadError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            wanted,
            respond: Box::new(respond),
            seen: Mutex::new(Vec::new()),
        })
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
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
