#if CHRONICLE_ASSISTANTS
import Foundation
import Testing

enum AssistantGuards {
    static let sources = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        .appendingPathComponent("Sources/ChronicleUI")

    static let newFiles = [
        "AssistantWire.swift", "AssistantsCopy.swift", "ApprovalGate.swift", "TokenHandover.swift",
        "ClipboardClearer.swift", "AssistantSetup.swift", "AssistantServices.swift",
        "AssistantsModel.swift", "AssistantSign.swift", "AssistantsTab.swift",
    ]

    static let refusedPlistKeys = [
        "CFBundleURLTypes", "NSAppleScriptEnabled", "OSAScriptingDefinition",
        "NSServices", "CFBundleDocumentTypes", "NSUserActivityTypes",
    ]

    static let entryPoints = [
        "onOpenURL", "handlesExternalEvents", "application(_:open",
        "NSAppleEventManager", "UNUserNotificationCenter", "CommandLine.arguments", "ProcessInfo.processInfo.arguments",
        "DistributedNotificationCenter", "CFNotificationCenter", "NSUserNotification",
    ]

    /// What no view file may hold.
    static let viewTokenNeedles = ["AssistantToken", "withSecret", "takeToken("]

    /// The refused keys that `plist` has.
    static func refusedKeys(in plist: [String: Any]) -> [String] {
        refusedPlistKeys.filter { plist[$0] != nil }
    }

    /// `application(_ <any name>: NSApplication, open…`, across line breaks.
    static let openDelegatePattern = #"application\(\s*_\s+\w+\s*:\s*NSApplication\s*,\s*open"#

    /// Calls to the gate's entry methods on any receiver.
    static let gateCallPatterns = [#"\.add\(\s*name:"#, #"\.renew\(\s*id:"#, #"\.change\(\s*id:"#]

    static let defaultsReads = ["UserDefaults", "@AppStorage", "@SceneStorage"]

    static func text(_ file: String) throws -> String {
        try String(contentsOf: sources.appendingPathComponent(file), encoding: .utf8)
    }

    static func allSwiftFiles() throws -> [String] {
        try FileManager.default.contentsOfDirectory(atPath: sources.path).filter { $0.hasSuffix(".swift") }.sorted()
    }

    /// The needles found in `text`.
    static func hits(_ needles: [String], in text: String) -> [String] {
        needles.filter { text.contains($0) }
    }

    /// True when the regular expression matches anywhere in `text`.
    static func matches(_ pattern: String, in text: String) -> Bool {
        text.range(of: pattern, options: .regularExpression) != nil
    }

    /// Files other than `allowed` whose text matches `pattern`.
    static func matchersOutside(_ allowed: Set<String>, pattern: String, files: [String: String]) -> [String] {
        files.filter { !allowed.contains($0.key) && matches(pattern, in: $0.value) }.map(\.key).sorted()
    }

    /// True when the file is gated whole: `#if CHRONICLE_ASSISTANTS` first, `#endif` last.
    static func gatedWhole(_ text: String) -> Bool {
        let lines = text.split(separator: "\n", omittingEmptySubsequences: true)
        return lines.first == "#if CHRONICLE_ASSISTANTS" && lines.last == "#endif"
    }

    /// Files other than `allowed` whose text holds `needle`.
    static func callersOutside(_ allowed: Set<String>, needle: String, files: [String: String]) -> [String] {
        files.filter { !allowed.contains($0.key) && $0.value.contains(needle) }.map(\.key).sorted()
    }
}
#endif

#if CHRONICLE_ASSISTANTS
@Suite("Assistant entry-point, defaults, caller and token guards", .timeLimit(.minutes(1)), .watchdog)
struct AssistantGuardTests {
    typealias G = AssistantGuards

