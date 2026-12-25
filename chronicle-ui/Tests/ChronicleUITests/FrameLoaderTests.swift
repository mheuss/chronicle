import CoreGraphics
import Foundation
import ImageIO
import Testing
import UniformTypeIdentifiers
@testable import ChronicleUI

@Suite("Look-back frame loader", .watchdog)
@MainActor
struct FrameLoaderTests {
    /// Holds each decode until the test finishes it.
    @MainActor
    final class Decoder {
        var started: [String] = []
        private var parked: [String: CheckedContinuation<CGImage?, Never>] = [:]

        func decode(_ request: FrameLoader.Request) async -> CGImage? {
            started.append(request.path)
            return await withCheckedContinuation { (done: CheckedContinuation<CGImage?, Never>) in
                parked[request.path] = done
            }
        }

        func finish(_ path: String, _ image: CGImage? = FrameLoaderTests.image()) {
            parked.removeValue(forKey: path)?.resume(returning: image)
        }
    }

    @MainActor
    final class Shown { var paths: [String] = []; var missing: [String] = [] }

    static func image(width: Int = 10, height: Int = 10) -> CGImage {
        CGContext(data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: width * 4,
                  space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue)!
            .makeImage()!
    }

    let decoder = Decoder()
    let shown = Shown()

    func loader(limitBytes: Int = 10_000) -> FrameLoader {
        FrameLoader(limitBytes: limitBytes) { [decoder] in await decoder.decode($0) }
    }

    func request(_ path: String) -> FrameLoader.Request { .init(path: path, maxPixels: 100) }

    func show(_ path: String, in loader: FrameLoader, pane: String = "1") {
        loader.show(request(path), pane: pane) { [shown] request, image in
            if image == nil { shown.missing.append(request.path) } else { shown.paths.append(request.path) }
        }
    }

    func started(_ paths: [String]) async { _ = await waitUntil { decoder.started == paths } }

    @Test func twoDecodesRunAndOnlyTheNewestWaits() async {
        let loader = loader()
        for path in ["a", "b", "c", "d"] { show(path, in: loader) }
        await started(["a", "b"])
        decoder.finish("a")
        await started(["a", "b", "d"])
        #expect(decoder.started == ["a", "b", "d"])
    }

    @Test func aScrubKeepsDrawingWhileNewerPicturesLoad() async {
        let loader = loader()
        for path in ["a", "b", "c"] { show(path, in: loader) }
        await started(["a", "b"])
        decoder.finish("a")
        #expect(await waitUntil { shown.paths == ["a"] })
    }

    @Test func aLatePictureNeverReplacesANewerOne() async {
        let loader = loader()
        show("a", in: loader)
        show("b", in: loader)
        await started(["a", "b"])
        decoder.finish("b")
        #expect(await waitUntil { shown.paths == ["b"] })
        decoder.finish("a")
        show("c", in: loader)
        await started(["a", "b", "c"])
        decoder.finish("c")
        #expect(await waitUntil { shown.paths.count == 2 })
        #expect(shown.paths == ["b", "c"])
    }

    @Test func aHeldPictureIsDeliveredAtOnce() async {
        let loader = loader()
        show("a", in: loader)
        await started(["a"])
        decoder.finish("a")
        _ = await waitUntil { shown.paths == ["a"] }
        show("a", in: loader)
        #expect(shown.paths == ["a", "a"])
        #expect(decoder.started == ["a"])
    }

    @Test func aMissingFileIsDeliveredAsNil() async {
        let loader = loader()
        show("a", in: loader)
        await started(["a"])
        decoder.finish("a", nil)
        #expect(await waitUntil { shown.missing == ["a"] })
    }

    @Test func theLeastRecentlyUsedPictureIsDroppedAtTheLimit() async {
        let loader = loader(limitBytes: 1_200)
        for path in ["a", "b", "c"] {
            show(path, in: loader)
            _ = await waitUntil { decoder.started.last == path }
            decoder.finish(path)
            _ = await waitUntil { shown.paths.last == path }
        }
        // `a` is used again but leaves the screen, so only its use can save it.
        show("a", in: loader)
        show("b", in: loader)
        show("d", in: loader)
        _ = await waitUntil { decoder.started.last == "d" }
        decoder.finish("d")
        _ = await waitUntil { shown.paths.last == "d" }
        #expect(loader.heldBytes == 1_200)
        show("a", in: loader)
        #expect(decoder.started == ["a", "b", "c", "d"])
        show("c", in: loader)
        await started(["a", "b", "c", "d", "c"])
        #expect(decoder.started == ["a", "b", "c", "d", "c"])
        decoder.finish("c")
    }

    @Test func thePictureOnScreenIsNeverDropped() async {
        let loader = loader(limitBytes: 850)
        show("shown", in: loader)
        await started(["shown"])
        decoder.finish("shown")
        _ = await waitUntil { shown.paths == ["shown"] }
        loader.prepare([request("n1"), request("n2")], pane: "1")
        await started(["shown", "n1", "n2"])
        decoder.finish("n1")
        _ = await waitUntil { loader.heldBytes == 800 }
        // A taller picture, so the size held shows that `n1` was dropped for it.
        decoder.finish("n2", Self.image(height: 11))
        #expect(await waitUntil { loader.heldBytes == 840 })
        show("shown", in: loader)
        #expect(decoder.started == ["shown", "n1", "n2"])
        #expect(shown.paths == ["shown", "shown"])
    }

