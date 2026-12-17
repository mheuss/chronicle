import Testing
@testable import ChronicleUI

@Suite("Pipeline loss copy", .watchdog)
struct PipelineLossCopyTests {
    @Test func windowMinutesMatchTracker() {
        #expect(PipelineLossCopy.windowMinutes * 60
                == PipelineLossTracker.windowBuckets * PipelineLossTracker.bucketSecs)
        let lines = PipelineLossCopy.lines([.screenshotSave: 2, .screenshotText: 2])
        #expect(lines.count == 2)
        for line in lines {
            #expect(line.contains("in the last \(PipelineLossCopy.windowMinutes) minutes"), "\(line)")
        }
    }

    @Test func singularAndPluralForms() {
        #expect(PipelineLossCopy.lines([.screenshotSave: 1])
                == ["1 screenshot couldn't be saved in the last 5 minutes."])
        #expect(PipelineLossCopy.lines([.screenshotSave: 14])
                == ["14 screenshots couldn't be saved in the last 5 minutes."])
        #expect(PipelineLossCopy.lines([.screenshotText: 1])
                == ["1 screenshot was saved without searchable text in the last 5 minutes."])
        #expect(PipelineLossCopy.lines([.screenshotText: 14])
                == ["14 screenshots were saved without searchable text in the last 5 minutes."])
        #expect(PipelineLossCopy.lines([.screenshotText: 2, .screenshotSave: 3]) == [
            "3 screenshots couldn't be saved in the last 5 minutes.",
            "2 screenshots were saved without searchable text in the last 5 minutes.",
        ])
    }

    @Test func noLinesWhileNothingRaised() {
        #expect(PipelineLossCopy.lines([:]).isEmpty)
        var t = PipelineLossTracker()
        _ = t.record(uptimeSecs: 0, counters: [.screenshotSave: 0])
        _ = t.record(uptimeSecs: 30, counters: [.screenshotSave: 5])
        _ = t.record(uptimeSecs: 90, counters: [.screenshotSave: 9])
        #expect(PipelineLossCopy.lines(t.losing).isEmpty)
    }

    @Test func lineGoesWhenPipelineClears() {
        var t = PipelineLossTracker()
        for (uptime, value): (UInt64, UInt64) in [(0, 0), (30, 1), (90, 2), (150, 3)] {
            _ = t.record(uptimeSecs: uptime, counters: [.screenshotSave: value])
        }
        #expect(PipelineLossCopy.lines(t.losing)
                == ["3 screenshots couldn't be saved in the last 5 minutes."])
        for uptime: UInt64 in [210, 270, 330, 390, 450] {
            _ = t.record(uptimeSecs: uptime, counters: [.screenshotSave: 3])
        }
        #expect(PipelineLossCopy.lines(t.losing).isEmpty)
    }
}
