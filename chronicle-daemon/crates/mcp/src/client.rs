//! One tool call's trip to `assist.sock`: the hello, one request and one
//! reply. Calls take turns.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chronicle_ipc::assist::{
    AssistErrorCode, AssistHello, AssistLine, AssistRequest, BYTES_PER_TOKEN, REPLY_TOKENS,
    ReadData,
};
use chronicle_ipc::{HelloTag, ServerLimits};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedReadHalf;
use tokio::sync::Mutex;

use crate::errors::CallError;

/// The assistants' socket, in the data folder.
pub const SOCKET_NAME: &str = "assist.sock";
/// How long one call may take, its wait for an earlier call included.
pub const CALL_DEADLINE: Duration = Duration::from_secs(30);
/// The longest reply line read. It holds the daemon's largest reply.
const MAX_LINE_BYTES: u64 = 128 * 1024;
const _: () = assert!(MAX_LINE_BYTES > REPLY_TOKENS as u64 * BYTES_PER_TOKEN as u64);

/// The assistant's token. It has no `Debug` or `Display`. Nothing prints it.
pub struct Token(String);

impl Token {
    /// The token in a variable's value. An empty value is no token.
    pub fn from_value(value: Option<String>) -> Option<Self> {
        value.filter(|value| !value.is_empty()).map(Self)
    }

    fn hello_line(&self) -> Vec<u8> {
        let hello = AssistHello {
            kind: HelloTag::Hello,
            token: self.0.clone(),
        };
        let mut line = serde_json::to_vec(&hello).unwrap_or_default();
        line.push(b'\n');
        line
    }
}

/// Sends tool calls to the daemon, one at a time.
pub struct Client {
    token: Option<Token>,
    socket: Option<PathBuf>,
    turn: Mutex<()>,
    deadline: Duration,
}

impl Client {
    pub fn new(token: Option<Token>, socket: Option<PathBuf>) -> Self {
        Self {
            token,
            socket,
            turn: Mutex::new(()),
            deadline: CALL_DEADLINE,
        }
    }

    /// A client for the socket in the data folder that `HOME` and
    /// `CHRONICLE_DATA_DIR` name, by the daemon's rule.
    pub fn from_env(token: Option<Token>) -> Self {
        let home = std::env::var_os("HOME").unwrap_or_default();
        let root = chronicle_ipc::data_root(
            Path::new(&home),
            std::env::var_os("CHRONICLE_DATA_DIR").as_deref(),
        );
        Self::new(token, root.ok().map(|root| root.join(SOCKET_NAME)))
    }

    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Sends `request` after the hello and returns the read's data.
    /// A request line over `assist.sock`'s line limit is refused without connecting.
    pub async fn read(&self, request: &AssistRequest) -> Result<ReadData, CallError> {
        let Some(token) = &self.token else {
            return Err(CallError::NoToken);
        };
        let Some(socket) = &self.socket else {
            return Err(CallError::NoDataFolder);
        };
        let mut line = serde_json::to_vec(request).map_err(|_| CallError::Failed)?;
        line.push(b'\n');
        if line.len() as u64 > ServerLimits::ASSIST.max_line {
            return Err(CallError::Daemon(AssistErrorCode::RequestTooLarge));
        }
        let trip = async {
            let _turn = self.turn.lock().await;
            exchange(socket, token, &line).await
        };
        tokio::time::timeout(self.deadline, trip)
            .await
            .unwrap_or(Err(CallError::TimedOut))
    }
}

async fn exchange(socket: &Path, token: &Token, line: &[u8]) -> Result<ReadData, CallError> {
    let stream = UnixStream::connect(socket)
        .await
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => CallError::NotRunning,
            _ => CallError::Failed,
        })?;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_half
        .write_all(&token.hello_line())
        .await
        .map_err(|_| CallError::Failed)?;
    match next_line(&mut reader).await? {
        AssistLine::HelloAck => {}
        AssistLine::Error(code) => return Err(CallError::Daemon(code)),
        AssistLine::Read(_) | AssistLine::Whoami => return Err(CallError::Failed),
    }
    write_half
        .write_all(line)
        .await
        .map_err(|_| CallError::Failed)?;
    match next_line(&mut reader).await? {
        AssistLine::Read(data) => Ok(data),
        AssistLine::Error(code) => Err(CallError::Daemon(code)),
        AssistLine::HelloAck | AssistLine::Whoami => Err(CallError::Failed),
    }
}

