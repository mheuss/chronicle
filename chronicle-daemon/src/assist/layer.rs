//! The scope layer of `assist.sock`. It stands between an assistant's read
//! and storage.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chronicle_ipc::assist::{AssistErrorCode, AssistReply, MIN_MAX_TOKENS};
use chronicle_ipc::{LogLimiter, SearchFilter};
use chronicle_storage::assistants::{CommitOutcome, NewReadLogEntry};
use chronicle_storage::{
    AssistError, AssistItem, AssistOutput, AssistScope, AssistSearch, AssistSource, AssistText,
    MAX_TRANSCRIBE_ATTEMPTS, Storage, StorageError,
};
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::protocol::{LockProbe, warn_limited};
use super::registry::{DAILY_TOKENS, Entry, Limits, MIN_TOKENS_LEFT, Registry};
use crate::ipc_handler::CAPTURE_INTERVAL_MS;
use crate::session_lock::LockReading;

pub use chronicle_ipc::assist::REPLY_TOKENS;
/// How long a read waits for the slot before it gets `busy`.
pub const SLOT_WAIT: Duration = Duration::from_secs(5);
pub(super) const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Where an item's text came from. Both audio sources are transcripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Screen,
    Mic,
    System,
}

impl Source {
    fn allowed_by(self, sources: SearchFilter) -> bool {
        match self {
            Source::Screen => has_screen(sources),
            Source::Mic | Source::System => has_audio(sources),
        }
    }
}

/// What one read may see, and the present it runs at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadScope {
    earliest_ms: Option<i64>,
    sources: SearchFilter,
    reply_tokens: u32,
    now_ms: i64,
}

impl ReadScope {
    pub(super) fn new(
        earliest_ms: Option<i64>,
        sources: SearchFilter,
        reply_tokens: u32,
        now_ms: i64,
    ) -> Self {
        Self {
            earliest_ms,
            sources,
            reply_tokens,
            now_ms,
        }
    }

    /// The earliest time the read may return. None means everything
    /// Chronicle keeps.
    #[cfg(test)]
    pub fn earliest_ms(&self) -> Option<i64> {
        self.earliest_ms
    }

    #[cfg(test)]
    pub fn sources(&self) -> SearchFilter {
        self.sources
    }

    pub fn reply_tokens(&self) -> u32 {
        self.reply_tokens
    }

    /// The clock reading that `earliest_ms` came from: the present of the read.
    pub fn now_ms(&self) -> i64 {
        self.now_ms
    }
}

/// The only way a read reaches storage. A storage method added here must pass
/// the scope's earliest time to storage.
pub struct ScopedStore {
    storage: Arc<Storage>,
    scope: ReadScope,
}

impl ScopedStore {
    pub(super) fn new(storage: Arc<Storage>, scope: ReadScope) -> Self {
        Self { storage, scope }
    }

    #[cfg(test)]
    pub fn scope(&self) -> &ReadScope {
        &self.scope
    }

    pub fn earliest_ms(&self) -> Option<i64> {
        self.scope.earliest_ms
    }

    pub fn sources(&self) -> SearchFilter {
        self.scope.sources
    }

    /// The bytes the read may spend on `items`: the reply limit in bytes, less
    /// the envelope allowance.
    pub fn item_budget_bytes(&self) -> usize {
        chronicle_ipc::assist::item_budget_bytes(self.scope.reply_tokens())
    }

    /// A search inside the scope. The scope's sources replace the request's.
    pub fn search(&self, request: &AssistSearch<'_>) -> Result<ReadOutput, ReadError> {
        let request = AssistSearch {
            filter: self.sources(),
            ..*request
        };
        let size = |item: &AssistItem| view_bytes(&ItemView::from(item));
        let reader = self.storage.assist_reader();
        let output = reader.search_at(&request, &self.storage_scope(&size), self.scope.now_ms())?;
        Ok(output.into())
    }

    /// A text read inside the scope. The scope's sources replace the request's.
    pub fn read_text(&self, request: &AssistText) -> Result<ReadOutput, ReadError> {
        let request = AssistText {
            filter: self.sources(),
            ..*request
        };
        let size = |item: &AssistItem| view_bytes(&ItemView::from(item));
        let reader = self.storage.assist_reader();
        let output =
            reader.read_text_at(&request, &self.storage_scope(&size), self.scope.now_ms())?;
        Ok(output.into())
    }

    fn storage_scope<'a>(&self, item_size: &'a dyn Fn(&AssistItem) -> usize) -> AssistScope<'a> {
        AssistScope {
            earliest_ms: self.earliest_ms(),
            budget: self.item_budget_bytes(),
            item_size,
            max_transcribe_attempts: MAX_TRANSCRIBE_ATTEMPTS,
            capture_interval_ms: CAPTURE_INTERVAL_MS,
        }
    }
}

/// One read request on `assist.sock`.
pub trait AssistRead: Send + Sync + 'static {
    /// The tool name the read log records.
    fn tool(&self) -> &'static str;
    /// The query the read log records. No log line ever holds it.
    fn query_for_log(&self) -> Option<&str>;
    /// The sources this read asks for.
    fn wanted(&self) -> SearchFilter;
    /// The smaller reply limit the request asked for, in tokens, if any.
    fn max_tokens(&self) -> Option<u32> {
        None
    }
    /// A blocking call. An implementation must stop itself after 5 s.
    fn run(&self, store: &ScopedStore) -> Result<ReadOutput, ReadError>;
}

/// What a read hands back.
#[derive(Clone)]
pub struct ReadOutput {
    pub items: Vec<TextItem>,
    /// `(from_ms, to_ms)`, the range really covered.
    pub covered: (i64, i64),
    pub rest: Rest,
    pub not_ready: NotReady,
    /// The sources really read, from the scope.
    pub sources: SearchFilter,
}

/// What a read left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Rest {
    Search {
        #[serde(skip_serializing_if = "Option::is_none")]
        next_offset: Option<u32>,
    },
    Text {
        before: bool,
        after: bool,
    },
}

/// Text not ready yet inside `covered`, for the sources the scope allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct NotReady {
    pub pictures: u32,
    pub sound: u32,
}

/// Why a read returned no output.
pub enum ReadError {
    /// The read's arguments are out of bounds.
    BadRequest,
    /// The read stopped itself after 5 s.
    TimedOut,
    /// Not even the first search match fits the budget, or the first moment with
    /// text, even when cut.
    BudgetTooSmall,
    Storage(StorageError),
}

impl From<AssistError> for ReadError {
    fn from(e: AssistError) -> Self {
        match e {
            AssistError::BadRequest(_) => ReadError::BadRequest,
            AssistError::TooSlow => ReadError::TimedOut,
            AssistError::BudgetTooSmall => ReadError::BudgetTooSmall,
            AssistError::Storage(e) => ReadError::Storage(e),
        }
    }
}

impl From<AssistOutput> for ReadOutput {
    fn from(output: AssistOutput) -> Self {
        let rest = match output.rest {
            chronicle_storage::Rest::Search { next_offset } => Rest::Search { next_offset },
            chronicle_storage::Rest::Text { before, after } => Rest::Text { before, after },
        };
        Self {
            items: output.items.into_iter().map(TextItem::from).collect(),
            covered: output.covered,
            rest,
            not_ready: NotReady {
                pictures: output.not_ready.pictures,
                sound: output.not_ready.sound,
            },
            sources: output.sources,
        }
    }
}

/// The refusal for a failed read. `cap_set_budget` is true when today's cap,
/// not the reply limit, set the budget.
fn read_error_code(
    assistant_id: i64,
    error: &ReadError,
    cap_set_budget: bool,
    warn_log: &LogLimiter,
) -> AssistErrorCode {
    match error {
        ReadError::BadRequest => AssistErrorCode::BadRequest,
        ReadError::TimedOut => AssistErrorCode::ReadTimedOut,
        ReadError::BudgetTooSmall if cap_set_budget => AssistErrorCode::DailyCapReached,
        ReadError::BudgetTooSmall => {
            warn_limited(
                warn_log,
                format_args!("assistant {assistant_id}: no item fit the reply limit"),
            );
            AssistErrorCode::Internal
        }
        ReadError::Storage(e) => {
            warn_limited(
                warn_log,
                format_args!("assistant {assistant_id}: read failed: {}", e.for_log()),
            );
            AssistErrorCode::Internal
        }
    }
}

fn has_screen(sources: SearchFilter) -> bool {
    matches!(sources, SearchFilter::All | SearchFilter::ScreenOnly)
}

fn has_audio(sources: SearchFilter) -> bool {
    matches!(sources, SearchFilter::All | SearchFilter::AudioOnly)
}

/// The sources a read asks for, narrowed to the ones the assistant allows.
/// None means every source it asks for is switched off.
pub fn narrow(wanted: SearchFilter, limits: &Limits) -> Option<SearchFilter> {
    let screen = limits.screen && has_screen(wanted);
    let audio = limits.audio && has_audio(wanted);
    match (screen, audio) {
        (true, true) => Some(SearchFilter::All),
        (true, false) => Some(SearchFilter::ScreenOnly),
        (false, true) => Some(SearchFilter::AudioOnly),
        (false, false) => None,
    }
}

/// A scope's earliest time: `max_age_days` before now, or none.
pub(super) fn scope_earliest_ms(now_ms: i64, max_age_days: Option<u32>) -> Option<i64> {
    max_age_days.map(|days| now_ms.saturating_sub(i64::from(days) * DAY_MS))
}

/// A reply's token limit: the reply limit, or what is left today when that
/// is less.
pub(super) fn reply_limit(tokens_left: u64) -> u32 {
    let left = tokens_left.min(u64::from(REPLY_TOKENS));
    u32::try_from(left).unwrap_or(REPLY_TOKENS)
}

/// A read's reply limit, and whether what is left today set it.
pub(super) fn read_budget(tokens_left: u64, asked: Option<u32>) -> (u32, bool) {
    let wanted = asked.map_or(REPLY_TOKENS, |asked| asked.min(REPLY_TOKENS));
    let left = reply_limit(tokens_left);
    (left.min(wanted), left < wanted)
}

#[derive(Serialize)]
struct Envelope<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    ok: bool,
    data: Data<'a>,
}

#[derive(Serialize)]
struct Data<'a> {
    items: &'a [TextItem],
    covered: Covered,
    rest: Rest,
    not_ready: NotReady,
    sources: SearchFilter,
}

#[derive(Serialize)]
struct Covered {
    from_ms: i64,
    to_ms: i64,
}

/// The one encoder from a read's output to its whole reply line, without the
/// newline. Empty optional fields are left out.
pub fn encode(output: &ReadOutput) -> Vec<u8> {
    let (from_ms, to_ms) = output.covered;
    let envelope = Envelope {
        kind: "read",
        ok: true,
        data: Data {
            items: &output.items,
            covered: Covered { from_ms, to_ms },
            rest: output.rest,
            not_ready: output.not_ready,
            sources: output.sources,
        },
    };
    serde_json::to_vec(&envelope).expect("a read reply always serializes")
}

/// One item of a reply. It has one moment, `at_ms`.
#[derive(Clone)]
pub struct TextItem {
    pub source: Source,
    pub at_ms: i64,
    /// The picture's real capture time, when it differs from `at_ms`.
    pub captured_ms: Option<i64>,
    pub text: String,
    pub app: Option<String>,
    pub window_title: Option<String>,
    /// The item's text was cut to fit: at a line end, or at a character for a
    /// text of one line.
    pub text_cut: bool,
}

/// An item as `encode` writes it. `item_bytes` and `view_bytes` measure the same
/// struct, so a size can't drift from the reply.
#[derive(Serialize)]
pub struct ItemView<'a> {
    source: Source,
    at_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    captured_ms: Option<i64>,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    app: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    window_title: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    text_cut: bool,
}

impl<'a> From<&'a TextItem> for ItemView<'a> {
    fn from(item: &'a TextItem) -> Self {
        let TextItem {
            source,
            at_ms,
            captured_ms,
            text,
            app,
            window_title,
            text_cut,
        } = item;
        Self {
            source: *source,
            at_ms: *at_ms,
            captured_ms: *captured_ms,
            text,
            app: app.as_deref(),
            window_title: window_title.as_deref(),
            text_cut: *text_cut,
        }
    }
}

