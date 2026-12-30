# Domain: IPC

**Status:** Decided 2026-09-18, revised 2026-09-21, revised 2026-10-05, revised 2026-11-21, revised 2026-12-30
**Owns:** The daemon–UI wire — the request and response vocabulary, the value types carried on it, the socket transport at both ends, the dispatch that turns a request into a response and gathers what it reports, and the rules that keep the two sides talking across a version gap. It also owns finding the data folder both sides use. It owns the MCP helper and its times too. The helper is an assistant's side of `assist.sock`.
**Code:** `chronicle-daemon/crates/ipc/src/lib.rs`, `chronicle-daemon/crates/ipc/src/retention.rs`, `chronicle-daemon/crates/ipc/src/server.rs`, `chronicle-daemon/crates/ipc/src/assist.rs`, `chronicle-daemon/crates/ipc/src/data_root.rs`, `chronicle-daemon/crates/mcp/src/lib.rs`, `chronicle-daemon/crates/mcp/src/main.rs`, `chronicle-daemon/crates/mcp/src/time.rs`, `chronicle-daemon/crates/mcp/src/client.rs`, `chronicle-daemon/crates/mcp/src/errors.rs`, `chronicle-daemon/crates/mcp/src/fake.rs`, `chronicle-daemon/crates/mcp/src/render.rs`, `chronicle-daemon/crates/mcp/src/tools.rs`, `chronicle-daemon/src/ipc_handler.rs`, `chronicle-daemon/src/media_presence.rs`, `chronicle-daemon/src/peer_auth.rs`, `chronicle-daemon/src/assist/mod.rs`, `chronicle-daemon/src/assist/token.rs`, `chronicle-daemon/src/assist/clock.rs`, `chronicle-daemon/src/assist/registry.rs`, `chronicle-daemon/src/assist/protocol.rs`, `chronicle-daemon/src/assist/socket.rs`, `chronicle-daemon/src/assist/layer.rs`, `chronicle-daemon/src/assist/reads.rs`, `chronicle-daemon/src/assist/stub.rs`, `chronicle-ui/Sources/ChronicleUI/DaemonConnection.swift`, `chronicle-ui/Sources/ChronicleUI/ConnectionSession.swift`, `chronicle-ui/Sources/ChronicleUI/DataRoot.swift`, `chronicle-ui/Sources/ChronicleUI/AssistantWire.swift`

## Boundary

