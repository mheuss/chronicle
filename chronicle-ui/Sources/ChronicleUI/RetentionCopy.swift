import Foundation

/// The periods Settings offers and the words around changing one, split out
/// from the view that renders them so tests can reach them.
///
/// Same shape and reasoning as `TranscriptionBannerCopy`. See
/// docs/use-cases/ipc-compat.md, "Wire Copy Split From the View That Renders
/// It".
enum RetentionCopy {
    /// Shown under the picker, so it names the setting as well as the problem.
    /// VoiceOver reads it without the row's label.
    nonisolated static let invalidSetting =
        "Retention setting is invalid — nothing is being deleted"

    // MARK: - The picker

    /// The periods Settings offers, in days. 0 keeps data forever.
    nonisolated static let periods: [Int64] = [7, 14, 30, 90, 180, 365, 0]

    /// The setting as a picker value, or `nil` when it names no period.
    nonisolated static func days(for retention: Retention?) -> Int64? {
        switch retention {
        case .days(let n): Int64(n)
        case .disabled: 0
        case .invalid, .unknown, nil: nil
        }
    }

    /// `periods`, plus the stored period when it isn't one of them.
    nonisolated static func entries(for retention: Retention?) -> [Int64] {
        guard let stored = days(for: retention), !periods.contains(stored) else { return periods }
        return (periods.dropLast() + [stored]).sorted() + [0]
    }

    nonisolated static func periodLabel(_ days: Int64) -> String {
        switch days {
        case 0: "Keep forever"
        case 1: "1 day"
        case 365: "1 year"
        default: "\(days) days"
        }
    }

    // MARK: - The confirmation

    struct Question: Equatable {
        let title: String
        let message: String
        let button: String
        /// Whether data is already past the new period.
        let deletes: Bool
    }

    /// What to ask before `days` replaces a longer period. The cutoff moves
    /// until cleanup runs, so the text gives counts for now and no date.
    nonisolated static func question(
        days: Int64, loss: RetentionLoss, locale: Locale = .current
    ) -> Question {
        let period = periodLabel(days)
        let title = days == 365 ? "Keep only the last year?" : "Keep only the last \(period)?"
        guard loss.screenshots > 0 || loss.audioSegments > 0 else {
            return Question(
                title: title,
                message: "Nothing is that old right now. From now on, Chronicle will delete data "
                    + "once it is more than \(period) old. You can't get deleted data back.",
                button: "Change",
                deletes: false)
        }
        func count(_ n: UInt64, _ noun: String) -> String {
            "\(n.formatted(.number.locale(locale))) \(noun)\(n == 1 ? "" : "s")"
        }
        return Question(
            title: title,
            message: "Chronicle will delete everything older than \(period). Right now that is "
                + "\(count(loss.screenshots, "screenshot")) and "
                + "\(count(loss.audioSegments, "audio segment")). More will pass that age before "
                + "the next cleanup, which usually runs within 6 hours. "
                + "You can't get deleted data back.",
            button: "Delete Older Data",
            deletes: true)
    }

    // MARK: - Failures

    nonisolated static let notChanged = "The retention period wasn't changed. Try again."
    nonisolated static let needsDaemonUpdate = "Changing retention requires a daemon update."
    nonisolated static let unconfirmed =
        "Chronicle lost contact before it could confirm the retention change. "
            + "Check the period shown here."
}
