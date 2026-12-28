import SwiftUI

/// What a key does in the player.
enum LookbackKey: Equatable {
    case playOrPause
    case step(Int)
    /// By tenths of the strip.
    case move(tenths: Int)
    case zoomIn
    case zoomOut
    case scroll(PictureScrollView.Direction)

    enum Response: Equatable {
        case perform(LookbackKey)
        /// The key is the player's, but does nothing now.
        case swallow
        /// The key goes on to others.
        case ignore
    }

    /// A held Space must not flip between play and pause. A focused button needs
    /// Space for itself.
    static func response(
        to key: KeyEquivalent, modifiers: EventModifiers, isRepeat: Bool, stripHasFocus: Bool
    ) -> Response {
        guard let action = action(for: key, modifiers: modifiers) else { return .ignore }
        guard action == .playOrPause else { return .perform(action) }
        if !stripHasFocus { return .ignore }
        return isRepeat ? .swallow : .perform(action)
    }

    /// Nil for a combination the player does not use.
    static func action(for key: KeyEquivalent, modifiers: EventModifiers) -> LookbackKey? {
        let held = modifiers.intersection([.shift, .command, .option, .control])
        if held == [.option] {
            switch key {
            case .upArrow: return .scroll(.up)
            case .downArrow: return .scroll(.down)
            case .leftArrow: return .scroll(.left)
            case .rightArrow: return .scroll(.right)
            default: return nil
            }
        }
        switch key {
        // Plus is Shift with "=" on many keyboards.
        case "+" where held.isSubset(of: [.shift]), "=" where held.isEmpty: return .zoomIn
        case "-" where held.isEmpty: return .zoomOut
        case .space where held.isEmpty: return .playOrPause
        case .leftArrow where held.isEmpty: return .step(-1)
        case .rightArrow where held.isEmpty: return .step(1)
        case .leftArrow where held == [.shift]: return .move(tenths: -1)
        case .rightArrow where held == [.shift]: return .move(tenths: 1)
        default: return nil
        }
    }
}

/// The look-back player: the pictures, what the one in view shows, the strip and the controls.
struct LookbackView: View {
    let model: LookbackModel
    /// Nothing can load or play without the daemon.
    let isConnected: Bool
    enum FocusPlace { case strip, timeBox }

    /// Where a request from outside the window puts the focus, once.
    @Binding var wantedFocus: FocusPlace?
    let retry: @MainActor () -> Void
    let openTranscript: @MainActor (PlaybackSegment) -> Void
    @State private var strip: StripControl
    @State private var scrollers = PictureScrollers()
    @State private var pictureSize = CGSize.zero
    @FocusState private var stripHasFocus: Bool
    @FocusState private var paneFocus: LookbackModel.Pane.ID?
    @FocusState private var timeBoxHasFocus: Bool
    @FocusState private var searchFocus: SearchPanel.SearchFocus?
    @State private var selection: RowKey?
    @Environment(\.displayScale) private var displayScale

    init(
        model: LookbackModel, isConnected: Bool, wantedFocus: Binding<FocusPlace?>, retry: @escaping @MainActor () -> Void,
        openTranscript: @escaping @MainActor (PlaybackSegment) -> Void
    ) {
        self.model = model
        self.isConnected = isConnected
        _wantedFocus = wantedFocus
        self.retry = retry
        self.openTranscript = openTranscript
        _strip = State(initialValue: StripControl(model: model))
    }

    var body: some View {
        VStack(spacing: 0) {
            if let message = LookbackCopy.message(for: model.phase) {
                MessageView(message: message, systemImage: "exclamationmark.triangle") {
                    if case .failed = model.phase { Button("Try again", action: retry) }
                }
            } else {
                player
            }
            Divider()
            boxes
        }
        // The player is disabled while it opens, and can't take the focus then.
        .onChange(of: model.isAtATime, initial: true) {
            placeFocus()
        }
        .onChange(of: wantedFocus) { if wantedFocus != nil { placeFocus() } }
        .onChange(of: displayScale) { fit(pictureSize) }
        .onChange(of: model.timeNoticeCount) {
            // The focus stays in the box, so VoiceOver would not reach the notice.
            if let notice = model.timeNotice { AccessibilityNotification.Announcement(notice).post() }
        }
    }