- inside: declaring the request and response vocabulary both processes serialize against — `chronicle-daemon/crates/ipc/src/lib.rs` — `Request`
- inside: accepting connections on the Unix socket, framing newline-delimited JSON, and bounding a request line — `chronicle-daemon/crates/ipc/src/server.rs` — `IpcServer`
- inside: the daemon-side gate that writes the per-run secret next to the socket and checks the one a connection presents — `chronicle-daemon/src/peer_auth.rs` — `ContainerSecretAuthenticator`
- inside: declaring the assistant socket's hello, requests, replies and error codes, and each code's fixed message — `chronicle-daemon/crates/ipc/src/assist.rs` — `AssistErrorCode`
- inside: resolving Chronicle's data folder from `HOME` and `CHRONICLE_DATA_DIR`, and the app group ID that names it — `chronicle-daemon/crates/ipc/src/data_root.rs` — `data_root`
- inside: grouping the MCP helper's modules — `chronicle-daemon/crates/mcp/src/lib.rs` — `time`
- inside: the MCP helper's entry point. It takes the token from `CHRONICLE_ASSIST_TOKEN`, removes it from the environment and serves MCP over stdio — `chronicle-daemon/crates/mcp/src/main.rs` — `TOKEN_VAR`
- inside: reading and writing the MCP helper's ISO 8601 times in the Mac's zone at each call — `chronicle-daemon/crates/mcp/src/time.rs` — `Zone`
- inside: the MCP helper's side of `assist.sock`. It sends the token hello and one request per call, and reads one reply. Calls run one at a time — `chronicle-daemon/crates/mcp/src/client.rs` — `Client`
- inside: the fixed sentences the MCP helper gives an assistant when a call fails — `chronicle-daemon/crates/mcp/src/errors.rs` — `CallError`
- inside: a stand-in `assist.sock`, built only into the MCP helper's tests — `chronicle-daemon/crates/mcp/src/fake.rs` — `FakeDaemon`
- inside: the JSON an assistant gets for a read, with everything captured under `recorded` — `chronicle-daemon/crates/mcp/src/render.rs` — `render`
- inside: the MCP helper's server and its two tools, the checks on their arguments and the `assist.sock` request each sends — `chronicle-daemon/crates/mcp/src/tools.rs` — `Server`
- inside: grouping the assistant socket's daemon modules — `chronicle-daemon/src/assist/mod.rs` — `token`
- inside: making assistant tokens, hashing a presented token with SHA-256, and checking assistant names, in types whose debug output hides them — `chronicle-daemon/src/assist/token.rs` — `Token`
- inside: the wall clock the assistant list reads for expiry and for the start of the local day — `chronicle-daemon/src/assist/clock.rs` — `Clock`
- inside: holding the assistant list in memory by token hash. It also owns the lock for every change to assistants and the read log — `chronicle-daemon/src/assist/registry.rs` — `Registry`
- inside: judging the token hello on the assistant socket and answering its requests — `chronicle-daemon/src/assist/protocol.rs` — `AssistProtocol`
- inside: opening the assistant socket while the list holds an assistant and closing it when the list empties — `chronicle-daemon/src/assist/socket.rs` — `AssistSocket`
- inside: the scope an assistant read runs in and the one slot reads share. It also owns the reply encoder, the token count and the commit that logs a read before its reply is sent — `chronicle-daemon/src/assist/layer.rs` — `Layer`
- inside: running the assistant's search and read_text reads through the scoped store — `chronicle-daemon/src/assist/reads.rs` — `SearchRead`
- inside: a stand-in read with a set answer, built only into tests of the assistant read path — `chronicle-daemon/src/assist/stub.rs` — `StubRead`
- inside: the trait a daemon-side handler implements to answer a request — `chronicle-daemon/crates/ipc/src/lib.rs` — `RequestHandler`
- inside: dispatching each request variant against the daemon's runtime and shaping the response — `chronicle-daemon/src/ipc_handler.rs` — `DaemonHandler`
- inside: converting a domain's own type into the wire shape at the daemon boundary — `chronicle-daemon/src/ipc_handler.rs` — `search_hit_from_storage`
- inside: deciding whether a media file behind a row is genuinely gone, read-only, to fill a counter on the status response — `chronicle-daemon/src/media_presence.rs` — `media_is_absent`
- inside: the client's socket lifecycle, reconnect loop, and per-connection reader — `chronicle-ui/Sources/ChronicleUI/ConnectionSession.swift` — `ConnectionSession`
- inside: the client's request methods and its independently declared restatement of the same vocabulary — `chronicle-ui/Sources/ChronicleUI/DaemonConnection.swift` — `DaemonConnection`
- inside: decoding an enum value this client does not recognise without failing the response — `chronicle-ui/Sources/ChronicleUI/DaemonConnection.swift` — `DaemonErrorCode`
- inside: absorbed from the `ipc-compat` candidate on 2026-09-18 — keeping the two sides able to talk across a version gap: additive fields optional on the decoder, unknown enum values degraded rather than thrown, and a tagged payload read only under the tag that carries it — `chronicle-ui/Sources/ChronicleUI/DaemonConnection.swift` — `Retention`
- inside: absorbed from the `ipc-compat` candidate on 2026-09-18 — what a configured retention value means, what an invalid one means, and the single bound every entry point validates against — `chronicle-daemon/crates/ipc/src/retention.rs` — `classify`
- outside: the work a response reports on, and the types each domain declares for its own use — `chronicle-daemon/crates/storage/src/models.rs` — `StorageStatus`
- outside: constructing the handler, opening the channels it sends on, and starting and stopping the server — `chronicle-daemon/src/main.rs` — `run`
- outside: the view layer that calls the client and renders what it returns — `chronicle-ui/Sources/ChronicleUI/MenuBarIcon.swift` — `MenuBarIcon`
- outside: what a wire value means to the person reading it on screen — `chronicle-ui/Sources/ChronicleUI/RetentionCopy.swift` — `RetentionCopy`

