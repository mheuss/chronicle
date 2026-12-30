import Foundation
import Darwin

/// One connection's descriptor, reader, and waiting callers.
///
/// Created `live`, leaves `live` exactly once, ends `finished`. Two edges reach
/// `closing` — `close()`, and the reader exiting on its own, which is the more
/// common one — and the descriptor is released only once nothing holds it.
@MainActor
final class ConnectionSession {
    enum State { case live, closing, finished }

    let fd: Int32
    let maxResponseSize: Int

    private(set) var state: State = .live
    private(set) var terminalError: Error?

    private var readerStarted = false
    private var readerExited = false
    private var writesInFlight = 0

    private var finishedWaiters: [Int: CheckedContinuation<Void, Never>] = [:]
    private var nextWaiterID = 0

    /// The reserved `type` value marking a daemon-initiated message. CHR-93
    /// ships the Rust side and the test that the two agree.
    nonisolated static let eventDiscriminator = "event"

    /// Daemon-initiated lines. Single-consumer: two callers each making an
    /// iterator would steal elements from one another.
    let eventLines: AsyncStream<String>
    private let eventContinuation: AsyncStream<String>.Continuation
    private var readerTask: Task<Void, Never>?
    private var waiters: [CheckedContinuation<String, Error>] = []
    /// True while a caller waits. False as soon as its reply is delivered,
    /// which is before that caller resumes.
    var isAwaitingReply: Bool { !waiters.isEmpty }
    private var lastWrite: Task<Void, Never>?

    private let io: IO

    #if DEBUG
    private(set) var shutdownCountForTesting = 0
    private(set) var descriptorCloseCountForTesting = 0
    private(set) var eventsYieldedForTesting = 0
    private(set) var droppedResponsesForTesting = 0
    var finishedWaiterCountForTesting: Int { finishedWaiters.count }
    var waiterCountForTesting: Int { waiters.count }
    var writesInFlightForTesting: Int { writesInFlight }
    /// The threads that ran blocking reads and writes, oldest first.
    var ioThreadsForTesting: [Thread] { io.threads.all }
    #endif

    init(fd: Int32, maxResponseSize: Int) {
        self.fd = fd
        self.maxResponseSize = maxResponseSize
        self.io = IO(fd: fd, reader: LineReader(fd: fd, maxLength: maxResponseSize))
        // Bounded: nothing on this branch consumes the stream, so an unbounded
        // buffer would grow for the life of the connection.
        let (stream, continuation) = AsyncStream<String>.makeStream(
            bufferingPolicy: .bufferingNewest(16)
        )
        self.eventLines = stream
        self.eventContinuation = continuation
    }

    /// Start reading.
    ///
    /// The reader parks in a blocking `read` that cancellation cannot
    /// interrupt, and it holds `self` strongly. `close()` is the only thing
    /// that stops it — releasing the last reference instead strands a thread
    /// on a descriptor nothing will close.
    func start() {
        guard !readerStarted, state == .live else { return }
        readerStarted = true
        readerTask = Task { [self] in
            while true {
                do {
                    let line = try await io.readLine()
                    guard state == .live else {
                        // Every waiter was already resumed when the state left
                        // `.live`, so this line has no destination. Logged
                        // without its body: a response can carry an FTS5
                        // snippet of the user's screen.
                        NSLog("ChronicleUI: dropping a line read during teardown")
                        break
                    }
                    deliver(line)
                } catch {
                    readerDidExit(with: error)
                    return
                }
            }
            readerDidExit(with: nil)
        }
    }

    /// Send one line and wait for its response.
    ///
    /// The waiter is registered before the write, so a response cannot arrive
    /// with nowhere to go. Writes are chained because two write loops on one
    /// stream socket interleave payloads and, since `waiters` is ordered by
    /// registration, hand callers each other's responses — silently, as the
    /// protocol carries no correlation id. Cancellation is ignored, as in
    /// `start()`: the write goes out regardless, so dropping the waiter would
    /// misalign every response after it.
    func send(_ line: String) async throws -> String {
        guard state == .live else { throw IPCError.notConnected }
        return try await withCheckedThrowingContinuation { cont in
            waiters.append(cont)
            // A count, not a flag: a queued write still holds the descriptor,
            // and a flag would let the first completion clear it while the
            // next one is still to come.
            writesInFlight += 1
            let previousWrite = lastWrite
            let write = Task { [self] in
                _ = await previousWrite?.value
                // close() may have landed between the registration above and
                // this task's turn. It calls shutdown() synchronously, so the
                // write would fail anyway — but resting on another method's
                // statement order is not the same as saying so.
                guard state == .live else {
                    writesInFlight -= 1
                    closeIfDone()
                    return
                }
                do {
                    try await io.write(line)
                } catch {
                    fail(error)
                }
                writesInFlight -= 1
                closeIfDone()
            }
            lastWrite = write
        }
    }

