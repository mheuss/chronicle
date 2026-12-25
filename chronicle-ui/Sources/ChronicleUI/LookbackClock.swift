/// The look-back player's one clock. While it runs, the position is worked out
/// from the uptime that has passed, so nothing has to tick it.
struct LookbackClock: Equatable {
    /// Clock ms per uptime ms.
    let rate: Double
    private var baseMs: Int64
    /// The uptime at `baseMs`, or nil while the clock is stopped.
    private var runningSince: Duration?

    var isRunning: Bool { runningSince != nil }

    init(positionMs: Int64, rate: Double = 1) {
        baseMs = positionMs
        self.rate = rate
    }

    func position(at uptime: Duration) -> Int64 {
        guard let runningSince else { return baseMs }
        let passed = (uptime - runningSince) / .milliseconds(1)
        return baseMs + Int64((max(0, passed) * rate).rounded())
    }

    mutating func start(at uptime: Duration) {
        if runningSince == nil { runningSince = uptime }
    }

    mutating func stop(at uptime: Duration) {
        baseMs = position(at: uptime)
        runningSince = nil
    }

    /// Moves to `ms` and keeps running if it was running.
    mutating func move(to ms: Int64, at uptime: Duration) {
        baseMs = ms
        if runningSince != nil { runningSince = uptime }
    }
}
