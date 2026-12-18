import Foundation
import Darwin

// MARK: - Socket test helpers

/// Writes all `bytes` to `fd`, looping in case of partial writes.
@discardableResult
func writeAll(_ bytes: [UInt8], to fd: Int32) -> Bool {
    var offset = 0
    while offset < bytes.count {
        let n = bytes.withUnsafeBufferPointer { buf -> Int in
            Darwin.write(fd, buf.baseAddress!.advanced(by: offset), bytes.count - offset)
        }
        if n <= 0 { return false }
        offset += n
    }
    return true
}

@discardableResult
func writeAll(_ string: String, to fd: Int32) -> Bool {
    writeAll(Array(string.utf8), to: fd)
}

/// Reads bytes from `fd` until LF (0x0A) or `maxBytes`. Returns the payload
/// without the trailing LF, or nil on a read error — including the
/// `SO_RCVTIMEO` expiry `SocketPairHelper` sets — so a caller cannot mistake a
/// truncated line for a whole one. An orderly EOF still yields what arrived.
func readLineSync(from fd: Int32, maxBytes: Int = 64 * 1024) -> [UInt8]? {
    var buffer: [UInt8] = []
    var byte: UInt8 = 0
    while buffer.count < maxBytes {
        let n = Darwin.read(fd, &byte, 1)
        if n < 0 && errno == EINTR { continue }
        if n < 0 { return nil }
        if n == 0 { return buffer.isEmpty ? nil : buffer }
        if byte == 0x0A { return buffer }
        buffer.append(byte)
    }
    return nil   // hit maxBytes with no LF: not a whole line
}

/// Reads one newline-delimited request from `fd`, then writes `response`
/// followed by LF. Closes neither side.
/// Answers only if a request actually arrived. Replying anyway would hand the
/// client an unsolicited line its waiter is already registered for, so a test
/// whose code under test never wrote a request would pass on that reply.
func respondToOneRequest(on fd: Int32, with response: String) {
    guard readLineSync(from: fd) != nil else { return }
    writeAll(response + "\n", to: fd)
}

/// Sets `fd` to non-blocking mode. Used in the FIFO probe.
@discardableResult
func setNonBlocking(_ fd: Int32) -> Bool {
    let flags = fcntl(fd, F_GETFL, 0)
    if flags < 0 { return false }
    return fcntl(fd, F_SETFL, flags | O_NONBLOCK) == 0
}

/// Sets `SO_NOSIGPIPE` on `fd`, so a write to a shut-down or closed peer
/// returns `EPIPE` instead of killing the test process. Production sets this in
/// `connectToDaemonSocket`; a session built straight on a `socketpair` needs it
/// applied by hand.
@discardableResult
func setNoSigPipe(_ fd: Int32) -> Bool {
    var on: Int32 = 1
    return setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size)) == 0
}

/// Bounds every blocking `read` on `fd`, so a test whose bytes never arrive
/// fails on its assertion instead of parking a thread for the whole run.
@discardableResult
func setReceiveTimeout(_ fd: Int32, seconds: Int32) -> Bool {
    var tv = timeval(tv_sec: Int(seconds), tv_usec: 0)
    return setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size)) == 0
}

/// Runs a blocking socket-server body off the Swift concurrency cooperative
/// pool, returning a `Task` so callers can still `await` it.
///
/// Running `body()` inside a task instead — detached or not — parks its
/// blocking syscall on the cooperative pool, which is about as wide as the core
/// count. Enough blocked servers deadlock the runtime outright, including the
/// MainActor work that would have unblocked them. `DispatchQueue.global()`
/// grows, but stops at a limit. Each `ConnectionSession` reader already parks
/// one of its threads, so a server gets a thread of its own.
func blockingServer<T: Sendable>(_ body: @escaping @Sendable () -> T) -> Task<T, Never> {
    Task {
        await withCheckedContinuation { (cont: CheckedContinuation<T, Never>) in
            Thread.detachNewThread { cont.resume(returning: body()) }
        }
    }
}

/// Runs a blocking, possibly-throwing client call off the cooperative pool on
/// its own thread, and awaits the result. A test body must never call a
/// blocking function (`performHandshake`, `connectAndHandshake`) directly: that
/// parks a cooperative-pool thread and can starve the server tasks and other
/// tests. See docs/development/swiftui-concurrency.md.
func blockingCall<T: Sendable>(_ body: @escaping @Sendable () throws -> T) async throws -> T {
    try await withCheckedThrowingContinuation { (cont: CheckedContinuation<T, any Error>) in
        Thread.detachNewThread { cont.resume(with: Result { try body() }) }
    }
}

/// Binds and listens a Unix stream socket at `path`. Returns the listener fd,
/// or nil on failure. The caller closes it.
func makeUnixListener(at path: String) -> Int32? {
    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    guard fd >= 0 else { return nil }
    var addr = sockaddr_un()
    addr.sun_family = sa_family_t(AF_UNIX)
    let pathBytes = path.utf8CString
    guard pathBytes.count <= MemoryLayout.size(ofValue: addr.sun_path) else {
        Darwin.close(fd)
        return nil
    }
    withUnsafeMutablePointer(to: &addr.sun_path) { ptr in
        ptr.withMemoryRebound(to: CChar.self, capacity: pathBytes.count) { dest in
            pathBytes.withUnsafeBufferPointer { src in
                _ = memcpy(dest, src.baseAddress!, src.count)
            }
        }
    }
    let bound = withUnsafePointer(to: &addr) { ptr in
        ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sp in
            Darwin.bind(fd, sp, socklen_t(MemoryLayout<sockaddr_un>.size))
        }
    }
    guard bound == 0, Darwin.listen(fd, 1) == 0 else {
        Darwin.close(fd)
        return nil
    }
    return fd
}

/// Accepts one connection on `listener`. Returns the accepted fd, negative on error.
func acceptOne(_ listener: Int32) -> Int32 {
    Darwin.accept(listener, nil, nil)
}

/// Polls every 10 ms until `condition` holds, the task is cancelled, or
/// `ticks` × 10 ms of wall time has passed. Returns whether it held, so a
/// caller can write `#expect(await waitUntil { … })`.
///
/// A fixed sleep is a guess about how fast the reader drains under a loaded
/// parallel suite, and it guesses wrong often enough to flake. This converts
/// that into a bounded wait, so a genuine regression still fails the caller's
/// assertion rather than passing on a lucky schedule.
@MainActor @discardableResult
func waitUntil(ticks: Int = 1_000, _ condition: @MainActor () -> Bool) async -> Bool {
    let deadline = ContinuousClock.now + .milliseconds(10 * ticks)
    while !condition() && ContinuousClock.now < deadline && !Task.isCancelled {
        try? await Task.sleep(for: .milliseconds(10))
    }
    return condition()
}

/// Answers requests on `fd` until the client goes, then closes it. `reply`
/// returns nil to leave a request unanswered.
func scriptedServer(
    on fd: Int32, reply: @escaping @Sendable (String) -> String?
) -> Task<Void, Never> {
    setReceiveTimeout(fd, seconds: 30)
    return blockingServer {
        defer { Darwin.close(fd) }
        while let bytes = readLineSync(from: fd) {
            guard let answer = reply(String(decoding: bytes, as: UTF8.self)) else { continue }
            guard writeAll(answer + "\n", to: fd) else { return }
        }
    }
}
