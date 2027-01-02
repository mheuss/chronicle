import Foundation
import SwiftUI

/// Welcome's facts: the saved data, its folder and its retention (CHR-184 design §7.1).
struct WelcomeContent: View {
    let retention: Retention?

    /// The Text and its accessibility label both use this one string.
    nonisolated static func retentionLabel(_ retention: Retention?) -> String {
        OnboardingCopy.retentionLine(retention)
    }

    private static let folder = OnboardingCopy.dataFolder(
        environment: ProcessInfo.processInfo.environment,
        containerURL: { FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: $0) },
        home: NSHomeDirectory())

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(OnboardingCopy.welcomeIntro)
            Text(OnboardingCopy.welcomeStartsRecording)
            Text(OnboardingCopy.savesHeading).font(.headline).accessibilityAddTraits(.isHeader)
            VStack(alignment: .leading, spacing: 4) {
                ForEach(OnboardingCopy.savesItems, id: \.self) { item in
                    Text("• " + item).accessibilityLabel(item)
                }
            }
            Text(OnboardingCopy.exclusionLine)
            if let folder = Self.folder {
                Text(OnboardingCopy.folderLine(folder))
            }
            let line = Self.retentionLabel(retention)
            Text(line).accessibilityLabel(line)
            Text(OnboardingCopy.internetLine)
        }
        .fixedSize(horizontal: false, vertical: true)
    }
}

/// The menu bar icon, background capture and transcription (design §7.2).
struct ClosingContent: View {
    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(OnboardingCopy.iconHeading).font(.headline).accessibilityAddTraits(.isHeader)
            ForEach(OnboardingCopy.legendRows, id: \.availability) { row in
                HStack(spacing: 8) {
                    Image(systemName: row.symbol)
                        .foregroundStyle(row.tint.color)
                        .accessibilityHidden(true)
                    Text(row.text)
                }
                .accessibilityElement(children: .combine)
                .accessibilityLabel(row.text)
            }
            Text(OnboardingCopy.otherShapesLine)
            #if CHRONICLE_ASSISTANTS
            Text(OnboardingCopy.sparklesLine)
            #endif
            Text(OnboardingCopy.iconClickLine)
            Text(OnboardingCopy.backgroundHeading).font(.headline).accessibilityAddTraits(.isHeader)
            Text(OnboardingCopy.backgroundBody)
            Text(OnboardingCopy.transcriptionHeading).font(.headline).accessibilityAddTraits(.isHeader)
            Text(OnboardingCopy.transcriptionBody)
        }
        .fixedSize(horizontal: false, vertical: true)
    }
}

/// The onboarding window's first page.
struct WelcomeScreen: View {
    let controller: OnboardingWindowController
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            Text(OnboardingCopy.welcomeTitle).font(.title2).accessibilityAddTraits(.isHeader)
            WelcomeContent(retention: controller.model.retention)
            HStack {
                Spacer()
                Button(OnboardingCopy.continueButton) { controller.continueToSteps() }
                    .keyboardShortcut(.defaultAction)
                    .focused($focused)
            }
        }
        .onAppear { focused = true }
    }
}

/// The onboarding window's last page, after Done.
struct ClosingScreen: View {
    let controller: OnboardingWindowController
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            Text(OnboardingCopy.closingTitle).font(.title2).accessibilityAddTraits(.isHeader)
            ClosingContent()
            HStack {
                Spacer()
                Button(OnboardingCopy.closeButton) { controller.close() }
                    .keyboardShortcut(.defaultAction)
                    .focused($focused)
            }
        }
        .onAppear { focused = true }
    }
}