    private func readerDidExit(with error: Error?) {
        readerExited = true
        if state == .live {
            state = .closing
            let cause = terminalError ?? error ?? IPCError.connectionClosed
            terminalError = cause
            shutdownDescriptor()
            resumeAllWaiters(with: cause)
        }
        closeIfDone()
    }

    private func deliver(_ line: String) {
        if Self.isDaemonInitiated(line) {
            // The buffer is bounded, so a yield can be refused. Counting the
            // attempt rather than the result would let a test assert on events
            // that never reached a consumer.
            switch eventContinuation.yield(line) {
            case .enqueued:
                #if DEBUG
                eventsYieldedForTesting += 1
                #endif
            case .dropped:
                NSLog("ChronicleUI: event stream full, dropping an event")
            case .terminated:
                NSLog("ChronicleUI: event stream already finished, dropping an event")
            @unknown default:
                NSLog("ChronicleUI: event not enqueued, dropping it")
            }
            return
        }
        guard !waiters.isEmpty else {
            // Never the line itself: a response can carry an FTS5 snippet of
            // the user's screen.
            NSLog("ChronicleUI: dropping unsolicited response line")
            #if DEBUG
            droppedResponsesForTesting += 1
            #endif
            return
        }
        waiters.removeFirst().resume(returning: line)
    }

