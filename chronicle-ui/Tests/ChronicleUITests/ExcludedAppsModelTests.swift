import Foundation
import Testing
@testable import ChronicleUI

@MainActor
private final class FakeExcludedAppsDaemon: ExcludedAppsDaemonClient {
    enum Call: Equatable {
        case get
        case set([String])
    }
    private(set) var calls: [Call] = []
    var getReplies: [Result<ExcludedAppsResponse, any Error>] = []
    var setReplies: [Result<ExcludedAppsResponse, any Error>] = []
    /// Runs once, while a set request is out.
    var whileOut: (() async -> Void)?
    /// Runs once, while a get request is out.
    var whileGetOut: (() async -> Void)?

    func getExcludedApps() async throws -> ExcludedAppsResponse {
        calls.append(.get)
        let hook = whileGetOut
        whileGetOut = nil
        await hook?()
        guard !getReplies.isEmpty else { throw IPCError.connectionClosed }
        return try getReplies.removeFirst().get()
    }

    func setExcludedApps(_ ids: [String]) async throws -> ExcludedAppsResponse {
        calls.append(.set(ids))
        let hook = whileOut
        whileOut = nil
        await hook?()
        guard !setReplies.isEmpty else { throw IPCError.connectionClosed }
        return try setReplies.removeFirst().get()
    }
}

private func list(ok: Bool = true, _ ids: [String]) -> Result<ExcludedAppsResponse, any Error> {
    .success(ExcludedAppsResponse(ok: ok, bundleIds: ids))
}

private let refused: Result<ExcludedAppsResponse, any Error> = .failure(
    IPCError.daemonError("refused", code: .invalidRequest))

@Suite("Excluded apps model", .watchdog)
@MainActor
struct ExcludedAppsModelTests {
    private let daemon = FakeExcludedAppsDaemon()
    private var model: ExcludedAppsModel { ExcludedAppsModel(daemon: daemon) }

    /// A model that has loaded `ids`.
    private func loaded(_ ids: [String]) async -> ExcludedAppsModel {
        daemon.getReplies = [list(ids)]
        let model = ExcludedAppsModel(daemon: daemon)
        await model.load()
        return model
    }

    @Test func loadShowsTheDaemonList() async {
        let model = await loaded(["com.example.notes"])
        #expect(model.ids == ["com.example.notes"])
        #expect(model.canEdit)
        #expect(!model.isUnavailable)
        #expect(model.error == nil)
    }

    @Test func addSendsTheWholeListAndShowsTheReply() async {
        let model = await loaded(["com.example.a"])
        daemon.setReplies = [list(["com.example.a", "com.example.b"])]
        await model.add("com.example.b")
        #expect(daemon.calls.last == .set(["com.example.a", "com.example.b"]))
        #expect(model.ids == ["com.example.a", "com.example.b"])
        #expect(model.error == nil)
    }

    @Test func removeSendsTheWholeListAndShowsTheReply() async {
        let model = await loaded(["com.example.a", "com.example.b"])
        daemon.setReplies = [list(["com.example.b"])]
        await model.remove("com.example.a")
        #expect(daemon.calls.last == .set(["com.example.b"]))
        #expect(model.ids == ["com.example.b"])
    }

    @Test func failureShowsTheStoredListAndAnError() async {
        let model = await loaded(["com.example.a"])
        daemon.setReplies = [list(ok: false, ["com.example.a"])]
        daemon.getReplies = [list(["com.example.a"])]
        await model.add("com.example.b")
        #expect(model.ids == ["com.example.a"])
        #expect(model.error == ExcludedAppsCopy.notSaved)
        #expect(daemon.calls.last == .get, "a refusal reads the stored list again")
    }

    @Test func invalidRequestOnLoadMeansUnavailable() async {
        daemon.getReplies = [refused]
        let model = model
        await model.load()
        #expect(model.isUnavailable)
        #expect(!model.canEdit)
    }

    @Test func refusedIdOnAddShowsAnInlineError() async {
        let model = await loaded([])
        await model.add("not a bundle id")
        await model.add(ExcludedAppsModel.chronicleId)
        #expect(model.error == ExcludedAppsCopy.unusableId)
        #expect(daemon.calls == [.get], "nothing was sent")
    }

    @Test func controlsAreBusyUntilTheReply() async {
        let model = await loaded([])
        daemon.setReplies = [list(["com.example.a"])]
        var busyWhileOut = false
        daemon.whileOut = { busyWhileOut = model.isBusy }
        await model.add("com.example.a")
        #expect(busyWhileOut)
        #expect(!model.isBusy)
    }

