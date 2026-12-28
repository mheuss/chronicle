#if CHRONICLE_ASSISTANTS
import SwiftUI

/// The Assistants tab in Settings: the list, the limits, the add sheet, the read log and the notes.
struct AssistantsTab: View {
    enum Field: Hashable { case name, copy, done }

    static let initialAddFocus: Field = .name

    /// A row's limits with one field changed.
    nonisolated static func edited(_ base: AssistantLimits, _ change: (inout AssistantLimits) -> Void) -> AssistantLimits {
        var next = base
        change(&next)
        return next
    }

    nonisolated static func refreshesAfter(_ outcome: ApprovalGate.ChangeOutcome) -> Bool {
        if case .stored = outcome { return true }
        return false
    }

    nonisolated static func refreshesAfter(_ outcome: ApprovalGate.RenewOutcome) -> Bool {
        if case .renewed = outcome { return true }
        return false
    }

    /// The limits a row shows after a change: the new ones if the change was stored, and the old ones if not.
    nonisolated static func shownLimits(stored: AssistantLimits, outcome: ApprovalGate.ChangeOutcome) -> AssistantLimits {
        if case .stored(let limits) = outcome { return limits }
        return stored
    }

    nonisolated static func message(for outcome: ApprovalGate.ChangeOutcome) -> String? {
        switch outcome {
        case .failed(let f): AssistantsCopy.message(for: f)
        case .unknownAssistant: AssistantsCopy.message(for: .daemon(.unknownAssistant))
        case .busy: AssistantsCopy.busy
        case .stored, .unchanged, .refused, .cancelled: nil
        }
    }

    nonisolated static func message(for outcome: ApprovalGate.RenewOutcome) -> String? {
        switch outcome {
        case .failed(let f): AssistantsCopy.message(for: f)
        case .unknownAssistant: AssistantsCopy.message(for: .daemon(.unknownAssistant))
        case .busy: AssistantsCopy.busy
        case .renewed, .refused, .cancelled, .notExpired: nil
        }
    }

    nonisolated static func socketMessage(_ state: AssistantsModel.SocketState) -> String? {
        switch state {
        case .listUnavailable: AssistantsCopy.listUnavailable
        case .failed: AssistantsCopy.listFailed
        case .closed: AssistantsCopy.socketClosed
        case .pathTooLong: AssistantsCopy.pathTooLong
        case .noAssistants: AssistantsCopy.noAssistants
        case .ok, .loading: nil
        }
    }

    nonisolated static func showsRetry(_ state: AssistantsModel.SocketState) -> Bool {
        state == .listUnavailable || state == .failed || state == .closed
    }

    /// Add needs a name and at least one source, and no other approval may be open.
    nonisolated static func addEnabled(name: String, limits: AssistantLimits, busy: Bool) -> Bool {
        !name.trimmingCharacters(in: .whitespaces).isEmpty && (limits.screen || limits.audio) && !busy
    }

    /// Failures that belong beside the name field.
    nonisolated static func isNameError(_ failure: AssistantFailure) -> Bool {
        failure == .daemon(.badName) || failure == .daemon(.nameTaken)
    }

    nonisolated static func readRowText(entry: AssistantReadEntry, name: String, time: String, range: String?) -> String {
        var parts = [time, name, entry.tool]
        if let query = entry.query { parts.append("\"\(AssistantsCopy.cappedQuery(query))\"") }
        parts.append("\(entry.resultCount) results" + (range.map { ", \($0)" } ?? ""))
        parts.append("\(entry.tokens) tokens")
        return parts.joined(separator: " · ")
    }

    @Environment(DaemonConnection.self) private var connection
    @Environment(AssistantServices.self) private var services
    @State private var model: AssistantsModel?
    @State private var setup: AssistantSetup?
    @State private var showingAdd = false
    @State private var newName = ""
    @State private var newLimits = AssistantLimits.defaults
    @State private var changeMessage: String?
    @State private var refreshing = false
    @State private var removing: Set<Int64> = []
    @FocusState private var focus: Field?

