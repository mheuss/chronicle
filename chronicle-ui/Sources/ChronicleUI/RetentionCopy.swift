import Foundation

/// What Settings says about the configured retention, split out from the view
/// that renders it.
///
/// A value type rather than a computed property on a `private struct: View`,
/// because a private view is unreachable from tests and these branches are the
/// user-visible half of CHR-33.
///
/// Same shape and reasoning as `TranscriptionBannerCopy`. See
/// docs/use-cases/ipc-compat.md, "Wire Copy Split From the View That Renders
/// It".
enum RetentionCopy {
    /// `nonisolated` is inert today and kept deliberately. The SIGTRAP in
    /// docs/development/swiftui-concurrency.md needs main-actor isolation via
    /// `View` conformance AND a closure in the body; this enum conforms to
    /// nothing, so the first can only become true by moving this onto a view —
    /// which is when the annotation starts earning its place.
    nonisolated static func text(for retention: Retention?) -> String {
        // `nil` is a daemon that could not read the setting, or one too old to
        // send the field. Neither says what the policy is, so this must not
        // claim one.
        guard let retention else { return "Unavailable" }

        // Exhaustive with no `default:` arm — NFR-2. A variant added to
        // `Retention` later must fail to compile here rather than silently
        // inherit whichever branch happened to catch it.
        switch retention {
        case .days(1):
            return "1 day"
        case .days(let n):
            return "\(n) days"
        case .disabled:
            return "Keep forever"
        case .invalid:
            // Names the setting and the consequence. "Retention" rather than
            // the design table's bare "Setting" because the row label is a
            // sibling Text with no combined accessibility element, so VoiceOver
            // reads this string without it. docs/standards/accessibility.md
            // requires an error message to identify the field.
            return "Retention setting is invalid — nothing is being deleted"
        case .unknown:
            // A kind this build does not know. Rendering a guess would be the
            // display lie this type exists to remove.
            return "Unavailable"
        }
    }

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