**Placement test:** Does the file declare the wire vocabulary, move bytes across the socket at either end, or turn a request into a response? Producing the data a response carries belongs to the domain that produces it.
**Document comparison:** differs — `docs/use-cases/INDEX.md:12` names no `IPC` domain at all and gives `ipc-compat` the whole of `chronicle-daemon/crates/ipc/` and `chronicle-ui/Sources/ChronicleUI/`. Row 13 merged here on 2026-09-18. So the first of those two trees is now this domain. The second still spans this domain and row 14.

## Owned Files

- chronicle-daemon/crates/ipc/src/assist.rs
- chronicle-daemon/crates/ipc/src/data_root.rs
- chronicle-daemon/crates/ipc/src/lib.rs
- chronicle-daemon/crates/ipc/src/retention.rs
- chronicle-daemon/crates/ipc/src/server.rs
- chronicle-daemon/crates/mcp/src/client.rs
- chronicle-daemon/crates/mcp/src/errors.rs
- chronicle-daemon/crates/mcp/src/fake.rs
- chronicle-daemon/crates/mcp/src/lib.rs
- chronicle-daemon/crates/mcp/src/main.rs
- chronicle-daemon/crates/mcp/src/render.rs
- chronicle-daemon/crates/mcp/src/time.rs
- chronicle-daemon/crates/mcp/src/tools.rs
- chronicle-daemon/src/assist/clock.rs
- chronicle-daemon/src/assist/layer.rs
- chronicle-daemon/src/assist/mod.rs
- chronicle-daemon/src/assist/protocol.rs
- chronicle-daemon/src/assist/reads.rs
- chronicle-daemon/src/assist/registry.rs
- chronicle-daemon/src/assist/socket.rs
- chronicle-daemon/src/assist/stub.rs
- chronicle-daemon/src/assist/token.rs
- chronicle-daemon/src/ipc_handler.rs
- chronicle-daemon/src/media_presence.rs
- chronicle-daemon/src/peer_auth.rs
- chronicle-ui/Sources/ChronicleUI/AssistantWire.swift
- chronicle-ui/Sources/ChronicleUI/ConnectionSession.swift
- chronicle-ui/Sources/ChronicleUI/DaemonConnection.swift
- chronicle-ui/Sources/ChronicleUI/DataRoot.swift

## Depends On

- storage — `chronicle-daemon/src/ipc_handler.rs` — `Storage`
- pipeline — `chronicle-daemon/src/ipc_handler.rs` — `PipelineCounters`
- pipeline — `chronicle-daemon/src/ipc_handler.rs` — `BackfillStatus`
- transcription — `chronicle-daemon/src/ipc_handler.rs` — `TranscriptionStatusCell`
- capture — `chronicle-daemon/src/ipc_handler.rs` — `EngineState`
- audio — `chronicle-daemon/src/ipc_handler.rs` — `MicToggleOutcome`
- permissions — `chronicle-daemon/src/ipc_handler.rs` — `PermissionRead`
- power — `chronicle-daemon/src/assist/protocol.rs` — `LockReading`

## Depended On By

- pipeline — `chronicle-daemon/src/main.rs` — `IpcServer`
- pipeline — the backfill phase and the speed record use the wire types — `chronicle-daemon/src/pipeline/backfill.rs` — `BackfillState`
- pipeline — `chronicle-daemon/src/pipeline/counters.rs` — `TranscriptionSpeed`
- capture — `chronicle-daemon/src/mic_gate.rs` — `map_outcome`
- capture — `chronicle-daemon/src/permission_gate.rs` — `MicState`
- capture — through this crate's re-export of `tokio_util`'s type at `crates/ipc/src/lib.rs:960`, not the wire — `chronicle-daemon/src/permission_monitor.rs` — `CancellationToken`
- storage — `chronicle-daemon/crates/storage/src/lib.rs` — `Retention`
- background-work — through this crate's re-export of `tokio_util`'s type at `crates/ipc/src/lib.rs:960`, not the wire — `chronicle-daemon/src/retention_task.rs` — `CancellationToken`
- background-work — the read-log prune holds the assistant list's write lock and drops pruned assistants from it — `chronicle-daemon/src/retention_task.rs` — `Registry`
- transcription — `chronicle-daemon/src/provisioning.rs` — `TranscriptionStats`
- UI — `chronicle-ui/Sources/ChronicleUI/ChronicleApp.swift` — `DaemonConnection`

