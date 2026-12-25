import Testing
@testable import ChronicleUI

@Suite("Look-back clock", .watchdog)
struct LookbackClockTests {
    @Test func aStoppedClockHoldsItsPosition() {
        let clock = LookbackClock(positionMs: 1_000)
        #expect(clock.position(at: .seconds(50)) == 1_000)
    }

    @Test func aRunningClockFollowsUptime() {
        var clock = LookbackClock(positionMs: 1_000)
        clock.start(at: .seconds(10))
        #expect(clock.position(at: .milliseconds(10_250)) == 1_250)
        clock.start(at: .seconds(20))
        #expect(clock.position(at: .seconds(21)) == 12_000)
    }

    @Test func stoppingKeepsThePositionReached() {
        var clock = LookbackClock(positionMs: 0)
        clock.start(at: .zero)
        clock.stop(at: .seconds(3))
        #expect(clock.position(at: .seconds(9)) == 3_000)
        #expect(!clock.isRunning)
    }

    @Test func aMoveKeepsTheClockRunning() {
        var clock = LookbackClock(positionMs: 0)
        clock.start(at: .zero)
        clock.move(to: 60_000, at: .seconds(5))
        #expect(clock.position(at: .seconds(6)) == 61_000)
    }

    @Test func theRateScalesUptime() {
        var clock = LookbackClock(positionMs: 0, rate: 2)
        clock.start(at: .zero)
        #expect(clock.position(at: .seconds(3)) == 6_000)
    }

    @Test func aMoveLeavesAStoppedClockStopped() {
        var clock = LookbackClock(positionMs: 0)
        clock.move(to: 60_000, at: .seconds(5))
        #expect(!clock.isRunning)
        #expect(clock.position(at: .seconds(9)) == 60_000)
    }

    @Test func anEarlierUptimeDoesNotRunItBackward() {
        var clock = LookbackClock(positionMs: 1_000)
        clock.start(at: .seconds(10))
        #expect(clock.position(at: .seconds(9)) == 1_000)
    }

    @Test func aRealClockTimeKeepsItsMilliseconds() {
        var clock = LookbackClock(positionMs: 1_800_000_000_001)
        clock.start(at: .zero)
        #expect(clock.position(at: .microseconds(1_600)) == 1_800_000_000_003)
    }
}