impl<'a> From<&'a AssistItem> for ItemView<'a> {
    fn from(item: &'a AssistItem) -> Self {
        let AssistItem {
            source,
            at_ms,
            captured_ms,
            text,
            app,
            window_title,
            text_cut,
        } = item;
        Self {
            source: Source::from(*source),
            at_ms: *at_ms,
            captured_ms: *captured_ms,
            text,
            app: app.as_deref(),
            window_title: window_title.as_deref(),
            text_cut: *text_cut,
        }
    }
}

impl Serialize for TextItem {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ItemView::from(self).serialize(serializer)
    }
}

impl From<AssistSource> for Source {
    fn from(source: AssistSource) -> Self {
        match source {
            AssistSource::Screen => Source::Screen,
            AssistSource::Mic => Source::Mic,
            AssistSource::System => Source::System,
        }
    }
}

impl From<AssistItem> for TextItem {
    fn from(item: AssistItem) -> Self {
        let AssistItem {
            source,
            at_ms,
            captured_ms,
            text,
            app,
            window_title,
            text_cut,
        } = item;
        Self {
            source: Source::from(source),
            at_ms,
            captured_ms,
            text,
            app,
            window_title,
            text_cut,
        }
    }
}

/// [`view_bytes`] of the item's view.
#[cfg(test)]
pub fn item_bytes(item: &TextItem) -> usize {
    view_bytes(&ItemView::from(item))
}

/// The JSON bytes of one item plus a comma. `encode` writes no comma before
/// the first item, so a sum is one byte over, never under.
pub fn view_bytes(view: &ItemView<'_>) -> usize {
    serde_json::to_vec(view)
        .expect("a text item always serializes")
        .len()
        + 1
}

/// A reply's text tokens: its JSON bytes divided by `BYTES_PER_TOKEN`,
/// rounded up.
pub fn tokens(json: &[u8]) -> u32 {
    u32::try_from(json.len().div_ceil(chronicle_ipc::assist::BYTES_PER_TOKEN)).unwrap_or(u32::MAX)
}

/// Why a finished read's reply was dropped. Its text is fixed, so a warn line
/// that names it holds no content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropReason {
    Sources,
    Covered,
    NotReady,
    ItemSource,
    ItemTime,
    CapturedTime,
    TooLarge,
}

impl std::fmt::Display for DropReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DropReason::Sources => "the sources differ from the scope",
            DropReason::Covered => "covered starts before the earliest time",
            DropReason::NotReady => "a not-ready count is for a source the scope leaves out",
            DropReason::ItemSource => "an item's source is switched off",
            DropReason::ItemTime => "an item is from before the earliest time",
            DropReason::CapturedTime => "a capture time is before the earliest time",
            DropReason::TooLarge => "the reply is over its token limit",
        })
    }
}

/// Checks a finished read against its scope, then encodes it and checks its
/// size.
fn checked_reply(scope: &ReadScope, output: &ReadOutput) -> Result<Vec<u8>, DropReason> {
    if output.sources != scope.sources {
        return Err(DropReason::Sources);
    }
    let before_earliest = |ms: i64| scope.earliest_ms.is_some_and(|earliest| ms < earliest);
    if before_earliest(output.covered.0) {
        return Err(DropReason::Covered);
    }
    let not_ready = output.not_ready;
    if (!has_screen(scope.sources) && not_ready.pictures > 0)
        || (!has_audio(scope.sources) && not_ready.sound > 0)
    {
        return Err(DropReason::NotReady);
    }
    for item in &output.items {
        if !item.source.allowed_by(scope.sources) {
            return Err(DropReason::ItemSource);
        }
        if before_earliest(item.at_ms) {
            return Err(DropReason::ItemTime);
        }
        if item.captured_ms.is_some_and(before_earliest) {
            return Err(DropReason::CapturedTime);
        }
    }
    let reply = encode(output);
    if tokens(&reply) > scope.reply_tokens {
        return Err(DropReason::TooLarge);
    }
    Ok(reply)
}

/// A locked screen, or one whose state can't be read, allows a read only when
/// the assistant may read while the screen is locked.
fn lock_allows(reading: LockReading, limits: &Limits) -> bool {
    limits.allow_locked || reading == LockReading::Unlocked
}

/// True when `now` has a shorter age limit than `then`, or switches off a source
/// in `sources`. It compares stored values, so time alone never trips it.
fn tightened(then: &Limits, now: &Limits, sources: SearchFilter) -> bool {
    let shorter = match (then.max_age_days, now.max_age_days) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(before), Some(after)) => after < before,
    };
    let screen_off = has_screen(sources) && !now.screen;
    let audio_off = has_audio(sources) && !now.audio;
    shorter || screen_off || audio_off
}

/// The slot while an assistant holds it. Dropping it clears the holder, and
/// records the read's end if the read ran. Then the permit frees the slot.
struct SlotHold {
    _permit: OwnedSemaphorePermit,
    assistant_id: i64,
    /// Set when the read starts to run.
    ran: bool,
    readers: Arc<Mutex<Readers>>,
    registry: Arc<Registry>,
}

impl Drop for SlotHold {
    fn drop(&mut self) {
        let mut readers = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        readers.current = None;
        if self.ran {
            readers.last = Some((self.assistant_id, self.registry.clock().now_ms()));
        }
    }
}

/// A read that passed its checks and waits for its commit. It holds the slot.
struct Finished {
    assistant_id: i64,
    read: Arc<dyn AssistRead>,
    output: ReadOutput,
    reply: Vec<u8>,
    built_from: Limits,
    sources: SearchFilter,
    slot: SlotHold,
}

/// One snapshot of who is reading, or who read last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastReader {
    /// The assistant that holds the slot now, or whose read ran last, or that
    /// took the slot last if no read has run.
    pub id: i64,
    /// When the last read that ran ended. None until one has.
    pub ended_at_ms: Option<i64>,
    /// True while `id` holds the slot.
    pub reading: bool,
}

/// Who holds the slot, who took it last, and the last read that ran. One mutex
/// guards all three, so a snapshot never mixes two holders.
#[derive(Default)]
struct Readers {
    /// The assistant that holds the slot now.
    current: Option<i64>,
    /// The assistant whose read ran last, and when that read ended.
    last: Option<(i64, i64)>,
    /// The assistant that took the slot last, whether or not its read ran.
    last_holder: Option<i64>,
}

/// A test's hold on the next commit. The commit sends on the first half when
/// it stops. Then it waits for the second.
#[cfg(test)]
type CommitHold = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// Runs assistant reads one at a time, each inside its scope.
pub struct Layer {
    registry: Arc<Registry>,
    lock_probe: LockProbe,
    /// Holds the per-read warnings to one line a second, across reads.
    warn_log: LogLimiter,
    slot: Arc<Semaphore>,
    readers: Arc<Mutex<Readers>>,
    /// Set by a test to stop the next commit between its database write and
    /// its publish.
    #[cfg(test)]
    commit_hold: Mutex<Option<CommitHold>>,
}

impl Layer {
    pub fn new(registry: Arc<Registry>, lock_probe: LockProbe) -> Self {
        Self {
            registry,
            lock_probe,
            warn_log: LogLimiter::new(),
            slot: Arc::new(Semaphore::new(1)),
            readers: Arc::new(Mutex::new(Readers::default())),
            #[cfg(test)]
            commit_hold: Mutex::new(None),
        }
    }

    /// Serves one read and returns the reply line for the server to send.
    pub async fn serve(self: &Arc<Self>, assistant_id: i64, read: Arc<dyn AssistRead>) -> Vec<u8> {
        match self.try_serve(assistant_id, read).await {
            Ok(reply) => reply,
            Err(code) => AssistReply::error(code).to_line(),
        }
    }

    /// True while a read holds the slot.
    #[cfg(test)]
    pub fn reading_now(&self) -> bool {
        self.slot.available_permits() == 0
    }

    #[cfg(test)]
    fn hold_next_commit(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (stopped_tx, stopped) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        let mut hold = self.commit_hold.lock().unwrap_or_else(|e| e.into_inner());
        *hold = Some((stopped_tx, release_rx));
        (stopped, release)
    }

    /// None until a read has taken the slot.
    pub fn last_reader(&self) -> Option<LastReader> {
        let readers = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        let ended_at_ms = readers.last.map(|(_, ended_at_ms)| ended_at_ms);
        let (id, reading) = match (readers.current, readers.last, readers.last_holder) {
            (Some(id), _, _) => (id, true),
            (None, Some((id, _)), _) => (id, false),
            (None, None, Some(id)) => (id, false),
            (None, None, None) => return None,
        };
        Some(LastReader {
            id,
            ended_at_ms,
            reading,
        })
    }

    /// Everything `serve` does, with a refusal as the error.
    async fn try_serve(
        self: &Arc<Self>,
        assistant_id: i64,
        read: Arc<dyn AssistRead>,
    ) -> Result<Vec<u8>, AssistErrorCode> {
        let clock = self.registry.clock();
        let now_ms = clock.now_ms();
        let entry = self.listed(assistant_id)?;
        if entry.is_expired(now_ms) {
            return Err(AssistErrorCode::Expired);
        }
        if read
            .max_tokens()
            .is_some_and(|asked| asked < MIN_MAX_TOKENS)
        {
            return Err(AssistErrorCode::BadRequest);
        }
        let limits = Limits::of(&entry.row);
        let Some(sources) = narrow(read.wanted(), &limits) else {
            return Err(AssistErrorCode::SourceOff);
        };
        if !lock_allows((self.lock_probe)(), &limits) {
            return Err(AssistErrorCode::Locked);
        }
        if entry.tokens_left(clock.day_start_ms(now_ms)) < MIN_TOKENS_LEFT {
            return Err(AssistErrorCode::DailyCapReached);
        }
        let permit = self.take_slot().await?;
        let mut slot = self.hold_slot(assistant_id, permit);
        let left = self.left_today(assistant_id).await?;
        if left < MIN_TOKENS_LEFT {
            return Err(AssistErrorCode::DailyCapReached);
        }
        let read_now_ms = clock.now_ms();
        let earliest_ms = scope_earliest_ms(read_now_ms, limits.max_age_days);
        let (reply_tokens, cap_set_budget) = read_budget(left, read.max_tokens());
        let scope = ReadScope::new(earliest_ms, sources, reply_tokens, read_now_ms);
        let store = ScopedStore::new(Arc::clone(self.registry.storage()), scope);
        let task_read = Arc::clone(&read);
        let task = tokio::task::spawn_blocking(move || {
            slot.ran = true;
            crate::qos::at_utility(|| (task_read.run(&store), slot))
        });
        let Ok((result, slot)) = task.await else {
            warn_limited(
                &self.warn_log,
                format_args!("assistant {assistant_id}: read task failed"),
            );
            return Err(AssistErrorCode::Internal);
        };
        let output = match result {
            Ok(output) => output,
            Err(e) => {
                let code = read_error_code(assistant_id, &e, cap_set_budget, &self.warn_log);
                return Err(code);
            }
        };
        let reply = match checked_reply(&scope, &output) {
            Ok(reply) => reply,
            Err(reason) => {
                warn_limited(
                    &self.warn_log,
                    format_args!("assistant {assistant_id}: reply dropped: {reason}"),
                );
                return Err(AssistErrorCode::Internal);
            }
        };
        let finished = Finished {
            assistant_id,
            read,
            output,
            reply,
            built_from: limits,
            sources,
            slot,
        };
        // The commit runs on a task of its own. A request dropped mid-commit
        // then can't leave the read log and the map apart.
        let layer = Arc::clone(self);
        let commit = tokio::spawn(async move { layer.commit(finished).await });
        let Ok(result) = commit.await else {
            warn_limited(
                &self.warn_log,
                format_args!("assistant {assistant_id}: commit task failed"),
            );
            return Err(AssistErrorCode::Internal);
        };
        result
    }

