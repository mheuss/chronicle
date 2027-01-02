import Carbon.HIToolbox
import Foundation
import Testing
@testable import ChronicleUI

// Serialized because every test shares one defaults domain.
@Suite("Pause shortcut recording", .serialized, .watchdog)
@MainActor
final class PauseShortcutRecordingTests {
    private let suite = "dev.heuss.chronicle.tests.PauseShortcutRecording"

    init() {
        UserDefaults().removePersistentDomain(forName: suite)
    }

    deinit {
        UserDefaults().removePersistentDomain(forName: suite)
    }

    private static let saved = PauseShortcutCombo(keyCode: UInt32(kVK_ANSI_P), carbonModifiers: UInt32(controlKey | optionKey), keyLabel: "P")
    private static let other = PauseShortcutCombo(keyCode: UInt32(kVK_ANSI_K), carbonModifiers: UInt32(controlKey | cmdKey), keyLabel: "K")
    private static let weak = PauseShortcutCombo(keyCode: UInt32(kVK_ANSI_P), carbonModifiers: UInt32(cmdKey), keyLabel: "P")

    private func store(with combo: PauseShortcutCombo? = nil) -> UserDefaults {
        let defaults = UserDefaults(suiteName: suite)!
        combo?.save(to: defaults)
        return defaults
    }

    @Test func freshDefaultsRegisterNothing() {
        let registrar = FakeRegistrar()
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store())
        shortcut.launch()
        #expect(shortcut.combo == nil)
        #expect(registrar.registered.isEmpty)
    }

    @Test func launchRegistersTheSavedCombo() {
        let registrar = FakeRegistrar()
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store(with: Self.saved))
        shortcut.launch()
        #expect(registrar.registered == [Self.saved])
        #expect(shortcut.error == nil)
    }

    @Test func launchSkipsASavedComboThatIsNowReserved() {
        let registrar = FakeRegistrar()
        let system = [SymbolicHotKey(keyCode: Self.saved.keyCode, carbonModifiers: Self.saved.carbonModifiers, enabled: true)]
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store(with: Self.saved), symbolic: system)
        shortcut.launch()
        #expect(registrar.registered.isEmpty)
        #expect(shortcut.error == .reservedBySystem)
    }

    @Test func beginRecordingClearsTheError() {
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), defaults: store())
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.finishRecording(Self.weak)
        #expect(shortcut.error == .needsTwoModifiers)
        shortcut.beginRecording()
        #expect(shortcut.error == nil)
    }

    @Test func beginRecordingUnregisters() {
        let registrar = FakeRegistrar()
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store(with: Self.saved))
        shortcut.launch()
        shortcut.beginRecording()
        #expect(shortcut.isRecording)
        #expect(!registrar.isRegistered)
    }

    @Test func finishRecordingSavesAndRegisters() {
        let registrar = FakeRegistrar()
        let defaults = store(with: Self.saved)
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: defaults)
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.finishRecording(Self.other)
        #expect(!shortcut.isRecording)
        #expect(shortcut.combo == Self.other)
        #expect(PauseShortcutCombo.load(from: defaults) == Self.other)
        #expect(registrar.registered.last == Self.other)
        #expect(registrar.isRegistered)
    }

    @Test func refusalRegistersTheSavedComboAgain() {
        let registrar = FakeRegistrar()
        let defaults = store(with: Self.saved)
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: defaults)
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.finishRecording(Self.weak)
        #expect(!shortcut.isRecording)
        #expect(shortcut.error == .needsTwoModifiers)
        #expect(shortcut.combo == Self.saved)
        #expect(PauseShortcutCombo.load(from: defaults) == Self.saved)
        #expect(registrar.registered.last == Self.saved)
        #expect(registrar.isRegistered)
    }

    @Test func cancelRegistersTheSavedComboAgain() {
        let registrar = FakeRegistrar()
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store(with: Self.saved))
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.cancelRecording()
        #expect(!shortcut.isRecording)
        #expect(registrar.isRegistered)
        #expect(registrar.registered == [Self.saved, Self.saved])
    }

    @Test func windowResignCancelsRecording() {
        let registrar = FakeRegistrar()
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store(with: Self.saved))
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.windowResignedKey()
        #expect(!shortcut.isRecording)
        #expect(registrar.isRegistered)
    }

    @Test func clearDuringRecordingRegistersNothing() {
        let registrar = FakeRegistrar()
        let defaults = store(with: Self.saved)
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: defaults)
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.showBareKeyError()
        shortcut.clear()
        #expect(shortcut.error == nil)
        #expect(!shortcut.isRecording)
        #expect(shortcut.combo == nil)
        #expect(PauseShortcutCombo.load(from: defaults) == nil)
        #expect(registrar.registered == [Self.saved])
        #expect(!registrar.isRegistered)
    }

    @Test func nonzeroStatusSetsTheError() {
        let registrar = FakeRegistrar()
        registrar.nextStatus = OSStatus(eventHotKeyExistsErr)
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store())
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.finishRecording(Self.other)
        #expect(shortcut.error == .registrationFailed(OSStatus(eventHotKeyExistsErr)))
        #expect(shortcut.combo == Self.other)
    }

    @Test func bareKeyErrorKeepsRecording() {
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), defaults: store())
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.showBareKeyError()
        #expect(shortcut.isRecording)
        #expect(shortcut.error == .needsTwoModifiers)
    }

    @Test func aFailedReRegistrationOutranksTheRefusal() {
        let registrar = FakeRegistrar()
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store(with: Self.saved))
        shortcut.launch()
        shortcut.beginRecording()
        registrar.nextStatus = OSStatus(eventHotKeyExistsErr)
        shortcut.finishRecording(Self.weak)
        #expect(shortcut.error == .registrationFailed(OSStatus(eventHotKeyExistsErr)))
        #expect(!registrar.isRegistered)
    }

    @Test func launchWhileRecordingChangesNothing() {
        let registrar = FakeRegistrar()
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store(with: Self.saved))
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.showBareKeyError()
        shortcut.launch()
        #expect(shortcut.isRecording)
        #expect(!registrar.isRegistered)
        #expect(registrar.registered == [Self.saved])
        #expect(shortcut.error == .needsTwoModifiers)
    }

    @Test func recordingAReservedComboIsRefused() {
        let registrar = FakeRegistrar()
        let system = [SymbolicHotKey(keyCode: Self.other.keyCode, carbonModifiers: Self.other.carbonModifiers, enabled: true)]
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store(with: Self.saved), symbolic: system)
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.finishRecording(Self.other)
        #expect(shortcut.error == .reservedBySystem)
        #expect(shortcut.combo == Self.saved)
        #expect(registrar.registered.last == Self.saved)
        #expect(registrar.isRegistered)
    }

    @Test func aGoodComboClearsAnEarlierBareKeyError() {
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), defaults: store())
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.showBareKeyError()
        shortcut.finishRecording(Self.other)
        #expect(shortcut.error == nil)
        #expect(shortcut.combo == Self.other)
    }

    @Test func cancelWithNoSavedComboClearsTheBareKeyError() {
        let registrar = FakeRegistrar()
        let shortcut = makeShortcut(daemon: FakePauseDaemon(), registrar: registrar, defaults: store())
        shortcut.launch()
        shortcut.beginRecording()
        shortcut.showBareKeyError()
        shortcut.cancelRecording()
        #expect(!shortcut.isRecording)
        #expect(shortcut.error == nil)
        #expect(registrar.registered.isEmpty)
    }
}
