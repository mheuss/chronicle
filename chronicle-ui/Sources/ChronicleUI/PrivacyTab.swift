import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// The Privacy tab in Settings: the excluded app list, with adds from the
/// running apps or a chosen `.app`, and removes.
struct PrivacyTab: View {
    @Environment(DaemonConnection.self) private var connection
    @State private var model: ExcludedAppsModel?

    private var holdKind: String? {
        connection.currentStatus?.data.exclusionHold?.kind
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
                connection.currentStatus?.data.exclusionHold?.kind
            }
            self.model = model
            await model.holdChanged(to: holdKind)
            await model.load()
        }
        .onChange(of: holdKind) { _, kind in
            guard let model else { return }
            Task { await model.holdChanged(to: kind) }
        }
    }

    @ViewBuilder
    private func content(_ model: ExcludedAppsModel) -> some View {
        if model.isUnavailable {
            HStack {
                Label(ExcludedAppsCopy.unavailable, systemImage: "exclamationmark.triangle")
                Button("Retry") { Task { await model.load() } }
                    .accessibilityLabel("Retry loading the excluded app list")
            }
        } else {
            List(model.ids, id: \.self) { id in
                row(id, model: model)
            }
            .frame(minHeight: 160)
            .accessibilityLabel("Excluded apps")
            HStack {
                Menu("Add Running App") {
                    ForEach(
                        ExcludedAppsModel.addable(ExcludedAppsModel.runningApps(), listed: model.ids),
                        id: \.bundleId
                    ) { app in
                        Button(app.name) { Task { await model.add(app.bundleId) } }
                    }
                }
                .accessibilityLabel("Add a running app to the excluded list")
                Button("Choose App…") { choose(model) }
                    .accessibilityLabel("Choose an app to add to the excluded list")
            }
            .disabled(!model.canEdit || model.isBusy)
            if let error = model.error {
                Label(error, systemImage: "exclamationmark.circle")
                    .accessibilityLabel("Error: \(error)")
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func row(_ id: String, model: ExcludedAppsModel) -> some View {
        let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: id)
        let installed = url.flatMap { FileManager.default.displayName(atPath: $0.path) }
            .map { $0.hasSuffix(".app") ? String($0.dropLast(4)) : $0 }
        let name = ExcludedAppsModel.name(for: id, installed: installed)
        let icon = url.map { NSWorkspace.shared.icon(forFile: $0.path) }
            ?? NSWorkspace.shared.icon(for: .application)
        return HStack {
            Image(nsImage: icon)
                .resizable()
                .frame(width: 20, height: 20)
                .accessibilityLabel(name)
            Text(name)
            Spacer()
            Button("Remove") { Task { await model.remove(id) } }
                .disabled(!model.canEdit || model.isBusy)
                .accessibilityLabel("Remove \(name) from the excluded list")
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
