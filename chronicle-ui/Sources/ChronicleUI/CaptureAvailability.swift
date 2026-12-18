import Foundation

/// Is capture working, and if not, why (CHR-96/97 design §6.1). The menu bar,
/// Settings and the popover share this one classifier (CHR-96/97 AD11).
enum CaptureAvailability: Equatable, Hashable, CaseIterable {
    case backgroundOff, starting, notRunning, needsScreenRecording, permissionUnverified
    case paused, capturing, losingData, recovering, held, notCapturing

    /// `status` must be `DaemonConnection.currentStatus`: nil until this
    /// connection's first Status. `startingWindowOpen` is
    /// `BackgroundService.startingWindowOpen`. `replyOverdue` is
    /// `DaemonConnection.replyOverdue`: a daemon that stopped answering reads
    /// as not running, connected or not. `losing` is the set of raised
    /// pipelines.
    ///
    /// Precedence, highest first. Steps 6 to 9 all sit inside one switch on
    /// the capture state, so only one of them can match.
    /// 1. backgroundOff: not connected, and background capture is off.
    /// 2. starting or notRunning: not connected.
    /// 3. starting or notRunning: connected, with no current Status.
    /// 4. notCapturing: the Status has no capture block.
    /// 5. paused.
    /// 6. needsScreenRecording or permissionUnverified: `permission_denied`.
    /// 7a. held: `held`.
    /// 7b. recovering: `recovering` or `suspended`.
    /// 7c. notCapturing: any other state that is not `running`.
    /// 8. losingData: `running`, and a pipeline is raised.
    /// 9. capturing.
    static func classify(
        connection: DaemonConnection.ConnectionState,
        status: StatusResponse?,
        backgroundEnabled: Bool,
        startingWindowOpen: Bool,
        replyOverdue: Bool,
        losing: Set<LossPipeline>
    ) -> CaptureAvailability {
        guard connection == .connected else {
            guard backgroundEnabled else { return .backgroundOff }
            return startingWindowOpen && !replyOverdue ? .starting : .notRunning
        }
        guard let status else { return replyOverdue ? .notRunning : .starting }
        guard let capture = status.data.capture else { return .notCapturing }
        if capture.paused { return .paused }
        switch capture.state {
        case "running":
            return losing.isEmpty ? .capturing : .losingData
        case "permission_denied":
            return status.data.permissions?.screenRecording == .unavailable
                ? .permissionUnverified : .needsScreenRecording
        case "held":
            return .held
        case "recovering", "suspended":
            return .recovering
        default:
            return .notCapturing
        }
    }

    /// Symbol for the menu bar. Each state has its own shape.
    var menuBarSymbol: String {
        switch self {
        case .backgroundOff: "power.circle"
        case .starting: "ellipsis.circle"
        case .notRunning: "xmark.circle"
        case .needsScreenRecording: "lock.circle"
        case .permissionUnverified: "questionmark.circle"
        case .paused: "pause.circle.fill"
        case .capturing: "record.circle.fill"
        case .losingData: "exclamationmark.triangle.fill"
        case .recovering: "arrow.clockwise.circle"
        case .held: "stop.circle"
        case .notCapturing: "exclamationmark.circle"
        }
    }

    /// Filled symbol for the Settings badge. Each state has its own shape.
    var badgeSymbol: String {
        switch self {
        case .backgroundOff: "power.circle.fill"
        case .starting: "ellipsis.circle.fill"
        case .notRunning: "xmark.circle.fill"
        case .needsScreenRecording: "lock.circle.fill"
        case .permissionUnverified: "questionmark.circle.fill"
        case .paused: "pause.circle.fill"
        case .capturing: "record.circle.fill"
        case .losingData: "exclamationmark.triangle.fill"
        case .recovering: "arrow.clockwise.circle.fill"
        case .held: "stop.circle.fill"
        case .notCapturing: "exclamationmark.circle.fill"
        }
    }

    var tint: MenuBarDisplay.Tint {
        switch self {
        case .backgroundOff, .paused: .orange
        case .starting, .permissionUnverified, .losingData, .recovering: .yellow
        case .notRunning, .needsScreenRecording, .notCapturing, .held: .red
        case .capturing: .green
        }
    }
}

extension DaemonConnection {
    /// The availability for this connection and the background setting.
    func availability(background: BackgroundService) -> CaptureAvailability {
        CaptureAvailability.classify(
            connection: state, status: currentStatus,
            backgroundEnabled: background.isEnabled,
            startingWindowOpen: background.startingWindowOpen,
            replyOverdue: replyOverdue, losing: Set(pipelineLoss.losing.keys))
    }
}