    /// Rechecks the assistant, logs the read and its use in one transaction,
    /// publishes them, then frees the slot.
    async fn commit(&self, finished: Finished) -> Result<Vec<u8>, AssistErrorCode> {
        let assistant_id = finished.assistant_id;
        let guard = self.registry.write().await;
        let commit_ms = self.registry.clock().now_ms();
        let entry = self.listed(assistant_id)?;
        if entry.is_expired(commit_ms) {
            return Err(AssistErrorCode::Expired);
        }
        let limits_now = Limits::of(&entry.row);
        if tightened(&finished.built_from, &limits_now, finished.sources) {
            return Err(AssistErrorCode::LimitsChanged);
        }
        if !lock_allows((self.lock_probe)(), &limits_now) {
            return Err(AssistErrorCode::Locked);
        }
        let reply_tokens = tokens(&finished.reply);
        let today_ms = self.registry.clock().day_start_ms(commit_ms);
        // The day start can move during the read, at midnight or with a time
        // zone change. Then today's use is summed again before the cap check.
        let used = if entry.day_start_ms == today_ms {
            entry.tokens_today
        } else {
            let since = self
                .registry
                .storage()
                .read_tokens_since(assistant_id, today_ms);
            match since.await {
                Ok(tokens) => tokens,
                Err(e) => {
                    warn_limited(
                        &self.warn_log,
                        format_args!("assistant {assistant_id}: use not summed: {}", e.for_log()),
                    );
                    return Err(AssistErrorCode::Internal);
                }
            }
        };
        let used_now = used.saturating_add(u64::from(reply_tokens));
        if used_now > DAILY_TOKENS {
            return Err(AssistErrorCode::DailyCapReached);
        }
        let count = finished.output.items.len();
        let log_entry = NewReadLogEntry {
            assistant_id,
            at_ms: commit_ms,
            tool: finished.read.tool().to_owned(),
            query: finished.read.query_for_log().map(str::to_owned),
            result_count: u32::try_from(count).unwrap_or(u32::MAX),
            from_ms: Some(finished.output.covered.0),
            to_ms: Some(finished.output.covered.1),
            tokens: reply_tokens,
        };
        match self.registry.storage().commit_read(log_entry).await {
            Ok(CommitOutcome::Committed) => {}
            Ok(CommitOutcome::Gone) => return Err(AssistErrorCode::Removed),
            Err(e) => {
                warn_limited(
                    &self.warn_log,
                    format_args!("assistant {assistant_id}: not logged: {}", e.for_log()),
                );
                return Err(AssistErrorCode::Internal);
            }
        }
        #[cfg(test)]
        self.wait_if_held().await;
        self.registry.publish(&guard, |map| {
            if let Some(entry) = map.values_mut().find(|e| e.row.id == assistant_id) {
                entry.row.last_used_at_ms = Some(commit_ms);
                entry.day_start_ms = today_ms;
                entry.tokens_today = used_now;
            }
        });
        drop(finished.slot);
        drop(guard);
        Ok(finished.reply)
    }

    /// The assistant's entry, while it is on the list.
    fn listed(&self, assistant_id: i64) -> Result<Entry, AssistErrorCode> {
        match self.registry.by_id(assistant_id) {
            Some(entry) if entry.on_list() => Ok(entry),
            _ => Err(AssistErrorCode::Removed),
        }
    }

