enum PauseShortcutAction: Equatable {
    case pause, resume, beep, ignore
}

/// What one press of the pause shortcut does. The first matching rule wins.
enum PauseShortcutDecision {
    static func decide(
        state: DaemonConnection.ConnectionState, paused: Bool?, inFlight: Bool
    ) -> PauseShortcutAction {
        guard state == .connected else { return .beep }
        if inFlight { return .ignore }
        return paused == true ? .resume : .pause
    }
}