    /// Each `.take()` and `takeToken(` call in `text`, after removing every exact `requests.take()`.
    static func tokenTakes(_ text: String) -> [String] {
        let cleaned = text.replacingOccurrences(of: "requests.take()", with: "")
        let regex = try! NSRegularExpression(pattern: #"\.take\(\)|takeToken\("#)
        let range = NSRange(cleaned.startIndex..., in: cleaned)
        return regex.matches(in: cleaned, range: range).compactMap { Range($0.range, in: cleaned).map { String(cleaned[$0]) } }
    }

    private static func allFiles() throws -> [String: String] {
        var files: [String: String] = [:]
        for name in try G.allSwiftFiles() { files[name] = try G.text(name) }
        return files
    }

    @Test("each scan catches a planted line")
    func scansCatchPlantedLines() {
        #expect(!G.hits(G.entryPoints, in: ".onOpenURL { _ in }").isEmpty)
        #expect(G.matches(G.openDelegatePattern, in: "func application(_ sender: NSApplication,\n open urls: [URL])"))
        #expect(!G.hits(G.defaultsReads, in: "@AppStorage(\"x\") var x = 1").isEmpty)
        #expect(!G.gatedWhole("import Foundation\n"))
        #expect(G.gatedWhole("#if CHRONICLE_ASSISTANTS\nlet x = 1\n#endif\n"))
        let planted = [
            "approvalGate.add(name: n, limits: l)",
            "approvalGate.renew(id: 1)",
            "approvalGate.change(id: 1, to: l)",
        ]
        for (pattern, line) in zip(G.gateCallPatterns, planted) {
            #expect(G.matchersOutside(["A.swift"], pattern: pattern, files: ["B.swift": line]) == ["B.swift"], "\(pattern)")
        }
        #expect(G.callersOutside(["A.swift"], needle: "AssistantSetup(",
                                 files: ["B.swift": "AssistantSetup(gate: g, clearer: c)"]) == ["B.swift"])
        #expect(Self.tokenTakes("guard let target = requests.take() else { return }").isEmpty)
        #expect(!Self.tokenTakes("let t = services.setup?.handover?.take()").isEmpty)
        #expect(!Self.tokenTakes("let t = setup.takeToken()").isEmpty)
        #expect(G.refusedKeys(in: ["CFBundleURLTypes": [Any](), "CFBundleName": "x"]) == ["CFBundleURLTypes"])
        #expect(G.hits(G.viewTokenNeedles, in: "let t: AssistantToken? = nil") == ["AssistantToken"])
        #expect(!G.hits(G.entryPoints, in: "DistributedNotificationCenter.default()").isEmpty)
    }

    @Test("Info.plist has no outside entry point")
    func infoPlistHasNoOutsideEntryPoints() throws {
        let data = try Data(contentsOf: G.sources.appendingPathComponent("Info.plist"))
        let plist = try #require(try PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any])
        #expect(!plist.isEmpty)
        #expect(G.refusedKeys(in: plist) == [])
    }

    @Test("no source file has an outside entry point")
    func noSourceHasAnOutsideEntryPoint() throws {
        let files = try Self.allFiles()
        #expect(files.count > 50)
        for (name, text) in files {
            #expect(G.hits(G.entryPoints, in: text).isEmpty, "\(name)")
            #expect(!G.matches(G.openDelegatePattern, in: text), "\(name)")
        }
    }

    @Test("the approval path reads no defaults")
    func approvalPathReadsNoDefaults() throws {
        for name in ["ApprovalGate.swift", "AssistantSetup.swift", "AssistantServices.swift", "AssistantsTab.swift",
                     "TokenHandover.swift", "ClipboardClearer.swift", "AssistantsCopy.swift", "AssistantWire.swift",
                     "DaemonConnection.swift"] {
            #expect(G.hits(G.defaultsReads, in: try G.text(name)).isEmpty, "\(name)")
        }
    }

    @Test("every new file is gated whole")
    func newFilesAreGatedWhole() throws {
        for name in G.newFiles {
            #expect(G.gatedWhole(try G.text(name)), "\(name)")
        }
    }

    @Test("only the tab and the setup call the gate")
    func onlyTheTabAndSetupCallTheGate() throws {
        let files = try Self.allFiles()
        for pattern in G.gateCallPatterns {
            #expect(G.matchersOutside(["AssistantsTab.swift", "AssistantSetup.swift"], pattern: pattern, files: files) == [],
                    "\(pattern)")
        }
        #expect(G.callersOutside(["AssistantsTab.swift", "AssistantServices.swift"], needle: "startSetup(", files: files) == [])
        #expect(G.callersOutside(["AssistantServices.swift", "AssistantSetup.swift"], needle: "AssistantSetup(", files: files) == [])
    }

    @Test("only the setup takes the token")
    func onlyTheSetupTakesTheToken() throws {
        let files = try Self.allFiles()
        #expect(G.callersOutside(["AssistantSetup.swift"], needle: "takeToken(", files: files) == [])
        for (name, text) in files where name != "AssistantSetup.swift" && name != "TokenHandover.swift" {
            #expect(Self.tokenTakes(text).isEmpty, "\(name)")
        }
    }

    @Test("only the clearer reads the secret")
    func onlyTheClearerReadsTheSecret() throws {
        #expect(G.callersOutside(["AssistantWire.swift", "ClipboardClearer.swift"], needle: "withSecret",
                                 files: try Self.allFiles()) == [])
    }

    @Test("no view holds the token")
    func noViewHoldsTheToken() throws {
        for name in ["AssistantsTab.swift", "SettingsView.swift", "MenuBarIcon.swift"] {
            #expect(G.hits(G.viewTokenNeedles, in: try G.text(name)) == [], "\(name)")
        }
    }
}
#endif
