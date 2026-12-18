import Testing
import Darwin
@testable import ChronicleUI

@MainActor
@Suite("waitUntil", .timeLimit(.minutes(1)), .watchdog)
struct WaitUntilTests {
    @MainActor final class Calls { var count = 0 }

    @Test("waitUntil stops at its deadline, however long each check takes")
    func waitUntilStopsAtTheDeadline() async {
        let calls = Calls()
        let held = await waitUntil(ticks: 10) {
            calls.count += 1
            usleep(100_000)
            return false
        }
        #expect(!held)
        #expect(calls.count == 2, "a count of sleeps runs past the 100 ms deadline")
    }

    @Test("waitUntil stops when its task is cancelled")
    func waitUntilStopsWhenCancelled() async {
        let calls = Calls()
        let task = Task { await waitUntil(ticks: 1_000) { calls.count += 1; return false } }
        task.cancel()
        #expect(!(await task.value))
        #expect(calls.count <= 2, "a cancelled wait keeps polling")
    }
}
