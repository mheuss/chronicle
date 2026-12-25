import SwiftUI

/// The "Go to" box. It shows the time it understood while the user types, and
/// then why the player is not at that time.
struct TimeEntryBox: View {
    let dayInView: Date
    let notice: String?
    /// Goes up with each notice.
    let noticeCount: Int
    @FocusState.Binding var hasFocus: Bool
    let go: @MainActor (Date) -> Void
    let leave: @MainActor () -> Void

    @State private var text = ""
    @State private var time: Date?
    @State private var hasTypedSinceNotice = false

    private var line: String? {
        Self.line(
            understood: LookbackCopy.understood(text, as: time), notice: notice,
            hasTypedSinceNotice: hasTypedSinceNotice)
    }

    static func line(understood: String?, notice: String?, hasTypedSinceNotice: Bool) -> String? {
        hasTypedSinceNotice ? understood : notice ?? understood
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack {
                Button("Go to") { hasFocus = true }
                    .buttonStyle(.plain)
                    .keyboardShortcut("l", modifiers: .command)
                    .focusable(false)
                    .accessibilityHidden(true)
                TextField("Go to", text: $text, prompt: Text(verbatim: "2:30 pm"))
                    .labelsHidden()
                    .textFieldStyle(.roundedBorder)
                    .focused($hasFocus)
                    .accessibilityLabel("Go to")
                    .accessibilityHint(line ?? "")
                    .onSubmit {
                        if let time {
                            go(time)
                        } else if let line {
                            // The focus stays in the box, so VoiceOver would not read the new line.
                            // Return selects the text after this. VoiceOver would read that
                            // instead of a message posted now.
                            Task { AccessibilityNotification.Announcement(line).post() }
                        }
                    }
                    .onKeyPress(.escape, phases: .down) { _ in
                        leave()
                        return .handled
                    }
            }
            // The space keeps the box in place while the text comes and goes.
            Text(line ?? " ")
                .font(.callout)
                .accessibilityHidden(true)
        }
        .onChange(of: text) {
            hasTypedSinceNotice = true
            read()
        }
        .onChange(of: noticeCount) { hasTypedSinceNotice = false }
        .onChange(of: dayInView) { read() }
    }

    private func read() { time = TimeEntry.time(text, now: Date(), dayInView: dayInView) }
}
