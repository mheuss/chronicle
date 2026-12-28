#if CHRONICLE_ASSISTANTS
import Foundation

/// Whether the menu bar shows that an assistant read recently.
enum AssistantSign {
    static let recentReadWindowMs: Int64 = 60_000

    static func show(_ reading: AssistantReading?, nowMs: Int64) -> Bool {
        guard let reading else { return false }
        if reading.reading { return true }
        guard let last = reading.lastReadAtMs else { return false }
        let age = nowMs - last
        return age >= 0 && age < recentReadWindowMs
    }

    static func label(base: String, reading: AssistantReading) -> String {
        "\(base) — \(reading.name) read recently"
    }
}
#endif