    async fn take_slot(&self) -> Result<OwnedSemaphorePermit, AssistErrorCode> {
        let acquire = Arc::clone(&self.slot).acquire_owned();
        match tokio::time::timeout(SLOT_WAIT, acquire).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => Err(AssistErrorCode::Internal),
            Err(_) => Err(AssistErrorCode::Busy),
        }
    }

    /// Records `assistant_id` as the slot's holder and wraps the slot, so that
    /// giving the slot back clears the holder.
    fn hold_slot(&self, assistant_id: i64, permit: OwnedSemaphorePermit) -> SlotHold {
        let mut readers = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        readers.current = Some(assistant_id);
        readers.last_holder = Some(assistant_id);
        drop(readers);
        SlotHold {
            _permit: permit,
            assistant_id,
            ran: false,
            readers: Arc::clone(&self.readers),
            registry: Arc::clone(&self.registry),
        }
    }

    /// Waits here when a test has set a hold on this commit.
    #[cfg(test)]
    async fn wait_if_held(&self) {
        let hold = self
            .commit_hold
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some((stopped, release)) = hold {
            let _ = stopped.send(());
            let _ = release.await;
        }
    }

    async fn left_today(&self, assistant_id: i64) -> Result<u64, AssistErrorCode> {
        match self.registry.tokens_today(assistant_id).await {
            Ok(used) => Ok(DAILY_TOKENS.saturating_sub(used)),
            Err(e) => {
                warn_limited(
                    &self.warn_log,
                    format_args!("assistant {assistant_id}: use unread: {}", e.for_log()),
                );
                Err(AssistErrorCode::Internal)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use chronicle_ipc::assist::ENVELOPE_ALLOWANCE_BYTES;

    use super::*;
    use crate::assist::registry::EXPIRY_MS;
    use crate::assist::stub::*;
    use crate::assist::testing::{self, ALL, HOUR_MS, MIDNIGHT_MS, NOON_MS};
    use chronicle_storage::{AssistItem, AssistSource};

    #[tokio::test]
    async fn no_scoped_read_reply_is_over_its_token_limit() {
        const TEXTS: [&str; 8] = [
            "kettle",
            "a \"quote\" kettle",
            "kettle \u{1}\u{1f}\u{7f}",
            "\u{1F600} kettle \u{1F680}",
            "中文 kettle 文字",
            "kettle\nline two\nline three",
            "back\\slash kettle",
            "kettle </script> & <b>",
        ];
        let mut random = Lcg(7);
        let (mut checked, mut cut, mut cut_items) = (0, 0, 0);
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let storage = testing::open_storage(dir.path()).await;
            for i in 0..1 + random.below(40) as i64 {
                let at = NOON_MS - HOUR_MS + i * MINUTE_MS;
                let text = match random.below(6) {
                    0 => "kettle ".repeat(1_000),
                    1 => (0..400)
                        .map(|n| format!("kettle line {n}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => {
                        let count = 1 + random.below(30);
                        let parts: Vec<&str> = (0..count)
                            .map(|_| TEXTS[random.below(8) as usize])
                            .collect();
                        parts.join("\n")
                    }
                };
                let kind = random.below(3);
                if kind != 1 {
                    insert_shot(&storage, at, Some(&text)).await;
                }
                if kind != 0 {
                    insert_sound(&storage, at, Some(&text)).await;
                }
            }
            for _ in 0..10 {
                let reply_tokens = [1_000, 2_500, 5_000, REPLY_TOKENS][random.below(4) as usize];
                let store = scoped(&storage, None, SearchFilter::All, reply_tokens);
                let search = chronicle_storage::AssistSearch {
                    limit: 50,
                    offset: random.below(5) as u32,
                    ..kettle(NOON_MS - HOUR_MS, NOON_MS)
                };
                let text = chronicle_storage::AssistText {
                    from_ms: NOON_MS - HOUR_MS,
                    to_ms: NOON_MS,
                    at_ms: NOON_MS - 1 - random.below(HOUR_MS as u64 - 1) as i64,
                    filter: SearchFilter::All,
                };
                for read in [store.search(&search), store.read_text(&text)] {
                    let output = match read {
                        Ok(output) => output,
                        Err(ReadError::BudgetTooSmall) => continue,
                        Err(_) => panic!("only a too-small budget may fail"),
                    };
                    let reply = checked_reply(store.scope(), &output).expect("never dropped");
                    assert!(
                        tokens(&reply) <= reply_tokens,
                        "{} tokens over {reply_tokens}",
                        tokens(&reply)
                    );
                    checked += 1;
                    cut_items += output.items.iter().filter(|i| i.text_cut).count();
                    let partial = match output.rest {
                        Rest::Search { next_offset } => next_offset.is_some(),
                        Rest::Text { before, after } => before || after,
                    };
                    cut += usize::from(partial || output.items.iter().any(|i| i.text_cut));
                }
            }
        }
        assert!(checked >= 300, "{checked} replies checked");
        assert!(cut >= 30, "{cut} replies left something out");
        assert!(cut_items >= 10, "{cut_items} items had their text cut");
    }

    fn scoped(
        storage: &Arc<Storage>,
        earliest: Option<i64>,
        sources: SearchFilter,
        reply_tokens: u32,
    ) -> ScopedStore {
        let scope = ReadScope::new(earliest, sources, reply_tokens, NOON_MS);
        ScopedStore::new(Arc::clone(storage), scope)
    }

    fn kettle(from_ms: i64, to_ms: i64) -> chronicle_storage::AssistSearch<'static> {
        chronicle_storage::AssistSearch {
            query: "kettle",
            from_ms,
            to_ms,
            filter: SearchFilter::All,
            limit: 20,
            offset: 0,
        }
    }

    #[tokio::test]
    async fn scoped_reads_count_waiting_rows_only_for_the_scope_sources() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let t = NOON_MS - 30 * MINUTE_MS;
        insert_shot(&storage, t, None).await;
        let given_up = insert_shot(&storage, t + 1_000, None).await;
        let empty = insert_shot(&storage, t + 2_000, None).await;
        let twice = insert_shot(&storage, t + 3_000, None).await;
        insert_shot(&storage, t + 4_000, Some("kettle on the stove")).await;
        insert_sound(&storage, t, None).await;
        let tried = insert_sound(&storage, t + 1_000, None).await;
        let silent = insert_sound(&storage, t + 2_000, None).await;
        let retried = insert_sound(&storage, t + 3_000, None).await;
        insert_sound(&storage, t + 4_000, Some("the kettle boiled")).await;
        run_sql(
            &storage,
            &format!(
                "UPDATE screenshots SET ocr_attempts = 3 WHERE id = {given_up};
                 UPDATE screenshots SET ocr_completed_at = 1 WHERE id = {empty};
                 UPDATE screenshots SET ocr_attempts = 2 WHERE id = {twice};
                 UPDATE audio_segments SET transcribe_attempts = 3 WHERE id = {tried};
                 UPDATE audio_segments SET whisper_model = 'base' WHERE id = {silent};
                 UPDATE audio_segments SET transcribe_attempts = 2 WHERE id = {retried};"
            ),
        );
        let cases = [
            (SearchFilter::All, 2, 2),
            (SearchFilter::ScreenOnly, 2, 0),
            (SearchFilter::AudioOnly, 0, 2),
        ];
        for (sources, pictures, sound) in cases {
            let store = scoped(&storage, None, sources, REPLY_TOKENS);
            let waiting = NotReady { pictures, sound };
            let Ok(found) = store.search(&kettle(NOON_MS - HOUR_MS, NOON_MS)) else {
                panic!("the search runs");
            };
            assert_eq!(found.not_ready, waiting, "search over {sources:?}");
            assert_eq!(found.sources, sources);
            let text = chronicle_storage::AssistText {
                from_ms: NOON_MS - HOUR_MS,
                to_ms: NOON_MS,
                at_ms: t,
                filter: SearchFilter::All,
            };
            let Ok(read) = store.read_text(&text) else {
                panic!("the text read runs");
            };
            assert_eq!(read.not_ready, waiting, "text read over {sources:?}");
            assert_eq!(read.sources, sources);
        }
    }

    #[tokio::test]
    async fn scoped_reads_keep_to_the_scope_time_and_present() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        insert_shot(&storage, NOON_MS - 2 * HOUR_MS, Some("kettle early")).await;
        insert_shot(&storage, NOON_MS - 10 * MINUTE_MS, Some("kettle inside")).await;
        // After the scope's present, though before the wall clock.
        insert_shot(&storage, NOON_MS + MINUTE_MS, Some("kettle later")).await;
        let store = scoped(
            &storage,
            Some(NOON_MS - HOUR_MS),
            SearchFilter::All,
            REPLY_TOKENS,
        );
        let Ok(found) = store.search(&kettle(NOON_MS - 3 * HOUR_MS, NOON_MS + HOUR_MS)) else {
            panic!("the search runs");
        };
        let times: Vec<i64> = found.items.iter().map(|i| i.at_ms).collect();
        assert_eq!(times, [NOON_MS - 10 * MINUTE_MS]);
        assert_eq!(found.covered, (NOON_MS - HOUR_MS, NOON_MS + 1));
        assert!(checked_reply(store.scope(), &found).is_ok());
        let text = chronicle_storage::AssistText {
            from_ms: NOON_MS - 2 * HOUR_MS - MINUTE_MS,
            to_ms: NOON_MS + HOUR_MS,
            at_ms: NOON_MS - 10 * MINUTE_MS,
            filter: SearchFilter::All,
        };
        let Ok(read) = store.read_text(&text) else {
            panic!("the text read runs");
        };
        let times: Vec<i64> = read.items.iter().map(|i| i.at_ms).collect();
        assert_eq!(times, [NOON_MS - 10 * MINUTE_MS]);
        assert!(read.covered.0 >= NOON_MS - HOUR_MS && read.covered.1 <= NOON_MS + 1);
        assert!(checked_reply(store.scope(), &read).is_ok());
    }

    #[tokio::test]
    async fn scoped_read_errors_map_to_read_errors() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        insert_shot(&storage, NOON_MS - MINUTE_MS, Some("kettle")).await;
        let store = scoped(&storage, None, SearchFilter::All, REPLY_TOKENS);
        let none = chronicle_storage::AssistSearch {
            limit: 0,
            ..kettle(NOON_MS - HOUR_MS, NOON_MS)
        };
        assert!(matches!(store.search(&none), Err(ReadError::BadRequest)));
        let tiny = scoped(&storage, None, SearchFilter::All, 256);
        let found = tiny.search(&kettle(NOON_MS - HOUR_MS, NOON_MS));
        assert!(matches!(found, Err(ReadError::BudgetTooSmall)));
        let stopped = ReadError::from(chronicle_storage::AssistError::TooSlow);
        assert!(matches!(stopped, ReadError::TimedOut));
    }

    /// Made-up numbers for the random tests.
    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) % n
        }
    }

    /// Items with every optional field set or not, and text that JSON escapes.
    fn storage_items() -> Vec<AssistItem> {
        const TEXTS: [&str; 8] = [
            "",
            "a \"quote\"",
            "\u{1}\u{1f}\u{7f}",
            "\u{1F600} \u{1F680}",
            "中文 文字",
            "line one\nline two",
            "back\\slash",
            "</script> & <b>",
        ];
        let sources = [
            AssistSource::Screen,
            AssistSource::Mic,
            AssistSource::System,
        ];
        let mut random = Lcg(5);
        let name = |random: &mut Lcg| {
            (random.below(2) == 0).then(|| TEXTS[random.below(8) as usize].to_owned())
        };
        let mut items = Vec::new();
        for i in 0..500 {
            let source = sources[random.below(3) as usize];
            let lines = random.below(4);
            let text: Vec<&str> = (0..lines)
                .map(|_| TEXTS[random.below(8) as usize])
                .collect();
            items.push(AssistItem {
                source,
                at_ms: i * 1_000,
                captured_ms: (random.below(2) == 0).then_some(i * 1_000 - 7),
                text: text.join("\n"),
                app: name(&mut random),
                window_title: name(&mut random),
                text_cut: random.below(2) == 0,
            });
        }
        items
    }

    #[test]
    fn the_item_view_of_a_storage_item_measures_its_text_item() {
        for stored in storage_items() {
            let view = serde_json::to_vec(&ItemView::from(&stored)).unwrap();
            let size = view_bytes(&ItemView::from(&stored));
            let item = TextItem::from(stored);
            assert_eq!(view, serde_json::to_vec(&item).unwrap());
            assert_eq!(size, item_bytes(&item));
        }
    }

    fn full_output() -> ReadOutput {
        let first = TextItem {
            source: Source::Screen,
            at_ms: 1_000,
            captured_ms: Some(900),
            text: "Total\n150".to_owned(),
            app: Some("Mail".to_owned()),
            window_title: Some("Inbox".to_owned()),
            text_cut: true,
        };
        ReadOutput {
            items: vec![first, item(Source::System, 2_000, "heard")],
            covered: (500, 3_000),
            rest: Rest::Text {
                before: true,
                after: false,
            },
            not_ready: NotReady {
                pictures: 2,
                sound: 1,
            },
            sources: SearchFilter::All,
        }
    }

    #[test]
    fn encode_writes_the_documented_reply_line() {
        let line = encode(&full_output());
        let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
        let expected = serde_json::json!({
            "type": "read",
            "ok": true,
            "data": {
                "items": [
                    {
                        "source": "screen",
                        "at_ms": 1000,
                        "captured_ms": 900,
                        "text": "Total\n150",
                        "app": "Mail",
                        "window_title": "Inbox",
                        "text_cut": true
                    },
                    {"source": "system", "at_ms": 2000, "text": "heard"}
                ],
                "covered": {"from_ms": 500, "to_ms": 3000},
                "rest": {"kind": "text", "before": true, "after": false},
                "not_ready": {"pictures": 2, "sound": 1},
                "sources": "all"
            }
        });
        assert_eq!(value, expected);
    }

    #[test]
    fn encode_leaves_out_empty_fields_and_keeps_the_text_exact() {
        let text = "a \"quote\"\n\u{1} \u{1F600} 中文";
        let output = ReadOutput {
            items: vec![item(Source::Mic, 5, text)],
            covered: (0, 10),
            rest: Rest::Search { next_offset: None },
            not_ready: NotReady::default(),
            sources: SearchFilter::AudioOnly,
        };
        let line = encode(&output);
        assert!(!line.contains(&b'\n'), "one line");
        let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
        let first = &value["data"]["items"][0];
        assert_eq!(first["text"], text);
        for key in ["captured_ms", "app", "window_title", "text_cut"] {
            assert!(first.get(key).is_none(), "{key} is left out");
        }
        assert_eq!(value["data"]["rest"], serde_json::json!({"kind": "search"}));
        assert_eq!(value["data"]["sources"], "audio");
    }

    #[test]
    fn tokens_are_json_bytes_divided_by_4_rounded_up() {
        let cases = [
            (0, 0),
            (1, 1),
            (4, 1),
            (5, 2),
            (8, 2),
            (80_000, 20_000),
            (80_001, 20_001),
        ];
        for (bytes, expected) in cases {
            assert_eq!(tokens(&vec![b'{'; bytes]), expected, "{bytes} bytes");
        }
    }

    #[test]
    fn the_envelope_allowance_covers_the_largest_envelope() {
        let rests = [
            Rest::Search {
                next_offset: Some(u32::MAX),
            },
            Rest::Text {
                before: false,
                after: false,
            },
        ];
        let filters = [
            SearchFilter::All,
            SearchFilter::ScreenOnly,
            SearchFilter::AudioOnly,
        ];
        for rest in rests {
            for sources in filters {
                let output = ReadOutput {
                    items: Vec::new(),
                    covered: (i64::MIN, i64::MIN),
                    rest,
                    not_ready: NotReady {
                        pictures: u32::MAX,
                        sound: u32::MAX,
                    },
                    sources,
                };
                let size = encode(&output).len();
                assert!(
                    size <= ENVELOPE_ALLOWANCE_BYTES,
                    "{size} bytes for {rest:?}"
                );
            }
        }
    }

    #[test]
    fn item_bytes_add_up_to_what_encode_writes() {
        let full = full_output();
        let empty = ReadOutput {
            items: Vec::new(),
            ..full.clone()
        };
        let summed: usize = full.items.iter().map(item_bytes).sum();
        assert_eq!(encode(&full).len(), encode(&empty).len() + summed - 1);
    }

    #[test]
    fn narrowing_keeps_only_the_sources_the_assistant_allows() {
        use SearchFilter::{All, AudioOnly as Audio, ScreenOnly as Screen};
        // (wanted, screen on, audio on, what the read may use)
        let cases = [
            (All, true, true, Some(All)),
            (All, true, false, Some(Screen)),
            (All, false, true, Some(Audio)),
            (All, false, false, None),
            (Screen, true, true, Some(Screen)),
            (Screen, true, false, Some(Screen)),
            (Screen, false, true, None),
            (Screen, false, false, None),
            (Audio, true, true, Some(Audio)),
            (Audio, true, false, None),
            (Audio, false, true, Some(Audio)),
            (Audio, false, false, None),
        ];
        for (wanted, screen, audio, narrowed) in cases {
            let limits = Limits {
                max_age_days: None,
                screen,
                audio,
                allow_locked: false,
            };
            let what = format!("{wanted:?} with screen {screen} and audio {audio}");
            assert_eq!(narrow(wanted, &limits), narrowed, "{what}");
        }
    }

    #[test]
    fn a_scope_starts_max_age_days_before_now() {
        assert_eq!(scope_earliest_ms(NOON_MS, None), None);
        assert_eq!(
            scope_earliest_ms(NOON_MS, Some(7)),
            Some(NOON_MS - 7 * DAY_MS)
        );
        assert_eq!(scope_earliest_ms(i64::MIN + 1, Some(3_650)), Some(i64::MIN));
    }

    #[test]
    fn the_reply_limit_is_20000_or_what_is_left_today() {
        assert_eq!(reply_limit(500_000), REPLY_TOKENS);
        assert_eq!(reply_limit(20_000), 20_000);
        assert_eq!(reply_limit(5_000), 5_000);
        assert_eq!(reply_limit(0), 0);
    }

    #[tokio::test]
    async fn a_scoped_store_holds_its_storage_and_scope() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let cases = [(20_000, 78_976), (1_000, 2_976), (256, 0), (100, 0)];
        for (reply_tokens, budget) in cases {
            let scope = ReadScope::new(
                Some(FROM_MS),
                SearchFilter::AudioOnly,
                reply_tokens,
                NOON_MS,
            );
            assert_eq!(scope.earliest_ms(), Some(FROM_MS));
            assert_eq!(scope.sources(), SearchFilter::AudioOnly);
            assert_eq!(scope.reply_tokens(), reply_tokens);
            let store = ScopedStore::new(Arc::clone(&storage), scope);
            assert!(Arc::ptr_eq(&store.storage, &storage));
            assert_eq!(*store.scope(), scope);
            assert_eq!(store.earliest_ms(), Some(FROM_MS));
            assert_eq!(store.sources(), SearchFilter::AudioOnly);
            assert_eq!(store.item_budget_bytes(), budget, "{reply_tokens} tokens");
        }
    }

    #[test]
    fn read_errors_map_to_their_codes() {
        let cases = [
            (ReadError::BadRequest, false, AssistErrorCode::BadRequest),
            (ReadError::TimedOut, false, AssistErrorCode::ReadTimedOut),
            (
                ReadError::BudgetTooSmall,
                true,
                AssistErrorCode::DailyCapReached,
            ),
            (ReadError::BudgetTooSmall, false, AssistErrorCode::Internal),
            (
                ReadError::Storage(StorageError::Other("stub".to_owned())),
                false,
                AssistErrorCode::Internal,
            ),
        ];
        let warn_log = LogLimiter::new();
        for (error, cap_set_budget, code) in cases {
            assert_eq!(read_error_code(1, &error, cap_set_budget, &warn_log), code);
        }
    }

    #[tokio::test]
    async fn the_stub_answers_as_set_and_records_its_scope() {
        let dir = tempfile::tempdir().unwrap();
        let storage = testing::open_storage(dir.path()).await;
        let scope = ReadScope::new(None, SearchFilter::ScreenOnly, 300, NOON_MS);
        let store = ScopedStore::new(storage, scope);
        let items = vec![item(Source::Screen, NOON_MS, "a")];
        let stub = StubRead::new(SearchFilter::All, answer(items));
        assert_eq!(stub.tool(), STUB_TOOL);
        assert_eq!(stub.query_for_log(), Some(STUB_QUERY));
        assert_eq!(stub.wanted(), SearchFilter::All);
        let Ok(output) = stub.run(&store) else {
            panic!("the stub answers");
        };
        assert_eq!(output.items.len(), 1);
        assert_eq!(output.covered, (FROM_MS, NOON_MS));
        assert_eq!(output.sources, SearchFilter::ScreenOnly);
        let seen = Seen {
            scope,
            item_budget_bytes: 176,
        };
        assert_eq!(stub.seen(), [seen]);
    }

    #[tokio::test]
    async fn a_read_scope_holds_the_present_its_earliest_time_came_from() {
        let limits = Limits {
            max_age_days: Some(1),
            ..ALL
        };
        let setup = Setup::new().await;
        let id = setup.add(limits).await;
        let h = setup.load().await;
        h.clock.set_now_ms(NOON_MS + HOUR_MS);
        let stub = StubRead::new(SearchFilter::All, answer(vec![]));
        let reply = h.layer.serve(id, stub.clone()).await;
        assert_eq!(reply_type(&reply), "read");
        let scope = stub.seen()[0].scope;
        assert_eq!(scope.now_ms(), NOON_MS + HOUR_MS);
        assert_eq!(scope.earliest_ms(), Some(NOON_MS + HOUR_MS - DAY_MS));
    }

    #[tokio::test]
    async fn a_read_is_served_inside_its_scope() {
        let limits = Limits {
            max_age_days: Some(7),
            allow_locked: true,
            ..ALL
        };
        let setup = Setup::new().await;
        let id = setup.add(limits).await;
        let h = setup.load().await;
        h.lock.set(LockReading::Locked);
        let items = vec![
            item(Source::Screen, NOON_MS - MINUTE_MS, "on screen"),
            item(Source::Mic, NOON_MS - 2 * MINUTE_MS, "heard"),
        ];
        let stub = StubRead::new(SearchFilter::All, answer(items.clone()));
        let reply = h.layer.serve(id, stub.clone()).await;
        let expected = ReadOutput {
            items,
            covered: (FROM_MS, NOON_MS),
            rest: Rest::Search { next_offset: None },
            not_ready: NotReady::default(),
            sources: SearchFilter::All,
        };
        assert_eq!(
            reply,
            encode(&expected),
            "the reply is the encoded output and nothing more"
        );
        let scope = ReadScope::new(
            Some(NOON_MS - 7 * DAY_MS),
            SearchFilter::All,
            REPLY_TOKENS,
            NOON_MS,
        );
        let seen = Seen {
            scope,
            item_budget_bytes: 80_000 - ENVELOPE_ALLOWANCE_BYTES,
        };
        assert_eq!(stub.seen(), [seen]);
        let utility = libc::qos_class_t::QOS_CLASS_UTILITY as u32;
        assert_eq!(stub.qos_classes(), [utility], "the read runs at utility");
        assert!(!h.layer.reading_now());
    }

    #[tokio::test]
    async fn a_removed_or_unknown_assistant_gets_removed() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        h.remove(id).await;
        for assistant in [id, 999] {
            let stub = StubRead::new(SearchFilter::All, answer(vec![]));
            let reply = h.layer.serve(assistant, stub.clone()).await;
            assert_eq!(code(&reply).as_deref(), Some("removed"));
            assert!(stub.seen().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_that_waits_5_s_for_the_slot_gets_busy() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let held = Arc::clone(&h.layer.slot).try_acquire_owned().unwrap();
        let stub = StubRead::new(SearchFilter::All, answer(vec![]));
        let start = tokio::time::Instant::now();
        let reply = h.layer.serve(id, stub.clone()).await;
        let waited = start.elapsed();
        assert_eq!(code(&reply).as_deref(), Some("busy"));
        assert!(waited >= SLOT_WAIT, "it waited {waited:?}");
        assert!(
            waited < SLOT_WAIT + Duration::from_secs(1),
            "it waited {waited:?}"
        );
        assert!(stub.seen().is_empty());
        drop(held);
        let reply = h.layer.serve(id, stub).await;
        assert_eq!(reply_type(&reply), "read");
    }

    /// Aborting the task stands for both a disconnect and a request given up.
    #[tokio::test]
    async fn a_dropped_serve_holds_the_slot_until_the_read_returns() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(vec![]));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        serving.abort();
        assert!(serving.await.unwrap_err().is_cancelled());
        assert!(h.layer.reading_now(), "the read still holds the slot");
        assert!(h.layer.slot.try_acquire().is_err());
        gate.release();
        let slot = Arc::clone(&h.layer.slot);
        let back = tokio::time::timeout(Duration::from_secs(5), slot.acquire_owned()).await;
        assert!(back.is_ok(), "the slot comes back once the read returns");
    }

    #[tokio::test]
    async fn read_errors_get_their_codes_and_free_the_slot() {
        let setup = Setup::new().await;
        let open = setup.add(ALL).await;
        let nearly_spent = setup.add(ALL).await;
        testing::log_read(&setup.storage, nearly_spent, NOON_MS - MINUTE_MS, 490_000).await;
        let no_audio = setup
            .add(Limits {
                audio: false,
                ..ALL
            })
            .await;
        let h = setup.load().await;
        let storage_error = || ReadError::Storage(StorageError::Other("stub".to_owned()));
        let heard = vec![item(Source::Mic, NOON_MS, "heard")];
        let cases = [
            (
                open,
                StubRead::new(SearchFilter::All, |_| Err(ReadError::BadRequest)),
                "bad_request",
            ),
            (
                open,
                StubRead::new(SearchFilter::All, |_| Err(ReadError::TimedOut)),
                "read_timed_out",
            ),
            (
                open,
                StubRead::new(SearchFilter::All, |_| Err(ReadError::BudgetTooSmall)),
                "internal",
            ),
            (
                nearly_spent,
                StubRead::new(SearchFilter::All, |_| Err(ReadError::BudgetTooSmall)),
                "daily_cap_reached",
            ),
            (
                open,
                StubRead::new(SearchFilter::All, move |_| Err(storage_error())),
                "internal",
            ),
            (
                open,
                StubRead::new(SearchFilter::All, |_| panic!("the stub read panics")),
                "internal",
            ),
            (
                no_audio,
                StubRead::new(SearchFilter::All, answer(heard)),
                "internal",
            ),
        ];
        for (id, stub, expected) in cases {
            let reply = h.layer.serve(id, stub.clone()).await;
            assert_eq!(code(&reply).as_deref(), Some(expected));
            assert_eq!(stub.seen().len(), 1, "{expected}: the read ran");
            assert!(!h.layer.reading_now(), "{expected}: the slot is free");
        }
    }

    #[test]
    fn a_reply_that_fails_a_check_is_dropped_with_a_fixed_reason() {
        const WORDS: &str = "captured words";
        let earliest = NOON_MS - DAY_MS;
        let audio = ReadScope::new(
            Some(earliest),
            SearchFilter::AudioOnly,
            REPLY_TOKENS,
            NOON_MS,
        );
        let all = ReadScope::new(Some(earliest), SearchFilter::All, REPLY_TOKENS, NOON_MS);
        let small = ReadScope::new(None, SearchFilter::All, 100, NOON_MS);
        let reply = |sources: SearchFilter, from_ms: i64, items: Vec<TextItem>| ReadOutput {
            items,
            covered: (from_ms, NOON_MS),
            rest: Rest::Search { next_offset: None },
            not_ready: NotReady::default(),
            sources,
        };
        let mut still = item(Source::Screen, earliest, WORDS);
        still.captured_ms = Some(earliest - 1);
        let screen_item = vec![item(Source::Screen, NOON_MS, WORDS)];
        let old_item = vec![item(Source::Mic, earliest - 1, WORDS)];
        let long_item = vec![item(Source::Mic, NOON_MS, &WORDS.repeat(40))];
        let screen = ReadScope::new(
            Some(earliest),
            SearchFilter::ScreenOnly,
            REPLY_TOKENS,
            NOON_MS,
        );
        let pending = |sources: SearchFilter, pictures: u32, sound: u32| ReadOutput {
            not_ready: NotReady { pictures, sound },
            ..reply(sources, earliest, vec![])
        };
        let cases = [
            (
                audio,
                pending(SearchFilter::AudioOnly, 1, 0),
                DropReason::NotReady,
            ),
            (
                screen,
                pending(SearchFilter::ScreenOnly, 0, 1),
                DropReason::NotReady,
            ),
            (
                audio,
                reply(SearchFilter::All, earliest, vec![]),
                DropReason::Sources,
            ),
            (
                audio,
                reply(SearchFilter::AudioOnly, earliest - 1, vec![]),
                DropReason::Covered,
            ),
            (
                audio,
                reply(SearchFilter::AudioOnly, earliest, screen_item),
                DropReason::ItemSource,
            ),
            (
                all,
                reply(SearchFilter::All, earliest, old_item),
                DropReason::ItemTime,
            ),
            (
                all,
                reply(SearchFilter::All, earliest, vec![still]),
                DropReason::CapturedTime,
            ),
            (
                small,
                reply(SearchFilter::All, earliest, long_item),
                DropReason::TooLarge,
            ),
        ];
        for (scope, output, reason) in cases {
            assert_eq!(checked_reply(&scope, &output).err(), Some(reason));
            assert!(
                !reason.to_string().contains(WORDS),
                "the warn line holds no content"
            );
        }
        let fine = reply(
            SearchFilter::All,
            earliest,
            vec![item(Source::Mic, earliest, WORDS)],
        );
        assert_eq!(checked_reply(&all, &fine).ok(), Some(encode(&fine)));
        for (scope, output) in [
            (audio, pending(SearchFilter::AudioOnly, 0, 2)),
            (screen, pending(SearchFilter::ScreenOnly, 2, 0)),
            (all, pending(SearchFilter::All, 2, 2)),
        ] {
            assert!(
                checked_reply(&scope, &output).is_ok(),
                "{:?}",
                output.not_ready
            );
        }
    }

    /// Asserts that `id` has no read-log entry, no use today and no last use,
    /// and that the slot is free.
    async fn assert_nothing_charged(h: &Harness, id: i64) {
        assert!(h.log(id).await.is_empty(), "no read-log entry");
        let entry = h.registry.by_id(id).expect("on the map");
        assert_eq!(entry.tokens_today, 0, "no use today");
        assert_eq!(entry.row.last_used_at_ms, None, "no last use");
        assert!(!h.layer.reading_now(), "the slot is free");
    }

    #[tokio::test]
    async fn a_served_read_logs_one_entry_without_captured_text() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let items = vec![
            item(Source::Screen, NOON_MS - MINUTE_MS, "SCREEN-WORDS"),
            item(Source::Mic, NOON_MS - 2 * MINUTE_MS, "SPOKEN-WORDS"),
        ];
        let reply = h
            .layer
            .serve(id, StubRead::new(SearchFilter::All, answer(items)))
            .await;
        assert_eq!(reply_type(&reply), "read");
        let log = h.log(id).await;
        assert_eq!(log.len(), 1);
        let entry = &log[0];
        assert_eq!(entry.assistant_id, id);
        assert_eq!(entry.at_ms, NOON_MS);
        assert_eq!(entry.tool, STUB_TOOL);
        assert_eq!(entry.query.as_deref(), Some(STUB_QUERY));
        assert_eq!(entry.result_count, 2);
        assert_eq!((entry.from_ms, entry.to_ms), (Some(FROM_MS), Some(NOON_MS)));
        assert_eq!(entry.tokens, tokens(&reply));
        let logged = format!("{} {:?}", entry.tool, entry.query);
        assert!(!logged.contains("WORDS"), "no captured text in the entry");
        assert_eq!(h.used_today(id), u64::from(tokens(&reply)));
    }

    #[tokio::test]
    async fn a_served_read_updates_last_used_at_so_it_does_not_expire() {
        let setup = Setup::new().await;
        let id = setup.add_at(ALL, NOON_MS - EXPIRY_MS + MINUTE_MS).await;
        let h = setup.load().await;
        let reply = h
            .layer
            .serve(id, StubRead::new(SearchFilter::All, answer(vec![])))
            .await;
        assert_eq!(reply_type(&reply), "read");
        let entry = h.registry.by_id(id).unwrap();
        assert_eq!(entry.row.last_used_at_ms, Some(NOON_MS));
        assert_eq!(entry.expires_at_ms(), NOON_MS + EXPIRY_MS);
        h.clock.set_now_ms(NOON_MS + 2 * MINUTE_MS);
        let reply = h
            .layer
            .serve(id, StubRead::new(SearchFilter::All, answer(vec![])))
            .await;
        assert_eq!(
            reply_type(&reply),
            "read",
            "past the old expiry, still served"
        );
        let rows = h.storage.load_assistants().await.unwrap();
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.last_used_at_ms, Some(NOON_MS + 2 * MINUTE_MS));
    }

    #[tokio::test]
    async fn a_commit_whose_row_is_gone_sends_no_results() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let items = vec![item(Source::Screen, NOON_MS, "SCREEN-WORDS")];
        let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(items));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        assert!(h.storage.remove_assistant(id, NOON_MS).await.unwrap());
        gate.release();
        let reply = serving.await.unwrap();
        assert_eq!(code(&reply).as_deref(), Some("removed"));
        assert!(!String::from_utf8_lossy(&reply).contains("WORDS"));
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn a_commit_that_fails_sends_internal_and_no_results() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        h.fail_commits();
        let items = vec![item(Source::Screen, NOON_MS, "SCREEN-WORDS")];
        let reply = h
            .layer
            .serve(id, StubRead::new(SearchFilter::All, answer(items)))
            .await;
        assert_eq!(code(&reply).as_deref(), Some("internal"));
        assert!(!String::from_utf8_lossy(&reply).contains("WORDS"));
        assert_nothing_charged(&h, id).await;
        let rows = h.storage.load_assistants().await.unwrap();
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(row.last_used_at_ms, None, "the transaction rolled back");
    }

    #[tokio::test]
    async fn a_removal_during_the_read_drops_its_reply() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let items = vec![item(Source::Screen, NOON_MS, "SCREEN-WORDS")];
        let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(items));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        h.remove(id).await;
        gate.release();
        let reply = serving.await.unwrap();
        assert_eq!(code(&reply).as_deref(), Some("removed"));
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn a_tighter_limit_during_the_read_drops_its_reply() {
        let month = Limits {
            max_age_days: Some(30),
            ..ALL
        };
        let tighter = [
            Limits {
                max_age_days: Some(7),
                ..month
            },
            Limits {
                screen: false,
                ..month
            },
            Limits {
                audio: false,
                ..month
            },
        ];
        for limits in tighter {
            let setup = Setup::new().await;
            let id = setup.add(month).await;
            let h = setup.load().await;
            let items = vec![item(Source::Mic, NOON_MS, "heard")];
            let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(items));
            let serving = h.spawn_serve(id, stub);
            gate.entered().await;
            h.set_limits(id, limits).await;
            gate.release();
            let reply = serving.await.unwrap();
            assert_eq!(code(&reply).as_deref(), Some("limits_changed"));
            assert_nothing_charged(&h, id).await;
        }
    }

    #[tokio::test]
    async fn an_age_limit_set_during_a_read_with_none_drops_its_reply() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(vec![]));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        let week = Limits {
            max_age_days: Some(7),
            ..ALL
        };
        h.set_limits(id, week).await;
        gate.release();
        let reply = serving.await.unwrap();
        assert_eq!(code(&reply).as_deref(), Some("limits_changed"));
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn a_source_outside_the_scope_switched_off_during_a_read_still_commits() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let items = vec![item(Source::Screen, NOON_MS, "on screen")];
        let (stub, mut gate) = StubRead::held(SearchFilter::ScreenOnly, answer(items));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        let no_audio = Limits {
            audio: false,
            ..ALL
        };
        h.set_limits(id, no_audio).await;
        gate.release();
        assert_eq!(reply_type(&serving.await.unwrap()), "read");
        assert_eq!(h.log(id).await.len(), 1);
    }

    #[tokio::test]
    async fn a_looser_limit_during_the_read_still_commits() {
        let week = Limits {
            max_age_days: Some(7),
            screen: false,
            ..ALL
        };
        let looser = [
            Limits {
                max_age_days: Some(30),
                ..week
            },
            Limits {
                max_age_days: None,
                ..week
            },
            Limits {
                screen: true,
                ..week
            },
        ];
        for limits in looser {
            let setup = Setup::new().await;
            let id = setup.add(week).await;
            let h = setup.load().await;
            let items = vec![item(Source::Mic, NOON_MS, "heard")];
            let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(items));
            let serving = h.spawn_serve(id, stub);
            gate.entered().await;
            h.set_limits(id, limits).await;
            gate.release();
            assert_eq!(reply_type(&serving.await.unwrap()), "read");
            assert_eq!(h.log(id).await.len(), 1);
        }
    }

    #[tokio::test]
    async fn a_lock_during_the_read_drops_its_reply() {
        for reading in [LockReading::Locked, LockReading::Unavailable] {
            let setup = Setup::new().await;
            let id = setup.add(ALL).await;
            let h = setup.load().await;
            let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(vec![]));
            let serving = h.spawn_serve(id, stub);
            gate.entered().await;
            h.lock.set(reading);
            gate.release();
            let reply = serving.await.unwrap();
            assert_eq!(code(&reply).as_deref(), Some("locked"), "{reading:?}");
            assert_nothing_charged(&h, id).await;
        }
    }

    #[tokio::test]
    async fn turning_off_locked_reads_during_a_locked_read_drops_its_reply() {
        let while_locked = Limits {
            allow_locked: true,
            ..ALL
        };
        let setup = Setup::new().await;
        let id = setup.add(while_locked).await;
        let h = setup.load().await;
        h.lock.set(LockReading::Locked);
        let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(vec![]));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        h.set_limits(id, ALL).await;
        gate.release();
        let reply = serving.await.unwrap();
        assert_eq!(code(&reply).as_deref(), Some("locked"));
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn an_expiry_during_the_read_drops_its_reply() {
        let setup = Setup::new().await;
        let id = setup.add_at(ALL, NOON_MS - EXPIRY_MS + MINUTE_MS).await;
        let h = setup.load().await;
        let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(vec![]));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        h.clock.set_now_ms(NOON_MS + 2 * MINUTE_MS);
        gate.release();
        let reply = serving.await.unwrap();
        assert_eq!(code(&reply).as_deref(), Some("expired"));
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn time_passing_during_a_read_with_an_age_limit_still_commits() {
        let day = Limits {
            max_age_days: Some(1),
            ..ALL
        };
        let setup = Setup::new().await;
        let id = setup.add(day).await;
        let h = setup.load().await;
        let items = vec![item(Source::Screen, NOON_MS - MINUTE_MS, "on screen")];
        let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(items));
        let serving = h.spawn_serve(id, Arc::clone(&stub));
        gate.entered().await;
        h.clock.set_now_ms(NOON_MS + 60 * MINUTE_MS);
        gate.release();
        assert_eq!(reply_type(&serving.await.unwrap()), "read");
        assert_eq!(stub.seen()[0].scope.earliest_ms(), Some(NOON_MS - DAY_MS));
        assert_eq!(h.log(id).await.len(), 1);
    }

    #[tokio::test]
    async fn two_reads_of_one_assistant_at_the_cap_edge_serve_one() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        testing::log_read(&setup.storage, id, NOON_MS - MINUTE_MS, 498_500).await;
        let h = setup.load().await;
        let (first, mut gate) = StubRead::held(SearchFilter::All, |store| Ok(sized(store, 600)));
        let second = StubRead::new(SearchFilter::All, |store| Ok(sized(store, 600)));
        let first_serving = h.spawn_serve(id, first);
        gate.entered().await;
        let second_serving = h.spawn_serve(id, Arc::clone(&second));
        tokio::task::yield_now().await;
        assert!(
            !second_serving.is_finished(),
            "the second read waits for the slot"
        );
        gate.release();
        assert_eq!(reply_type(&first_serving.await.unwrap()), "read");
        let refused = second_serving.await.unwrap();
        assert_eq!(code(&refused).as_deref(), Some("daily_cap_reached"));
        assert!(second.seen().is_empty(), "the second read never runs");
        assert_eq!(h.log(id).await.len(), 2, "the seed and the first read");
        assert_eq!(h.used_today(id), 499_100);
    }

    #[tokio::test]
    async fn a_read_that_ends_after_midnight_counts_for_the_new_day() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        testing::log_read(&setup.storage, id, NOON_MS - MINUTE_MS, 7_000).await;
        let h = setup.load().await;
        let (stub, mut gate) = StubRead::held(SearchFilter::All, |store| Ok(sized(store, 600)));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        h.clock.set_now_ms(NOON_MS + DAY_MS);
        gate.release();
        assert_eq!(reply_type(&serving.await.unwrap()), "read");
        let entry = h.registry.by_id(id).unwrap();
        assert_eq!(entry.day_start_ms, MIDNIGHT_MS + DAY_MS);
        assert_eq!(
            entry.tokens_today, 600,
            "only this read counts for the new day"
        );
        assert_eq!(h.registry.tokens_today(id).await.unwrap(), 600);
    }

    #[tokio::test]
    async fn a_time_zone_change_during_a_read_sums_the_new_day_again() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        testing::log_read(&setup.storage, id, MIDNIGHT_MS - HOUR_MS, 300).await;
        let h = setup.load().await;
        assert_eq!(
            h.used_today(id),
            0,
            "at UTC, the 300 fall on the day before"
        );
        let (stub, mut gate) = StubRead::held(SearchFilter::All, |store| Ok(sized(store, 600)));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        // 12:00 UTC is 21:00 at UTC+9, whose day began at 15:00 UTC the day before.
        h.clock.set_utc_offset_secs(9 * 3600);
        gate.release();
        assert_eq!(reply_type(&serving.await.unwrap()), "read");
        let entry = h.registry.by_id(id).unwrap();
        assert_eq!(entry.day_start_ms, MIDNIGHT_MS - 9 * HOUR_MS);
        assert_eq!(
            entry.tokens_today, 900,
            "the earlier read falls inside the new day"
        );
        assert_eq!(h.registry.tokens_today(id).await.unwrap(), 900);
    }

    /// 495,000 fall on the day before at UTC and inside the new day at UTC+9,
    /// so a 20,000-token reply would take the new day over the cap.
    #[tokio::test]
    async fn a_time_zone_change_during_a_read_still_meets_the_cap() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        testing::log_read(&setup.storage, id, MIDNIGHT_MS - HOUR_MS, 495_000).await;
        let h = setup.load().await;
        let last_use = h.registry.by_id(id).unwrap().row.last_used_at_ms;
        let (stub, mut gate) =
            StubRead::held(SearchFilter::All, |store| Ok(sized(store, REPLY_TOKENS)));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        h.clock.set_utc_offset_secs(9 * 3600);
        gate.release();
        let reply = serving.await.unwrap();
        assert_eq!(code(&reply).as_deref(), Some("daily_cap_reached"));
        assert_eq!(h.log(id).await.len(), 1, "no entry for the refused read");
        let entry = h.registry.by_id(id).unwrap();
        assert_eq!(entry.row.last_used_at_ms, last_use, "the last use stays");
        assert!(entry.tokens_today <= DAILY_TOKENS);
    }

    #[tokio::test]
    async fn a_time_zone_change_during_a_read_allows_exactly_the_cap() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        testing::log_read(&setup.storage, id, MIDNIGHT_MS - HOUR_MS, 480_000).await;
        let h = setup.load().await;
        let (stub, mut gate) =
            StubRead::held(SearchFilter::All, |store| Ok(sized(store, REPLY_TOKENS)));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        h.clock.set_utc_offset_secs(9 * 3600);
        gate.release();
        assert_eq!(reply_type(&serving.await.unwrap()), "read");
        assert_eq!(h.used_today(id), DAILY_TOKENS, "exactly the cap is allowed");
        assert_eq!(h.log(id).await.len(), 2);
    }

    #[tokio::test]
    async fn a_failed_sum_at_the_commit_sends_internal_and_changes_nothing() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let before = h.registry.by_id(id).unwrap();
        let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(vec![]));
        let serving = h.spawn_serve(id, stub);
        gate.entered().await;
        h.clock.set_utc_offset_secs(9 * 3600);
        // The insert would fail too, so this pins the outcome, not which call failed.
        h.hide_read_log();
        gate.release();
        let reply = serving.await.unwrap();
        h.show_read_log();
        assert_eq!(code(&reply).as_deref(), Some("internal"));
        assert!(h.log(id).await.is_empty(), "no entry");
        let after = h.registry.by_id(id).unwrap();
        assert_eq!(
            after.day_start_ms, before.day_start_ms,
            "the day start stays"
        );
        assert_eq!(after.tokens_today, before.tokens_today);
        assert_eq!(after.row.last_used_at_ms, None, "no last use");
        assert!(!h.layer.reading_now(), "the slot is free");
    }

    #[tokio::test]
    async fn the_last_reader_is_set_when_a_read_starts_and_when_it_ends() {
        let setup = Setup::new().await;
        let first = setup.add(ALL).await;
        let second = setup.add(ALL).await;
        let capped = setup.add(ALL).await;
        let h = setup.load().await;
        let reader = |id, ended_at_ms, reading| {
            Some(LastReader {
                id,
                ended_at_ms,
                reading,
            })
        };
        assert_eq!(h.layer.last_reader(), None);

        let (stub, mut gate) = StubRead::held(SearchFilter::All, answer(vec![]));
        let serving = h.spawn_serve(first, stub);
        gate.entered().await;
        assert!(h.layer.reading_now());
        assert_eq!(
            h.layer.last_reader(),
            reader(first, None, true),
            "a first read has no end yet"
        );
        gate.release();
        assert_eq!(reply_type(&serving.await.unwrap()), "read");
        assert!(
            !h.layer.reading_now(),
            "the slot is free before the reply goes out"
        );
        assert_eq!(h.layer.last_reader(), reader(first, Some(NOON_MS), false));

        h.clock.set_now_ms(NOON_MS + MINUTE_MS);
        let (stub, mut gate) = StubRead::held(SearchFilter::All, |_| Err(ReadError::BadRequest));
        let serving = h.spawn_serve(second, stub);
        gate.entered().await;
        assert!(h.layer.reading_now());
        assert_eq!(
            h.layer.last_reader(),
            reader(second, Some(NOON_MS), true),
            "the reader now, with the end of the last read"
        );
        gate.release();
        assert_eq!(
            code(&serving.await.unwrap()).as_deref(),
            Some("bad_request")
        );
        assert!(!h.layer.reading_now());
        assert_eq!(
            h.layer.last_reader(),
            reader(second, Some(NOON_MS + MINUTE_MS), false),
            "a read that fails still ends"
        );

        h.lock.set(LockReading::Locked);
        let refused = h
            .layer
            .serve(first, StubRead::new(SearchFilter::All, answer(vec![])))
            .await;
        assert_eq!(code(&refused).as_deref(), Some("locked"));
        assert_eq!(
            h.layer.last_reader(),
            reader(second, Some(NOON_MS + MINUTE_MS), false),
            "a refusal before the slot is not a read"
        );

        // The map counted the day before, so only the check inside the slot
        // sees the direct write and refuses.
        h.lock.set(LockReading::Unlocked);
        h.clock.set_now_ms(NOON_MS + DAY_MS);
        testing::log_read(&h.storage, capped, NOON_MS + DAY_MS - MINUTE_MS, 499_500).await;
        let stub = StubRead::new(SearchFilter::All, answer(vec![]));
        let refused = h.layer.serve(capped, stub.clone()).await;
        assert_eq!(code(&refused).as_deref(), Some("daily_cap_reached"));
        assert!(stub.seen().is_empty(), "the read never runs");
        let counted = h.registry.by_id(capped).unwrap().day_start_ms;
        assert_eq!(
            counted,
            MIDNIGHT_MS + DAY_MS,
            "the check inside the slot counted the day"
        );
        assert_eq!(
            h.layer.last_reader(),
            reader(second, Some(NOON_MS + MINUTE_MS), false),
            "a refusal inside the slot frees it and is not a read"
        );
    }

    #[tokio::test]
    async fn the_holder_reads_from_the_moment_it_takes_the_slot() {
        let setup = Setup::new().await;
        let first = setup.add(ALL).await;
        let second = setup.add(ALL).await;
        let h = setup.load().await;
        let reply = h
            .layer
            .serve(first, StubRead::new(SearchFilter::All, answer(vec![])))
            .await;
        assert_eq!(reply_type(&reply), "read");

        // On a new day, the check inside the slot sums the day again under the
        // write lock. Holding the lock holds the second read there.
        h.clock.set_now_ms(NOON_MS + DAY_MS);
        let held = h.registry.write().await;
        let stub = StubRead::new(SearchFilter::All, answer(vec![]));
        let serving = h.spawn_serve(second, stub.clone());
        let took = tokio::time::timeout(Duration::from_secs(5), async {
            while !h.layer.reading_now() {
                tokio::task::yield_now().await;
            }
        });
        took.await.expect("the second read takes the slot");
        assert!(stub.seen().is_empty(), "the read waits for its day's use");
        let during = LastReader {
            id: second,
            ended_at_ms: Some(NOON_MS),
            reading: true,
        };
        assert_eq!(
            h.layer.last_reader(),
            Some(during),
            "the holder reads, with the end of the last read"
        );
        drop(held);
        assert_eq!(reply_type(&serving.await.unwrap()), "read");
        let after = LastReader {
            id: second,
            ended_at_ms: Some(NOON_MS + DAY_MS),
            reading: false,
        };
        assert_eq!(h.layer.last_reader(), Some(after));
    }

    /// Aborting the task stands for a helper that disconnects between the
    /// commit's database write and its publish.
    #[tokio::test]
    async fn a_request_dropped_mid_commit_still_publishes_its_use() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let (stopped, release) = h.layer.hold_next_commit();
        let stub = StubRead::new(SearchFilter::All, |store| Ok(sized(store, 600)));
        let serving = h.spawn_serve(id, stub);
        let reached = tokio::time::timeout(Duration::from_secs(5), stopped).await;
        assert!(
            matches!(reached, Ok(Ok(()))),
            "the commit stops after its database write"
        );
        serving.abort();
        assert!(serving.await.unwrap_err().is_cancelled());
        assert_eq!(h.log(id).await.len(), 1, "the database holds the entry");
        let _ = release.send(());
        let slot = Arc::clone(&h.layer.slot);
        let back = tokio::time::timeout(Duration::from_secs(5), slot.acquire_owned()).await;
        assert!(back.is_ok(), "the slot comes back");
        let at_ms = h.log(id).await[0].at_ms;
        let entry = h.registry.by_id(id).unwrap();
        assert_eq!(entry.tokens_today, 600, "the map counts the read");
        let summed = h.storage.read_tokens_since(id, MIDNIGHT_MS).await.unwrap();
        assert_eq!(
            entry.tokens_today, summed,
            "the map's use matches the read log"
        );
        assert_eq!(entry.row.last_used_at_ms, Some(at_ms));
        let rows = h.storage.load_assistants().await.unwrap();
        let row = rows.iter().find(|row| row.id == id).unwrap();
        assert_eq!(
            entry.row.last_used_at_ms, row.last_used_at_ms,
            "the map matches the row"
        );
    }

    #[tokio::test]
    async fn limit_how_far_back() {
        let week = Limits {
            max_age_days: Some(7),
            ..ALL
        };
        let setup = Setup::new().await;
        let id = setup.add(week).await;
        let h = setup.load().await;
        let old = vec![item(Source::Screen, NOON_MS - 8 * DAY_MS, "eight days ago")];
        let ignores_scope = StubRead::new(SearchFilter::All, answer(old));
        let reply = h.layer.serve(id, ignores_scope.clone()).await;
        let scope = ignores_scope.seen()[0].scope;
        assert_eq!(scope.earliest_ms(), Some(NOON_MS - 7 * DAY_MS));
        assert_eq!(code(&reply).as_deref(), Some("internal"));
        assert!(!String::from_utf8_lossy(&reply).contains("eight days ago"));
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn limit_screen_text() {
        let no_screen = Limits {
            screen: false,
            ..ALL
        };
        let setup = Setup::new().await;
        let id = setup.add(no_screen).await;
        let h = setup.load().await;
        let on_screen = vec![item(Source::Screen, NOON_MS, "on screen")];
        let stub = StubRead::new(SearchFilter::All, answer(on_screen));
        let reply = h.layer.serve(id, stub.clone()).await;
        assert_eq!(stub.seen()[0].scope.sources(), SearchFilter::AudioOnly);
        assert_eq!(code(&reply).as_deref(), Some("internal"));
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn limit_transcripts() {
        let no_audio = Limits {
            audio: false,
            ..ALL
        };
        let setup = Setup::new().await;
        let id = setup.add(no_audio).await;
        let h = setup.load().await;
        for source in [Source::Mic, Source::System] {
            let heard = vec![item(source, NOON_MS, "heard")];
            let stub = StubRead::new(SearchFilter::All, answer(heard));
            let reply = h.layer.serve(id, stub.clone()).await;
            assert_eq!(stub.seen()[0].scope.sources(), SearchFilter::ScreenOnly);
            assert_eq!(code(&reply).as_deref(), Some("internal"), "{source:?}");
        }
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn limit_expiry() {
        let setup = Setup::new().await;
        let id = setup.add_at(ALL, NOON_MS - EXPIRY_MS - 1).await;
        let h = setup.load().await;
        let stub = StubRead::new(SearchFilter::All, answer(vec![]));
        let reply = h.layer.serve(id, stub.clone()).await;
        assert_eq!(code(&reply).as_deref(), Some("expired"));
        assert!(
            stub.seen().is_empty(),
            "an expired assistant's read never runs"
        );
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn limit_locked_screen() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let allowed = setup
            .add(Limits {
                allow_locked: true,
                ..ALL
            })
            .await;
        let h = setup.load().await;
        for reading in [LockReading::Locked, LockReading::Unavailable] {
            h.lock.set(reading);
            let stub = StubRead::new(SearchFilter::All, answer(vec![]));
            let reply = h.layer.serve(id, stub.clone()).await;
            assert_eq!(code(&reply).as_deref(), Some("locked"), "{reading:?}");
            assert!(stub.seen().is_empty(), "{reading:?}: the read never runs");
            let reply = h
                .layer
                .serve(allowed, StubRead::new(SearchFilter::All, answer(vec![])))
                .await;
            assert_eq!(
                reply_type(&reply),
                "read",
                "{reading:?}: allowed while locked"
            );
        }
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn limit_reply_size() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let over = StubRead::new(SearchFilter::All, |store| {
            Ok(sized(store, REPLY_TOKENS + 1))
        });
        let reply = h.layer.serve(id, over.clone()).await;
        let seen = over.seen()[0];
        assert_eq!(seen.scope.reply_tokens(), REPLY_TOKENS);
        assert_eq!(seen.item_budget_bytes, 80_000 - ENVELOPE_ALLOWANCE_BYTES);
        assert_eq!(code(&reply).as_deref(), Some("internal"));
        assert_nothing_charged(&h, id).await;
        let fits = StubRead::new(SearchFilter::All, |store| Ok(sized(store, REPLY_TOKENS)));
        let reply = h.layer.serve(id, fits).await;
        assert_eq!(reply_type(&reply), "read");
        assert_eq!(tokens(&reply), REPLY_TOKENS);
    }

    #[tokio::test]
    async fn limit_daily_cap() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        testing::log_read(&setup.storage, id, NOON_MS - MINUTE_MS, 495_000).await;
        let h = setup.load().await;
        let over = StubRead::new(SearchFilter::All, |store| Ok(sized(store, 5_001)));
        let reply = h.layer.serve(id, over.clone()).await;
        assert_eq!(over.seen()[0].scope.reply_tokens(), 5_000);
        assert_eq!(code(&reply).as_deref(), Some("internal"));
        assert_eq!(h.used_today(id), 495_000);
        let fits = StubRead::new(SearchFilter::All, |store| Ok(sized(store, 5_000)));
        assert_eq!(reply_type(&h.layer.serve(id, fits).await), "read");
        assert_eq!(h.used_today(id), DAILY_TOKENS);
        let refused = StubRead::new(SearchFilter::All, answer(vec![]));
        let after = h.layer.serve(id, refused.clone()).await;
        assert_eq!(code(&after).as_deref(), Some("daily_cap_reached"));
        assert!(refused.seen().is_empty(), "the refused read never runs");
        assert_eq!(h.log(id).await.len(), 2, "no entry for the refusal");
        assert_eq!(h.used_today(id), DAILY_TOKENS, "no charge for the refusal");
    }

    /// The map counted yesterday, so only the check inside the slot can
    /// refuse.
    #[tokio::test]
    async fn limit_1000_token_minimum() {
        let setup = Setup::new().await;
        let short = setup.add(ALL).await;
        let edge = setup.add(ALL).await;
        setup.clock.set_now_ms(NOON_MS - DAY_MS);
        let h = setup.load().await;
        testing::log_read(&h.storage, short, NOON_MS - MINUTE_MS, 499_001).await;
        testing::log_read(&h.storage, edge, NOON_MS - MINUTE_MS, 499_000).await;
        h.clock.set_now_ms(NOON_MS);
        let stub = StubRead::new(SearchFilter::All, answer(vec![]));
        let reply = h.layer.serve(short, stub.clone()).await;
        assert_eq!(code(&reply).as_deref(), Some("daily_cap_reached"));
        assert!(stub.seen().is_empty(), "the read never runs");
        assert_eq!(h.log(short).await.len(), 1, "only the seeded entry");
        let reply = h
            .layer
            .serve(edge, StubRead::new(SearchFilter::All, answer(vec![])))
            .await;
        assert_eq!(reply_type(&reply), "read", "exactly 1,000 left is enough");
    }

    /// The map counted today, so the check before the slot decides: it refuses
    /// without waiting for a slot another read holds, and lets exactly 1,000
    /// left through.
    #[tokio::test(start_paused = true)]
    async fn a_read_over_the_cap_is_refused_before_the_slot() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let edge = setup.add(ALL).await;
        testing::log_read(&setup.storage, id, NOON_MS - MINUTE_MS, 499_001).await;
        testing::log_read(&setup.storage, edge, NOON_MS - MINUTE_MS, 499_000).await;
        let h = setup.load().await;
        let held = Arc::clone(&h.layer.slot).try_acquire_owned().unwrap();
        let stub = StubRead::new(SearchFilter::All, answer(vec![]));
        let reply = h.layer.serve(id, stub.clone()).await;
        assert_eq!(code(&reply).as_deref(), Some("daily_cap_reached"));
        assert!(stub.seen().is_empty(), "the read never runs");
        assert_eq!(h.log(id).await.len(), 1, "only the seeded entry");
        drop(held);
        let reply = h
            .layer
            .serve(edge, StubRead::new(SearchFilter::All, answer(vec![])))
            .await;
        assert_eq!(reply_type(&reply), "read", "exactly 1,000 left is enough");
    }

    #[tokio::test(start_paused = true)]
    async fn source_off_takes_no_slot_entry_or_charge() {
        let setup = Setup::new().await;
        let id = setup
            .add(Limits {
                screen: false,
                ..ALL
            })
            .await;
        let h = setup.load().await;
        let held = Arc::clone(&h.layer.slot).try_acquire_owned().unwrap();
        let stub = StubRead::new(SearchFilter::ScreenOnly, answer(vec![]));
        let start = tokio::time::Instant::now();
        let reply = h.layer.serve(id, stub.clone()).await;
        assert_eq!(code(&reply).as_deref(), Some("source_off"));
        assert_eq!(start.elapsed(), Duration::ZERO, "no wait for the slot");
        assert!(stub.seen().is_empty());
        drop(held);
        assert_nothing_charged(&h, id).await;
    }

    #[tokio::test]
    async fn a_read_with_one_source_off_returns_the_other_and_says_so() {
        let setup = Setup::new().await;
        let id = setup
            .add(Limits {
                screen: false,
                ..ALL
            })
            .await;
        let h = setup.load().await;
        let heard = vec![item(Source::Mic, NOON_MS, "heard")];
        let stub = StubRead::new(SearchFilter::All, answer(heard));
        let reply = h.layer.serve(id, stub.clone()).await;
        assert_eq!(stub.seen()[0].scope.sources(), SearchFilter::AudioOnly);
        let value: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        assert_eq!(value["data"]["sources"], "audio");
        assert_eq!(value["data"]["items"][0]["source"], "mic");
    }

    #[tokio::test]
    async fn a_capture_time_before_the_earliest_time_drops_the_whole_reply() {
        let week = Limits {
            max_age_days: Some(7),
            ..ALL
        };
        let setup = Setup::new().await;
        let id = setup.add(week).await;
        let h = setup.load().await;
        let earliest = NOON_MS - 7 * DAY_MS;
        let mut still = item(Source::Screen, earliest + MINUTE_MS, "stood on screen");
        still.captured_ms = Some(earliest - 1);
        let items = vec![item(Source::Mic, NOON_MS, "fine words"), still];
        let reply = h
            .layer
            .serve(id, StubRead::new(SearchFilter::All, answer(items)))
            .await;
        assert_eq!(code(&reply).as_deref(), Some("internal"));
        assert!(!String::from_utf8_lossy(&reply).contains("fine words"));
        assert_nothing_charged(&h, id).await;
    }

    /// The stub stands for storage. It raises the asked start to the scope's
    /// earliest time. In the layer, this pins that a reply whose covered range
    /// starts at the earliest time passes.
    #[tokio::test]
    async fn a_range_from_before_the_earliest_time_returns_nothing_from_before_it() {
        let week = Limits {
            max_age_days: Some(7),
            ..ALL
        };
        let setup = Setup::new().await;
        let id = setup.add(week).await;
        let h = setup.load().await;
        let asked_from = NOON_MS - 10 * DAY_MS;
        let stored = [
            item(Source::Screen, NOON_MS - 10 * DAY_MS, "ten days"),
            item(Source::Mic, NOON_MS - 8 * DAY_MS, "eight days"),
            item(Source::Screen, NOON_MS - DAY_MS, "one day"),
            item(Source::Mic, NOON_MS - MINUTE_MS, "a minute"),
        ];
        let stub = StubRead::new(SearchFilter::All, move |store| {
            let from_ms = store
                .earliest_ms()
                .map_or(asked_from, |e| e.max(asked_from));
            let items = stored
                .iter()
                .filter(|i| i.at_ms >= from_ms)
                .cloned()
                .collect();
            let mut output = output_for(store, items);
            output.covered.0 = from_ms;
            Ok(output)
        });
        let reply = h.layer.serve(id, stub.clone()).await;
        assert_eq!(
            stub.seen()[0].scope.earliest_ms(),
            Some(NOON_MS - 7 * DAY_MS)
        );
        let value: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        let texts: Vec<&str> = value["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, ["one day", "a minute"]);
        assert_eq!(value["data"]["covered"]["from_ms"], NOON_MS - 7 * DAY_MS);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_writes_no_entry_and_charges_nothing() {
        let week = Limits {
            max_age_days: Some(7),
            ..ALL
        };
        let no_screen = Limits {
            screen: false,
            ..ALL
        };
        let setup = Setup::new().await;
        let removed = setup.add(ALL).await;
        let expired = setup.add_at(ALL, NOON_MS - EXPIRY_MS - 1).await;
        let screen_off = setup.add(no_screen).await;
        let open = setup.add(ALL).await;
        let aged = setup.add(week).await;
        let h = setup.load().await;
        h.remove(removed).await;
        let old = vec![item(Source::Screen, NOON_MS - 8 * DAY_MS, "old")];
        let cases = [
            (
                removed,
                StubRead::new(SearchFilter::All, answer(vec![])),
                "removed",
            ),
            (
                expired,
                StubRead::new(SearchFilter::All, answer(vec![])),
                "expired",
            ),
            (
                screen_off,
                StubRead::new(SearchFilter::ScreenOnly, answer(vec![])),
                "source_off",
            ),
            (
                open,
                StubRead::new(SearchFilter::All, |_| Err(ReadError::BadRequest)),
                "bad_request",
            ),
            (
                open,
                StubRead::new(SearchFilter::All, |_| Err(ReadError::TimedOut)),
                "read_timed_out",
            ),
            (
                aged,
                StubRead::new(SearchFilter::All, answer(old)),
                "internal",
            ),
        ];
        for (id, read, expected) in cases {
            let reply = h.layer.serve(id, read).await;
            assert_eq!(code(&reply).as_deref(), Some(expected));
        }
        let held = Arc::clone(&h.layer.slot).try_acquire_owned().unwrap();
        let reply = h
            .layer
            .serve(open, StubRead::new(SearchFilter::All, answer(vec![])))
            .await;
        assert_eq!(code(&reply).as_deref(), Some("busy"));
        drop(held);
        h.lock.set(LockReading::Locked);
        let reply = h
            .layer
            .serve(open, StubRead::new(SearchFilter::All, answer(vec![])))
            .await;
        assert_eq!(code(&reply).as_deref(), Some("locked"));
        for id in [removed, expired, screen_off, open, aged] {
            assert_nothing_charged(&h, id).await;
        }
    }

    #[test]
    fn the_budget_is_the_smaller_of_max_tokens_and_the_assistants_limit() {
        assert_eq!(read_budget(500_000, None), (REPLY_TOKENS, false));
        assert_eq!(read_budget(500_000, Some(5_000)), (5_000, false));
        assert_eq!(read_budget(500_000, Some(30_000)), (REPLY_TOKENS, false));
        assert_eq!(read_budget(3_000, Some(5_000)), (3_000, true));
        assert_eq!(read_budget(3_000, None), (3_000, true));
        assert_eq!(read_budget(5_000, Some(5_000)), (5_000, false));
    }

    #[tokio::test]
    async fn max_tokens_lowers_the_reply_limit_and_never_raises_it() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let cases = [
            (None, REPLY_TOKENS),
            (Some(5_000), 5_000),
            (Some(30_000), REPLY_TOKENS),
            (Some(MIN_MAX_TOKENS), MIN_MAX_TOKENS),
        ];
        for (asked, expected) in cases {
            let stub = StubRead::asking(asked, SearchFilter::All, answer(vec![]));
            let reply = h.layer.serve(id, stub.clone()).await;
            assert_eq!(reply_type(&reply), "read", "{asked:?}");
            assert_eq!(stub.seen()[0].scope.reply_tokens(), expected, "{asked:?}");
        }
    }

    #[tokio::test]
    async fn a_max_tokens_under_the_floor_is_refused_before_the_slot_and_the_log() {
        let setup = Setup::new().await;
        let id = setup.add(ALL).await;
        let h = setup.load().await;
        let stub = StubRead::asking(Some(MIN_MAX_TOKENS - 1), SearchFilter::All, answer(vec![]));
        let reply = h.layer.serve(id, stub.clone()).await;
        assert_eq!(code(&reply).as_deref(), Some("bad_request"));
        assert!(stub.seen().is_empty(), "the read never ran");
        assert!(h.layer.last_reader().is_none(), "no read took the slot");
        assert!(h.log(id).await.is_empty(), "nothing was logged");
    }

    #[tokio::test]
    async fn the_max_tokens_floor_is_checked_before_source_off_and_locked() {
        let setup = Setup::new().await;
        let screen_off = setup
            .add(Limits {
                screen: false,
                ..ALL
            })
            .await;
        let h = setup.load().await;
        h.lock.set(LockReading::Locked);
        let read = |asked| StubRead::asking(asked, SearchFilter::ScreenOnly, answer(vec![]));
        let reply = h.layer.serve(screen_off, read(Some(MIN_MAX_TOKENS))).await;
        assert_eq!(code(&reply).as_deref(), Some("source_off"));
        let all = StubRead::asking(Some(MIN_MAX_TOKENS), SearchFilter::All, answer(vec![]));
        let reply = h.layer.serve(screen_off, all).await;
        assert_eq!(code(&reply).as_deref(), Some("locked"));
        let reply = h
            .layer
            .serve(screen_off, read(Some(MIN_MAX_TOKENS - 1)))
            .await;
        assert_eq!(code(&reply).as_deref(), Some("bad_request"));
        let all = StubRead::asking(Some(MIN_MAX_TOKENS - 1), SearchFilter::All, answer(vec![]));
        let reply = h.layer.serve(screen_off, all).await;
        assert_eq!(code(&reply).as_deref(), Some("bad_request"));
    }

    #[tokio::test]
    async fn a_budget_too_small_under_max_tokens_is_internal_not_daily_cap_reached() {
        let setup = Setup::new().await;
        let open = setup.add(ALL).await;
        let nearly_spent = setup.add(ALL).await;
        testing::log_read(&setup.storage, nearly_spent, NOON_MS - MINUTE_MS, 497_000).await;
        let h = setup.load().await;
        let small = StubRead::asking(Some(MIN_MAX_TOKENS), SearchFilter::All, |_| {
            Err(ReadError::BudgetTooSmall)
        });
        let reply = h.layer.serve(open, small).await;
        assert_eq!(code(&reply).as_deref(), Some("internal"));
        let capped = StubRead::asking(Some(5_000), SearchFilter::All, |_| {
            Err(ReadError::BudgetTooSmall)
        });
        let reply = h.layer.serve(nearly_spent, capped.clone()).await;
        assert_eq!(code(&reply).as_deref(), Some("daily_cap_reached"));
        assert_eq!(capped.seen()[0].scope.reply_tokens(), 3_000);
    }

    #[test]
    fn the_encoded_reply_parses_as_the_wire_read_type() {
        use chronicle_ipc::assist::{AssistLine, Covered, ItemSource, ReadRest};
        let Ok(AssistLine::Read(data)) = AssistLine::parse(&encode(&full_output())) else {
            panic!("a read line");
        };
        assert_eq!(data.items.len(), 2);
        let first = &data.items[0];
        assert_eq!(
            (first.source, first.at_ms, first.captured_ms),
            (ItemSource::Screen, 1000, Some(900))
        );
        assert_eq!(
            (
                first.text.as_str(),
                first.app.as_deref(),
                first.window_title.as_deref(),
                first.text_cut
            ),
            ("Total\n150", Some("Mail"), Some("Inbox"), true)
        );
        let second = &data.items[1];
        assert_eq!(
            (
                second.source,
                second.at_ms,
                second.captured_ms,
                second.text_cut
            ),
            (ItemSource::System, 2000, None, false)
        );
        assert_eq!(
            data.covered,
            Covered {
                from_ms: 500,
                to_ms: 3000
            }
        );
        assert_eq!(
            data.rest,
            ReadRest::Text {
                before: true,
                after: false
            }
        );
        assert_eq!((data.not_ready.pictures, data.not_ready.sound), (2, 1));
        assert_eq!(data.sources, SearchFilter::All);
    }
}
