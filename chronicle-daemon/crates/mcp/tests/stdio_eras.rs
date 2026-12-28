//! Runs the built helper over stdio in both MCP protocol eras, against a
//! stand-in `assist.sock` in a temporary folder.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TOKEN: &str = "chra_stdio_eras_token_0123456789";

/// Claude Code 2.1.358's first request, as a logging server received it.
const DISCOVER: &str = r#"{"jsonrpc":"2.0","id":"server-discover-probe-1","method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"claude-code","title":"Claude Code","version":"2.1.358","description":"Anthropic's agentic coding tool","websiteUrl":"https://claude.com/claude-code"},"io.modelcontextprotocol/clientCapabilities":{"roots":{"listChanged":true},"elicitation":{"form":{},"url":{}},"extensions":{"io.modelcontextprotocol/tasks":{}}}}}}"#;

/// The per-request metadata of the 2026-07-28 era.
fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "stdio-eras-test", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {}
    })
}

/// An empty search reply, as the daemon writes it.
const EMPTY_SEARCH: &str = r#"{"type":"read","ok":true,"data":{"items":[],"covered":{"from_ms":0,"to_ms":1},"rest":{"kind":"search"},"not_ready":{"pictures":0,"sound":0},"sources":"all"}}"#;

/// A stand-in daemon that takes `TOKEN` and answers every request with
/// `answer`. It reports each connection.
fn fake_daemon(dir: &Path, answer: &'static str) -> mpsc::Receiver<()> {
    let listener = UnixListener::bind(dir.join("assist.sock")).unwrap();
    let (connected, connections) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let _ = connected.send(());
            let mut writer = stream.try_clone().unwrap();
            let mut lines = BufReader::new(stream).lines();
            let Some(Ok(hello)) = lines.next() else {
                continue;
            };
            let hello: Value = serde_json::from_str(&hello).unwrap_or_default();
            if hello["token"] != TOKEN {
                let _ = writer.write_all(b"{\"type\":\"error\",\"ok\":false,\"code\":\"unauthorized\",\"message\":\"x\"}\n");
                continue;
            }
            let _ = writer.write_all(b"{\"type\":\"hello\",\"ok\":true}\n");
            let _ = lines.next();
            let _ = writer.write_all(answer.as_bytes());
            let _ = writer.write_all(b"\n");
        }
    });
    connections
}

struct Helper {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<Value>,
    /// Ends with an error for a stdout line that isn't a JSON-RPC message.
    reader: JoinHandle<Result<(), String>>,
}

impl Helper {
    #[allow(
        clippy::disallowed_methods,
        reason = "launches the helper from a test process"
    )]
    fn start(data_dir: &Path, token: Option<&str>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_chronicle-mcp"));
        command
            .env("CHRONICLE_DATA_DIR", data_dir)
            .env_remove("CHRONICLE_ASSIST_TOKEN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(token) = token {
            command.env("CHRONICLE_ASSIST_TOKEN", token);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, replies) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.map_err(|error| format!("reading stdout: {error}"))?;
                let value = serde_json::from_str::<Value>(&line)
                    .ok()
                    .filter(|value| {
                        value["jsonrpc"] == "2.0"
                            && (value.get("id").is_some() || value.get("method").is_some())
                    })
                    .ok_or_else(|| format!("stdout line that isn't a JSON-RPC message: {line}"))?;
                if sender.send(value).is_err() {
                    return Ok(());
                }
            }
            Ok(())
        });
        Self {
            child,
            stdin,
            replies,
            reader,
        }
    }

    fn send(&mut self, message: &str) {
        self.stdin.write_all(message.as_bytes()).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();
    }

    /// The reply to request `id`. Lines without that id are skipped.
    fn reply(&self, id: &Value) -> Value {
        loop {
            let value = match self.replies.recv_timeout(Duration::from_secs(10)) {
                Ok(value) => value,
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!(
                    "stdout ended, or held a line that isn't JSON-RPC, before the reply to {id}"
                ),
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("no reply to {id} within 10 s"),
            };
            if &value["id"] == id {
                return value;
            }
        }
    }

    /// Closes stdin, waits up to 10 s for the helper to exit with success,
    /// checks that all of stdout was JSON-RPC, and returns its stderr.
    fn finish(self) -> String {
        let Self {
            mut child,
            stdin,
            reader,
            ..
        } = self;
        drop(stdin);
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the helper didn't exit within 10 s");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        if let Err(error) = reader.join().expect("the stdout reader didn't panic") {
            panic!("{error}");
        }
        assert!(
            status.success(),
            "the helper exited with {status}: {stderr}"
        );
        stderr
    }
}

/// Checks a `tools/call` reply for a search result, with no token in it.
fn assert_search_result(reply: &Value) {
    let result = &reply["result"];
    assert_ne!(result["isError"], true, "{reply}");
    assert!(result.get("structuredContent").is_none(), "{reply}");
    let text = result["content"][0]["text"].as_str().expect("a text block");
    let body: Value = serde_json::from_str(text).unwrap();
    assert!(body["matches"].is_array(), "{body}");
    assert!(!reply.to_string().contains(TOKEN));
}