    private var player: some View {
        VStack(spacing: 0) {
            pictures
            Divider()
            line
            LookbackStripView(model: model, control: strip, pressed: focusStrip)
                .focusable()
                .focused($stripHasFocus)
                .padding(.horizontal, 8)
            controls
                .padding(8)
        }
        // Only here, so the boxes under the player keep every key.
        .onKeyPress(phases: [.down, .repeat]) { press in
            switch LookbackKey.response(
                to: press.key, modifiers: press.modifiers, isRepeat: press.phase == .repeat,
                stripHasFocus: stripHasFocus || paneFocus != nil) {
            case .ignore: return .ignored
            case .swallow: return .handled
            case .perform(let key):
                perform(key)
                return .handled
            }
        }
        .disabled(!model.isAtATime)
    }

    /// Outside the player, which is disabled while it opens. A picked result must
    /// not take the focus from the list.
    private var boxes: some View {
        VStack(spacing: 0) {
            TimeEntryBox(
                dayInView: dayInView, notice: model.timeNotice, noticeCount: model.timeNoticeCount,
                hasFocus: $timeBoxHasFocus,
                go: { model.goTo(Int64($0.timeIntervalSince1970 * 1000)) }, leave: focusStrip)
                .padding(8)
            Divider()
            SearchPanel(focus: $searchFocus, selection: $selection, open: open, resultsAbove: true, leave: focusStrip)
        }
        .onKeyPress(phases: [.down, .repeat]) { _ in
            // A slow opening must not take the focus away.
            wantedFocus = nil
            return .ignored
        }
    }

    /// Changes once a day, so the box does not read its text again on each tick.
    private var dayInView: Date {
        Calendar.current.startOfDay(for: Date(timeIntervalSince1970: Double(model.positionMs) / 1000))
    }

    private var isInABox: Bool { timeBoxHasFocus || searchFocus != nil }

    private func placeFocus() {
        guard model.isAtATime else { return }
        switch wantedFocus {
        case .strip: focusStrip()
        case .timeBox: timeBoxHasFocus = true
        case nil: if !isInABox { focusStrip() }
        }
        wantedFocus = nil
    }

    private func open(_ hit: SearchHit) {
        guard let target = SearchPopoverView.target(for: hit) else { return }
        // The list keeps the focus.
        wantedFocus = nil
        model.openSoon(target)
    }

    private func focusStrip() {
        if model.isAtATime {
            stripHasFocus = true
        } else {
            // There is no strip to go to.
            timeBoxHasFocus = false
            searchFocus = nil
        }
    }

    private func fit(_ size: CGSize) {
        let pixels = Int((max(size.width, size.height) * displayScale).rounded())
        if pixels > 0 { model.fitPixels = pixels }
    }

    // MARK: The pictures

    private var pictures: some View {
        HStack(spacing: 0) {
            ForEach(model.panes) { pane in
                if pane.id != model.panes.first?.id { Divider() }
                LookbackPaneView(
                    model: model, pane: pane, isConnected: isConnected, scroller: scrollers[pane.id], strip: strip,
                    resized: {
                        pictureSize = $0
                        fit($0)
                    },
                    pressed: { press(pane) })
                    .focusable(showsPanes)
                    .focused($paneFocus, equals: pane.id)
            }
        }
        .onChange(of: paneFocus) { if let paneFocus { model.choose(paneFocus) } }
        .onChange(of: model.panes.map(\.id)) { _, shown in
            // Without a new place for the focus, the keys do nothing.
            if Self.focusLeavesPanes(focused: paneFocus, shown: shown) { focusStrip() }
        }
    }

