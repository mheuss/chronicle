#if CHRONICLE_ASSISTANTS
import Foundation
import Testing
@testable import ChronicleUI

@Suite("Assistant copy and the loosening rule", .timeLimit(.minutes(1)), .watchdog)
struct AssistantsCopyTests {
    private static func limits(_ days: UInt32?, screen: Bool = true, audio: Bool = true,
                               locked: Bool = false) -> AssistantLimits {
        AssistantLimits(maxAgeDays: days, screen: screen, audio: audio, allowLocked: locked)
    }

    @Test("the loosening judgment, case by case")
    func judgeTable() {
        let cases: [(AssistantLimits, AssistantLimits, Loosening)] = [
            (.defaults, .defaults, .unchanged),
            (Self.limits(30), Self.limits(90), .loosens),
            (Self.limits(30), Self.limits(nil), .loosens),
            (Self.limits(nil), Self.limits(30), .tightens),
            (Self.limits(90), Self.limits(30), .tightens),
            (Self.limits(nil, screen: false), Self.limits(nil, screen: true), .loosens),
            (Self.limits(nil, audio: true), Self.limits(nil, audio: false), .tightens),
            (Self.limits(nil, locked: false), Self.limits(nil, locked: true), .loosens),
            (Self.limits(90, screen: false), Self.limits(30, screen: true), .loosens),
        ]
        for (current, new, expected) in cases {
            #expect(Loosening.judge(current: current, new: new) == expected, "\(current) → \(new)")
        }
    }

    @Test("how-far-back labels")
    func howFarBackLabels() {
        #expect(AssistantsCopy.howFarBackLabel(nil) == "Everything")
        #expect(AssistantsCopy.howFarBackLabel(1) == "1 day")
        #expect(AssistantsCopy.howFarBackLabel(7) == "1 week")
        #expect(AssistantsCopy.howFarBackLabel(30) == "30 days")
        #expect(AssistantsCopy.howFarBackLabel(90) == "90 days")
        #expect(AssistantsCopy.howFarBackLabel(365) == "1 year")
        #expect(AssistantsCopy.howFarBackLabel(45) == "45 days")
    }

    @Test("the picker keeps a stored value that isn't a step")
    func pickerOptionsKeepAnOffStepValue() {
        #expect(AssistantsCopy.pickerOptions(stored: 45) == [1, 7, 30, 45, 90, 365, nil])
        #expect(AssistantsCopy.pickerOptions(stored: 30) == AssistantsCopy.howFarBackSteps)
        #expect(AssistantsCopy.pickerOptions(stored: nil) == AssistantsCopy.howFarBackSteps)
    }

