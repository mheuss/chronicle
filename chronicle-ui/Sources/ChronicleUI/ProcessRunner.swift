#if CHRONICLE_ASSISTANTS
import Foundation

struct ProcessOutcome: Equatable, Sendable {
    enum End: Equatable, Sendable { case exited(Int32), timedOut, couldNotStart }
    let end: End
    let stdout: Data
    let stderr: Data
}

protocol ProcessRunning: Sendable {
    func run(_ executable: URL, arguments: [String], stdin: Data, deadline: Duration) async -> ProcessOutcome
    func terminateAll()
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

    /// Kills every running child at once. Refuses new ones from then on.
    func terminateAll() {
        lock.lock(); stopped = true; let children = Array(running.values); lock.unlock()
        for child in children { kill(child.processIdentifier, SIGKILL) }
    }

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
        let out = CappedBuffer(cap: Self.outputCap), err = CappedBuffer(cap: Self.outputCap)
        outPipe.fileHandleForReading.readabilityHandler = { out.append($0.availableData) }
        errPipe.fileHandleForReading.readabilityHandler = { err.append($0.availableData) }
        let exited = DispatchSemaphore(value: 0)
        process.terminationHandler = { _ in exited.signal() }
        do { try process.run() } catch {
            outPipe.fileHandleForReading.readabilityHandler = nil
            errPipe.fileHandleForReading.readabilityHandler = nil
            return ProcessOutcome(end: .couldNotStart, stdout: Data(), stderr: Data())
        }
        lock.lock()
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
        // A grandchild can hold the pipe open, and keep writing. Don't wait for EOF: read until the
        // pipe is empty, and at most one cap's worth, since the buffer keeps no more.
        for (pipe, buffer) in [(outPipe, out), (errPipe, err)] {
            pipe.fileHandleForReading.readabilityHandler = nil
            let fd = pipe.fileHandleForReading.fileDescriptor
            _ = fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK)
            var chunk = [UInt8](repeating: 0, count: 65_536)
            var drained = 0
            while drained < Self.outputCap {
                let n = read(fd, &chunk, chunk.count)
                if n <= 0 { break }
                drained += n
                buffer.append(Data(chunk[0..<n]))
            }
        }
        let terminatedByUs = process.terminationReason == .uncaughtSignal
        let end: ProcessOutcome.End = timedOut || terminatedByUs ? .timedOut : .exited(process.terminationStatus)
        return ProcessOutcome(end: end, stdout: out.data, stderr: err.data)
    }
}

/// Keeps at most `cap` bytes and drops the rest. A chatty child can't fill memory.
private final class CappedBuffer: @unchecked Sendable {
    private let lock = NSLock()
    private var bytes = Data()
    private let cap: Int
    init(cap: Int) { self.cap = cap }
    func append(_ more: Data) {
        lock.lock(); defer { lock.unlock() }
        let room = cap - bytes.count
        if room > 0 { bytes.append(more.prefix(room)) }
    }
    var data: Data { lock.lock(); defer { lock.unlock() }; return bytes }
}
#endif