    /// A lone pane can't take the focus, since it is focusable only beside another.
    static func focusLeavesPanes(focused: String?, shown: [String]) -> Bool {
        guard let focused else { return false }
        return shown.count < 2 || !shown.contains(focused)
    }

    private var showsPanes: Bool { model.panes.count > 1 }

    private func press(_ pane: LookbackModel.Pane) {
        guard showsPanes else { return focusStrip() }
        model.choose(pane.id)
        paneFocus = pane.id
    }

    private var frame: ScreenFrame? { model.pane.frame }

    private var line: some View {
        HStack {
            if let frame {
                Text(frame.appName ?? "Unknown app").bold()
                if let title = frame.windowTitle { Text(title).truncationMode(.middle) }
            }
            Spacer()
            if model.nearbyDisplays.count > 1 {
                Button(
                    LookbackCopy.sideBySideTitle(isOn: model.isSideBySide, displays: model.nearbyDisplays.count),
                    action: toggleSideBySide)
                    .fixedSize()
            }
            if !showsPanes, model.displayNames.count > 1, let id = model.displayId, let name = model.displayNames[id] {
                Text(name)
            }
            Text(LookbackCopy.dateText(model.positionMs)).monospacedDigit().fixedSize()
        }
        .lineLimit(1)
        .padding(8)
    }

    // MARK: The controls

    private var isPlaying: Bool { model.phase == .playing }

    private var controls: some View {
        HStack {
            iconButton("Previous picture", "backward.frame") { model.step(by: -1) }
            iconButton(isPlaying ? "Pause" : "Play", isPlaying ? "pause.fill" : "play.fill", action: playOrPause)
            iconButton("Next picture", "forward.frame") { model.step(by: 1) }
            iconButton("Zoom out", "minus.magnifyingglass") { strip.zoom(by: 1 / StripControl.zoomStep) }
            iconButton("Zoom in", "plus.magnifyingglass") { strip.zoom(by: StripControl.zoomStep) }
            Button(model.actualSize ? "Fit" : "Actual size") {
                scrollers.forget()
                model.actualSize.toggle()
            }
                .keyboardShortcut(model.actualSize ? "9" : "0", modifiers: .command)
                .accessibilityValue(model.actualSize ? "Shown at actual size" : "Shown to fit")
                .labelStyle(.titleOnly)
            if case .atBreak(let ms) = model.phase {
                Button(LookbackCopy.continueTitle(atMs: ms, fromMs: model.positionMs), action: model.continueAtNextRun)
                    .labelStyle(.titleOnly)
            } else if let ms = model.skipToMs {
                Button(LookbackCopy.skipTitle(toMs: ms, fromMs: model.positionMs), action: model.skipToNextSound)
                    .labelStyle(.titleOnly)
            }
            Spacer()
            if let notice = LookbackCopy.notice(
                for: model.phase, sound: model.soundNotice, isConnected: isConnected) {
                Text(notice).font(.callout)
            }
            transcriptButton
        }
        .labelStyle(.iconOnly)
    }

    private func iconButton(_ title: String, _ image: String, action: @escaping @MainActor () -> Void) -> some View {
        Button(title, systemImage: image, action: action).help(title)
    }

    @ViewBuilder private var transcriptButton: some View {
        let segments = model.transcripts
        if segments.count > 1 {
            Menu("Transcript") {
                ForEach(segments, id: \.id) { segment in
                    Button(segment.source == "mic" ? "Mic" : "System") { openTranscript(segment) }
                }
            }
            .labelStyle(.titleOnly)
            .fixedSize()
        } else if let segment = segments.first {
            Button("Transcript") { openTranscript(segment) }
        }
    }

    private func toggleSideBySide() {
        let paneHadFocus = paneFocus != nil
        model.setSideBySide(!model.isSideBySide)
        if paneHadFocus { focusStrip() }
    }