## Seams

- SEAM-permission-wire — permissions — permissions owns the grant vocabulary and IPC owns what the UI is told. Grant states cross the wire in Status's `permissions` block as `PermissionState`. Only `wire_permission` maps a `PermissionRead` to one. Status's capture state reports `permission_denied` while `sr_denied` is set, unless capture is paused. A microphone start the gate refused still replies `permission_denied`, and Status then reports `off`. — owner: permissions — `chronicle-daemon/crates/ipc/src/lib.rs` — `MicState`
- SEAM-storage-status-wire — storage — `models.rs` declares `StorageStatus` and this domain declares `StorageStats` independently, neither importing the other, and this domain converts between them at `src/ipc_handler.rs`; storage decides what a status can report — owner: storage — `chronicle-daemon/crates/ipc/src/lib.rs` — `StorageStats`
- SEAM-transcription-wire — transcription — transcription converts its own state into this domain's independently declared `TranscriptionState`, `TranscriptionStats` and `ModelEntry`, and decides which provisioning states exist — owner: transcription — `chronicle-daemon/crates/ipc/src/lib.rs` — `TranscriptionStats`
- SEAM-daemon-connection-api — UI — the view layer holds one `DaemonConnection`, calls its request methods and reads its published state, and never touches the socket; this domain decides the method surface and the error vocabulary, UI decides what it renders — owner: IPC — `chronicle-ui/Sources/ChronicleUI/DaemonConnection.swift` — `DaemonConnection`

## How The Existing Documents Saw This

