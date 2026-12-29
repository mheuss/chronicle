#if CHRONICLE_ASSISTANTS
import Foundation
import os

struct ProcessOutcome: Equatable, Sendable {
    enum End: Equatable, Sendable { case exited(Int32), timedOut, couldNotStart }
    let end: End
    let stdout: Data
    let stderr: Data
}

protocol ProcessRunning: Sendable {
    func run(_ executable: URL, arguments: [String], stdin: Data, deadline: Duration) async -> ProcessOutcome
    func terminateAll()
    /// Takes new children again after `terminateAll()`, for a quit that didn't happen.
    func reopen()
}

/// Runs a child on its own thread, outside the cooperative pool. The token's variable never reaches it.
final class ProcessRunner: ProcessRunning, @unchecked Sendable {
    static let outputCap = 65_536
    static let strippedVariables = [ClientServerEntry.tokenVariable]

    private let lock = NSLock()
    private var running: [Int32: Process] = [:]
    private let baseEnvironment: [String: String]

    init(environment: [String: String] = ProcessInfo.processInfo.environment) {
        var env = environment
        for name in Self.strippedVariables { env[name] = nil }
        baseEnvironment = env
    }

    private var stopped = false

    /// Kills every running child at once. Refuses new ones until `reopen()`.
    func terminateAll() {
        lock.lock(); stopped = true; let children = Array(running.values); lock.unlock()
        for child in children { kill(child.processIdentifier, SIGKILL) }
    }

    func reopen() { lock.withLock { stopped = false } }

    func run(_ executable: URL, arguments: [String], stdin: Data, deadline: Duration) async -> ProcessOutcome {
        if lock.withLock({ stopped }) { return ProcessOutcome(end: .timedOut, stdout: Data(), stderr: Data()) }
        return await withCheckedContinuation { (c: CheckedContinuation<ProcessOutcome, Never>) in
            let thread = Thread { c.resume(returning: self.runBlocking(executable, arguments, stdin, deadline)) }
            thread.start()
        }
    }

    private func runBlocking(_ executable: URL, _ arguments: [String], _ input: Data, _ deadline: Duration) -> ProcessOutcome {
        let process = Process()
        process.executableURL = executable
        process.arguments = arguments
        process.environment = baseEnvironment
        let inPipe = Pipe(), outPipe = Pipe(), errPipe = Pipe()
        process.standardInput = inPipe
        process.standardOutput = outPipe
        process.standardError = errPipe
        _ = fcntl(inPipe.fileHandleForWriting.fileDescriptor, F_SETNOSIGPIPE, 1)
        let out = PipeCollector(outPipe.fileHandleForReading, cap: Self.outputCap)
        let err = PipeCollector(errPipe.fileHandleForReading, cap: Self.outputCap)
        let exited = DispatchSemaphore(value: 0)
        process.terminationHandler = { [weak self] child in
            // Drop the child as soon as we hear it ended, so terminateAll can't signal it after. Foundation
            // reaps it a moment before this runs, so a kill in that gap stays possible, and harmless unless
            // the pid is reused within it.
            self?.lock.withLock { self?.running[child.processIdentifier] = nil }
            exited.signal()
        }
        // Hold the lock across the start and the insert, so the termination handler's removal comes after the insert.
        lock.lock()
        // terminateAll can run between run()'s early check and this lock.
        if stopped {
            lock.unlock()
            _ = out.finish()
            _ = err.finish()
            return ProcessOutcome(end: .timedOut, stdout: Data(), stderr: Data())
        }
        do { try process.run() } catch {
            lock.unlock()
            _ = out.finish()
            _ = err.finish()
            return ProcessOutcome(end: .couldNotStart, stdout: Data(), stderr: Data())
        }
        running[process.processIdentifier] = process
        let lateStop = stopped
        lock.unlock()
        if lateStop { kill(process.processIdentifier, SIGKILL) }
        // The stdin write runs on its own thread. A child that never reads can't hold it past the deadline.
        let writer = inPipe.fileHandleForWriting
        Thread {
            try? writer.write(contentsOf: input)
            try? writer.close()
        }.start()
        let seconds = Double(deadline.components.seconds) + Double(deadline.components.attoseconds) / 1e18
        var timedOut = false
        if exited.wait(timeout: .now() + seconds) == .timedOut {
            timedOut = true
            process.terminate()
            if exited.wait(timeout: .now() + 1) == .timedOut {
                kill(process.processIdentifier, SIGKILL)
                exited.wait()
            }
        }
        lock.lock(); running[process.processIdentifier] = nil; lock.unlock()
        let stdout = out.finish(), stderr = err.finish()
        // A child ended by any signal, ours or its own crash, reports as timed out: the caller can't trust what it did.
        let killedBySignal = process.terminationReason == .uncaughtSignal
        let end: ProcessOutcome.End = timedOut || killedBySignal ? .timedOut : .exited(process.terminationStatus)
        return ProcessOutcome(end: end, stdout: stdout, stderr: stderr)
    }
}

/// Reads one pipe into at most `cap` bytes. The handler and `finish` read under one lock, so they never
/// interleave, and a handler that runs after `finish` reads nothing. Reads are raw and non-blocking:
/// `availableData` raises on an empty non-blocking pipe.
final class PipeCollector: @unchecked Sendable {
    private let lock = NSLock()
    private let handle: FileHandle
    private var bytes = Data()
    private var done = false
    private let cap: Int
    #if DEBUG
    static let pumpsForTesting = OSAllocatedUnfairLock(initialState: 0)
    #endif

    init(_ handle: FileHandle, cap: Int) {
        self.handle = handle
        self.cap = cap
        let fd = handle.fileDescriptor
        _ = fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK)
        handle.readabilityHandler = { [weak self] _ in self?.pump() }
    }

    private func pump() {
        lock.lock(); defer { lock.unlock() }
        guard !done else { return }
        #if DEBUG
        Self.pumpsForTesting.withLock { $0 += 1 }
        #endif
        // One cap's worth at a time, so the lock is never held for long. The handler fires again while data remains.
        // EOF: stop the handler, which Darwin would otherwise fire again and again.
        if readAvailable(limit: cap) { handle.readabilityHandler = nil }
    }

    /// Stops reading and returns what was read. A grandchild can hold the pipe open and keep writing, so this
    /// doesn't wait for EOF: it reads what is there, at most one cap's worth.
    func finish() -> Data {
        lock.lock(); defer { lock.unlock() }
        if !done {
            done = true
            handle.readabilityHandler = nil
            _ = readAvailable(limit: cap)
        }
        return bytes
    }

    /// Reads until the pipe is empty or `limit` bytes. True at EOF.
    private func readAvailable(limit: Int) -> Bool {
        var chunk = [UInt8](repeating: 0, count: 65_536)
        var total = 0
        while total < limit {
            let n = read(handle.fileDescriptor, &chunk, chunk.count)
            if n == 0 { return true }
            if n < 0 { return false }
            total += n
            let room = cap - bytes.count
            if room > 0 { bytes.append(contentsOf: chunk[0..<min(n, room)]) }
        }
        return false
    }
}
#endif
