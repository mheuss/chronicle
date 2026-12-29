#if CHRONICLE_ASSISTANTS
import SwiftUI

/// A row's picked limits while the change request is out. The stored limits show once it ends.
/// Controls are off when busy or disconnected, since those requests fail before the pick draws.
struct PendingLimits: Equatable {
    private var picks: [Int64: AssistantLimits] = [:]

    func shown(id: Int64, stored: AssistantLimits) -> AssistantLimits { picks[id] ?? stored }

    mutating func pick(_ limits: AssistantLimits, for id: Int64) { picks[id] = limits }

    /// Ends the request that picked `limits`. A newer pick on the row stays.
    mutating func settle(_ limits: AssistantLimits, for id: Int64) {
        if picks[id] == limits { picks[id] = nil }
    }
}

/// The Assistants tab in Settings: the list, the limits, the add sheet, the read log and the notes.
struct AssistantsTab: View {
    enum Field: Hashable { case name, copy, done }

    nonisolated static func clientName(_ client: AssistantClient) -> String {
        client == .claudeDesktop ? "Claude Desktop" : "Claude Code"
    }

    /// A row's line for one client it owns. Nil for a state Chronicle can't read.
    nonisolated static func clientLabel(_ client: AssistantClient, _ state: ClientEntryState) -> String? {
        switch state {
        case .setUp: "Set up in \(clientName(client))"
        case .missing: "\(clientName(client)) lost Chronicle's settings"
        case .unknown: nil
        }
    }

    nonisolated static func cleanupMessage(_ failure: AssistantClient?) -> String? {
        failure.map(AssistantsCopy.cleanupFailed)
    }

    /// A client's setup already handed the token over, so the hand-over instruction drops.
    nonisolated static func addedLine(name: String, wroteTo: AssistantClient?) -> String {
        wroteTo == nil ? AssistantsCopy.added(name: name) : AssistantsCopy.addedAndSetUp(name: name)
    }

    /// The line after a hand-over: which client now has Chronicle, or the clipboard line after Copy Token.
    nonisolated static func doneLine(wroteTo: AssistantClient?) -> String {
        switch wroteTo {
        case .claudeDesktop: AssistantsCopy.desktopDone
        case .claudeCode: AssistantsCopy.codeDone
        case nil: AssistantsCopy.copied
        }
    }

    /// A busy or refused second click sets no failure, so it shows nothing.
    nonisolated static func failureLine(_ failure: ClientWriteFailure?) -> String? {
        failure.map(AssistantsCopy.message(for:))
    }

    static let initialAddFocus: Field = .name

    nonisolated static func edited(_ base: AssistantLimits, _ change: (inout AssistantLimits) -> Void) -> AssistantLimits {
        var next = base
        change(&next)
        return next
    }

    nonisolated static func storedLimits(_ outcome: ApprovalGate.ChangeOutcome) -> AssistantLimits? {
        if case .stored(let limits) = outcome { return limits }
        return nil
    }

    nonisolated static func limitsEnabled(busy: Bool, connected: Bool) -> Bool { !busy && connected }

