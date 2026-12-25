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
        let number: Int
        let deliver: @MainActor (Request, CGImage?) -> Void
    }

    private let limitBytes: Int
    private let decode: Decode
    /// The least recently used first.
    private var order: [Request] = []
    private var images: [Request: CGImage] = [:]
    /// The decoded images held, the one on screen included.
    private(set) var heldBytes = 0
    /// The last picture delivered. The size limit never drops it, since the caller
    /// may still draw it. `empty` does.
    private var onScreen: Request?
    private var inFlight: Set<Request> = []
    /// Decodes that were running at an `empty` and have not been asked for since.
    private var unwanted: Set<Request> = []
    /// The newest wanted picture that no decode has taken yet.
    private var next: Wanted?
    /// Wanted pictures whose decode is running.
    private var waiting: [Wanted] = []
    private var ahead: [Request] = []
    private var lastNumber = 0
    private var lastDelivered = 0

    init(limitBytes: Int = FrameLoader.defaultLimitBytes, decode: @escaping Decode = FrameLoader.decodeFile) {
        self.limitBytes = limitBytes
        self.decode = decode
    }

    /// Delivers the picture for `request`, at once when it is held. A newer call
    /// replaces one that has not started. One that finishes late is still
    /// delivered unless a newer one already was, so a long scrub keeps drawing.
    func show(_ request: Request, deliver: @escaping @MainActor (Request, CGImage?) -> Void) {
        lastNumber += 1
        next = nil
        unwanted.remove(request)
        if let image = images[request] {
            touch(request)
            lastDelivered = lastNumber
            onScreen = request
            deliver(request, image)
            return
        }
        let wanted = Wanted(request: request, number: lastNumber, deliver: deliver)
        if inFlight.contains(request) { waiting.append(wanted) } else { next = wanted }
        startDecodes()
    }

    /// Replaces the pictures to decode ahead. One to show takes a free decode first.
    func prepare(_ requests: [Request]) {
        ahead = requests
        unwanted.subtract(requests)
        startDecodes()
    }

    /// Drops pictures that were asked for and not yet delivered.
    func cancel() {
        next = nil
        waiting = []
        ahead = []
    }

    /// Drops every picture. One still being decoded is dropped when it is done,
    /// unless it is asked for again first.
    func empty() {
        cancel()
        images = [:]
        order = []
        heldBytes = 0
        onScreen = nil
        unwanted = inFlight
    }

    private func startDecodes() {
        while inFlight.count < Self.maxDecodes {
            if let wanted = next {
                next = nil
                waiting.append(wanted)
                start(wanted.request)
            } else if let index = ahead.firstIndex(where: { images[$0] == nil && !inFlight.contains($0) }) {
                let request = ahead[index]
                ahead.removeSubrange(...index)
                start(request)
            } else {
                return
            }
        }
    }

    private func start(_ request: Request) {
        inFlight.insert(request)
        Task { [decode] in
            let image = await decode(request)
            finished(request, image)
        }
    }

    private func finished(_ request: Request, _ image: CGImage?) {
        inFlight.remove(request)
        if unwanted.remove(request) == nil, let image { hold(image, for: request) }
        let mine = waiting.filter { $0.request == request }
        waiting.removeAll { $0.request == request }
        if let newest = mine.last, newest.number > lastDelivered {
            lastDelivered = newest.number
            if image != nil { onScreen = request }
            trim()
            newest.deliver(request, image)
        } else {
            trim()
        }
        startDecodes()
    }

    private func hold(_ image: CGImage, for request: Request) {
        images[request] = image
        heldBytes += Self.bytes(image)
        order.append(request)
    }

    private func trim() {
        while heldBytes > limitBytes, let index = order.firstIndex(where: { $0 != onScreen }) {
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
