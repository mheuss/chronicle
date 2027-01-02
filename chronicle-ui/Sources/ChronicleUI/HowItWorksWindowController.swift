import Observation

/// Shows the How Chronicle Works window, or brings it forward when it is open.
@MainActor
protocol HowItWorksPresenter: AnyObject {
    func present(_ controller: HowItWorksWindowController)
    /// Closes the window if it is open. That close calls `didClose()`.
    func close()
}

/// The How Chronicle Works window: Welcome's and Closing's content with no steps
/// (CHR-184 design §5). It saves nothing.
@MainActor @Observable
final class HowItWorksWindowController {
    private(set) var isOpen = false
    @ObservationIgnored private let presenter: HowItWorksPresenter

    init(presenter: HowItWorksPresenter) {
        self.presenter = presenter
    }

    func show() {
        isOpen = true
        presenter.present(self)
    }

    func close() {
        presenter.close()
    }

    func didClose() {
        isOpen = false
    }
}
