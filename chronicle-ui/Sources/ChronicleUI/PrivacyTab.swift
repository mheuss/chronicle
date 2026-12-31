import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// The Privacy tab in Settings: the excluded app list, with adds from the
/// running apps or a chosen `.app`, and removes.
struct PrivacyTab: View {
    @Environment(DaemonConnection.self) private var connection
    @State private var model: ExcludedAppsModel?

    private var holdKind: String? {
        ExcludedAppsModel.holdKind(connection.currentStatus)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(ExcludedAppsCopy.heading).font(.headline)
            Text(ExcludedAppsCopy.explanation)
                .fixedSize(horizontal: false, vertical: true)
            if let model {
                content(model)
            } else {
                ProgressView()
            }
            Text(ExcludedAppsCopy.footer)
                .font(.footnote)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .task {
            let model = model ?? ExcludedAppsModel(daemon: connection)
            model.currentHoldKind = { [connection] in
                ExcludedAppsModel.holdKind(connection.currentStatus)
            }
            self.model = model
            await model.holdChanged(to: holdKind)
            await model.load()
        }
        .onChange(of: holdKind) { _, kind in
            guard let model else { return }
            Task { await model.holdChanged(to: kind) }
        }
        .background(KeyLoopRefresh(token: model?.isUnavailable ?? false))
    }

    @ViewBuilder
    private func content(_ model: ExcludedAppsModel) -> some View {
        if model.isUnavailable {
            HStack {
                Label(ExcludedAppsCopy.unavailable, systemImage: "exclamationmark.triangle")
                Button("Retry") { Task { await model.load() } }
                    .disabled(model.isBusy)
                    .accessibilityHint("Loads the excluded app list again")
            }
        } else {
            // A VStack, not a List, so every Remove button joins the Tab order.
            ScrollView {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(model.ids, id: \.self) { id in
                        row(id, model: model)
                    }
                }
                .padding(6)
            }
            .frame(minHeight: 160)
            .border(Color.secondary.opacity(0.3))
            .accessibilityElement(children: .contain)
            .accessibilityLabel("Excluded apps")
            HStack {
                Menu("Add Running App") {
                    let apps = ExcludedAppsModel.addable(
                        ExcludedAppsModel.runningApps(), listed: model.ids)
                    if apps.isEmpty {
                        Button(ExcludedAppsCopy.noRunningApps) {}.disabled(true)
                    }
                    ForEach(apps, id: \.bundleId) { app in
                        Button(app.name) { Task { await model.add(app.bundleId) } }
                    }
                }
                .accessibilityHint("Adds a running app to the excluded list")
                Button("Choose App…") { choose(model) }
                    .accessibilityHint("Picks an app to add to the excluded list")
            }
            .disabled(!model.canEdit || model.isBusy)
            // Locked until a read succeeds. Retry covers a read that Status
            // gave no hold change to repeat, such as during a budget hold.
            if !model.canEdit, !model.isBusy {
                HStack {
                    if model.error == nil { Text(ExcludedAppsCopy.locked) }
                    Button("Retry") { Task { await model.load() } }
                        .accessibilityHint("Reads the saved list again")
                }
            }
            if let error = model.error {
                Label(error, systemImage: "exclamationmark.circle")
                    .accessibilityLabel("Error: \(error)")
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func row(_ id: String, model: ExcludedAppsModel) -> some View {
        let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: id)
        let name = ExcludedAppsModel.displayName(for: id, at: url)
        let icon = url.map { NSWorkspace.shared.icon(forFile: $0.path) }
            ?? NSWorkspace.shared.icon(for: .application)
        return HStack {
            HStack {
                Image(nsImage: icon)
                    .resizable()
                    .frame(width: 20, height: 20)
                    .accessibilityLabel(name)
                // The icon carries the name, so VoiceOver reads it once.
                Text(name).accessibilityHidden(true)
            }
            .accessibilityElement(children: .combine)
            Spacer()
            Button("Remove") { Task { await model.remove(id) } }
                .disabled(!model.canEdit || model.isBusy)
                .accessibilityLabel("Remove \(name) from the excluded list")
                .accessibilityInputLabels(["Remove \(name)", "Remove"])
        }
    }

    /// Opens the panel with `begin`, never `runModal`, which would freeze the
    /// main actor from inside a task.
    private func choose(_ model: ExcludedAppsModel) {
        let panel = NSOpenPanel()
        panel.allowedContentTypes = [.application]
        panel.allowsMultipleSelection = false
        panel.canChooseDirectories = false
        panel.directoryURL = URL(fileURLWithPath: "/Applications")
        panel.begin { response in
            guard response == .OK, let url = panel.url else { return }
            Task { @MainActor in await model.addChosenApp(at: url) }
        }
    }
}

/// Rebuilds the window's key view loop when `token` changes. Without it,
/// controls that appear in place of others, such as Retry when the list can't
/// load, can be left out of the Tab order. It moves no focus.
private struct KeyLoopRefresh: NSViewRepresentable {
    let token: Bool

    func makeNSView(context: Context) -> NSView { NSView() }

    func updateNSView(_ view: NSView, context: Context) {
        guard context.coordinator.last != token else { return }
        context.coordinator.last = token
        DispatchQueue.main.async { view.window?.recalculateKeyViewLoop() }
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    final class Coordinator {
        var last: Bool?
    }
}
