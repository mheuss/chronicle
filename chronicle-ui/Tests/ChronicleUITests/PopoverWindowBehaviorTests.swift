import AppKit
import Testing

@testable import ChronicleUI

@Suite("SearchPopoverView panel collection behavior", .watchdog)
struct PopoverWindowBehaviorTests {
    @Test("default behavior gains stationary and moveToActiveSpace and keeps its flag")
    func defaultBehavior() {
        let result = SearchPopoverView.popoverCollectionBehavior(from: [.canJoinAllApplications])
        #expect(result == [.canJoinAllApplications, .stationary, .moveToActiveSpace])
    }

    @Test("canJoinAllSpaces is removed")
    func canJoinAllSpacesRemoved() {
        let result = SearchPopoverView.popoverCollectionBehavior(
            from: [.canJoinAllApplications, .canJoinAllSpaces])
        #expect(result == [.canJoinAllApplications, .stationary, .moveToActiveSpace])
    }

    @Test("transient and managed are removed")
    func transientAndManagedRemoved() {
        let result = SearchPopoverView.popoverCollectionBehavior(
            from: [.transient, .managed, .ignoresCycle])
        #expect(result == [.ignoresCycle, .stationary, .moveToActiveSpace])
    }

    @Test("a behavior that already holds both flags is unchanged")
    func alreadyApplied() {
        let current: NSWindow.CollectionBehavior = [.canJoinAllApplications, .stationary, .moveToActiveSpace]
        #expect(SearchPopoverView.popoverCollectionBehavior(from: current) == current)
    }
}
