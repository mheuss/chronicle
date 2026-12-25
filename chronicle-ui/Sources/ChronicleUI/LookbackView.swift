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

    /// Nil for a combination the player does not use, so it goes on to others.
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

/// The look-back player: the picture, what it shows, the strip and the controls.
struct LookbackView: View {
    let model: LookbackModel
    /// Nothing can load or play without the daemon.
    let isConnected: Bool
    let retry: @MainActor () -> Void
    let openTranscript: @MainActor (PlaybackSegment) -> Void
    @State private var strip: StripControl
    @State private var scroller = PictureScroller()
    @FocusState private var stripHasFocus: Bool
    @Environment(\.displayScale) private var displayScale

    init(
        model: LookbackModel, isConnected: Bool, retry: @escaping @MainActor () -> Void,
        openTranscript: @escaping @MainActor (PlaybackSegment) -> Void
    ) {
        self.model = model
        self.isConnected = isConnected
        self.retry = retry
        self.openTranscript = openTranscript
        _strip = State(initialValue: StripControl(model: model))
    }

    var body: some View {
        Group {
            if let message = LookbackCopy.message(for: model.phase) {
                ContentUnavailableView {
                    Label(message.title, systemImage: "exclamationmark.triangle")
                } description: {
                    if let detail = message.detail { Text(detail) }
                } actions: {
                    if case .failed = model.phase { Button("Try again", action: retry) }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                player
            }
        }
        .onKeyPress(phases: [.down, .repeat]) { press in
            guard model.isAtATime, let key = LookbackKey.action(for: press.key, modifiers: press.modifiers) else {
                return .ignored
            }
            perform(key)
            return .handled
        }
    }

    private var player: some View {
        VStack(spacing: 0) {
            picture
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .onGeometryChange(for: CGSize.self) { $0.size } action: { fit($0) }
            Divider()
            line
            LookbackStripView(model: model, control: strip)
                .focusable()
                .focused($stripHasFocus)
                .padding(.horizontal, 8)
            controls
                .padding(8)
        }
        .disabled(!model.isAtATime)
        .defaultFocus($stripHasFocus, true)
    }

    private func fit(_ size: CGSize) {
        let pixels = Int((max(size.width, size.height) * displayScale).rounded())
        if pixels > 0 { model.fitPixels = pixels }
    }

    // MARK: The picture

    @ViewBuilder private var picture: some View {
        if let message = LookbackCopy.message(for: model.picture, atMs: model.positionMs) {
            ContentUnavailableView {
                Label(message.title, systemImage: "photo")
            } description: {
                if let detail = message.detail { Text(detail) }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .overlay { timeEvents }
        } else if let image = model.image {
            if model.actualSize {
                ActualSizePicture(image: image, label: pictureLabel, scroller: scroller)
            } else {
                Image(decorative: image, scale: 1)
                    .resizable()
                    .aspectRatio(contentMode: .fit)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .overlay { timeEvents }
                    .accessibilityElement()
                    .accessibilityAddTraits(.isImage)
                    .accessibilityLabel(pictureLabel)
            }
        } else {
            ProgressView(LookbackCopy.loading(isConnected: isConnected))
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    /// Moves through time over the picture too. A click there does nothing.
    private var timeEvents: some View {
        StripEvents(takesClicks: false, handle: strip.handle, dragEnded: strip.endPan)
            .accessibilityHidden(true)
    }

    private var frame: ScreenFrame? {
        switch model.picture {
        case .shown(let frame), .fileMissing(let frame): frame
        case .loading, .removed, .notSaved, .notRecorded: nil
        }
    }

    private var pictureLabel: String { frame.map { LookbackCopy.pictureLabel($0) } ?? "Screenshot" }

    private var line: some View {
        HStack {
            if let frame {
                Text(frame.appName ?? "Unknown app").bold()
                if let title = frame.windowTitle { Text(title).truncationMode(.middle) }
            }
            Spacer()
            Text(LookbackCopy.dateText(model.positionMs)).monospacedDigit()
        }
        .lineLimit(1)
        .padding(8)
    }

    // MARK: The controls

    private var isPlaying: Bool { model.phase == .playing }

    private var controls: some View {
        HStack {
            Button("Previous picture", systemImage: "backward.frame") { model.step(by: -1) }
            Button(isPlaying ? "Pause" : "Play", systemImage: isPlaying ? "pause.fill" : "play.fill", action: playOrPause)
            Button("Next picture", systemImage: "forward.frame") { model.step(by: 1) }
            Button("Zoom out", systemImage: "minus.magnifyingglass") { strip.zoom(by: 1 / StripControl.zoomStep) }
            Button("Zoom in", systemImage: "plus.magnifyingglass") { strip.zoom(by: StripControl.zoomStep) }
            Button(model.actualSize ? "Fit" : "Actual size") { model.actualSize.toggle() }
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
        case .scroll(let direction): scroller.scroll(direction)
        }
    }
}
