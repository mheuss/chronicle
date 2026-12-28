#if CHRONICLE_ASSISTANTS
import AppKit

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

    /// The status symbol and the sparkles drawn side by side as one template image. A MenuBarExtra
    /// label draws only its first image, so the two can't be separate views. Nil when a symbol is unknown.
    static func image(symbol: String) -> NSImage? {
        guard let base = NSImage(systemSymbolName: symbol, accessibilityDescription: nil),
              let sparkles = NSImage(systemSymbolName: "sparkles", accessibilityDescription: nil) else { return nil }
        let gap: CGFloat = 2
        let size = NSSize(width: base.size.width + gap + sparkles.size.width,
                          height: max(base.size.height, sparkles.size.height))
        let image = NSImage(size: size, flipped: false) { _ in
            base.draw(in: NSRect(x: 0, y: (size.height - base.size.height) / 2,
                                 width: base.size.width, height: base.size.height))
            sparkles.draw(in: NSRect(x: base.size.width + gap, y: (size.height - sparkles.size.height) / 2,
                                     width: sparkles.size.width, height: sparkles.size.height))
            return true
        }
        image.isTemplate = true
        return image
    }

    static func label(base: String, reading: AssistantReading) -> String {
        "\(base) — \(reading.name) read recently"
    }
}
#endif