    @Test func chosenAppWithoutBundleIdIsRefusedInline() async throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString)
            .appendingPathComponent("Plain.app")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir.deletingLastPathComponent()) }
        let model = await loaded([])
        await model.addChosenApp(at: dir)
        #expect(model.error == ExcludedAppsCopy.unusableId)
        #expect(daemon.calls == [.get])
    }

    @Test func uninstalledDefaultShowsItsKnownName() {
        #expect(ExcludedAppsModel.name(for: "com.bitwarden.desktop", installed: nil) == "Bitwarden")
        #expect(ExcludedAppsModel.name(for: "com.example.gone", installed: nil) == "com.example.gone")
        #expect(ExcludedAppsModel.name(for: "com.example.here", installed: "Here") == "Here")
    }

    @Test func runningAppsLeaveOutListedAndChronicle() {
        let running = [
            RunningApp(bundleId: "com.example.a", name: "A"),
            RunningApp(bundleId: ExcludedAppsModel.chronicleId, name: "Chronicle"),
            RunningApp(bundleId: "dev.heuss.chronicle.daemon", name: "chronicle-daemon"),
            RunningApp(bundleId: "Dev.Heuss.Chronicle.Helper", name: "Helper"),
            RunningApp(bundleId: "dev.heuss.chronicler", name: "Not ours"),
            RunningApp(bundleId: "com.example.b", name: "B"),
        ]
        #expect(
            ExcludedAppsModel.addable(running, listed: ["com.example.a"])
                == [
                    RunningApp(bundleId: "dev.heuss.chronicler", name: "Not ours"),
                    RunningApp(bundleId: "com.example.b", name: "B"),
                ])
    }

    @Test func refusalWhileSettingsUnreadableShowsTheReadErrorText() async {
        let model = await loaded(["com.example.a"])
        model.currentHoldKind = { "settings_unreadable" }
        daemon.setReplies = [list(ok: false, ["com.example.a"])]
        daemon.getReplies = [list(ok: false, [])]
        await model.add("com.example.b")
        #expect(model.error == ExcludedAppsCopy.settingsUnreadable)
    }

    @Test func anEditFromAListReadWhileUnreadableIsNeverSent() async {
        daemon.getReplies = [list(ok: false, [])]
        let model = model
        await model.holdChanged(to: "settings_unreadable")
        await model.load()
        #expect(!model.canEdit)
        #expect(model.error == ExcludedAppsCopy.settingsUnreadable)
        await model.add("com.example.b")
        #expect(daemon.calls == [.get], "no edit from a list read while unreadable")

        daemon.getReplies = [list(["com.example.a"])]
        await model.holdChanged(to: nil)
        #expect(model.canEdit)
        #expect(model.ids == ["com.example.a"])
        #expect(model.error == nil, "the read error clears once the list reads")
        daemon.setReplies = [list(["com.example.a", "com.example.b"])]
        await model.add("com.example.b")
        #expect(daemon.calls == [.get, .get, .set(["com.example.a", "com.example.b"])])
    }

    @Test func aRefusedSetReadsTheStoredListAgain() async {
        let model = await loaded(["com.example.a"])
        daemon.setReplies = [refused]
        daemon.getReplies = [list(["com.example.a", "com.example.c"])]
        await model.add("com.example.b")
        #expect(model.error == ExcludedAppsCopy.refused)
        #expect(model.ids == ["com.example.a", "com.example.c"])
    }

    @Test func aLostReplyReadsTheStoredListAgain() async {
        let model = await loaded(["com.example.a"])
        daemon.setReplies = [.failure(IPCError.connectionClosed)]
        daemon.getReplies = [list(["com.example.a", "com.example.b"])]
        await model.add("com.example.b")
        #expect(model.error == ExcludedAppsCopy.notSaved)
        #expect(model.ids == ["com.example.a", "com.example.b"])
    }

    @Test func addingAListedAppSendsNothing() async {
        let model = await loaded(["com.example.a"])
        await model.add("com.example.a")
        #expect(daemon.calls == [.get])
    }

    @Test func aChosenAppIsAddedByItsBundleId() async throws {
        let app = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString)
            .appendingPathComponent("Zephyrly.app")
        let contents = app.appendingPathComponent("Contents")
        try FileManager.default.createDirectory(at: contents, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: app.deletingLastPathComponent()) }
        let plist: [String: Any] = [
            "CFBundleIdentifier": "com.example.zephyrly", "CFBundlePackageType": "APPL",
        ]
        try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
            .write(to: contents.appendingPathComponent("Info.plist"))
        let model = await loaded([])
        daemon.setReplies = [list(["com.example.zephyrly"])]
        await model.addChosenApp(at: app)
        #expect(daemon.calls.last == .set(["com.example.zephyrly"]))
    }

    @Test func aListOver64ShrinksInTheTabUntilItFits() async {
        let many = (0..<66).map { "com.example.app\($0)" }
        let model = await loaded(many)
        await model.remove(many[0])
        #expect(model.ids.count == 65)
        #expect(model.error == ExcludedAppsCopy.tooMany(over: 1))
        #expect(daemon.calls == [.get], "nothing sent while it doesn't fit")
        daemon.setReplies = [list(Array(many.dropFirst(2)))]
        await model.remove(many[1])
        #expect(daemon.calls.last == .set(Array(many.dropFirst(2))))
        #expect(model.ids.count == 64)
    }

    @Test func aHoldClearingWhileARequestIsOutReadsTheListAfterIt() async {
        daemon.getReplies = [list(["com.example.a"])]
        let model = model
        await model.load()
        await model.holdChanged(to: "settings_unreadable")
        daemon.setReplies = [list(["com.example.a", "com.example.b"])]
        daemon.getReplies = [list(["com.example.a", "com.example.b", "com.example.c"])]
        daemon.whileOut = { await model.holdChanged(to: nil) }
        await model.add("com.example.b")
        #expect(daemon.calls.last == .get, "read again once the set ended")
        #expect(model.ids == ["com.example.a", "com.example.b", "com.example.c"])
        #expect(model.canEdit)
    }

    @Test func excludedAppsModelReadsTheHoldKindFromStatus() throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let json = #"{"type":"status","ok":true,"data":{"uptime_secs":1,"version":"v","exclusion_hold":{"kind":"settings_unreadable","since_ms":1}}}"#
        let status = try decoder.decode(StatusResponse.self, from: Data(json.utf8))
        #expect(ExcludedAppsModel.holdKind(status) == "settings_unreadable")
        #expect(ExcludedAppsModel.holdKind(nil) == nil)
    }

    @Test func addingAtSixtyFourSaysTheListIsFull() async {
        let model = await loaded((0..<64).map { "com.example.app\($0)" })
        await model.add("com.example.more")
        #expect(model.error == ExcludedAppsCopy.full)
        #expect(daemon.calls == [.get])
    }

    @Test func aReloadDropsStagedRemovesAndTheirText() async {
        let many = (0..<66).map { "com.example.app\($0)" }
        let model = await loaded(many)
        await model.remove(many[0])
        #expect(model.error != nil)
        daemon.getReplies = [list(many)]
        await model.load()
        #expect(model.ids.count == 66)
        #expect(model.error == nil, "no text left over from the dropped remove")
    }

    @Test func addingOverSixtyFourSaysHowManyToRemove() async {
        let model = await loaded((0..<66).map { "com.example.app\($0)" })
        await model.add("com.example.more")
        #expect(model.error == ExcludedAppsCopy.tooMany(over: 2))
        #expect(daemon.calls == [.get])
    }

    @Test func aFailedSaveIntoAnUnreadableFileKeepsTheReadErrorText() async {
        let model = await loaded(["com.example.a"])
        daemon.setReplies = [refused]
        daemon.getReplies = [list(ok: false, [])]
        await model.add("com.example.b")
        #expect(!model.canEdit)
        #expect(model.error == ExcludedAppsCopy.settingsUnreadable)
    }

    @Test func aChoiceAfterTheTabLockedIsNotSentAndKeepsTheReadError() async {
        daemon.getReplies = [list(ok: false, [])]
        let model = model
        await model.load()
        await model.add("com.example.b")
        #expect(daemon.calls == [.get])
        #expect(model.error == ExcludedAppsCopy.settingsUnreadable)
        await model.addChosenApp(at: URL(fileURLWithPath: "/nonexistent/Zephyrly.app"))
        #expect(model.error == ExcludedAppsCopy.settingsUnreadable, "a chosen app with no id too")
    }

    @Test func aHoldClearingDuringAFailedSavesReadReadsAgain() async {
        let model = await loaded(["com.example.a"])
        await model.holdChanged(to: "settings_unreadable")
        daemon.setReplies = [refused]
        daemon.getReplies = [list(ok: false, []), list(["com.example.a", "com.example.c"])]
        daemon.whileGetOut = { await model.holdChanged(to: nil) }
        await model.add("com.example.b")
        #expect(daemon.calls.suffix(2) == [.get, .get])
        #expect(model.canEdit)
        #expect(model.ids == ["com.example.a", "com.example.c"])
    }

    @Test func aChoiceWhileTheListIsBeingReadSaysToTryAgain() async {
        let model = await loaded(["com.example.a"])
        daemon.getReplies = [list(["com.example.a"])]
        var seen: String?
        daemon.whileGetOut = {
            await model.add("com.example.b")
            seen = model.error
        }
        await model.load()
        #expect(seen == ExcludedAppsCopy.busy)
        #expect(!daemon.calls.contains(.set(["com.example.a", "com.example.b"])))
    }

    @Test func holdChangesDuringEachFollowUpReadReadAgainEachTime() async {
        let model = await loaded(["com.example.a"])
        await model.holdChanged(to: "settings_unreadable")
        daemon.getReplies = [list(ok: false, []), list(ok: false, []), list(["com.example.a"])]
        daemon.whileGetOut = {
            await model.holdChanged(to: nil)
            daemon.whileGetOut = {
                await model.holdChanged(to: "settings_unreadable")
                await model.holdChanged(to: nil)
            }
        }
        await model.load()
        #expect(daemon.calls.filter { $0 == .get }.count == 4, "the first load and three reads")
        #expect(model.canEdit)
    }

    @Test func noChronicleBundleIsUsable() {
        #expect(!ExcludedAppsModel.isUsable("dev.heuss.chronicle.daemon"))
        #expect(!ExcludedAppsModel.isUsable("Dev.Heuss.Chronicle.UI"))
        #expect(ExcludedAppsModel.isUsable("dev.heuss.chronicler"))
    }
}