/// The next whole line, parsed. A line over the limit, an end of file or a
/// line of another kind is a failure.
async fn next_line(reader: &mut BufReader<OwnedReadHalf>) -> Result<AssistLine, CallError> {
    let mut line = Vec::new();
    let mut limited = (&mut *reader).take(MAX_LINE_BYTES);
    limited
        .read_until(b'\n', &mut line)
        .await
        .map_err(|_| CallError::Failed)?;
    if line.last() != Some(&b'\n') {
        return Err(CallError::Failed);
    }
    AssistLine::parse(&line).map_err(|_| CallError::Failed)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chronicle_ipc::assist::{AssistErrorCode, SearchRequest};
    use chronicle_ipc::{ReadQuery, SearchFilter};
    use serde_json::json;

    use super::*;
    use crate::fake::{FakeDaemon, error_reply, read_reply};

    const TOKEN: &str = "chra_client_test_token";

    fn token() -> Option<Token> {
        Token::from_value(Some(TOKEN.to_owned()))
    }

    fn search(offset: u32) -> AssistRequest {
        AssistRequest::Search(SearchRequest {
            query: ReadQuery::new("kettle"),
            from_ms: 1,
            to_ms: 2,
            filter: SearchFilter::All,
            limit: 20,
            offset,
            max_tokens: Some(crate::render::MAX_TOKENS),
        })
    }

    /// A search whose request line, newline included, is `bytes` long.
    fn search_line_of(bytes: usize) -> AssistRequest {
        let line_len = |request: &AssistRequest| serde_json::to_vec(request).unwrap().len() + 1;
        let AssistRequest::Search(mut sized) = search(0) else {
            unreachable!()
        };
        sized.query = ReadQuery::new("");
        let base = line_len(&AssistRequest::Search(sized.clone()));
        sized.query = ReadQuery::new("k".repeat(bytes - base));
        let request = AssistRequest::Search(sized);
        assert_eq!(line_len(&request), bytes);
        request
    }

    fn empty_read() -> String {
        read_reply(json!([]), (1, 2), json!({"kind": "search"}))
    }

    #[tokio::test]
    async fn a_read_sends_the_hello_then_the_request_and_returns_the_data() {
        let fake = FakeDaemon::start(TOKEN, Duration::ZERO, |_| empty_read());
        let client = Client::new(token(), Some(fake.socket()));
        let data = client.read(&search(0)).await.unwrap();
        assert!(data.items.is_empty());
        assert_eq!((data.covered.from_ms, data.covered.to_ms), (1, 2));
        let sent = fake.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["type"], "search");
        assert_eq!(sent[0]["max_tokens"], crate::render::MAX_TOKENS);
    }

    #[test]
    fn an_empty_or_missing_token_is_no_token() {
        assert!(Token::from_value(None).is_none());
        assert!(Token::from_value(Some(String::new())).is_none());
        assert!(Token::from_value(Some(TOKEN.to_owned())).is_some());
    }

    #[tokio::test]
    async fn without_a_token_nothing_connects() {
        let fake = FakeDaemon::start(TOKEN, Duration::ZERO, |_| empty_read());
        let client = Client::new(None, Some(fake.socket()));
        assert_eq!(
            client.read(&search(0)).await.unwrap_err(),
            CallError::NoToken
        );
        assert_eq!(fake.open_most(), 0);
    }

    #[tokio::test]
    async fn without_a_data_folder_the_call_says_so() {
        let client = Client::new(token(), None);
        assert_eq!(
            client.read(&search(0)).await.unwrap_err(),
            CallError::NoDataFolder
        );
    }

    #[tokio::test]
    async fn a_missing_socket_or_a_refused_connect_reads_as_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join(SOCKET_NAME);
        let missing = Client::new(token(), Some(socket.clone()));
        assert_eq!(
            missing.read(&search(0)).await.unwrap_err(),
            CallError::NotRunning
        );
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        assert!(socket.exists(), "the socket file stays without a listener");
        let refused = Client::new(token(), Some(socket));
        assert_eq!(
            refused.read(&search(0)).await.unwrap_err(),
            CallError::NotRunning
        );
    }

    #[tokio::test]
    async fn a_refused_hello_gives_the_daemons_code_and_sends_no_request() {
        let fake = FakeDaemon::start("chra_another_token", Duration::ZERO, |_| empty_read());
        let client = Client::new(token(), Some(fake.socket()));
        assert_eq!(
            client.read(&search(0)).await.unwrap_err(),
            CallError::Daemon(AssistErrorCode::Unauthorized)
        );
        assert!(fake.requests().is_empty());
    }

    #[tokio::test]
    async fn a_refused_request_gives_the_daemons_code() {
        let fake = FakeDaemon::start(TOKEN, Duration::ZERO, |_| error_reply("locked"));
        let client = Client::new(token(), Some(fake.socket()));
        assert_eq!(
            client.read(&search(0)).await.unwrap_err(),
            CallError::Daemon(AssistErrorCode::Locked)
        );
    }

    #[tokio::test]
    async fn a_reply_that_is_not_a_read_or_an_error_is_a_failure() {
        let answers = [
            "not json",
            r#"{"type":"hello","ok":true}"#,
            r#"{"type":"read","ok":true}"#,
            "",
        ];
        for answer in answers {
            let fake = FakeDaemon::start(TOKEN, Duration::ZERO, move |_| answer.to_owned());
            let client = Client::new(token(), Some(fake.socket()));
            assert_eq!(
                client.read(&search(0)).await.unwrap_err(),
                CallError::Failed,
                "{answer:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_slow_answer_runs_out_of_time() {
        let fake = FakeDaemon::start(TOKEN, Duration::from_secs(5), |_| empty_read());
        let client =
            Client::new(token(), Some(fake.socket())).with_deadline(Duration::from_millis(100));
        assert_eq!(
            client.read(&search(0)).await.unwrap_err(),
            CallError::TimedOut
        );
    }

    #[tokio::test]
    async fn a_call_after_a_timed_out_one_takes_its_turn_and_gets_its_own_reply() {
        let fake = FakeDaemon::start_with_delays(
            TOKEN,
            |request| match request["offset"].as_u64() {
                Some(0) => Duration::from_secs(5),
                _ => Duration::ZERO,
            },
            |request| {
                let offset = request["offset"].as_i64().unwrap();
                read_reply(json!([]), (offset, offset + 1), json!({"kind": "search"}))
            },
        );
        let mut client =
            Client::new(token(), Some(fake.socket())).with_deadline(Duration::from_millis(200));
        assert_eq!(
            client.read(&search(0)).await.unwrap_err(),
            CallError::TimedOut
        );
        client.deadline = Duration::from_secs(10);
        let data = client.read(&search(1)).await.unwrap();
        assert_eq!((data.covered.from_ms, data.covered.to_ms), (1, 2));
        let offsets: Vec<_> = fake
            .requests()
            .iter()
            .map(|r| r["offset"].clone())
            .collect();
        assert_eq!(offsets, [json!(0), json!(1)]);
    }

    /// An error reply line for `locked` that is `bytes` long, newline included.
    fn error_line_of(bytes: usize) -> String {
        let base = error_reply("locked").len() - "stub".len() + 1;
        let line = json!({
            "type": "error",
            "ok": false,
            "code": "locked",
            "message": "m".repeat(bytes - base),
        })
        .to_string();
        assert_eq!(line.len() + 1, bytes);
        line
    }

    #[tokio::test]
    async fn a_reply_line_over_the_limit_is_refused() {
        let limit = usize::try_from(MAX_LINE_BYTES).unwrap();
        for (bytes, expected) in [
            (limit, CallError::Daemon(AssistErrorCode::Locked)),
            (limit + 1, CallError::Failed),
        ] {
            let line = error_line_of(bytes);
            let fake = FakeDaemon::start(TOKEN, Duration::ZERO, move |_| line.clone());
            let client = Client::new(token(), Some(fake.socket()));
            assert_eq!(
                client.read(&search(0)).await.unwrap_err(),
                expected,
                "{bytes}"
            );
        }
    }

    #[tokio::test]
    async fn calls_take_turns_in_order_over_one_connection_each() {
        let fake = FakeDaemon::start(TOKEN, Duration::from_millis(50), |_| empty_read());
        let client = Arc::new(Client::new(token(), Some(fake.socket())));
        let calls: Vec<_> = (0..5)
            .map(|offset| {
                let client = Arc::clone(&client);
                tokio::spawn(async move { client.read(&search(offset)).await })
            })
            .collect();
        for call in calls {
            assert!(call.await.unwrap().is_ok());
        }
        let offsets: Vec<_> = fake
            .requests()
            .iter()
            .map(|r| r["offset"].clone())
            .collect();
        assert_eq!(offsets, [0, 1, 2, 3, 4].map(|o| json!(o)));
        assert_eq!(fake.open_most(), 1, "one connection at a time");
    }

    #[tokio::test]
    async fn a_call_waiting_its_turn_counts_the_wait_toward_its_deadline() {
        let fake = FakeDaemon::start(TOKEN, Duration::from_millis(200), |_| empty_read());
        let client = Arc::new(
            Client::new(token(), Some(fake.socket())).with_deadline(Duration::from_millis(300)),
        );
        let first = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.read(&search(0)).await }
        });
        let second = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.read(&search(1)).await }
        });
        assert!(first.await.unwrap().is_ok());
        assert_eq!(second.await.unwrap().unwrap_err(), CallError::TimedOut);
    }

    #[tokio::test]
    async fn a_request_line_over_the_sockets_limit_is_refused_without_connecting() {
        let limit = chronicle_ipc::ServerLimits::ASSIST.max_line as usize;
        let fake = FakeDaemon::start(TOKEN, Duration::ZERO, |_| empty_read());
        let client = Client::new(token(), Some(fake.socket()));
        assert_eq!(
            client.read(&search_line_of(limit + 1)).await.unwrap_err(),
            CallError::Daemon(AssistErrorCode::RequestTooLarge)
        );
        assert_eq!(fake.open_most(), 0);
        assert!(client.read(&search_line_of(limit)).await.is_ok());
        assert_eq!(fake.requests().len(), 1);
    }
}
