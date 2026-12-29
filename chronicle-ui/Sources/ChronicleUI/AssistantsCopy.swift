#if CHRONICLE_ASSISTANTS
import Foundation

/// Whether a change of limits gives an assistant more to read.
enum Loosening: Equatable {
    case unchanged, tightens, loosens

    static func judge(current: AssistantLimits, new: AssistantLimits) -> Loosening {
        if current == new { return .unchanged }
        let reachesFurther: Bool
        switch (current.maxAgeDays, new.maxAgeDays) {
        case (.some, nil): reachesFurther = true
        case let (.some(old), .some(next)): reachesFurther = next > old
        default: reachesFurther = false
        }
        let opens = (!current.screen && new.screen) || (!current.audio && new.audio)
            || (!current.allowLocked && new.allowLocked)
        return reachesFurther || opens ? .loosens : .tightens
    }
}

/// Why an assistant request didn't do what was asked.
enum AssistantFailure: Error, Equatable, Sendable {
    case daemon(DaemonErrorCode?)
    case notConnected
    case mayHaveBeenAdded
    case unreadable

    /// `sent` is true for an add whose request may have reached the daemon, so a lost
    /// connection reads as `.mayHaveBeenAdded`. Other requests pass false.
    init(_ error: Error, sent: Bool) {
        guard let ipc = error as? IPCError else {
            self = .daemon(nil)
            return
        }
        switch ipc {
        case .daemonError(_, let code): self = .daemon(code)
        case .malformedResponse, .responseTooLarge, .invalidUTF8: self = .unreadable
        case _ where ipc.isConnectionLoss: self = sent ? .mayHaveBeenAdded : .notConnected
        default: self = .daemon(nil)
        }
    }
}

enum AssistantsCopy {
    static let howFarBackSteps: [UInt32?] = [1, 7, 30, 90, 365, nil]
    static let queryLimit = 80

    static func howFarBackLabel(_ days: UInt32?) -> String {
        switch days {
        case nil: "Everything"
        case 1: "1 day"
        case 7: "1 week"
        case 365: "1 year"
        case let d?: "\(d) days"
        }
    }

    /// The steps, plus a stored value that isn't one, in order, with Everything last.
    static func pickerOptions(stored: UInt32?) -> [UInt32?] {
        guard let stored, !howFarBackSteps.contains(stored) else { return howFarBackSteps }
        let days = (howFarBackSteps.compactMap { $0 } + [stored]).sorted()
        return days.map { Optional($0) } + [nil]
    }

    static func addReason(name: String, limits: AssistantLimits) -> String {
        "add \"\(name)\" as an assistant that may read \(reach(limits)). Approval ends after 30 days unused"
    }

    static func renewReason(name: String, limits: AssistantLimits) -> String {
        "renew \"\(name)\", an assistant that may read \(reach(limits)). Approval ends after 30 days unused"
    }

    static func loosenReason(name: String, limits: AssistantLimits) -> String {
        "let \"\(name)\" read \(reach(limits))"
    }

    private static func reach(_ l: AssistantLimits) -> String {
        let sources = l.screen && l.audio ? "screen text and transcripts" : l.screen ? "screen text" : "transcripts"
        let back: String
        switch l.maxAgeDays {
        case nil: back = "everything Chronicle keeps"
        case 1: back = "the last day"
        case 7: back = "the last week"
        case 365: back = "the last year"
        case let d?: back = "the last \(d) days"
        }
        let locked = l.allowLocked ? "also while the screen is locked" : "not while the screen is locked"
        return "\(sources) from \(back), \(locked)"
    }

    static func cappedQuery(_ query: String) -> String {
        guard query.count > queryLimit else { return query }
        return String(query.prefix(queryLimit - 1)) + "…"
    }

    static let notes = [
        "What an assistant reads goes to its AI provider.",
        "Transcripts hold other people's words, and those go to the provider too.",
        "The assistant may keep its own copies, and Chronicle can't delete them.",
        "A scheduled job fails while the Mac is locked, unless that assistant may read while locked.",
        "While the token is on the clipboard, any program can read it.",
    ]

