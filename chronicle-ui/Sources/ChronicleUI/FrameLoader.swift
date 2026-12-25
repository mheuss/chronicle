import CoreGraphics
import Foundation
import ImageIO

/// Loads look-back pictures at the size they are drawn, off the main thread.
@MainActor
final class FrameLoader {
    struct Request: Hashable, Sendable {
        let path: String
        /// The longer side to decode to, in pixels. Nil keeps the full size.
        let maxPixels: Int?
    }

    static let maxDecodes = 2
    static let defaultLimitBytes = 300 * 1_000_000

    typealias Decode = @Sendable (Request) async -> CGImage?

    private struct Wanted {
        let request: Request
        let pane: String
        let number: Int
        let deliver: @MainActor (Request, CGImage?) -> Void
    }

    /// What one pane of the player waits for.
    private struct Queue {
        /// The newest wanted picture that no decode has taken yet.
        var next: Wanted?
        var ahead: [Request] = []
        /// The last picture delivered. The size limit doesn't drop it, since the
        /// caller may still draw it.
        var onScreen: Request?
        var lastDelivered = 0
    }

    private let limitBytes: Int
    private let decode: Decode
    /// The least recently used first.
    private var order: [Request] = []
    private var images: [Request: CGImage] = [:]
    /// The decoded images held, those on screen included.
    private(set) var heldBytes = 0
    private var inFlight: Set<Request> = []
    /// Decodes that were running at an `empty` and have not been asked for since.
    private var unwanted: Set<Request> = []
    private var queues: [String: Queue] = [:]
    /// The panes, with the one that waited longest for a decode first.
    private var turns: [String] = []
    /// Wanted pictures whose decode is running.
    private var waiting: [Wanted] = []
    private var lastNumber = 0

    init(limitBytes: Int = FrameLoader.defaultLimitBytes, decode: @escaping Decode = FrameLoader.decodeFile) {
        self.limitBytes = limitBytes
        self.decode = decode
    }

    /// Delivers the picture for `request`, at once when it is held. A newer call for
    /// the same pane replaces one that has not started. One that finishes late is still
    /// delivered unless a newer one already was, so a long scrub keeps drawing.
    func show(_ request: Request, pane: String, deliver: @escaping @MainActor (Request, CGImage?) -> Void) {
        lastNumber += 1
        var queue = queue(pane)
        queue.next = nil
        unwanted.remove(request)
        if let image = images[request] {
            touch(request)
            queue.lastDelivered = lastNumber
            queue.onScreen = request
            queues[pane] = queue
            deliver(request, image)
            return
        }
        let wanted = Wanted(request: request, pane: pane, number: lastNumber, deliver: deliver)
        if inFlight.contains(request) { waiting.append(wanted) } else { queue.next = wanted }
        queues[pane] = queue
        startDecodes()
    }

    /// Replaces the pictures to decode ahead for a pane. One to show takes a free
    /// decode first.
    func prepare(_ requests: [Request], pane: String) {
        var queue = queue(pane)
        queue.ahead = requests
        queues[pane] = queue
        unwanted.subtract(requests)
        startDecodes()
    }

    /// Drops a pane's pictures that were asked for and not yet delivered.
    func cancel(pane: String) {
        queues[pane]?.next = nil
        queues[pane]?.ahead = []
        waiting.removeAll { $0.pane == pane }
    }

    /// For a pane that is gone. Its picture may then make room for others.
    func remove(pane: String) {
        cancel(pane: pane)
        queues[pane] = nil
        turns.removeAll { $0 == pane }
        trim()
    }

    /// Drops every picture. One still being decoded is dropped when it is done,
    /// unless it is asked for again first.
    func empty() {
        queues = [:]
        turns = []
        waiting = []
        images = [:]
        order = []
        heldBytes = 0
        unwanted = inFlight
    }

    private func queue(_ pane: String) -> Queue {
        if !turns.contains(pane) { turns.insert(pane, at: 0) }
        return queues[pane] ?? Queue()
    }