    private func playOrPause() {
        if isPlaying { model.pause() } else { model.play() }
    }

    private func perform(_ key: LookbackKey) {
        switch key {
        case .playOrPause: playOrPause()
        case .step(let count): model.step(by: count)
        case .move(let tenths): strip.move(tenths: tenths)
        case .zoomIn: strip.zoom(by: StripControl.zoomStep)
        case .zoomOut: strip.zoom(by: 1 / StripControl.zoomStep)
        case .scroll(let direction): scrollers[model.pane.id].scroll(direction)
        }
    }
}

/// One display's picture, or why there is none.
private struct LookbackPaneView: View {
    let model: LookbackModel
    let pane: LookbackModel.Pane
    let isConnected: Bool
    let scroller: PictureScroller
    let strip: StripControl
    let resized: @MainActor (CGSize) -> Void
    let pressed: @MainActor () -> Void

    /// Nil with one pane. The line under the picture can name it then.
    private var name: String? {
        model.panes.count > 1 ? model.displayNames[pane.id] ?? "Display" : nil
    }

    private var isInView: Bool { pane.displayId == model.displayId }

    var body: some View {
        VStack(spacing: 0) {
            if let name {
                Button(action: pressed) {
                    Text(name).fontWeight(isInView ? .bold : .regular).lineLimit(1).frame(maxWidth: .infinity)
                }
                .buttonStyle(.plain)
                // The pane itself takes the focus.
                .focusable(false)
                .accessibilityAddTraits(isInView ? .isSelected : [])
                .padding(4)
            }
            // The stack makes one overlay for every state. Without it each state gets
            // its own, and a swipe or drag stops at a break.
            ZStack { picture }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .overlay { if !showsActualSize { timeEvents } }
                .onGeometryChange(for: CGSize.self) { $0.size } action: { resized($0) }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(name ?? "Picture")
    }

    private var message: LookbackCopy.Message? { LookbackCopy.message(for: pane.picture, atMs: model.positionMs) }

    private var showsActualSize: Bool {
        model.actualSize && pane.imageIsFull && pane.image != nil && message == nil
    }

    @ViewBuilder private var picture: some View {
        if let message {
            MessageView(message: message, systemImage: "photo") {}
        } else if let image = pane.image {
            if showsActualSize {
                ActualSizePicture(image: image, label: label, scroller: scroller, pressed: { if name != nil { pressed() } })
            } else {
                Image(decorative: image, scale: 1)
                    .resizable()
                    .aspectRatio(contentMode: .fit)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .accessibilityElement()
                    .accessibilityAddTraits(.isImage)
                    .accessibilityLabel(label)
            }
        } else {
            ProgressView(LookbackCopy.loading(isConnected: isConnected))
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    /// Moves through time over the picture too. A click there doesn't move the time.
    private var timeEvents: some View {
        StripEvents(takesClicks: false, pressed: pressed, handle: strip.handle, dragEnded: strip.endPan)
            .accessibilityHidden(true)
    }

    private var label: String { pane.frame.map { LookbackCopy.pictureLabel($0, display: name) } ?? "Screenshot" }
}

extension LookbackModel.Pane {
    fileprivate var frame: ScreenFrame? {
        switch picture {
        case .shown(let frame), .fileMissing(let frame): frame
        case .loading, .removed, .notSaved, .notRecorded: nil
        }
    }
}

/// A message that fills its place. macOS draws these texts in gray, which is hard
/// to read on a light window.
private struct MessageView<Actions: View>: View {
    let message: LookbackCopy.Message
    let systemImage: String
    @ViewBuilder let actions: Actions

    var body: some View {
        ContentUnavailableView {
            Label(message.title, systemImage: systemImage).foregroundStyle(.primary)
        } description: {
            if let detail = message.detail { Text(detail).foregroundStyle(.primary) }
        } actions: {
            actions
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}