    /// True when the line's TOP-LEVEL `type` is the reserved event value.
    ///
    /// This must stay a structural parse. `SearchHit.snippet` carries arbitrary
    /// OCR text, so a legitimate response can contain the characters
    /// `"type":"event"` inside a string value, and a substring match would send
    /// that response to the event stream and hang its caller.
    nonisolated static func isDaemonInitiated(_ line: String) -> Bool {
        guard let data = line.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data),
              let dict = object as? [String: Any],
              let type = dict["type"] as? String
        else { return false }
        return type == eventDiscriminator
    }

    /// Tear the connection down. Wakes the reader with an end of file rather
    /// than closing the descriptor — per design AD-3 the last user closes it.
    func close() {
        guard state == .live else { return }
        state = .closing
        let cause = terminalError ?? IPCError.notConnected
        terminalError = cause
        if !readerStarted { readerExited = true }
        shutdownDescriptor()
        resumeAllWaiters(with: cause)
        closeIfDone()
    }

    /// Record a terminal cause, then tear down. The first cause wins, so a
    /// caller learns why its connection died rather than a flat `notConnected`.
    func fail(_ error: Error) {
        terminalError = terminalError ?? error
        close()
    }

    /// Wait for `finished`.
    ///
    /// Latched, so a completion landing before registration is not missed, and
    /// cancellation-aware so it cannot become the unresumed continuation that
    /// hangs a task group. Nothing may suspend between installing the handler
    /// and `finishedWaiters[id] = cont`: an `await` there hangs this call
    /// forever, and the suite's time limit cannot convert that into a failure.
    func waitUntilFinished() async {
        if state == .finished { return }
        let id = nextWaiterID
        nextWaiterID += 1
        await withTaskCancellationHandler {
            await withCheckedContinuation { cont in
                if state == .finished {
                    cont.resume()
                    return
                }
                finishedWaiters[id] = cont
            }
        } onCancel: {
            Task { @MainActor in
                // Removing by id is what makes this safe: it takes only its own
                // entry, so a later real finish cannot resume it a second time.
                if let cont = self.finishedWaiters.removeValue(forKey: id) {
                    cont.resume()
                }
            }
        }
    }

    /// Transition to `finished` once nothing holds the descriptor.
    private func closeIfDone() {
        guard state == .closing, readerExited, writesInFlight == 0 else { return }
        state = .finished
        Darwin.close(fd)
        #if DEBUG
        descriptorCloseCountForTesting += 1
        #endif
        finishStream()
        let pendingFinished = finishedWaiters
        finishedWaiters.removeAll()
        for (_, cont) in pendingFinished { cont.resume() }
    }

    /// The only `shutdown` call site, so the DEBUG counter cannot drift from it.
    private func shutdownDescriptor() {
        shutdown(fd, SHUT_RDWR)
        #if DEBUG
        shutdownCountForTesting += 1
        #endif
    }

    private func finishStream() {
        eventContinuation.finish()
    }

    private func resumeAllWaiters(with error: Error) {
        let pending = waiters
        waiters.removeAll()
        for cont in pending { cont.resume(throwing: error) }
    }

    #if DEBUG
    // Test seams. `readerExited` is what closeIfDone() consults before closing
    // the descriptor, so a caller that sets it while a thread is parked in
    // read() closes the fd early and hands its number to the next socketpair —
    // the AD-3 hazard. The second close is harmless; the early one is not.
    // Production never touches these: start() and readerDidExit() own the flags.
    func markReaderStartedForTesting() { readerStarted = true }
    func markReaderExitedForTesting() { readerExited = true }
    func closeIfDoneForTesting() { closeIfDone() }
    #endif

    /// Raw socket I/O for this session.
    private struct IO: Sendable {
        let fd: Int32
        let reader: LineReader
        #if DEBUG
        let threads = ThreadLog()
        #endif

        /// Runs one blocking call on a thread of its own, which ends when the
        /// call returns. Not `DispatchQueue.global()`: its pool stops growing
        /// at a limit, and once parked reads fill it, a queued read or write
        /// waits for a thread that may never come.
        private func onOwnThread<T: Sendable>(
            named name: String, _ body: @escaping @Sendable () throws -> T
        ) async throws -> T {
            #if DEBUG
            let threads = self.threads
            #endif
            return try await withCheckedThrowingContinuation { (cont: CheckedContinuation<T, Error>) in
                let thread = Thread {
                    #if DEBUG
                    threads.record(Thread.current)
                    #endif
                    cont.resume(with: Result { try body() })
                }
                thread.name = name
                // The main actor waits on every reply.
                thread.qualityOfService = .userInitiated
                thread.start()
            }
        }

        func write(_ string: String) async throws {
            let fd = self.fd
            try await onOwnThread(named: "chronicle.ipc.write") {
                let data = Array(string.utf8)
                try data.withUnsafeBytes { rawBuffer in
                    var offset = 0
                    while offset < rawBuffer.count {
                        let written = Darwin.write(
                            fd,
                            rawBuffer.baseAddress! + offset,
                            rawBuffer.count - offset
                        )
                        if written < 0 {
                            if errno == EINTR { continue }
                            throw IPCError.writeFailed(errno: errno)
                        }
                        if written == 0 {
                            // POSIX write should not return 0 on non-zero count for a
                            // stream socket; treat it as a broken connection rather than
                            // an infinite loop.
                            throw IPCError.writeFailed(errno: errno)
                        }
                        offset += written
                    }
                }
            }
        }

        func readLine() async throws -> String {
            let reader = self.reader
            return try await onOwnThread(named: "chronicle.ipc.read") { try reader.next() }
        }
    }

    #if DEBUG
    /// Keeps the last 64, so a debug app reading for hours doesn't grow it
    /// without end. `@unchecked Sendable`: every access holds `lock`.
    final class ThreadLog: @unchecked Sendable {
        private let lock = NSLock()
        private var threads: [Thread] = []
        func record(_ thread: Thread) {
            lock.withLock {
                if threads.count == 64 { threads.removeFirst() }
                threads.append(thread)
            }
        }
        var all: [Thread] { lock.withLock { threads } }
    }
    #endif
}

/// Splits a socket's bytes into lines. A read for each byte took 115 ms for 512 KB.
/// `@unchecked Sendable`: the reader task waits for each line, so `next` never overlaps.
final class LineReader: @unchecked Sendable {
    private let fd: Int32
    private let maxLength: Int
    /// Bytes read and not returned yet. They can hold the start of a later line.
    private var pending: [UInt8] = []
    private var chunk = [UInt8](repeating: 0, count: 64 * 1024)

    init(fd: Int32, maxLength: Int) {
        self.fd = fd
        self.maxLength = maxLength
    }

    /// The next line, without its newline. Blocks the thread until it is whole.
    func next() throws -> String {
        var searched = 0
        while true {
            if let end = pending[searched...].firstIndex(of: UInt8(ascii: "\n")) {
                guard end <= maxLength else { throw IPCError.responseTooLarge }
                let line = String(bytes: pending[..<end], encoding: .utf8)
                pending.removeFirst(end + 1)
                guard let line else { throw IPCError.invalidUTF8 }
                return line
            }
            guard pending.count <= maxLength else { throw IPCError.responseTooLarge }
            searched = pending.count
            let count = Darwin.read(fd, &chunk, chunk.count)
            if count < 0 {
                if errno == EINTR { continue }
                throw IPCError.readFailed(errno: errno)
            }
            if count == 0 { throw IPCError.connectionClosed }
            pending.append(contentsOf: chunk[..<count])
        }
    }
}
