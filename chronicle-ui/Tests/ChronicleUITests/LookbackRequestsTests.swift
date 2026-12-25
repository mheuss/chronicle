import Testing
@testable import ChronicleUI

@Suite("Look-back requests", .watchdog)
@MainActor
struct LookbackRequestsTests {
    @Test func aNewerRequestReplacesOneNotTakenYet() {
        let requests = LookbackRequests()
        requests.request(.audio(ms: 1))
        requests.request(.audio(ms: 2))
        #expect(requests.take() == .audio(ms: 2))
    }

    @Test func aRequestIsTakenOnce() {
        let requests = LookbackRequests()
        #expect(requests.take() == nil)
        requests.request(.audio(ms: 1))
        #expect(requests.take() == .audio(ms: 1))
        #expect(requests.take() == nil)
    }
}