    @Test func aPicturePastTheLimitGoesOnceItLeavesTheScreen() async {
        let loader = loader(limitBytes: 1_000)
        show("big", in: loader)
        await started(["big"])
        decoder.finish("big", Self.image(height: 100))
        _ = await waitUntil { shown.paths == ["big"] }
        #expect(loader.heldBytes == 4_000)
        show("small", in: loader)
        await started(["big", "small"])
        decoder.finish("small")
        _ = await waitUntil { shown.paths == ["big", "small"] }
        #expect(loader.heldBytes == 400)
    }

    @Test func anOlderDecodeNeverReplacesAHeldPicture() async {
        let loader = loader()
        show("a", in: loader)
        await started(["a"])
        decoder.finish("a")
        _ = await waitUntil { shown.paths == ["a"] }
        show("b", in: loader)
        await started(["a", "b"])
        show("a", in: loader)
        decoder.finish("b")
        _ = await waitUntil { loader.heldBytes == 800 }
        #expect(shown.paths == ["a", "a"])
    }

    @Test func showingAPictureThatIsDecodingDoesNotDecodeItAgain() async {
        let loader = loader()
        loader.prepare([request("a")], pane: "1")
        await started(["a"])
        show("a", in: loader)
        loader.prepare([request("b")], pane: "1")
        await started(["a", "b"])
        #expect(decoder.started == ["a", "b"])
        decoder.finish("a")
        #expect(await waitUntil { shown.paths == ["a"] })
        decoder.finish("b")
    }

    /// `last` starts only after anything the cancel left behind.
    @Test(arguments: [true, false])
    func aCancelDropsPicturesThatHaveNotStarted(ahead: Bool) async {
        let loader = loader()
        if ahead {
            loader.prepare([request("a"), request("b"), request("c")], pane: "1")
        } else {
            for path in ["a", "b", "c"] { show(path, in: loader) }
        }
        await started(["a", "b"])
        loader.cancel(pane: "1")
        decoder.finish("a")
        _ = await waitUntil { loader.heldBytes == 400 }
        decoder.finish("b")
        _ = await waitUntil { loader.heldBytes == 800 }
        show("last", in: loader)
        _ = await waitUntil { decoder.started.last == "last" }
        #expect(decoder.started == ["a", "b", "last"])
        #expect(shown.paths.isEmpty)
        for path in ["c", "last"] { decoder.finish(path) }
    }

    @Test func aCancelledPictureIsNotDelivered() async {
        let loader = loader()
        show("a", in: loader)
        await started(["a"])
        loader.cancel(pane: "1")
        decoder.finish("a")
        _ = await waitUntil { loader.heldBytes > 0 }
        #expect(shown.paths.isEmpty)
    }

    @Test func emptyDropsThePicturesHeld() async {
        let loader = loader()
        show("a", in: loader)
        await started(["a"])
        decoder.finish("a")
        _ = await waitUntil { shown.paths == ["a"] }
        loader.empty()
        #expect(loader.heldBytes == 0)
        show("a", in: loader)
        await started(["a", "a"])
        #expect(decoder.started == ["a", "a"])
        #expect(shown.paths == ["a"])
        decoder.finish("a")
    }

    /// `b` starts once `a` has landed, so the size is read after that.
    @Test func aDecodeRunningAtAnEmptyPutsNothingBack() async {
        let loader = loader()
        loader.prepare([request("a"), request("x")], pane: "1")
        await started(["a", "x"])
        loader.empty()
        show("b", in: loader)
        decoder.finish("a")
        await started(["a", "x", "b"])
        #expect(decoder.started == ["a", "x", "b"])
        #expect(loader.heldBytes == 0)
        for path in ["x", "b"] { decoder.finish(path) }
    }

    @Test func aPictureAskedForAgainAfterAnEmptyIsDeliveredAndHeld() async {
        let loader = loader()
        show("a", in: loader)
        await started(["a"])
        loader.empty()
        show("a", in: loader)
        decoder.finish("a")
        #expect(await waitUntil { shown.paths == ["a"] })
        #expect(loader.heldBytes == 400)
        #expect(decoder.started == ["a"])
    }

    @Test func aPictureToShowGoesBeforeOnesDecodedAhead() async {
        let loader = loader()
        loader.prepare([request("n1"), request("n2"), request("n3")], pane: "1")
        await started(["n1", "n2"])
        show("now", in: loader)
        decoder.finish("n1")
        await started(["n1", "n2", "now"])
        #expect(decoder.started == ["n1", "n2", "now"])
        #expect(shown.paths.isEmpty)
        for path in ["n2", "now", "n3"] { decoder.finish(path) }
        loader.cancel(pane: "1")
    }