    @Test("the add prompt names every limit")
    func addReasonNamesEveryLimit() {
        #expect(AssistantsCopy.addReason(name: "Claude", limits: .defaults)
            == "add \"Claude\" as an assistant that may read screen text and transcripts from everything Chronicle keeps, not while the screen is locked. Approval ends after 30 days unused")
    }

    @Test("the renew and loosen prompts")
    func renewAndLoosenReasons() {
        let l = AssistantLimits(maxAgeDays: 7, screen: true, audio: false, allowLocked: true)
        #expect(AssistantsCopy.renewReason(name: "Claude", limits: l)
            == "renew \"Claude\", an assistant that may read screen text from the last week, also while the screen is locked. Approval ends after 30 days unused")
        #expect(AssistantsCopy.loosenReason(name: "Claude", limits: l)
            == "let \"Claude\" read screen text from the last week, also while the screen is locked")
    }

    @Test("no reason ends with a period, since macOS adds one")
    func reasonsEndWithoutAPeriod() {
        for limits in [AssistantLimits.defaults, AssistantLimits(maxAgeDays: 7, screen: true, audio: false, allowLocked: true)] {
            for reason in [AssistantsCopy.addReason(name: "A", limits: limits),
                           AssistantsCopy.renewReason(name: "A", limits: limits),
                           AssistantsCopy.loosenReason(name: "A", limits: limits)] {
                #expect(!reason.hasSuffix("."), "\(reason)")
            }
        }
    }

    @Test("a long query is cut at 80 characters")
    func queryCap() {
        let q79 = String(repeating: "a", count: 79)
        let q80 = String(repeating: "a", count: 80)
        let q81 = String(repeating: "a", count: 81)
        #expect(AssistantsCopy.cappedQuery(q79) == q79)
        #expect(AssistantsCopy.cappedQuery(q80) == q80)
        #expect(AssistantsCopy.cappedQuery(q81) == String(repeating: "a", count: 79) + "…")
        let emoji = String(repeating: "🦊", count: 81)
        let cut = AssistantsCopy.cappedQuery(emoji)
        #expect(cut.count == 80)
        #expect(cut == String(repeating: "🦊", count: 79) + "…")
    }

    @Test("each failure has its message")
    func failureMessages() {
        let cases: [(AssistantFailure, String)] = [
            (.daemon(.noSource), "Turn on screen text or transcripts."),
            (.daemon(.badLimits), "That limit isn't allowed."),
            (.daemon(.badName), "That name can't be used. Use 1 to 64 characters."),
            (.daemon(.nameTaken), "Another assistant already has that name."),
            (.daemon(.tooManyAssistants), "Chronicle allows 16 assistants. Remove one first."),
            (.daemon(.unknownAssistant), "That assistant is no longer on the list."),
            (.daemon(.assistSocketFailed), "The assistant wasn't added, because its connection didn't open."),
            (.daemon(.assistantsUnavailable), "The assistant list didn't load."),
            (.daemon(.invalidRequest), "Chronicle's background service needs an update to use assistants."),
            (.daemon(nil), "Chronicle couldn't make that change."),
            (.daemon(.unknown), "Chronicle couldn't make that change."),
            (.notConnected, "Chronicle isn't running."),
            (.mayHaveBeenAdded, "The assistant may have been added. If it shows Not used yet, remove it."),
            (.unreadable, "Chronicle's reply couldn't be read."),
        ]
        for (failure, message) in cases {
            #expect(AssistantsCopy.message(for: failure) == message, "\(failure)")
        }
    }

    @Test("an error maps to its failure")
    func failureFromError() {
        #expect(AssistantFailure(IPCError.daemonError("x", code: .nameTaken), sent: true) == .daemon(.nameTaken))
        #expect(AssistantFailure(IPCError.malformedResponse("x"), sent: true) == .unreadable)
        #expect(AssistantFailure(IPCError.replyTimedOut, sent: true) == .mayHaveBeenAdded)
        #expect(AssistantFailure(IPCError.replyTimedOut, sent: false) == .notConnected)
        #expect(AssistantFailure(IPCError.notConnected, sent: false) == .notConnected)
        #expect(AssistantFailure(IPCError.responseTooLarge, sent: true) == .unreadable)
        #expect(AssistantFailure(IPCError.invalidUTF8, sent: true) == .unreadable)
        #expect(AssistantFailure(URLError(.badURL), sent: true) == .daemon(nil))
        #expect(AssistantFailure(IPCError.daemonError("x", code: nil), sent: true) == .daemon(nil))
        #expect(AssistantFailure(IPCError.notConnected, sent: true) == .mayHaveBeenAdded)
        #expect(AssistantFailure(IPCError.connectionClosed, sent: false) == .notConnected)
        #expect(AssistantFailure(IPCError.encodingFailed, sent: false) == .daemon(nil))
    }

    @Test("the notes, in plain words")
    func notesInPlainWords() {
        #expect(AssistantsCopy.notes == [
            "What an assistant reads goes to its AI provider.",
            "Transcripts hold other people's words, and those go to the provider too.",
            "The assistant may keep its own copies, and Chronicle can't delete them.",
            "A scheduled job fails while the Mac is locked, unless that assistant may read while locked.",
            "While the token is on the clipboard, any program can read it.",
        ])
    }

    @Test("fixed messages")
    func fixedMessages() {
        #expect(AssistantsCopy.pathTooLong == "Assistants can't connect on this Mac, because the Chronicle data folder's path is too long for their connection.")
        #expect(AssistantsCopy.listUnavailable == "The assistant list didn't load.")
        #expect(AssistantsCopy.socketClosed == "Assistants can't connect right now.")
        #expect(AssistantsCopy.listFailed == "The assistant list couldn't be read.")
        #expect(AssistantsCopy.noAssistants == "No assistants yet.")
        #expect(AssistantsCopy.notUsedYet == "Not used yet")
        #expect(AssistantsCopy.expired == "Expired")
        #expect(AssistantsCopy.removedAssistant == "Removed assistant")
        #expect(AssistantsCopy.copied == "Copied. It clears from the clipboard in 1 minute.")
        #expect(AssistantsCopy.copyFailed == "Couldn't copy the token. Try again.")
        #expect(AssistantsCopy.busy == "Another approval is open. Finish it first.")
        #expect(AssistantsCopy.abandonFailed == "The new assistant may still be on the list. If it shows Not used yet, remove it.")
        #expect(AssistantsCopy.readsFailed == "The read log couldn't be loaded.")
        #expect(AssistantsCopy.added(name: "Claude") == "Claude was added. Hand its token over now. It can be handed over only once.")
        #expect(AssistantsCopy.addedAndSetUp(name: "Claude") == "Claude was added.")
    }

    @Test("a read's range needs both ends")
    func rangeText() {
        let text: (Int64) -> String = { "d\($0)" }
        #expect(AssistantsCopy.rangeText(fromMs: 1, toMs: 2, dateText: text) == "d1 – d2")
        #expect(AssistantsCopy.rangeText(fromMs: nil, toMs: 2, dateText: text) == nil)
        #expect(AssistantsCopy.rangeText(fromMs: 1, toMs: nil, dateText: text) == nil)
    }

    static let allWriteFailures: [ClientWriteFailure] = [
        .desktopRunning, .desktopNotFound, .fileIsLink, .fileNotRegular, .fileUnreadable, .fileTooLarge,
        .serversNotObject, .saveFailed, .noHelper, .claudeNotFound, .claudeTooOld, .claudeTimedOut,
        .claudeCouldNotAdd, .claudeEntryRemoved, .interrupted,
    ]

    @Test("every client write failure has a sentence with no token and no path")
    func everyWriteFailureHasASentence() {
        #expect(Self.allWriteFailures.count == 15)
        for failure in Self.allWriteFailures {
            let text = AssistantsCopy.message(for: failure)
            #expect(!text.isEmpty, "\(failure)")
            #expect(!text.contains("chra_"), "\(failure)")
            #expect(text.range(of: #"(^|[\s~])/\S"#, options: .regularExpression) == nil, "\(failure)")
            // Each sentence says what to do next.
            #expect(["again", "by hand", "Copy Token"].contains { text.contains($0) }, "\(failure)")
        }
    }

    @Test("a lost Claude Code entry says Chronicle's old one was removed")
    func entryRemovedSaysTheOldOneWasRemoved() {
        let text = AssistantsCopy.message(for: .claudeEntryRemoved)
        #expect(text.contains("removed"))
        #expect(text.contains("Copy Token"))
    }

    @Test("the guide link points at the guide")
    func guideURL() {
        #expect(AssistantsCopy.guideURL.absoluteString == "https://github.com/mheuss/chronicle/blob/main/docs/guides/assistants.md")
    }

    @Test("Set Up Again's confirm names the assistant and the remove")
    func setUpAgainConfirm() {
        let text = AssistantsCopy.setUpAgainConfirm(name: "Claude")
        #expect(text.contains("Claude"))
        #expect(text.contains("removes Claude first"))
        #expect(text.contains("Claude Desktop and Claude Code settings"))
        #expect(AssistantsCopy.setUpAgainTitle(name: "Claude") == "Set up Claude again?")
    }

    @Test("a cleanup failure sentence names no file path")
    func cleanupFailedHasNoPath() {
        for client in AssistantClient.allCases {
            let text = AssistantsCopy.cleanupFailed(client)
            #expect(!text.isEmpty)
            #expect(text.range(of: #"(^|[\s~])/\S"#, options: .regularExpression) == nil)
        }
    }
}
#endif