    private func startDecodes() {
        while inFlight.count < Self.maxDecodes, let (pane, request) = nextDecode() {
            turns.removeAll { $0 == pane }
            turns.append(pane)
            inFlight.insert(request)
            Task { [decode] in
                let image = await decode(request)
                finished(request, image)
            }
        }
    }

    /// Takes the next picture to decode from the pane whose turn it is.
    private func nextDecode() -> (pane: String, request: Request)? {
        for pane in turns {
            guard let wanted = queues[pane]?.next else { continue }
            queues[pane]?.next = nil
            waiting.append(wanted)
            // Another pane can have started it.
            if !inFlight.contains(wanted.request) { return (pane, wanted.request) }
        }
        for pane in turns {
            guard let ahead = queues[pane]?.ahead,
                  let index = ahead.firstIndex(where: { images[$0] == nil && !inFlight.contains($0) }) else { continue }
            queues[pane]?.ahead.removeSubrange(...index)
            return (pane, ahead[index])
        }
        return nil
    }

    private func finished(_ request: Request, _ image: CGImage?) {
        inFlight.remove(request)
        if unwanted.remove(request) == nil, let image { hold(image, for: request) }
        let mine = waiting.filter { $0.request == request }
        waiting.removeAll { $0.request == request }
        var ready: [Wanted] = []
        for wanted in mine.reversed() where wanted.number > queues[wanted.pane]?.lastDelivered ?? 0 {
            queues[wanted.pane]?.lastDelivered = wanted.number
            if image != nil { queues[wanted.pane]?.onScreen = request }
            ready.append(wanted)
        }
        trim()
        for wanted in ready { wanted.deliver(request, image) }
        startDecodes()
    }

    private func hold(_ image: CGImage, for request: Request) {
        // Two panes can have asked for the same one in turn.
        if let old = images[request] {
            heldBytes -= Self.bytes(old)
            order.removeAll { $0 == request }
        }
        images[request] = image
        heldBytes += Self.bytes(image)
        order.append(request)
    }

    private func trim() {
        let onScreen = Set(queues.values.compactMap(\.onScreen))
        while heldBytes > limitBytes, let index = order.firstIndex(where: { !onScreen.contains($0) }) {
            let oldest = order.remove(at: index)
            if let dropped = images.removeValue(forKey: oldest) { heldBytes -= Self.bytes(dropped) }
        }
    }

    private func touch(_ request: Request) {
        order.removeAll { $0 == request }
        order.append(request)
    }

    nonisolated private static func bytes(_ image: CGImage) -> Int { image.bytesPerRow * image.height }

    /// Decoding blocks its thread, so it stays off the cooperative pool.
    nonisolated private static let queue = DispatchQueue(
        label: "dev.heuss.chronicle.frames", qos: .userInitiated, attributes: .concurrent)

    nonisolated static func decodeFile(_ request: Request) async -> CGImage? {
        await withCheckedContinuation { (done: CheckedContinuation<CGImage?, Never>) in
            queue.async { done.resume(returning: decodeNow(request)) }
        }
    }

    nonisolated private static func decodeNow(_ request: Request) -> CGImage? {
        // ImageIO logs the path of a file it can't open, so it only gets the bytes.
        guard let data = try? Data(contentsOf: URL(fileURLWithPath: request.path)),
              let source = CGImageSourceCreateWithData(
                  data as CFData, [kCGImageSourceShouldCache: false] as CFDictionary),
              let maxPixels = request.maxPixels ?? longerSide(of: source)
        else { return nil }
        // At full size too: an image from `CGImageSourceCreateImageAtIndex` is
        // decoded again each time it is drawn.
        return CGImageSourceCreateThumbnailAtIndex(source, 0, [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceThumbnailMaxPixelSize: maxPixels,
        ] as CFDictionary)
    }

    nonisolated private static func longerSide(of source: CGImageSource) -> Int? {
        guard let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = properties[kCGImagePropertyPixelWidth] as? Int,
              let height = properties[kCGImagePropertyPixelHeight] as? Int
        else { return nil }
        return max(width, height)
    }
}