    @Test func everyPanesPictureStaysHeld() async {
        let loader = loader(limitBytes: 850)
        for (path, pane) in [("left", "1"), ("right", "2")] {
            show(path, in: loader, pane: pane)
            await started(decoder.started + [path])
            decoder.finish(path)
            _ = await waitUntil { shown.paths.last == path }
        }
        loader.prepare([request("n1")], pane: "1")
        await started(["left", "right", "n1"])
        decoder.finish("n1", Self.image(height: 11))
        show("last", in: loader, pane: "3")
        await started(["left", "right", "n1", "last"])
        #expect(loader.heldBytes == 800)
        show("left", in: loader, pane: "1")
        show("right", in: loader, pane: "2")
        #expect(shown.paths == ["left", "right", "left", "right"])
        #expect(decoder.started == ["left", "right", "n1", "last"])
        decoder.finish("last")
    }

    @Test func aRemovedPanesPictureMakesRoom() async {
        let loader = loader(limitBytes: 500)
        for (path, pane) in [("left", "1"), ("right", "2")] {
            show(path, in: loader, pane: pane)
            await started(decoder.started + [path])
            decoder.finish(path)
            _ = await waitUntil { shown.paths.last == path }
        }
        #expect(loader.heldBytes == 800)
        loader.remove(pane: "1")
        #expect(loader.heldBytes == 400)
        show("right", in: loader, pane: "2")
        #expect(shown.paths == ["left", "right", "right"])
    }

    @Test func aBusyPaneDoesNotStarveAnother() async {
        let loader = loader()
        for path in ["a1", "a2", "a3"] { show(path, in: loader) }
        await started(["a1", "a2"])
        show("b1", in: loader, pane: "2")
        show("a4", in: loader)
        decoder.finish("a1")
        await started(["a1", "a2", "b1"])
        show("a5", in: loader)
        decoder.finish("a2")
        await started(["a1", "a2", "b1", "a5"])
        show("b2", in: loader, pane: "2")
        show("a6", in: loader)
        decoder.finish("b1")
        await started(["a1", "a2", "b1", "a5", "b2"])
        show("b3", in: loader, pane: "2")
        decoder.finish("a5")
        await started(["a1", "a2", "b1", "a5", "b2", "a6"])
        #expect(decoder.started == ["a1", "a2", "b1", "a5", "b2", "a6"])
        for pane in ["1", "2"] { loader.cancel(pane: pane) }
        for path in ["b2", "a6"] { decoder.finish(path) }
    }

    /// The picture of pane 2 was asked for first and lands last.
    @Test func lateDeliveryIsJudgedPerPane() async {
        let loader = loader()
        show("b1", in: loader, pane: "2")
        show("a1", in: loader)
        await started(["b1", "a1"])
        decoder.finish("a1")
        #expect(await waitUntil { shown.paths == ["a1"] })
        decoder.finish("b1")
        #expect(await waitUntil { shown.paths == ["a1", "b1"] })
    }

    @Test func aPictureTwoPanesAskForIsCountedOnce() async {
        let loader = loader()
        for path in ["a", "b"] { show(path, in: loader) }
        await started(["a", "b"])
        show("shared", in: loader)
        show("shared", in: loader, pane: "2")
        decoder.finish("a")
        await started(["a", "b", "shared"])
        decoder.finish("shared")
        await started(["a", "b", "shared", "shared"])
        #expect(loader.heldBytes == 800)
        decoder.finish("shared")
        #expect(await waitUntil { shown.paths.filter { $0 == "shared" }.count == 2 })
        #expect(loader.heldBytes == 800)
        decoder.finish("b")
    }

    @Test func aPaneRemovedDuringADecodeGetsNothing() async {
        let loader = loader()
        show("a", in: loader)
        await started(["a"])
        loader.remove(pane: "1")
        show("b", in: loader)
        await started(["a", "b"])
        for path in ["a", "b"] { decoder.finish(path) }
        #expect(await waitUntil { loader.heldBytes == 800 })
        #expect(shown.paths == ["b"])
    }

    @Test func aCancelLeavesTheOtherPane() async {
        let loader = loader()
        show("a1", in: loader)
        show("b1", in: loader, pane: "2")
        await started(["a1", "b1"])
        loader.cancel(pane: "1")
        for path in ["a1", "b1"] { decoder.finish(path) }
        #expect(await waitUntil { loader.heldBytes == 800 })
        #expect(shown.paths == ["b1"])
    }

    @Test func aFileDecodesToTheAskedSizeAndAMissingOneIsNil() async throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("frame-\(UUID()).heic")
        defer { try? FileManager.default.removeItem(at: url) }
        let out = try #require(CGImageDestinationCreateWithURL(url as CFURL, UTType.heic.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(out, Self.image(width: 640, height: 320), nil)
        try #require(CGImageDestinationFinalize(out))
        let small = await FrameLoader.decodeFile(.init(path: url.path, maxPixels: 160))
        #expect(small?.width == 160)
        let full = await FrameLoader.decodeFile(.init(path: url.path, maxPixels: nil))
        #expect(full?.width == 640)
        #expect(full?.height == 320)
        let missing = await FrameLoader.decodeFile(.init(path: url.path + "x", maxPixels: nil))
        #expect(missing == nil)
    }
}
