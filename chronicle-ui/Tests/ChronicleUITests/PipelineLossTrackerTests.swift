import Testing
@testable import ChronicleUI

@Suite("Pipeline loss tracker", .watchdog)
struct PipelineLossTrackerTests {
    typealias T = PipelineLossTracker.Transition

    /// Feeds one reading and returns its transitions.
    @discardableResult
    func feed(_ t: inout PipelineLossTracker, _ uptime: UInt64,
              save: UInt64? = nil, text: UInt64? = nil) -> [T] {
        var counters: [LossPipeline: UInt64] = [:]
        if let save { counters[.screenshotSave] = save }
        if let text { counters[.screenshotText] = text }
        return t.record(uptimeSecs: uptime, counters: counters)
    }

    /// Baseline at 0, then rises in buckets 0, 1 and 2. Raised on the last one.
    func raised(save: Bool = true, text: Bool = false) -> PipelineLossTracker {
        var t = PipelineLossTracker()
        feed(&t, 0, save: save ? 0 : nil, text: text ? 0 : nil)
        feed(&t, 30, save: save ? 1 : nil, text: text ? 1 : nil)
        feed(&t, 90, save: save ? 2 : nil, text: text ? 2 : nil)
        feed(&t, 150, save: save ? 3 : nil, text: text ? 3 : nil)
        return t
    }

    @Test func steadyRiseRaisesOnThirdBucket() {
        var t = PipelineLossTracker()
        #expect(feed(&t, 0, save: 0).isEmpty)
        #expect(feed(&t, 30, save: 1).isEmpty)
        #expect(feed(&t, 90, save: 2).isEmpty)
        #expect(feed(&t, 150, save: 3) == [.raised(.screenshotSave, count: 3)])
        #expect(t.losing == [.screenshotSave: 3])
    }

    @Test(arguments: [UInt64(1), 10_000])
    func burstUnder60sNeverRaises(size: UInt64) {
        var t = PipelineLossTracker()
        feed(&t, 95, save: 0)
        // Rises observed at 100, 130 and 154: buckets 1 and 2, a 54 s span.
        #expect(feed(&t, 100, save: size).isEmpty)
        #expect(feed(&t, 130, save: size * 2).isEmpty)
        #expect(feed(&t, 154, save: size * 3).isEmpty)
        for uptime in stride(from: UInt64(180), through: 900, by: 30) {
            #expect(feed(&t, uptime, save: size * 3).isEmpty)
        }
        #expect(t.losing.isEmpty)
    }

    @Test func burstObservedAcross3BucketsRaises() {
        var t = PipelineLossTracker()
        feed(&t, 50, save: 0)
        #expect(feed(&t, 59, save: 1).isEmpty)
        #expect(feed(&t, 64, save: 2).isEmpty)
        #expect(feed(&t, 114, save: 2).isEmpty)
        #expect(feed(&t, 121, save: 3) == [.raised(.screenshotSave, count: 3)])
    }

    @Test func clearsOnFifthEmptyBucket() {
        var t = raised()
        // Last rise is in bucket 2. Readings with no rise keep arriving.
        for uptime: UInt64 in [210, 270, 330, 390] {
            #expect(feed(&t, uptime, save: 3).isEmpty, "\(uptime)")
        }
        #expect(feed(&t, 450, save: 3) == [.cleared(.screenshotSave, .recovered)])
        #expect(t.losing.isEmpty)
    }

    @Test func everyOtherMinuteRaisesAndHolds() {
        var t = PipelineLossTracker()
        feed(&t, 0, save: 0)
        #expect(feed(&t, 30, save: 1).isEmpty)
        #expect(feed(&t, 150, save: 2).isEmpty)
        #expect(feed(&t, 270, save: 3) == [.raised(.screenshotSave, count: 3)])
        let rest: [(UInt64, UInt64)] = [(330, 3), (390, 4), (450, 4), (510, 5)]
        for (uptime, value) in rest {
            #expect(feed(&t, uptime, save: value).isEmpty, "\(uptime)")
            #expect(t.losing[.screenshotSave] != nil, "\(uptime)")
        }
    }

    @Test func firstReadingIsBaselineOnly() {
        var t = PipelineLossTracker()
        #expect(feed(&t, 120, save: 1_000_000).isEmpty)
        // Rises in buckets 3 and 4 make 2 hits. Counting the first reading
        // as a rise would make 3 and raise.
        #expect(feed(&t, 180, save: 1_000_001).isEmpty)
        #expect(feed(&t, 240, save: 1_000_002).isEmpty)
        #expect(t.losing.isEmpty)
    }

    @Test func lowerCounterResetsOnlyThatPipeline() {
        var t = raised(save: true, text: true)
        #expect(feed(&t, 160, save: 0, text: 4) == [.cleared(.screenshotSave, .reset)])
        #expect(t.losing[.screenshotSave] == nil)
        #expect(t.losing[.screenshotText] != nil)
        #expect(feed(&t, 170, save: 1, text: 4).isEmpty)
        #expect(t.losing[.screenshotSave] == nil)
    }

