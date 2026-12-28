import AppKit
import SwiftUI

/// The picture at one point for each of its pixels, in a view that scrolls.
final class PictureScrollView: NSScrollView {
    enum Direction: CaseIterable {
        case up, down, left, right

        var name: String {
            switch self {
            case .up: "Scroll up"
            case .down: "Scroll down"
            case .left: "Scroll left"
            case .right: "Scroll right"
            }
        }
    }

    private let picture = PictureDocumentView()
    /// SwiftUI doesn't see the click, so it can't move the focus itself.
    var pressed: @MainActor () -> Void = {}

    override init(frame: NSRect) {
        super.init(frame: frame)
        contentView = CenteringClipView()
        documentView = picture
        hasVerticalScroller = true
        hasHorizontalScroller = true
        drawsBackground = false
        picture.setAccessibilityElement(true)
        picture.setAccessibilityRole(.image)
        picture.setAccessibilityCustomActions(Direction.allCases.map { direction in
            NSAccessibilityCustomAction(name: direction.name) { [weak self] in
                self?.scrollStep(direction)
                return true
            }
        })
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override func mouseDown(with event: NSEvent) {
        pressed()
        super.mouseDown(with: event)
    }

    /// Keeps the scroll place when the new image has the same size.
    func show(_ image: CGImage, label: String) {
        let size = NSSize(width: image.width, height: image.height)
        if picture.frame.size != size { picture.setFrameSize(size) }
        if picture.image !== image { picture.image = image }
        picture.setAccessibilityLabel(label)
    }

    /// The scroll place, and the picture size it belongs to.
    struct Place {
        let origin: NSPoint
        let size: NSSize
    }

    var place: Place { Place(origin: contentView.bounds.origin, size: picture.frame.size) }

    /// Does nothing for a picture of another size.
    func go(to place: Place) {
        guard place.size == picture.frame.size else { return }
        contentView.scroll(to: contentView.constrainBoundsRect(
            NSRect(origin: place.origin, size: contentView.bounds.size)).origin)
        reflectScrolledClipView(contentView)
    }

    /// Scrolls by a tenth of what is visible.
    func scrollStep(_ direction: Direction) {
        let visible = contentView.bounds.size
        switch direction {
        case .up: scroll(dx: 0, dy: -visible.height / 10)
        case .down: scroll(dx: 0, dy: visible.height / 10)
        case .left: scroll(dx: -visible.width / 10, dy: 0)
        case .right: scroll(dx: visible.width / 10, dy: 0)
        }
    }

    /// Stops at the picture's edges.
    func scroll(dx: Double, dy: Double) {
        var bounds = contentView.bounds
        bounds.origin.x += dx
        bounds.origin.y += dy
        contentView.scroll(to: contentView.constrainBoundsRect(bounds).origin)
        reflectScrolledClipView(contentView)
    }
}

/// Draws the image, and scrolls it when the mouse drags.
private final class PictureDocumentView: NSView {
    var image: CGImage? {
        didSet { needsDisplay = true }
    }

    override var isFlipped: Bool { true }
    override var wantsUpdateLayer: Bool { true }

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override func updateLayer() { layer?.contents = image }

    override func mouseDragged(with event: NSEvent) {
        (enclosingScrollView as? PictureScrollView)?.scroll(dx: -event.deltaX, dy: -event.deltaY)
    }
}

/// Keeps a picture that is smaller than the view in the middle.
private final class CenteringClipView: NSClipView {
    override func constrainBoundsRect(_ proposed: NSRect) -> NSRect {
        var bounds = super.constrainBoundsRect(proposed)
        guard let size = documentView?.frame.size else { return bounds }
        if size.width < bounds.width { bounds.origin.x = (size.width - bounds.width) / 2 }
        if size.height < bounds.height { bounds.origin.y = (size.height - bounds.height) / 2 }
        return bounds
    }
}

/// Lets the player's keys scroll the picture on screen, and keeps the scroll place
/// while a break's text stands there.
@MainActor
final class PictureScroller {
    private weak var view: PictureScrollView?
    private var place: PictureScrollView.Place?

    func appeared(_ view: PictureScrollView) {
        self.view = view
        if let place { view.go(to: place) }
    }

    func disappeared(_ view: PictureScrollView) { place = view.place }

    /// The next picture starts at its corner again.
    func forget() { place = nil }

    func scroll(_ direction: PictureScrollView.Direction) { view?.scrollStep(direction) }
}

/// One scroller for each pane, so each keeps its own place.
@MainActor
final class PictureScrollers {
    private var byPane: [String: PictureScroller] = [:]

    subscript(pane: String) -> PictureScroller {
        if let scroller = byPane[pane] { return scroller }
        let scroller = PictureScroller()
        byPane[pane] = scroller
        return scroller
    }

    func forget() { byPane.values.forEach { $0.forget() } }
}

struct ActualSizePicture: NSViewRepresentable {
    let image: CGImage
    let label: String
    let scroller: PictureScroller
    var pressed: @MainActor () -> Void = {}

    func makeCoordinator() -> PictureScroller { scroller }

    func makeNSView(context: Context) -> PictureScrollView {
        let view = PictureScrollView(frame: .zero)
        view.show(image, label: label)
        view.pressed = pressed
        scroller.appeared(view)
        return view
    }

    static func dismantleNSView(_ view: PictureScrollView, coordinator: PictureScroller) {
        coordinator.disappeared(view)
    }

    func updateNSView(_ view: PictureScrollView, context: Context) {
        view.show(image, label: label)
        view.pressed = pressed
    }
}