fn tool_names(reply: &Value) -> Vec<String> {
    reply["result"]["tools"]
        .as_array()
        .expect("a tool list")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

fn search_call(id: u32, with_meta: bool) -> String {
    let mut params = json!({"name": "search", "arguments": {
        "query": "kettle", "from": "2026-12-28T09:00:00Z", "to": "2026-12-28T10:00:00Z"}});
    if with_meta {
        params["_meta"] = meta();
    }
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params}).to_string()
}

#[test]
fn the_2026_07_28_era_discovers_lists_and_calls() {
    let dir = tempfile::tempdir().unwrap();
    let _connections = fake_daemon(dir.path(), EMPTY_SEARCH);
    let mut helper = Helper::start(dir.path(), Some(TOKEN));
    helper.send(DISCOVER);
    let discover = helper.reply(&json!("server-discover-probe-1"));
    let versions = discover["result"]["supportedVersions"]
        .as_array()
        .expect("supported versions");
    assert!(versions.contains(&json!("2026-07-28")), "{discover}");
    assert!(versions.contains(&json!("2025-11-25")), "{discover}");
    let instructions = discover["result"]["instructions"]
        .as_str()
        .unwrap_or_default();
    assert!(instructions.contains("recorded"), "{discover}");
    let list =
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {"_meta": meta()}});
    helper.send(&list.to_string());
    let tools = helper.reply(&json!(2));
    assert_eq!(tools["result"]["resultType"], "complete", "{tools}");
    assert_eq!(tool_names(&tools), ["search", "read_around"]);
    for tool in tools["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["annotations"]["readOnlyHint"], true, "{tool}");
        assert_eq!(tool["annotations"]["openWorldHint"], true, "{tool}");
    }
    helper.send(&search_call(3, true));
    let found = helper.reply(&json!(3));
    assert_eq!(found["result"]["resultType"], "complete", "{found}");
    assert_search_result(&found);
    let stderr = helper.finish();
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn the_2025_11_25_era_initializes_lists_and_calls() {
    let dir = tempfile::tempdir().unwrap();
    let _connections = fake_daemon(dir.path(), EMPTY_SEARCH);
    let mut helper = Helper::start(dir.path(), Some(TOKEN));
    let initialize = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": {"name": "stdio-eras-test", "version": "0"}}});
    helper.send(&initialize.to_string());
    let ready = helper.reply(&json!(0));
    assert_eq!(ready["result"]["protocolVersion"], "2025-11-25", "{ready}");
    let instructions = ready["result"]["instructions"].as_str().unwrap_or_default();
    assert!(instructions.contains("recorded"), "{ready}");
    helper.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    helper.send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#);
    let tools = helper.reply(&json!(1));
    assert_eq!(tool_names(&tools), ["search", "read_around"]);
    for tool in tools["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["annotations"]["readOnlyHint"], true, "{tool}");
        assert_eq!(tool["annotations"]["openWorldHint"], true, "{tool}");
    }
    helper.send(&search_call(2, false));
    assert_search_result(&helper.reply(&json!(2)));
    let unknown = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
        "name": "write", "arguments": {}}});
    helper.send(&unknown.to_string());
    let refused = helper.reply(&json!(3));
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    let stderr = helper.finish();
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn a_helper_started_without_a_token_returns_no_data() {
    let dir = tempfile::tempdir().unwrap();
    let connections = fake_daemon(dir.path(), EMPTY_SEARCH);
    let mut helper = Helper::start(dir.path(), None);
    let initialize = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": {"name": "stdio-eras-test", "version": "0"}}});
    helper.send(&initialize.to_string());
    helper.reply(&json!(0));
    helper.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    helper.send(&search_call(1, false));
    let reply = helper.reply(&json!(1));
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("No Chronicle token"), "{text}");
    let stderr = helper.finish();
    assert!(stderr.is_empty(), "{stderr}");
    assert!(
        connections.try_recv().is_err(),
        "the helper never connected"
    );
}

#[test]
fn failed_calls_leave_stderr_empty() {
    let refused = tempfile::tempdir().unwrap();
    let _refusing = fake_daemon(
        refused.path(),
        r#"{"type":"error","ok":false,"code":"locked","message":"x"}"#,
    );
    let garbled = tempfile::tempdir().unwrap();
    let _garbling = fake_daemon(garbled.path(), "not json");
    let missing = tempfile::tempdir().unwrap();
    for dir in [refused.path(), garbled.path(), missing.path()] {
        let mut helper = Helper::start(dir, Some(TOKEN));
        let initialize = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "stdio-eras-test", "version": "0"}}});
        helper.send(&initialize.to_string());
        helper.reply(&json!(0));
        helper.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        helper.send(&search_call(1, false));
        let reply = helper.reply(&json!(1));
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(!reply.to_string().contains(TOKEN), "{reply}");
        let stderr = helper.finish();
        assert!(stderr.is_empty(), "{stderr}");
    }
}