    @Test func lowerUptimeResetsEveryPipeline() {
        var t = raised(save: true, text: true)
        #expect(feed(&t, 10, save: 3, text: 3)
                == [.cleared(.screenshotSave, .reset), .cleared(.screenshotText, .reset)])
        #expect(t.losing.isEmpty)
        #expect(feed(&t, 40, save: 9, text: 9).isEmpty)
        #expect(t.losing.isEmpty)
    }

    @Test func gapCreditsOnlyTheLaterBucket() {
        var t = PipelineLossTracker()
        feed(&t, 0, save: 0)
        #expect(feed(&t, 420, save: 50).isEmpty)
        #expect(feed(&t, 480, save: 51).isEmpty)
        #expect(feed(&t, 540, save: 52) == [.raised(.screenshotSave, count: 52)])
    }

    @Test func bucketWithNoReadingsIsNoRise() {
        var t = PipelineLossTracker()
        feed(&t, 0, save: 0)
        #expect(feed(&t, 30, save: 1).isEmpty)
        // No reading in bucket 1.
        #expect(feed(&t, 150, save: 2).isEmpty)
        #expect(feed(&t, 210, save: 3) == [.raised(.screenshotSave, count: 3)])
    }

    @Test func longGapOnRaisedPipelineCreditsOneBucket() {
        var t = raised()
        #expect(feed(&t, 900, save: 10).isEmpty)
        #expect(t.losing == [.screenshotSave: 7])
        for uptime: UInt64 in [960, 1020, 1080, 1140] {
            #expect(feed(&t, uptime, save: 10).isEmpty, "\(uptime)")
        }
        #expect(feed(&t, 1200, save: 10) == [.cleared(.screenshotSave, .recovered)])
    }

    @Test func pipelinesAreIndependent() {
        var t = PipelineLossTracker()
        feed(&t, 0, save: 0, text: 5)
        feed(&t, 30, save: 1, text: 5)
        feed(&t, 90, save: 2, text: 5)
        #expect(feed(&t, 150, save: 3, text: 5) == [.raised(.screenshotSave, count: 3)])
        #expect(Set(t.losing.keys) == [.screenshotSave])
    }

    @Test func resetClearsEveryPipeline() {
        var t = raised(save: true, text: true)
        #expect(t.reset() == [.cleared(.screenshotSave, .reset), .cleared(.screenshotText, .reset)])
        #expect(t.losing.isEmpty)
        #expect(feed(&t, 160, save: 100, text: 100).isEmpty)
        #expect(t.losing.isEmpty)
    }

    @Test func missingCounterNeverRaises() {
        var t = PipelineLossTracker()
        #expect(feed(&t, 0).isEmpty)
        // A counter's first reading after one without it is a new baseline.
        #expect(feed(&t, 30, save: 1000).isEmpty)
        #expect(feed(&t, 90, save: 1001).isEmpty)
        #expect(feed(&t, 150, save: 1002).isEmpty)
        #expect(t.losing.isEmpty)
        var u = raised(save: false, text: true)
        #expect(feed(&u, 160, save: 0) == [.cleared(.screenshotText, .reset)])
        #expect(u.losing.isEmpty)
        #expect(feed(&u, 170, save: 0, text: 10).isEmpty)
        #expect(u.losing.isEmpty)
    }

    @Test func oneTransitionPerChange() {
        var t = PipelineLossTracker()
        var all: [T] = []
        for i in UInt64(0)...10 { all += feed(&t, i * 60, save: i) }
        for i in UInt64(11)...20 { all += feed(&t, i * 60, save: 10) }
        #expect(all == [.raised(.screenshotSave, count: 3), .cleared(.screenshotSave, .recovered)])
    }

    @Test func resetReportsResetNotRecovery() {
        var t = raised()
        #expect(t.reset() == [.cleared(.screenshotSave, .reset)])
    }

    @Test func losingCountSumsTheWindow() {
        var t = PipelineLossTracker()
        feed(&t, 0, save: 0)
        feed(&t, 30, save: 2)
        feed(&t, 90, save: 5)
        #expect(feed(&t, 150, save: 9) == [.raised(.screenshotSave, count: 9)])
        feed(&t, 210, save: 14)
        #expect(t.losing[.screenshotSave] == 14)
        feed(&t, 330, save: 14)
        #expect(t.losing[.screenshotSave] == 12)
    }

    @Test func pruningAtStartup() {
        #expect(PipelineLossTracker.windowStart(forBucket: 0) == 0)
        #expect(PipelineLossTracker.windowStart(forBucket: 1) == 0)
        #expect(PipelineLossTracker.windowStart(forBucket: 3) == 0)
        #expect(PipelineLossTracker.windowStart(forBucket: 4) == 0)
        #expect(PipelineLossTracker.windowStart(forBucket: 5) == 1)
        var t = PipelineLossTracker()
        feed(&t, 0, save: 0)
        #expect(feed(&t, 59, save: 1).isEmpty)
        #expect(feed(&t, 60, save: 2).isEmpty)
        #expect(feed(&t, 239, save: 3) == [.raised(.screenshotSave, count: 3)])
        #expect(feed(&t, 240, save: 4).isEmpty)
    }
}