    nonisolated static func refreshesAfter(_ outcome: ApprovalGate.RenewOutcome) -> Bool {
        switch outcome {
        case .renewed, .unknownAssistant: true
        default: false
        }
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

    nonisolated static func addEnabled(name: String, limits: AssistantLimits, busy: Bool, connected: Bool) -> Bool {
        connected && !name.trimmingCharacters(in: .whitespaces).isEmpty && (limits.screen || limits.audio) && !busy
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
    /// The setup the add sheet shows. Presenting from an item means the sheet's content gets it
    /// directly, never a value from before it was set.
    @State private var presented: AssistantSetup?
    @State private var newName = ""
    @State private var newLimits = AssistantLimits.defaults
    @State private var changeMessage: String?
    @State private var pending = PendingLimits()
    @State private var refreshing = false
    @State private var removing: Set<Int64> = []
    @State private var retryingReads = false
    @State private var confirmingSetUpAgain: AssistantsModel.Row?
    /// The confirmed row's name, kept after the dialog closes so its title doesn't empty mid-close.
    @State private var setUpAgainName = ""
    @FocusState private var focus: Field?

    var body: some View {
        ScrollView(.vertical) {
            VStack(alignment: .leading, spacing: 12) {
                if let model {
                    listSection(model)
                    readsSection(model)
                } else {
                    ProgressView().accessibilityLabel("Loading")
                }
                notesSection
            }
            .padding()
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .task {
            if model == nil {
                model = AssistantsModel(
                    daemon: connection, owners: services.owners, status: services.status,
                    cleanups: [.claudeDesktop: services.writer(for: .claudeDesktop),
                               .claudeCode: services.writer(for: .claudeCode)],
                    locks: services.locks)
            }
            await refresh()
        }
        .onChange(of: connection.state) { _, state in
            if state == .connected { Task { await reload() } }
        }
        .onDisappear { closeSetup() }
        .onChange(of: services.closeSheetRequests) { _, _ in presented = nil }
        .sheet(item: $presented, onDismiss: closeSetup) { setup in addSheet(setup) }
    }

    // MARK: - List

    @ViewBuilder
    private func listSection(_ model: AssistantsModel) -> some View {
        HStack {
            Text("Assistants").font(.headline)
            Spacer()
            if refreshing || model.socketState == .loading {
                ProgressView().controlSize(.small).accessibilityLabel("Loading")
            }
            Button("Refresh") { Task { await refresh() } }
                .disabled(refreshing)
            Button("Add Assistant…") { startAdd() }
        }
        // One dialog on the header, which is always there, so a row that changes or goes can't strand it.
        .confirmationDialog(
            Text(verbatim: AssistantsCopy.setUpAgainTitle(name: setUpAgainName)),
            isPresented: Binding(get: { confirmingSetUpAgain != nil },
                                 set: { if !$0 { confirmingSetUpAgain = nil } }),
            titleVisibility: .visible, presenting: confirmingSetUpAgain) { row in
            Button("Set Up Again", role: .destructive) { setUpAgain(row, model: model) }
            Button("Cancel", role: .cancel) {}
        } message: { row in
            Text(verbatim: AssistantsCopy.setUpAgainConfirm(name: row.name))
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
        if let cleanup = Self.cleanupMessage(model.cleanupFailure) {
            Text(cleanup).foregroundStyle(.secondary)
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
                    if removing.contains(row.id) {
                        ProgressView().controlSize(.small).accessibilityLabel(Text(verbatim: "Removing \(row.name)"))
                    }
                    Button("Remove") { remove(row, model: model) }
                        .disabled(removing.contains(row.id))
                        .accessibilityLabel(Text(verbatim: "Remove \(row.name)"))
                }
                Text(verbatim: row.lastUse).foregroundStyle(.secondary)
                Text(verbatim: row.approval).foregroundStyle(.secondary)
                ForEach(AssistantClient.allCases, id: \.self) { client in
                    if let state = row.clients[client], let label = Self.clientLabel(client, state) {
                        Text(verbatim: label).foregroundStyle(.secondary)
                            .accessibilityLabel(Text(verbatim: "\(row.name): \(label)"))
                    }
                }
                if row.showsSetUpAgain {
                    Button("Set Up Again") {
                        setUpAgainName = row.name
                        confirmingSetUpAgain = row
                    }
                        .disabled(removing.contains(row.id))
                        .accessibilityLabel(Text(verbatim: "Set up \(row.name) again"))
                }
                limitControls(Binding(get: { pending.shown(id: row.id, stored: row.limits) },
                                      set: { change(row, to: $0, model: model) }),
                              name: row.name)
                    .disabled(!Self.limitsEnabled(busy: services.gate.isBusy,
                                                  connected: connection.state == .connected))
            }
        }
    }

    /// The four limit controls. Each label names the assistant for VoiceOver.
    private func limitControls(_ limits: Binding<AssistantLimits>, name: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                // The visible title is its own Text, so VoiceOver reads only the label below.
                Text("How far back").accessibilityHidden(true)
                Picker(selection: Binding(
                    get: { limits.wrappedValue.maxAgeDays },
                    set: { v in limits.wrappedValue = Self.edited(limits.wrappedValue) { $0.maxAgeDays = v } })) {
                    ForEach(AssistantsCopy.pickerOptions(stored: limits.wrappedValue.maxAgeDays), id: \.self) { days in
                        Text(AssistantsCopy.howFarBackLabel(days)).tag(days)
                    }
                } label: {
                    // No title: VoiceOver reads a picker's title even when it is hidden.
                    EmptyView()
                }
                .labelsHidden()
                .accessibilityLabel(Text(verbatim: "How far back \(name) may read"))
            }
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
                Button("Retry") {
                    retryingReads = true
                    Task {
                        await model.loadFirstReads()
                        retryingReads = false
                    }
                }
                .disabled(retryingReads)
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
            HStack {
                Text(AssistantsCopy.byHandNote).font(.callout).foregroundStyle(.secondary)
                Button("Help") { NSWorkspace.shared.open(AssistantsCopy.guideURL) }
                    .accessibilityLabel("Open the assistant setup guide")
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
        // After a hand-over no button carries Escape. A key monitor handles it, since nothing
        // in the sheet may hold focus when Keyboard navigation is off.
        .modifier(EscapeInSheet(isOpen: setup.stage == .handingOver && setup.handedOver) {
            runHandoverAction(HandoverStep.escape(handedOver: true), setup)
        })
    }

    @ViewBuilder
    private func editStep(_ setup: AssistantSetup) -> some View {
        let working = setup.stage != .editing
        Text("Add an assistant").font(.headline)
        VStack(alignment: .leading, spacing: 2) {
            let nameError = setup.failure.flatMap { Self.isNameError($0) ? AssistantsCopy.message(for: $0) : nil }
            Text("Name").accessibilityHidden(true)
            TextField("Name", text: $newName)
                .labelsHidden()
                .focused($focus, equals: .name)
                .disabled(working)
                .accessibilityHint(nameError ?? "")
            if let nameError {
                Text(nameError).foregroundStyle(.red)
            }
        }
        limitControls($newLimits, name: "the new assistant")
            .disabled(working)
        if let failure = setup.failure, !Self.isNameError(failure) {
            Text(AssistantsCopy.message(for: failure)).foregroundStyle(.secondary)
        }
        if !working && services.gate.isBusy {
            Text(AssistantsCopy.busy).foregroundStyle(.secondary)
        } else if !working && connection.state != .connected {
            Text(AssistantsCopy.message(for: .notConnected)).foregroundStyle(.secondary)
        }
        HStack {
            if working {
                ProgressView().controlSize(.small)
                    .accessibilityLabel(setup.stage == .approving ? "Waiting for approval" : "Adding")
            }
            Spacer()
            Button("Cancel") { presented = nil }
                .keyboardShortcut(.cancelAction)
            Button("Add") { add(setup) }
                .keyboardShortcut(.defaultAction)
                .disabled(working || !Self.addEnabled(name: newName, limits: newLimits, busy: services.gate.isBusy,
                                                     connected: connection.state == .connected))
        }
        .onAppear { focus = Self.initialAddFocus }
        // The name field was disabled while the add ran, which dropped its focus.
        .onChange(of: setup.stage) { _, stage in
            if stage == .editing { focus = .name }
        }
    }

    @ViewBuilder
    private func handoverStep(_ setup: AssistantSetup) -> some View {
        let handedOver = setup.handedOver
        Text(verbatim: Self.addedLine(name: setup.addedName, wroteTo: setup.wroteTo))
        if setup.socketPathTooLong {
            Text(AssistantsCopy.pathTooLong).foregroundStyle(.secondary)
        }
        let writing = setup.writePending
        if setup.copyFailed {
            Text(AssistantsCopy.copyFailed).foregroundStyle(.secondary)
        } else if handedOver {
            Text(Self.doneLine(wroteTo: setup.wroteTo)).foregroundStyle(.secondary)
        }
        if !handedOver, let failure = Self.failureLine(setup.lastWriteFailure) {
            Text(failure).foregroundStyle(.secondary)
        }
        if HandoverStep.showsClientButtons(handedOver: handedOver) {
            HStack {
                ForEach(AssistantClient.allCases, id: \.self) { client in
                    Button("Set Up \(Self.clientName(client))") { runHandoverAction(.setUp(client), setup) }
                        .disabled(!HandoverStep.actionsEnabled(writing: writing))
                        .accessibilityLabel(Text(verbatim: "Set up \(setup.addedName) in \(Self.clientName(client))"))
                }
                if writing {
                    ProgressView().controlSize(.small)
                        .accessibilityLabel(Text(verbatim: "Setting up \(setup.addedName)"))
                }
            }
        }
        HStack {
            if HandoverStep.showsCancel(handedOver: handedOver) {
                Button("Cancel Setup") { runHandoverAction(HandoverStep.escape(handedOver: handedOver), setup) }
                    .keyboardShortcut(.cancelAction)
            }
            Spacer()
            if HandoverStep.showsCopy(handedOver: handedOver) {
                Button("Copy Token") { runHandoverAction(.copy, setup) }
                    .keyboardShortcut(HandoverStep.defaultAction(handedOver: handedOver) == .copy ? .defaultAction : nil)
                    .focused($focus, equals: .copy)
                    .disabled(!HandoverStep.actionsEnabled(writing: writing))
            }
            Button("Done") { runHandoverAction(.done, setup) }
                .keyboardShortcut(HandoverStep.defaultAction(handedOver: handedOver) == .done ? .defaultAction : nil)
                .disabled(!HandoverStep.doneEnabled(handedOver: handedOver))
                .focused($focus, equals: .done)
        }
        .onAppear { focus = .copy }
    }

    // MARK: - Actions

    /// The Refresh and Retry buttons: one at a time.
    private func refresh() async {
        guard !refreshing else { return }
        refreshing = true
        defer { refreshing = false }
        await reload()
    }

    /// Reloads the list and the read log. A read-log filter for an assistant that is gone goes back to All.
    private func reload() async {
        guard let model else { return }
        await model.refresh()
        await resetStaleFilter(model)
    }

    private func resetStaleFilter(_ model: AssistantsModel) async {
        if let id = model.readsFilter, !model.assistants.contains(where: { $0.id == id }) {
            await model.setReadsFilter(nil)
        }
    }

    private func change(_ row: AssistantsModel.Row, to next: AssistantLimits, model: AssistantsModel) {
        pending.pick(next, for: row.id)
        Task {
            let outcome = await services.gate.change(id: row.id, to: next)
            if let stored = Self.storedLimits(outcome) { model.storeLimits(stored, for: row.id) }
            pending.settle(next, for: row.id)
            changeMessage = Self.message(for: outcome)
            if Self.storedLimits(outcome) != nil {
                await reload()
            } else {
                await model.loadList()
                await resetStaleFilter(model)
            }
        }
    }

    private func renew(_ row: AssistantsModel.Row, model: AssistantsModel) {
        Task {
            let outcome = await services.gate.renew(id: row.id)
            changeMessage = Self.message(for: outcome)
            if Self.refreshesAfter(outcome) { await reload() }
        }
    }

    private func remove(_ row: AssistantsModel.Row, model: AssistantsModel) {
        guard !removing.contains(row.id) else { return }
        removing.insert(row.id)
        Task {
            let failure = await model.remove(row.id)
            removing.remove(row.id)
            changeMessage = failure.map(AssistantsCopy.message(for:))
            await resetStaleFilter(model)
        }
    }

    /// Removes the assistant, then opens Add with its name and limits. A failed remove shows like Remove's.
    private func setUpAgain(_ row: AssistantsModel.Row, model: AssistantsModel) {
        guard !removing.contains(row.id) else { return }
        removing.insert(row.id)
        Task {
            let failure = await model.runSetUpAgain(row, confirmed: true) { startAdd(name: $0, limits: $1) }
            removing.remove(row.id)
            if let failure { changeMessage = AssistantsCopy.message(for: failure) }
            await resetStaleFilter(model)
        }
    }

    private func startAdd(name: String = "", limits: AssistantLimits = .defaults) {
        newName = name
        newLimits = limits
        changeMessage = nil
        let fresh = services.startSetup()
        setup = fresh
        presented = fresh
    }

    private func add(_ setup: AssistantSetup) {
        Task {
            await setup.add(name: newName, limits: newLimits)
            if setup.abandonFailed { changeMessage = AssistantsCopy.abandonFailed }
            await reload()
        }
    }

    private func runHandoverAction(_ action: HandoverStep.Action, _ setup: AssistantSetup) {
        switch action {
        case .copy:
            setup.copy()
            // Done is enabled on the next update, so focus moves then.
            if setup.handedOver { DispatchQueue.main.async { focus = .done } }
            return
        case .setUp(let client):
            Task {
                _ = await setup.setUp(client, using: services.writer(for: client))
                // Done is enabled on the next update, so focus moves then. After a failure the
                // clicked button was disabled and lost focus, so Copy Token takes it.
                let next: Field = setup.handedOver ? .done : .copy
                DispatchQueue.main.async { focus = next }
                await reload()
            }
            return
        case .done:
            setup.finish()
        case .cancelSetup:
            break
        }
        presented = nil
    }

    /// Closing the sheet or the tab abandons an unfinished setup. A setup that has
    /// ended needs nothing: an abandon during the add reports from `add(_:)`.
    private func closeSetup() {
        guard let setup, setup.isOpen else { return }
        Task {
            await setup.abandon()
            if setup.abandonFailed { changeMessage = AssistantsCopy.abandonFailed }
            await reload()
        }
    }
}
#endif