| Document | Said | Verdict |
|---|---|---|
| `docs/project-description.md:34` | "JSON-over-Unix-domain-socket. Newline-delimited JSON request/response." | accurate — still the protocol |
| `docs/project-description.md:152` | The socket is at `~/Library/Application Support/Rewind/rewind.sock` | wrong — since CHR-169 both sides put `ipc.sock` in the app group container `~/Library/Group Containers/7TJEE2YF4G.chronicle`, or in `CHRONICLE_DATA_DIR` when it is set. The daemon builds the path in `checked_socket_path` in `src/main.rs`, and the UI in `DaemonConnection.socketPath` through `DataRoot.resolve`. Pre-existing Rewind-era drift already recorded in `.claude/audit/documentation-drift.md:52` |
| `docs/guides/chronicle-daemon.md`, Overview and Workspace Crates | "The current IPC surface is status-only" | was wrong — CHR-50 corrected the guide, which now lists the kinds of request. Recorded earlier in `docs/audits/2026-04-06-system-health-audit.md:90-95` |
| `docs/guides/chronicle-daemon.md`, "What depends on the daemon" | The UI "does not depend on the daemon as a library — only on the IPC protocol" | accurate — and it is why this domain owns both ends |
| `docs/guides/chronicle-daemon.md`, "Diagnosing a Microphone" | A second daemon exits on `chronicle.lock`, before it opens the database | accurate — since CHR-45 the guard is `instance_lock`, outside this domain. The socket probe in `IpcServer::start` still refuses a second listener. It runs after `Storage::open` |
| `docs/use-cases/INDEX.md:12` | Gives `ipc-compat` the code locations `chronicle-daemon/crates/ipc/` and `chronicle-ui/Sources/ChronicleUI/` | wrong as a grouping — those two trees span this domain, row 13 and row 14. Already covered by CHR-151, which re-scoped that column as a whole |
| `docs/use-cases/pipeline.md:21-22` | Shutdown stops the IPC server first, awaiting socket-file cleanup | accurate — the ordering is `pipeline`'s, the `shutdown` it calls is this domain's |
| `docs/decisions/015-shared-value-types-live-in-the-ipc-crate.md:19, 73-74` | `chronicle-ipc` is a leaf crate and keeping it a leaf is load-bearing | accurate — its `Cargo.toml` names no workspace crate, and the crate's source names none. The arrow it describes is recorded here as storage depending on this domain |
| `docs/decisions/015-shared-value-types-live-in-the-ipc-crate.md:38, 68, 84` | A value type both a domain crate and the wire need lives in `chronicle-ipc`; `MAX_RETENTION_DAYS` moved here from `chronicle-storage` | accurate — and it is why the merged `ipc-compat` candidate's one remaining file sits in this crate rather than in `storage` |
| `docs/use-cases/ipc-compat.md` | Five solutions for daemon/UI version skew | accurate as patterns, and split between this domain and UI — three name `DaemonConnection.swift` and `ConnectionSession.swift`, which this domain owns; two name `TranscriptionAlertState.swift` and `TranscriptionBannerCopy.swift`, which UI owns. None names `crates/ipc/src/retention.rs`, the file the candidate had left |
| `docs/use-cases/ipc-compat.md:54` | Names CHR-77 as the formal policy for degrading unknown wire enum values | accurate — CHR-77 is Backlog, and the rule is applied ad hoc in five hand-written decoders in `DaemonConnection.swift` |
| `docs/decisions/014-daemon-initiated-ipc-nudges.md` | Events reach "a connection that sent `subscribe`" | stale as a description of the code — `grep -rni 'subscribe'` over `chronicle-daemon/src`, `chronicle-daemon/crates` and `chronicle-ui/Sources` returns nothing in production source. The client half exists in `ConnectionSession.swift`; the daemon half is CHR-93, Todo |
| `.claude/audit/api-contracts.md:3-8` | Scopes the IPC contract to `crates/ipc/src/lib.rs`, `server.rs`, `ipc_handler.rs` and `DaemonConnection.swift` | accurate — four of this domain's seven files, and the closest existing statement of this boundary |
| `.claude/audit/dry-violations.md:76` | `DaemonConnection.swift` mirrors the Rust wire types, and that duplication "is currently the wire contract itself" rather than a defect | accurate — this domain owns both sides of the mirror, which is what makes the duplication a contract rather than a copy |
| `.claude/audit/architecture-design.md:86` | `ipc` is a leaf crate with `chronicle-daemon` as the orchestration root | accurate of the crate, incomplete as a description of this domain — `ipc_handler.rs` sits in the root package and names five workspace crates |

`ipc_handler.rs` carries two reasons to change: a 226-line match on the seven
`Request` variants at `:304-529`, and 203 lines of daemon runtime wiring at
`:84-125` and `:127-287` that only `main.rs` constructs. That wiring is three
`mpsc` channels to `run()`'s event loop, two readiness atomics, three reply
timeouts. `DaemonConnection.swift` splits the same way at its own
`// MARK: - Protocol Types` divider on line 478. The class runs `:10-476`. The
25 wire types run `:480-830`. Both are recorded as offshoots. The map
records who owns the file today, not who should.

`media_presence.rs` appears in row 4's Roots. `audio` did not claim it. The
revision pass placed it here on 2026-09-18. Its only production caller is
`count_media_presence` in `ipc_handler.rs`. It exists to fill the `media_absent` counter on the
status response. It reads the filesystem and changes nothing. So it crosses no
boundary that `storage` owns.

## Offshoots Filed

- CHR-56 — `ipc_handler.rs` mixes protocol dispatch with daemon runtime wiring; labelled `needs-domain` with the measurement added as a comment rather than a duplicate ticket
- CHR-154 — `DaemonConnection.swift` holds the transport class and the 25 wire types in one file
- CHR-155 — this crate's bare re-export of `tokio_util`'s `CancellationToken` at `crates/ipc/src/lib.rs:960` is the daemon's only path to the type. So the map shows a background-work dependency on IPC that is a build artifact rather than a protocol edge
