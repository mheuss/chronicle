#if CHRONICLE_ASSISTANTS
import AppKit
import Testing
@testable import ChronicleUI

@Suite("Assistant menu bar sign", .timeLimit(.minutes(1)), .watchdog)
struct AssistantSignTests {
    private let now: Int64 = 1_000_000

    private func reading(_ on: Bool, lastAgo: Int64?) -> AssistantReading {
        AssistantReading(id: 1, name: "Claude", lastReadAtMs: lastAgo.map { now - $0 }, reading: on)
    }

    @Test("59 s after a read shows") func at59s() { #expect(AssistantSign.show(reading(false, lastAgo: 59_000), nowMs: now)) }
    @Test("exactly 60 s after a read hides") func at60s() { #expect(!AssistantSign.show(reading(false, lastAgo: 60_000), nowMs: now)) }
    @Test("61 s after a read hides") func at61s() { #expect(!AssistantSign.show(reading(false, lastAgo: 61_000), nowMs: now)) }
    @Test("reading shows at any age") func readingAnyAge() {
        #expect(AssistantSign.show(reading(true, lastAgo: 86_400_000), nowMs: now))
        #expect(AssistantSign.show(reading(true, lastAgo: nil), nowMs: now))
    }
    @Test("no last read hides") func noLastRead() { #expect(!AssistantSign.show(reading(false, lastAgo: nil), nowMs: now)) }
    @Test("no block or no Status hides") func noBlock() { #expect(!AssistantSign.show(nil, nowMs: now)) }
    @Test("a read from the future hides") func negativeAge() { #expect(!AssistantSign.show(reading(false, lastAgo: -5_000), nowMs: now)) }
    @Test("the sign draws the status symbol and the sparkles as one template image")
    func signImage() throws {
        let base = try #require(NSImage(systemSymbolName: "record.circle", accessibilityDescription: nil))
        let image = try #require(AssistantSign.image(symbol: "record.circle"))
        #expect(image.size.width > base.size.width)
        #expect(image.size.height >= base.size.height)
        #expect(image.isTemplate)
        #expect(AssistantSign.image(symbol: "no.such.symbol.chr264") == nil)
    }

    @Test("the label names the assistant") func label() {
        #expect(AssistantSign.label(base: "Chronicle — recording", reading: reading(true, lastAgo: nil)) == "Chronicle — recording — Claude read recently")
    }
}
#endif
