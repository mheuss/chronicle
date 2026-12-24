import Foundation
import Testing
@testable import ChronicleUI

@MainActor
private final class FakeRetentionDaemon: RetentionDaemonClient {
    struct Sent: Equatable {
        let days: Int64
        let confirmed: Bool
    }
    private(set) var sent: [Sent] = []
    var replies: [Result<SetRetentionResponse, any Error>] = []
    /// Runs once, while a request is out.
    var whileOut: (() async -> Void)?

    func setRetention(days: Int64, confirmed: Bool) async throws -> SetRetentionResponse {
        sent.append(Sent(days: days, confirmed: confirmed))
        let hook = whileOut
        whileOut = nil
        await hook?()
        guard !replies.isEmpty else { throw IPCError.connectionClosed }
        return try replies.removeFirst().get()
    }
}

private func reply(
    ok: Bool, _ retention: Retention, asks loss: RetentionLoss? = nil
) -> Result<SetRetentionResponse, any Error> {
    .success(SetRetentionResponse(
        type: "set_retention", ok: ok, retention: retention, needsConfirmation: loss))
}

private let loss = RetentionLoss(screenshots: 3, audioSegments: 1, cutoffMs: 1)

@Suite("Retention model", .watchdog)
@MainActor
struct RetentionModelTests {
    private let daemon = FakeRetentionDaemon()
    private let model = RetentionModel()

    @Test func aLongerPeriodIsSentOnceWithNoQuestion() async {
        daemon.replies = [reply(ok: true, .days(90))]
        await model.choose(90, using: daemon)
        #expect(daemon.sent == [.init(days: 90, confirmed: false)])
        #expect(!model.isAsking)
        #expect(model.error == nil)
        #expect(!model.isBusy)
    }

    @Test func aShorterPeriodAsksAndCancelSendsNothing() async {
        daemon.replies = [reply(ok: false, .days(30), asks: loss)]
        await model.choose(7, using: daemon)
        #expect(model.isAsking)
        #expect(model.pending == RetentionModel.Pending(days: 7, loss: loss))
        #expect(model.error == nil)

        model.cancel()
        #expect(!model.isAsking)
        #expect(daemon.sent == [.init(days: 7, confirmed: false)])
    }

    /// SwiftUI clears the alert's binding as a button is pressed, so `cancel`
    /// can run before `confirm`.
    @Test func confirmSendsTheConfirmedRequestEvenAfterTheAlertCloses() async throws {
        daemon.replies = [reply(ok: false, .days(30), asks: loss), reply(ok: true, .days(7))]
        await model.choose(7, using: daemon)
        let asked = try #require(model.pending)
        model.cancel()
        await model.confirm(asked, using: daemon)
        #expect(daemon.sent == [.init(days: 7, confirmed: false), .init(days: 7, confirmed: true)])
        #expect(!model.isAsking)
        #expect(model.error == nil)
    }

    @Test func aConfirmedRequestNeverAsksAgain() async throws {
        daemon.replies = [
            reply(ok: false, .days(30), asks: loss), reply(ok: false, .days(30), asks: loss),
        ]
        await model.choose(7, using: daemon)
        await model.confirm(try #require(model.pending), using: daemon)
        #expect(!model.isAsking)
        #expect(model.error == RetentionCopy.notChanged)
    }

    @Test func aRefusalSaysNothingChanged() async {
        daemon.replies = [reply(ok: false, .days(30))]
        await model.choose(90, using: daemon)
        #expect(model.error == RetentionCopy.notChanged)
        #expect(!model.isAsking)
    }

    /// The reply an old daemon gives is pinned on its side by
    /// `server_answers_an_unknown_request_and_keeps_the_connection`.
    @Test func anOldDaemonNeedsAnUpdate() async {
        daemon.replies = [.failure(IPCError.daemonError("invalid request", code: .invalidRequest))]
        await model.choose(90, using: daemon)
        #expect(model.error == RetentionCopy.needsDaemonUpdate)
    }

    @Test func anyOtherFailureIsUnconfirmedAndNeverResent() async {
        let failures: [IPCError] = [
            .connectionClosed, .replyTimedOut, .notConnected, .malformedResponse("x"),
            .daemonError("x", code: .unknown), .daemonError("x", code: nil),
        ]
        for error in failures {
            daemon.replies = [.failure(error)]
            await model.choose(90, using: daemon)
            #expect(model.error == RetentionCopy.unconfirmed)
            #expect(!model.isBusy)
        }
        #expect(daemon.sent.count == failures.count)
    }

    @Test func aLostReplyToAConfirmedRequestIsUnconfirmedToo() async throws {
        daemon.replies = [reply(ok: false, .days(30), asks: loss), .failure(IPCError.connectionClosed)]
        await model.choose(7, using: daemon)
        await model.confirm(try #require(model.pending), using: daemon)
        #expect(model.error == RetentionCopy.unconfirmed)
        #expect(daemon.sent.count == 2)
    }

    @Test func aNewChoiceOrReopeningSettingsClearsTheError() async {
        daemon.replies = [reply(ok: false, .days(30)), reply(ok: true, .days(90))]
        await model.choose(90, using: daemon)
        #expect(model.error != nil)
        await model.choose(90, using: daemon)
        #expect(model.error == nil)

        daemon.replies = [reply(ok: false, .days(30))]
        await model.choose(90, using: daemon)
        model.settingsOpened()
        #expect(model.error == nil)
    }

    @Test func reopeningSettingsDropsAnOldQuestion() async {
        daemon.replies = [reply(ok: false, .days(30), asks: loss)]
        await model.choose(7, using: daemon)
        #expect(model.isAsking)
        model.settingsOpened()
        #expect(!model.isAsking)
        #expect(daemon.sent.count == 1)
    }

    @Test func aQuestionThatArrivesAfterSettingsClosesIsDropped() async {
        daemon.replies = [reply(ok: false, .days(30), asks: loss), reply(ok: false, .days(30), asks: loss)]
        daemon.whileOut = { [model] in model.settingsClosed() }
        await model.choose(7, using: daemon)
        #expect(!model.isAsking)

        await model.choose(7, using: daemon)
        #expect(model.isAsking, "a pick means the window is open again")
        model.settingsClosed()
        #expect(!model.isAsking)
    }

    @Test func aQuestionThatArrivesAfterSettingsReopensIsAsked() async {
        daemon.replies = [reply(ok: false, .days(30), asks: loss)]
        daemon.whileOut = { [model] in
            model.settingsClosed()
            model.settingsOpened()
        }
        await model.choose(7, using: daemon)
        #expect(model.isAsking)
    }

    @Test func aChoiceWhileAQuestionIsOpenIsIgnored() async {
        daemon.replies = [reply(ok: false, .days(30), asks: loss)]
        await model.choose(7, using: daemon)
        await model.choose(14, using: daemon)
        #expect(daemon.sent == [.init(days: 7, confirmed: false)])
        #expect(model.pending?.days == 7)
        #expect(model.isAsking)
    }

    @Test func aSecondChoiceWhileOneIsOutIsIgnored() async {
        daemon.replies = [reply(ok: true, .days(90))]
        daemon.whileOut = { [model, daemon] in
            #expect(model.isBusy)
            await model.choose(180, using: daemon)
        }
        await model.choose(90, using: daemon)
        #expect(daemon.sent == [.init(days: 90, confirmed: false)])
        #expect(!model.isBusy)
    }
}
