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

    /// Keeps the scroll place when the new image has the same size.
    func show(_ image: CGImage, label: String) {
        let size = NSSize(width: image.width, height: image.height)
        if picture.frame.size != size { picture.setFrameSize(size) }
        if picture.image !== image { picture.image = image }
        picture.setAccessibilityLabel(label)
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

/// Lets the player's keys scroll the picture on screen.
@MainActor
final class PictureScroller {
    fileprivate weak var view: PictureScrollView?

    func scroll(_ direction: PictureScrollView.Direction) { view?.scrollStep(direction) }
}

struct ActualSizePicture: NSViewRepresentable {
    let image: CGImage
    let label: String
    let scroller: PictureScroller

    func makeNSView(context: Context) -> PictureScrollView {
        let view = PictureScrollView(frame: .zero)
        scroller.view = view
        return view
    }

    func updateNSView(_ view: PictureScrollView, context: Context) { view.show(image, label: label) }
}