    var body: some View {
        ScrollView(.vertical) {
            VStack(alignment: .leading, spacing: 12) {
                if let model {
                    listSection(model)
                    readsSection(model)
                } else {
                    ProgressView()
                }
                notesSection
            }
            .padding()
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .task {
            if model == nil { model = AssistantsModel(daemon: connection) }
            await refresh()
        }
        .onChange(of: connection.state) { _, state in
            if state == .connected { Task { await refresh() } }
        }
        .onDisappear { closeSetup() }
        .sheet(isPresented: $showingAdd, onDismiss: closeSetup) {
            if let setup { addSheet(setup) }
        }
    }

    // MARK: - List

    @ViewBuilder
    private func listSection(_ model: AssistantsModel) -> some View {
        HStack {
            Text("Assistants").font(.headline)
            Spacer()
            Button("Refresh") { Task { await refresh() } }
                .disabled(refreshing)
            Button("Add Assistant…") { startAdd() }
        }
        if let message = Self.socketMessage(model.socketState) {
            HStack {
                Text(message).foregroundStyle(.secondary)
                if Self.showsRetry(model.socketState) {
                    Button("Retry") { Task { await refresh() } }
                        .disabled(refreshing)
                }
            }
        }
        ForEach(model.rows) { row in
            assistantRow(row, model: model)
        }
        if let changeMessage {
            Text(verbatim: changeMessage).foregroundStyle(.secondary)
        }
    }

    private func assistantRow(_ row: AssistantsModel.Row, model: AssistantsModel) -> some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text(verbatim: row.name).font(.headline)
                    Spacer()
                    if row.showsRenew {
                        Button("Renew") { renew(row, model: model) }
                            .accessibilityLabel(Text(verbatim: "Renew \(row.name)"))
                    }
                    Button("Remove") { remove(row, model: model) }
                        .disabled(removing.contains(row.id))
                        .accessibilityLabel(Text(verbatim: "Remove \(row.name)"))
                }
                Text(verbatim: row.lastUse).foregroundStyle(.secondary)
                Text(verbatim: row.approval).foregroundStyle(.secondary)
                limitControls(Binding(get: { row.limits }, set: { change(row, to: $0, model: model) }),
                              name: row.name)
            }
        }
    }

    /// The four limit controls. Each label names the assistant for VoiceOver.
    private func limitControls(_ limits: Binding<AssistantLimits>, name: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Picker("How far back", selection: Binding(
                get: { limits.wrappedValue.maxAgeDays },
                set: { v in limits.wrappedValue = Self.edited(limits.wrappedValue) { $0.maxAgeDays = v } })) {
                ForEach(AssistantsCopy.pickerOptions(stored: limits.wrappedValue.maxAgeDays), id: \.self) { days in
                    Text(AssistantsCopy.howFarBackLabel(days)).tag(days)
                }
            }
            .accessibilityLabel(Text(verbatim: "How far back \(name) may read"))
            Toggle("Screen text", isOn: Binding(
                get: { limits.wrappedValue.screen },
                set: { v in limits.wrappedValue = Self.edited(limits.wrappedValue) { $0.screen = v } }))
                .accessibilityLabel(Text(verbatim: "\(name) may read screen text"))
            Toggle("Transcripts", isOn: Binding(
                get: { limits.wrappedValue.audio },
                set: { v in limits.wrappedValue = Self.edited(limits.wrappedValue) { $0.audio = v } }))
                .accessibilityLabel(Text(verbatim: "\(name) may read transcripts"))
            Toggle("Read while locked", isOn: Binding(
                get: { limits.wrappedValue.allowLocked },
                set: { v in limits.wrappedValue = Self.edited(limits.wrappedValue) { $0.allowLocked = v } }))
                .accessibilityLabel(Text(verbatim: "\(name) may read while the Mac is locked"))
        }
    }

    // MARK: - Reads

    @ViewBuilder
    private func readsSection(_ model: AssistantsModel) -> some View {
        Divider()
        Text("Read log").font(.headline)
        Picker("Show reads by", selection: Binding(
            get: { model.readsFilter },
            set: { id in Task { await model.setReadsFilter(id) } })) {
            Text("All").tag(Int64?.none)
            ForEach(model.assistants) { a in
                Text(verbatim: a.name).tag(Int64?.some(a.id))
            }
        }
        ForEach(model.reads) { entry in
            Text(verbatim: Self.readRowText(
                entry: entry, name: model.name(for: entry.assistantId),
                time: AssistantsModel.defaultDateText(entry.atMs),
                range: AssistantsCopy.rangeText(fromMs: entry.fromMs, toMs: entry.toMs,
                                                dateText: AssistantsModel.defaultDateText)))
                .font(.callout)
                .accessibilityElement(children: .combine)
        }
        if model.readsFailed {
            HStack {
                Text(AssistantsCopy.readsFailed).foregroundStyle(.secondary)
                Button("Retry") { Task { await model.loadFirstReads() } }
                    .accessibilityLabel("Retry loading the read log")
            }
        } else if !model.readsEnd {
            Button("Show more") { Task { await model.showMoreReads() } }
        }
    }

    // MARK: - Notes

    private var notesSection: some View {
        VStack(alignment: .leading, spacing: 4) {
            Divider()
            ForEach(AssistantsCopy.notes, id: \.self) { note in
                Text(note).font(.callout).foregroundStyle(.secondary)
            }
        }
    }

    // MARK: - Add sheet

    @ViewBuilder
    private func addSheet(_ setup: AssistantSetup) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            switch setup.stage {
            case .editing, .approving, .adding:
                editStep(setup)
            case .handingOver, .done, .abandoned:
                handoverStep(setup)
            }
        }
        .padding()
        .frame(width: 420)
    }

    @ViewBuilder
    private func editStep(_ setup: AssistantSetup) -> some View {
        let working = setup.stage != .editing
        Text("Add an assistant").font(.headline)
        VStack(alignment: .leading, spacing: 2) {
            Text("Name")
            TextField("Name", text: $newName)
                .labelsHidden()
                .focused($focus, equals: .name)
                .disabled(working)
            if let failure = setup.failure, Self.isNameError(failure) {
                Text(AssistantsCopy.message(for: failure)).foregroundStyle(.red)
            }
        }
        limitControls($newLimits, name: "The new assistant")
            .disabled(working)
        if let failure = setup.failure, !Self.isNameError(failure) {
            Text(AssistantsCopy.message(for: failure)).foregroundStyle(.secondary)
        }
        if !working && services.gate.isBusy {
            Text(AssistantsCopy.busy).foregroundStyle(.secondary)
        }
        HStack {
            if working { ProgressView().controlSize(.small) }
            Spacer()
            Button("Cancel") { runAddSheetAction(AddSheet.escape(stage: setup.stage)) }
                .keyboardShortcut(.cancelAction)
            Button("Add") { add(setup) }
                .keyboardShortcut(.defaultAction)
                .disabled(working || !Self.addEnabled(name: newName, limits: newLimits, busy: services.gate.isBusy))
        }
        .onAppear { focus = Self.initialAddFocus }
    }

    @ViewBuilder
    private func handoverStep(_ setup: AssistantSetup) -> some View {
        let handedOver = setup.handedOver
        Text(verbatim: AssistantsCopy.added(name: setup.addedName))
        if setup.socketPathTooLong {
            Text(AssistantsCopy.pathTooLong).foregroundStyle(.secondary)
        }
        if setup.copyFailed {
            Text(AssistantsCopy.copyFailed).foregroundStyle(.secondary)
        } else if handedOver {
            Text(AssistantsCopy.copied).foregroundStyle(.secondary)
        }
        HStack {
            if HandoverStep.showsCancel(handedOver: handedOver) {
                Button("Cancel Setup") { runHandoverAction(HandoverStep.escape(handedOver: false), setup) }
                    .keyboardShortcut(.cancelAction)
            } else {
                // After a hand-over, Escape acts as Done. The button has no size and is hidden from VoiceOver.
                Button("Done") { runHandoverAction(HandoverStep.escape(handedOver: true), setup) }
                    .keyboardShortcut(.cancelAction)
                    .frame(width: 0, height: 0)
                    .opacity(0)
                    .accessibilityHidden(true)
            }
            Spacer()
            if HandoverStep.showsCopy(handedOver: handedOver) {
                Button("Copy Token") {
                    setup.copy()
                    if setup.handedOver { focus = .done }
                }
                .keyboardShortcut(HandoverStep.defaultAction(handedOver: handedOver) == .copy ? .defaultAction : nil)
                .focused($focus, equals: .copy)
            }
            Button("Done") { runHandoverAction(.done, setup) }
                .keyboardShortcut(HandoverStep.defaultAction(handedOver: handedOver) == .done ? .defaultAction : nil)
                .disabled(!HandoverStep.doneEnabled(handedOver: handedOver))
                .focused($focus, equals: .done)
        }
        .onAppear { focus = .copy }
    }

    // MARK: - Actions

    private func refresh() async {
        guard let model, !refreshing else { return }
        refreshing = true
        defer { refreshing = false }
        await model.refresh()
    }

    private func change(_ row: AssistantsModel.Row, to next: AssistantLimits, model: AssistantsModel) {
        Task {
            let outcome = await services.gate.change(id: row.id, to: next)
            changeMessage = Self.message(for: outcome)
            if Self.refreshesAfter(outcome) { await model.refresh() }
        }
    }

    private func renew(_ row: AssistantsModel.Row, model: AssistantsModel) {
        Task {
            let outcome = await services.gate.renew(id: row.id)
            changeMessage = Self.message(for: outcome)
            if Self.refreshesAfter(outcome) { await model.refresh() }
        }
    }

    private func remove(_ row: AssistantsModel.Row, model: AssistantsModel) {
        guard !removing.contains(row.id) else { return }
        removing.insert(row.id)
        Task {
            await model.remove(row.id)
            removing.remove(row.id)
            changeMessage = model.removeFailure.map(AssistantsCopy.message(for:))
        }
    }

    private func startAdd() {
        newName = ""
        newLimits = .defaults
        changeMessage = nil
        setup = services.startSetup()
        showingAdd = true
    }

    private func add(_ setup: AssistantSetup) {
        Task {
            await setup.add(name: newName, limits: newLimits)
            if setup.abandonFailed { changeMessage = AssistantsCopy.abandonFailed }
            await model?.refresh()
        }
    }

    private func runAddSheetAction(_ action: AddSheet.Action) {
        switch action {
        case .cancel: showingAdd = false
        }
    }

    private func runHandoverAction(_ action: HandoverStep.Action, _ setup: AssistantSetup) {
        switch action {
        case .copy:
            setup.copy()
            return
        case .done:
            setup.finish()
        case .cancelSetup:
            break
        }
        showingAdd = false
    }

    /// Closing the sheet or the tab abandons an unfinished setup. Safe to run more than once.
    private func closeSetup() {
        guard let setup else { return }
        Task {
            await setup.abandon()
            if setup.abandonFailed { changeMessage = AssistantsCopy.abandonFailed }
            await model?.refresh()
        }
    }
}
#endif
