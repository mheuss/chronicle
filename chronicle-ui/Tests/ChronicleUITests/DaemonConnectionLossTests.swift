import Testing
import Foundation
import Darwin
@testable import ChronicleUI

@MainActor
@Suite("DaemonConnection pipeline loss", .serialized, .timeLimit(.minutes(1)), .watchdog)
struct DaemonConnectionLossTests {
    static let suiteName = "dev.heuss.chronicle.tests.DaemonConnectionLoss"

    enum Counter: String, CaseIterable, Sendable { case framesFailed, ocrDropped }

    nonisolated static func reply(uptime: UInt64, counter: Counter, value: UInt64) -> String {
        let failed = counter == .framesFailed ? value : 0
        let dropped = counter == .ocrDropped ? value : 0
        return #"{"type":"status","ok":true,"data":{"uptime_secs":\#(uptime),"version":"0.0.1","capture":{"state":"running","active_displays":1,"frames_captured":0,"frames_dropped":0,"frames_processed":0,"frames_failed":\#(failed),"paused":false},"ocr":{"enqueued":0,"dropped":\#(dropped)}}}"#
    }

    func makeBackground() -> BackgroundService {
        let defaults = UserDefaults(suiteName: Self.suiteName)!
        defaults.removePersistentDomain(forName: Self.suiteName)
        return BackgroundService(
            agent: FakeLoginService("agent", log: CallLog()),
            mainApp: FakeLoginService("app", log: CallLog()),
            defaults: defaults, fingerprint: "fp", isInApplicationsFolder: true)
    }

    @Test(arguments: Counter.allCases)
    func climbingCounterShowsLosingData(counter: Counter) async throws {
        let background = makeBackground()
        let log = FactoryLog()
        let conn = DaemonConnection(connectionFactory: {
            let fd = try log.make()
            #expect(setNoSigPipe(fd))
            let serverFD = log.pairs.last!.serverFD
            log.track(blockingServer {
                defer { Darwin.close(serverFD) }
                var n: UInt64 = 0
                while readLineSync(from: serverFD) != nil {
                    let line = Self.reply(uptime: n * 60, counter: counter, value: n)
                    n += 1
                    guard writeAll(line + "\n", to: serverFD) else { return }
                }
            })
            return fd
        }, heartbeatInterval: .milliseconds(20))
        conn.connect()
        await waitUntil(ticks: 500) { conn.availability(background: background) == .losingData }
        #expect(conn.availability(background: background) == .losingData)
        let expected: LossPipeline = counter == .framesFailed ? .screenshotSave : .screenshotText
        #expect(Set(conn.pipelineLoss.losing.keys) == [expected])
        conn.disconnect()
        await log.awaitServers()
    }

    @Test(arguments: Counter.allCases)
    func statusWithoutBlocksRaisesNothing(counter: Counter) async throws {
        let log = FactoryLog()
        let conn = DaemonConnection(connectionFactory: {
            let fd = try log.make()
            #expect(setNoSigPipe(fd))
            let serverFD = log.pairs.last!.serverFD
            log.track(blockingServer {
                defer { Darwin.close(serverFD) }
                var n: UInt64 = 0
                while readLineSync(from: serverFD) != nil {
                    // No blocks at uptime 0, then the counter under test reads
                    // 1000, 1001 and 1002 in buckets 1 to 3, and that last reading
                    // repeats. Reading the missing block as 0 would make 0 to 1000
                    // a third rise and raise.
                    let k = min(n, 3)
                    let line = k == 0
                        ? #"{"type":"status","ok":true,"data":{"uptime_secs":0,"version":"0.0.1"}}"#
                        : Self.reply(uptime: k * 60, counter: counter, value: 999 + k)
                    n += 1
                    guard writeAll(line + "\n", to: serverFD) else { return }
                }
            })
            return fd
        }, heartbeatInterval: .milliseconds(20))
        conn.connect()
        let reached = await waitUntil(ticks: 500) { (conn.currentStatus?.data.uptimeSecs ?? 0) >= 180 }
        #expect(reached)
        #expect(conn.pipelineLoss.losing.isEmpty)
        conn.disconnect()
        await log.awaitServers()
    }

    @Test func reconnectStartsFromABaseline() async throws {
        let background = makeBackground()
        let log = FactoryLog()
        let dropFirst = TestSwitch()
        let conn = DaemonConnection(connectionFactory: {
            let fd = try log.make()
            #expect(setNoSigPipe(fd))
            let serverFD = log.pairs.last!.serverFD
            let isFirst = log.count == 1
            log.track(blockingServer {
                defer { Darwin.close(serverFD) }
                var n: UInt64 = 0
                while readLineSync(from: serverFD) != nil {
                    if isFirst && dropFirst.isOn { return }
                    // The first server climbs to 4 and then repeats that reading,
                    // so its window never ages out. The second always answers 5 at
                    // uptime 6000, a rise that only the connection reset turns into
                    // a baseline. Its uptime never moves, so its window never clears.
                    let k = min(n, 4)
                    let line = isFirst
                        ? Self.reply(uptime: k * 60, counter: .framesFailed, value: k)
                        : Self.reply(uptime: 6_000, counter: .framesFailed, value: 5)
                    n += 1
                    guard writeAll(line + "\n", to: serverFD) else { return }
                }
            })
            return fd
        }, heartbeatInterval: .milliseconds(20))
        conn.connect()
        await waitUntil(ticks: 500) { conn.availability(background: background) == .losingData }
        #expect(conn.availability(background: background) == .losingData)
        dropFirst.turnOn()
        let closed = await waitUntil(ticks: 500) { conn.state != .connected }
        #expect(closed)
        #expect(conn.pipelineLoss.losing.isEmpty)
        let reconnected = await waitUntil(ticks: 500) {
            log.count == 2 && (conn.currentStatus?.data.uptimeSecs ?? 0) >= 6_000
        }
        #expect(reconnected)
        #expect(conn.availability(background: background) == .capturing)
        #expect(conn.pipelineLoss.losing.isEmpty)
        conn.disconnect()
        await log.awaitServers()
    }
}
