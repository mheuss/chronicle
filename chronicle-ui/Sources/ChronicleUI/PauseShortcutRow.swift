import AppKit
import Carbon.HIToolbox
import SwiftUI

/// What the pause shortcut row says (design §3).
enum PauseShortcutCopy {
    static let label = "Pause shortcut"
    static let notSet = "Not set"
    static let recording = "Type a shortcut…"
    static let clear = "Clear"
    static let help = "Pauses and resumes capture, like the Pause Capture button. Works while Chronicle's menu bar app is running."
    static let secureInput = "It may not work while a password field has focus."

    static func message(_ error: PauseShortcutError) -> String {
        switch error {
        case .needsTwoModifiers: "Use two of ⌃, ⌥ and ⌘"
        case .reservedBySystem: "macOS already uses this shortcut"
        case .registrationFailed(let status): "Couldn't set this shortcut (error \(status))"
        }
    }

    /// The recorder's VoiceOver value. It carries the error while one shows,
    /// because VoiceOver re-reads the value when recording ends and that read
    /// can drown out an announcement posted at the same moment.
    static func recorderValue(_ title: String, error: PauseShortcutError?) -> String {
        guard let error else { return title }
        return title + ", " + message(error)
    }

    /// The error announcement, at high priority. In the VM, VoiceOver still
    /// didn't speak it when recording ended, so the recorder's value carries
    /// the error too.
    static func announcement(_ error: PauseShortcutError) -> [NSAccessibility.NotificationUserInfoKey: Any] {
        [.announcement: label + ": " + message(error),
         .priority: NSAccessibilityPriorityLevel.high.rawValue]
    }
}

/// The recorder on the General tab. While recording it takes every keyDown
/// in the app, so no other control acts on it.
struct PauseShortcutRow: View {
    @Environment(PauseShortcut.self) private var shortcut
    @State private var monitor: Any?
    @State private var recordingWindow: NSWindow?
    /// Bumped when the keyboard layout may have changed, so the key name is
    /// drawn again.
    @State private var layoutGeneration = 0

    var body: some View {
        let title = title
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Button(title) {
                    if shortcut.isRecording { shortcut.cancelRecording() } else { begin() }
                }
                .accessibilityLabel(PauseShortcutCopy.label)
                .accessibilityValue(PauseShortcutCopy.recorderValue(title, error: shortcut.error))
                if shortcut.combo != nil, !shortcut.isRecording {
                    Button(PauseShortcutCopy.clear) { shortcut.clear() }
                }
            }
            if let error = shortcut.error {
                Text(PauseShortcutCopy.message(error)).font(.caption).foregroundStyle(.red)
            }
            Text(PauseShortcutCopy.help + " " + PauseShortcutCopy.secureInput)
                .font(.caption).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .onChange(of: shortcut.isRecording) { _, recording in
            if !recording { removeMonitor() }
        }
        .onChange(of: shortcut.error) { _, error in
            if let error {
                NSAccessibility.post(element: NSApp!, notification: .announcementRequested,
                                     userInfo: PauseShortcutCopy.announcement(error))
            }
        }
        .onReceive(NotificationCenter.default.publisher(for: NSWindow.didResignKeyNotification)) { note in
            guard let window = note.object as? NSWindow, window === recordingWindow else { return }
            shortcut.windowResignedKey()
        }
        .onReceive(NotificationCenter.default.publisher(for: NSTextInputContext.keyboardSelectionDidChangeNotification)) { _ in
            layoutGeneration += 1
        }
        // AppKit may not post the selection change while another app is in
        // front, so coming back to the app redraws too.
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            layoutGeneration += 1
        }
        .onDisappear {
            shortcut.cancelRecording()
            removeMonitor()
        }
    }

    private var title: String {
        _ = layoutGeneration
        if shortcut.isRecording { return PauseShortcutCopy.recording }
        return shortcut.combo?.displayString() ?? PauseShortcutCopy.notSet
    }

    private func begin() {
        removeMonitor()
        recordingWindow = NSApp.keyWindow
        shortcut.beginRecording()
        let model = shortcut
        // A monitor that outlives recording passes keys through, so a late key
        // can't clear or change the saved combo.
        monitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { event in
            let consumed = MainActor.assumeIsolated { () -> Bool in
                guard model.isRecording else { return false }
                Self.handle(event, model)
                return true
            }
            return consumed ? nil : event
        }
    }

    private func removeMonitor() {
        if let monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
        recordingWindow = nil
    }

    /// Esc cancels, a bare Delete clears, other bare keys show the rule, and
    /// the first key with ⌃, ⌥ or ⌘ is checked and saved.
    @MainActor
    private static func handle(_ event: NSEvent, _ shortcut: PauseShortcut) {
        let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
        guard flags.intersection([.command, .control, .option]).isEmpty else {
            shortcut.finishRecording(PauseShortcutCombo(event: event))
            return
        }
        switch Int(event.keyCode) {
        case kVK_Escape: shortcut.cancelRecording()
        case kVK_Delete: shortcut.clear()
        default: shortcut.showBareKeyError()
        }
    }
}
