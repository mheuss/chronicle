import Foundation
import Testing
@testable import ChronicleUI

@MainActor
final class FakeHowItWorksPresenter: HowItWorksPresenter {
    var presents = 0
    var closes = 0
    weak var controller: HowItWorksWindowController?

    func present(_ controller: HowItWorksWindowController) {
        presents += 1
        self.controller = controller
    }

    func close() {
        closes += 1
        controller?.didClose()
    }
}

@Suite(.watchdog)
@MainActor
struct HowItWorksWindowControllerTests {
    @Test func aSecondShowPresentsAgainWhileOpen() {
        let presenter = FakeHowItWorksPresenter()
        let controller = HowItWorksWindowController(presenter: presenter)
        controller.show()
        controller.show()
        #expect(presenter.presents == 2)
        #expect(controller.isOpen)
    }

    @Test func aCloseThenShowPresentsAgain() {
        let presenter = FakeHowItWorksPresenter()
        let controller = HowItWorksWindowController(presenter: presenter)
        controller.show()
        controller.close()
        #expect(!controller.isOpen)
        controller.show()
        #expect(presenter.presents == 2)
        #expect(controller.isOpen)
    }

    @Test func showAndCloseLeaveTheOnboardingKeyAlone() {
        let before = UserDefaults.standard.string(forKey: OnboardingState.key)
        let presenter = FakeHowItWorksPresenter()
        let controller = HowItWorksWindowController(presenter: presenter)
        controller.show()
        controller.close()
        #expect(UserDefaults.standard.string(forKey: OnboardingState.key) == before)
    }
}
