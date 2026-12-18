import Foundation

/// A screenshot pipeline whose silent losses the UI watches (CHR-213).
enum LossPipeline: String, CaseIterable, Sendable {
    case screenshotSave, screenshotText
}

/// Raises a pipeline when its loss counter rose in 3 of the last 5 one-minute
/// buckets of daemon uptime, and clears it when none of them has a rise.
struct PipelineLossTracker: Sendable {
    static let bucketSecs: UInt64 = 60
    static let windowBuckets: UInt64 = 5
    static let raiseBuckets = 3

    enum ClearReason: Equatable, Sendable { case recovered, reset }
    enum Transition: Equatable, Sendable {
        case raised(LossPipeline, count: UInt64)
        case cleared(LossPipeline, ClearReason)
    }

    private struct Track: Sendable {
        var last: UInt64
        /// Bucket to the rise seen in it. Holds only buckets with a rise.
        var buckets: [UInt64: UInt64] = [:]
        var raised = false
    }

    /// Raised pipelines only, each with its rise summed over the window.
    private(set) var losing: [LossPipeline: UInt64] = [:]
    private var tracks: [LossPipeline: Track] = [:]
    private var lastUptime: UInt64?

    static func windowStart(forBucket bucket: UInt64) -> UInt64 {
        bucket >= windowBuckets - 1 ? bucket - (windowBuckets - 1) : 0
    }

    mutating func record(uptimeSecs: UInt64, counters: [LossPipeline: UInt64]) -> [Transition] {
        var out: [Transition] = []
        if let last = lastUptime, uptimeSecs < last {
            out += reset()
        }
        lastUptime = uptimeSecs
        let bucket = uptimeSecs / Self.bucketSecs
        let first = Self.windowStart(forBucket: bucket)
        for pipeline in LossPipeline.allCases {
            guard let value = counters[pipeline] else {
                if tracks.removeValue(forKey: pipeline)?.raised == true {
                    out.append(.cleared(pipeline, .reset))
                }
                losing[pipeline] = nil
                continue
            }
            guard var track = tracks[pipeline] else {
                tracks[pipeline] = Track(last: value)
                continue
            }
            if value < track.last {
                if track.raised { out.append(.cleared(pipeline, .reset)) }
                tracks[pipeline] = Track(last: value)
                losing[pipeline] = nil
                continue
            }
            if value > track.last {
                track.buckets[bucket, default: 0] += value - track.last
            }
            track.last = value
            track.buckets = track.buckets.filter { $0.key >= first }
            let hits = track.buckets.count
            let sum = track.buckets.values.reduce(0, +)
            if !track.raised && hits >= Self.raiseBuckets {
                track.raised = true
                out.append(.raised(pipeline, count: sum))
            } else if track.raised && hits == 0 {
                track.raised = false
                out.append(.cleared(pipeline, .recovered))
            }
            losing[pipeline] = track.raised ? sum : nil
            tracks[pipeline] = track
        }
        return out
    }

    mutating func reset() -> [Transition] {
        let out = LossPipeline.allCases.compactMap { pipeline in
            tracks[pipeline]?.raised == true ? Transition.cleared(pipeline, .reset) : nil
        }
        tracks = [:]
        losing = [:]
        lastUptime = nil
        return out
    }
}
