import Testing
@testable import ChronicleUI

@Suite(.watchdog)
@MainActor
struct OnboardingPagesTests {
    @Test(arguments: [Retention.days(30), .days(365), .disabled, .invalid, .unknown])
    func theSpokenRetentionIsTheShownOne(r: Retention) {
        #expect(WelcomeContent.retentionLabel(r) == OnboardingCopy.retentionLine(r))
    }

    @Test func theSpokenRetentionWithNoStatusIsTheNeutralLine() {
        #expect(WelcomeContent.retentionLabel(nil) == OnboardingCopy.retentionNeutral)
    }
}
