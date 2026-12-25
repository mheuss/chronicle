import SwiftUI

/// The "Go to" box. It shows the time it understood while the user types.
struct TimeEntryBox: View {
    let dayInView: Date
    @FocusState.Binding var hasFocus: Bool
    let go: @MainActor (Date) -> Void
    let leave: @MainActor () -> Void

    @State private var text = ""
    @State private var time: Date?

    private var understood: String? { LookbackCopy.understood(text, as: time) }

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
                    .accessibilityHint(understood ?? "")
                    .onSubmit { if let time { go(time) } }
                    .onKeyPress(.escape, phases: .down) { _ in
                        leave()
                        return .handled
                    }
            }
            // The space keeps the box in place while the text comes and goes.
            Text(understood ?? " ")
                .font(.callout)
                .accessibilityHidden(true)
        }
        .onChange(of: text) { read() }
        .onChange(of: dayInView) { read() }
    }

    private func read() { time = TimeEntry.time(text, now: Date(), dayInView: dayInView) }
}
