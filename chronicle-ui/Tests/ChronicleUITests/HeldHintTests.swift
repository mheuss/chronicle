import Testing

@testable import ChronicleUI

@Suite("HeldHint", .watchdog)
@MainActor
struct HeldHintTests {
    private func make() -> (HeldHint, SteppedSleep) {
        let sleeper = SteppedSleep(clock: FakeClock())
        return (HeldHint(sleep: { await sleeper.sleep($0) }), sleeper)
    }

    @Test("the hint waits for the pause, then names the held letter")
    func showsAfterThePause() async {
        let (hint, sleeper) = make()
        let waiting = Task { await hint.wait(for: "plan b") }
        await sleeper.untilParked(1)
        #expect(hint.letter == nil)
        sleeper.step()
        await waiting.value
        #expect(hint.letter == "b")
        #expect(sleeper.clock.offset == HeldHint.delay)
    }

    @Test("new text hides the hint at once")
    func hidesOnChange() async {
        let (hint, sleeper) = make()
        let first = Task { await hint.wait(for: "plan b") }
        await sleeper.untilParked(1)
        sleeper.step()
        await first.value
        #expect(hint.letter == "b")
        let second = Task { await hint.wait(for: "plan c") }
        await sleeper.untilParked(2)
        #expect(hint.letter == nil)
        second.cancel()
        await second.value
    }

    @Test("a wait that is cancelled shows nothing")
    func cancelledWaitShowsNothing() async {
        let (hint, sleeper) = make()
        let waiting = Task { await hint.wait(for: "iphone 7") }
        await sleeper.untilParked(1)
        waiting.cancel()
        await waiting.value
        #expect(hint.letter == nil)
    }

    @Test("no hint, and no wait, without a held letter after words")
    func noHintOtherwise() async {
        let (hint, sleeper) = make()
        for query in ["", "c", "plan", "plan bu", "\"plan b\""] {
            await hint.wait(for: query)
            #expect(hint.letter == nil, "\(query)")
        }
        #expect(sleeper.entered == 0)
    }

    @Test("the hint holds a letter only for the shared cases that are held after other terms")
    func sharedCasesThroughTheHint() async throws {
        let hint = HeldHint(sleep: { _ in })
        for c in try SearchHoldTests.cases() {
            await hint.wait(for: c.typed)
            if c.result == "after" {
                #expect(hint.letter == c.held, "typed: \(c.typed.debugDescription)")
            } else {
                #expect(hint.letter == nil, "typed: \(c.typed.debugDescription)")
            }
        }
    }

    @Test("the hint puts the held character in quotes")
    func hintText() {
        #expect(SearchPanel.hintText("7") == "Keep typing, or put \"7\" in quotes to search for it.")
    }
}