    static let pathTooLong = "Assistants can't connect on this Mac, because the Chronicle data folder's path is too long for their connection."
    static let listUnavailable = "The assistant list didn't load."
    static let socketClosed = "Assistants can't connect right now."
    static let listFailed = "The assistant list couldn't be read."
    static let busy = "Another approval is open. Finish it first."
    static let abandonFailed = "The new assistant may still be on the list. If it shows Not used yet, remove it."
    static let readsFailed = "The read log couldn't be loaded."
    static let noAssistants = "No assistants yet."
    static let notUsedYet = "Not used yet"
    static let expired = "Expired"
    static let removedAssistant = "Removed assistant"
    static let handover = "It can be handed over only once."
    static let copied = "Copied. It clears from the clipboard in 1 minute."
    static let copyFailed = "Couldn't copy the token. Try again."
    static let guideURL = URL(string: "https://github.com/mheuss/chronicle/blob/main/docs/guides/assistants.md")!
    static let byHandNote = "Other assistants can be set up by hand."
    static let desktopDone = "Open Claude Desktop to start using Chronicle."
    static let codeDone = "Claude Code can now use Chronicle in a folder you trust."

    static func setUpAgainTitle(name: String) -> String { "Set up \(name) again?" }

    static func setUpAgainConfirm(name: String) -> String {
        "Chronicle removes \(name) first, with its Claude Desktop and Claude Code settings. Then it opens Add with the same name and limits."
    }

    static func cleanupFailed(_ client: AssistantClient) -> String {
        client == .claudeDesktop
            ? "Chronicle was removed. Claude Desktop may still list it. Quit Claude Desktop. Then delete the chronicle entry from its settings file by hand."
            : "Chronicle was removed. Claude Code may still list it. Run claude mcp remove chronicle --scope user."
    }

    static func message(for failure: ClientWriteFailure) -> String {
        switch failure {
        case .desktopRunning: "Quit Claude Desktop, then click Set Up Claude Desktop again."
        case .desktopNotFound: "Claude Desktop's settings folder wasn't found. Open Claude Desktop once, quit it, then try again."
        case .fileIsLink, .fileNotRegular: "Claude Desktop's settings file is a link or not a plain file. Chronicle left it alone. Add the server by hand."
        case .fileUnreadable: "Claude Desktop's settings file couldn't be read. Chronicle left it alone. Add the server by hand with Copy Token and the guide."
        case .fileTooLarge: "Claude Desktop's settings file is too large for Chronicle to change. Chronicle left it alone. Add the server by hand with Copy Token and the guide."
        case .serversNotObject: "Chronicle can't change Claude Desktop's server list in its current form. It left the list alone. Add the server by hand with Copy Token and the guide."
        case .saveFailed: "Chronicle couldn't save Claude Desktop's settings. Try again, or set it up by hand with Copy Token and the guide."
        case .noHelper: "This Chronicle build has no assistant helper. Use Copy Token and the guide, or install a full Chronicle build."
        case .claudeNotFound: "Claude Code wasn't found. Set it up by hand with Copy Token and the guide."
        case .claudeTooOld: "This Claude Code is too old. Update it, or set it up by hand with Copy Token and the guide."
        case .claudeTimedOut: "Claude Code didn't answer in time. Try again."
        case .claudeCouldNotAdd: "Claude Code couldn't add Chronicle. Try again, or set it up by hand with Copy Token and the guide."
        case .claudeEntryRemoved: "Chronicle's old Claude Code settings were removed, and adding the new ones failed. Click Set Up Claude Code again, or use Copy Token and the guide."
        case .interrupted: "The setup ended before it finished. Try again."
        }
    }

    static func rangeText(fromMs: Int64?, toMs: Int64?, dateText: (Int64) -> String) -> String? {
        guard let fromMs, let toMs else { return nil }
        return "\(dateText(fromMs)) – \(dateText(toMs))"
    }

    static func added(name: String) -> String { "\(name) was added. Hand its token over now. \(handover)" }
    static func addedAndSetUp(name: String) -> String { "\(name) was added." }

    static func message(for failure: AssistantFailure) -> String {
        switch failure {
        case .daemon(.noSource?): "Turn on screen text or transcripts."
        case .daemon(.badLimits?): "That limit isn't allowed."
        case .daemon(.badName?): "That name can't be used. Use 1 to 64 characters."
        case .daemon(.nameTaken?): "Another assistant already has that name."
        case .daemon(.tooManyAssistants?): "Chronicle allows 16 assistants. Remove one first."
        case .daemon(.unknownAssistant?): "That assistant is no longer on the list."
        case .daemon(.assistSocketFailed?): "The assistant wasn't added, because its connection didn't open."
        case .daemon(.assistantsUnavailable?): listUnavailable
        case .daemon(.invalidRequest?): "Chronicle's background service needs an update to use assistants."
        case .daemon: "Chronicle couldn't make that change."
        case .notConnected: "Chronicle isn't running."
        case .mayHaveBeenAdded: "The assistant may have been added. If it shows Not used yet, remove it."
        case .unreadable: "Chronicle's reply couldn't be read."
        }
    }
}
#endif
