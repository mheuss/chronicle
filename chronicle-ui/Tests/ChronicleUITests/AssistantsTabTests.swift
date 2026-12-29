#if CHRONICLE_ASSISTANTS
import Testing
@testable import ChronicleUI

@Suite("Assistants tab rules", .timeLimit(.minutes(1)), .watchdog)
struct AssistantsTabTests {
    private let base = AssistantLimits(maxAgeDays: 30, screen: true, audio: true, allowLocked: false)

    @Test("each control changes only its own field")
    func eachControlKeepsTheOtherFields() {
        #expect(AssistantsTab.edited(base) { $0.maxAgeDays = 7 }
            == AssistantLimits(maxAgeDays: 7, screen: true, audio: true, allowLocked: false))
        #expect(AssistantsTab.edited(base) { $0.screen = false }
            == AssistantLimits(maxAgeDays: 30, screen: false, audio: true, allowLocked: false))
        #expect(AssistantsTab.edited(base) { $0.audio = false }
            == AssistantLimits(maxAgeDays: 30, screen: true, audio: false, allowLocked: false))
        #expect(AssistantsTab.edited(base) { $0.allowLocked = true }
            == AssistantLimits(maxAgeDays: 30, screen: true, audio: true, allowLocked: true))
    }

    @Test("only a stored change gives limits to show at once")
    func onlyAStoredChangeGivesLimits() {
        #expect(AssistantsTab.storedLimits(.stored(base)) == base)
        #expect(AssistantsTab.storedLimits(.refused) == nil)
        #expect(AssistantsTab.storedLimits(.cancelled) == nil)
        #expect(AssistantsTab.storedLimits(.busy) == nil)
        #expect(AssistantsTab.storedLimits(.unchanged) == nil)
        #expect(AssistantsTab.storedLimits(.unknownAssistant) == nil)
    }

    @Test("a refused pick shows the stored limits again")
    func refusedPickShowsStored() {
        let picked = AssistantsTab.edited(base) { $0.allowLocked = true }
        var pending = PendingLimits()
        #expect(pending.shown(id: 3, stored: base) == base)
        pending.pick(picked, for: 3)
        #expect(pending.shown(id: 3, stored: base) == picked)
        #expect(pending.shown(id: 4, stored: base) == base)
        pending.settle(picked, for: 3)
        #expect(pending.shown(id: 3, stored: base) == base)
    }

    @Test("limit controls are off while the gate is busy or Chronicle is disconnected")
    func limitControlsOffWhileBusyOrDisconnected() {
        #expect(AssistantsTab.limitsEnabled(busy: false, connected: true))
        #expect(!AssistantsTab.limitsEnabled(busy: true, connected: true))
        #expect(!AssistantsTab.limitsEnabled(busy: false, connected: false))
    }

    @Test("an older request's end leaves a newer pick in place")
    func olderEndKeepsNewerPick() {
        let first = AssistantsTab.edited(base) { $0.allowLocked = true }
        let second = AssistantsTab.edited(base) { $0.maxAgeDays = nil }
        var pending = PendingLimits()
        pending.pick(first, for: 3)
        pending.pick(second, for: 3)
        pending.settle(first, for: 3)
        #expect(pending.shown(id: 3, stored: base) == second)
        pending.settle(second, for: 3)
        #expect(pending.shown(id: 3, stored: base) == base)
    }

    @Test("the add sheet focuses the name")
    func addSheetFocusesTheName() {
        #expect(AssistantsTab.initialAddFocus == .name)
    }

    @Test("a renewal or a gone assistant reloads the list")
    func outcomeRefreshes() {
        #expect(AssistantsTab.refreshesAfter(ApprovalGate.RenewOutcome.renewed(expiresAtMs: 1)))
        #expect(AssistantsTab.refreshesAfter(ApprovalGate.RenewOutcome.unknownAssistant))
        #expect(!AssistantsTab.refreshesAfter(ApprovalGate.RenewOutcome.refused))
        #expect(!AssistantsTab.refreshesAfter(ApprovalGate.RenewOutcome.notExpired))
    }

    @Test("a read row is one sentence")
    func readRowIsOneSentence() {
        let query = String(repeating: "q", count: 100)
        let entry = AssistantReadEntry(id: 1, assistantId: 2, atMs: 5, tool: "search", query: query,
                                       resultCount: 4, fromMs: 1, toMs: 2, tokens: 321)
        let text = AssistantsTab.readRowText(entry: entry, name: "Claude", time: "t", range: "r")
        #expect(text.contains("Claude"))
        #expect(text.contains("search"))
        #expect(text.contains(AssistantsCopy.cappedQuery(query)))
        #expect(!text.contains(query))
        #expect(text.contains("321 tokens"))
        #expect(text.contains("4 results, r"))
        #expect(!text.contains("\n"))
    }

    @Test("a read row with no query or range")
    func readRowWithoutQueryOrRange() {
        let entry = AssistantReadEntry(id: 1, assistantId: 2, atMs: 5, tool: "timeline", query: nil,
                                       resultCount: 4, fromMs: nil, toMs: nil, tokens: 9)
        #expect(AssistantsTab.readRowText(entry: entry, name: "Claude", time: "t", range: nil)
            == "t · Claude · timeline · 4 results · 9 tokens")
    }

    @Test("change messages")
    func changeMessages() {
        typealias C = ApprovalGate.ChangeOutcome
        #expect(AssistantsTab.message(for: C.failed(.daemon(.noSource))) == AssistantsCopy.message(for: .daemon(.noSource)))
        #expect(AssistantsTab.message(for: C.unknownAssistant) == AssistantsCopy.message(for: .daemon(.unknownAssistant)))
        #expect(AssistantsTab.message(for: C.busy) == AssistantsCopy.busy)
        for quiet in [C.stored(.defaults), .unchanged, .refused, .cancelled] {
            #expect(AssistantsTab.message(for: quiet) == nil, "\(quiet)")
        }
    }

    @Test("renew messages")
    func renewMessages() {
        typealias R = ApprovalGate.RenewOutcome
        #expect(AssistantsTab.message(for: R.failed(.notConnected)) == AssistantsCopy.message(for: .notConnected))
        #expect(AssistantsTab.message(for: R.unknownAssistant) == AssistantsCopy.message(for: .daemon(.unknownAssistant)))
        #expect(AssistantsTab.message(for: R.busy) == AssistantsCopy.busy)
        for quiet in [R.renewed(expiresAtMs: 1), .refused, .cancelled, .notExpired] {
            #expect(AssistantsTab.message(for: quiet) == nil, "\(quiet)")
        }
    }

    @Test("list state messages")
    func listStateMessages() {
        #expect(AssistantsTab.socketMessage(.failed) == AssistantsCopy.listFailed)
        #expect(AssistantsTab.socketMessage(.listUnavailable) == AssistantsCopy.listUnavailable)
        #expect(AssistantsTab.socketMessage(.closed) == AssistantsCopy.socketClosed)
        #expect(AssistantsTab.socketMessage(.pathTooLong) == AssistantsCopy.pathTooLong)
        #expect(AssistantsTab.socketMessage(.noAssistants) == AssistantsCopy.noAssistants)
        #expect(AssistantsTab.socketMessage(.ok) == nil)
        #expect(AssistantsTab.socketMessage(.loading) == nil)
    }

    @Test("Retry shows only for states that can recover")
    func retryStates() {
        #expect(AssistantsTab.showsRetry(.listUnavailable))
        #expect(AssistantsTab.showsRetry(.failed))
        #expect(AssistantsTab.showsRetry(.closed))
        #expect(!AssistantsTab.showsRetry(.pathTooLong))
        #expect(!AssistantsTab.showsRetry(.noAssistants))
        #expect(!AssistantsTab.showsRetry(.ok))
        #expect(!AssistantsTab.showsRetry(.loading))
    }

    @Test("Add needs a name, a source and a free gate")
    func addEnabled() {
        #expect(AssistantsTab.addEnabled(name: "Claude", limits: .defaults, busy: false, connected: true))
        #expect(!AssistantsTab.addEnabled(name: "Claude", limits: .defaults, busy: false, connected: false))
        #expect(!AssistantsTab.addEnabled(name: "  ", limits: .defaults, busy: false, connected: true))
        let noSource = AssistantLimits(maxAgeDays: nil, screen: false, audio: false, allowLocked: false)
        #expect(!AssistantsTab.addEnabled(name: "Claude", limits: noSource, busy: false, connected: true))
        let audioOnly = AssistantLimits(maxAgeDays: nil, screen: false, audio: true, allowLocked: false)
        #expect(AssistantsTab.addEnabled(name: "Claude", limits: audioOnly, busy: false, connected: true))
        #expect(!AssistantsTab.addEnabled(name: "Claude", limits: .defaults, busy: true, connected: true))
    }

    @Test("name errors show beside the name field")
    func nameErrors() {
        #expect(AssistantsTab.isNameError(.daemon(.badName)))
        #expect(AssistantsTab.isNameError(.daemon(.nameTaken)))
        #expect(!AssistantsTab.isNameError(.daemon(.noSource)))
        #expect(!AssistantsTab.isNameError(.mayHaveBeenAdded))
    }

    @Test("a row's client label says the state")
    func clientLabels() {
        #expect(AssistantsTab.clientLabel(.claudeDesktop, .setUp) == "Set up in Claude Desktop")
        #expect(AssistantsTab.clientLabel(.claudeCode, .setUp) == "Set up in Claude Code")
        #expect(AssistantsTab.clientLabel(.claudeDesktop, .missing) == "Claude Desktop lost Chronicle's settings")
        #expect(AssistantsTab.clientLabel(.claudeCode, .missing) == "Claude Code lost Chronicle's settings")
        #expect(AssistantsTab.clientLabel(.claudeDesktop, .unknown) == nil)
    }

    @Test("a cleanup failure shows from the body")
    func cleanupFailureShowsFromTheBody() {
        #expect(AssistantsTab.cleanupMessage(.claudeDesktop) == AssistantsCopy.cleanupFailed(.claudeDesktop))
        #expect(AssistantsTab.cleanupMessage(nil) == nil)
    }

    @Test("the hand-over line after a write names the client, and Copy's line shows only without one")
    func handoverLines() {
        #expect(AssistantsTab.doneLine(wroteTo: .claudeDesktop) == AssistantsCopy.desktopDone)
        #expect(AssistantsTab.doneLine(wroteTo: .claudeCode) == AssistantsCopy.codeDone)
        #expect(AssistantsTab.doneLine(wroteTo: nil) == AssistantsCopy.copied)
    }

    @Test("after a client's setup the added line drops the hand-over instruction; before it or after Copy it keeps it")
    func addedLineAfterSetUp() {
        #expect(AssistantsTab.addedLine(name: "A", wroteTo: .claudeDesktop) == "A was added.")
        #expect(AssistantsTab.addedLine(name: "A", wroteTo: .claudeCode) == "A was added.")
        #expect(AssistantsTab.addedLine(name: "A", wroteTo: nil) == AssistantsCopy.added(name: "A"))
    }

    @Test("no failure shows no line, and a failure shows its sentence")
    func failureLines() {
        #expect(AssistantsTab.failureLine(nil) == nil)
        #expect(AssistantsTab.failureLine(.desktopRunning) == AssistantsCopy.message(for: .desktopRunning))
    }
}
#endif
