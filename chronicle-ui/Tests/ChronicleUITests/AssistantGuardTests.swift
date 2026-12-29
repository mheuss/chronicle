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
        "AssistantsModel.swift", "AssistantSign.swift", "AssistantsTab.swift", "ClientSetup.swift", "DesktopConfigMerge.swift", "ClientConfigFiles.swift", "DesktopConfigWriter.swift", "ProcessRunner.swift", "ClaudeCodeRegistrar.swift", "ClientSetupRecord.swift", "ClientSetupStatus.swift",
    ]

    static let refusedPlistKeys = [
        "CFBundleURLTypes", "NSAppleScriptEnabled", "OSAScriptingDefinition",
        "NSServices", "CFBundleDocumentTypes", "NSUserActivityTypes",
    ]

    static let entryPoints = [
        "onOpenURL", "handlesExternalEvents", "application(_:open",
        "NSAppleEventManager", "UNUserNotificationCenter", "CommandLine.arguments", "ProcessInfo.processInfo.arguments",
        "DistributedNotificationCenter", "CFNotificationCenter", "NSUserNotification",
        "CommandLine.unsafeArgv", "onContinueUserActivity", "AEInstallEventHandler",
    ]

    static func refusedKeys(in plist: [String: Any]) -> [String] {
        refusedPlistKeys.filter { plist[$0] != nil }
    }

    /// `application(_ <any name>: NSApplication, open…`, across line breaks.
    static let openDelegatePattern = #"application\(\s*_\s*(\w+\s*)?:\s*(\w+\.)?NSApplication\s*,\s*open"#

    /// Calls to the gate's entry methods on any receiver.
    static let gateCallPatterns = [#"\.add\(\s*name:"#, #"\.renew\(\s*id:"#, #"\.change\(\s*id:"#]

    static let defaultsReads = ["UserDefaults", "AppStorage", "SceneStorage", "CFPreferences"]

    /// The daemon calls that need an approval. Only the gate sends them, through `DaemonConnection`.
    static let approvedRequests = [
        "assistantAdd(", "assistantChange(", "assistantRenew(",
        "\"assistant_add\"", "\"assistant_change\"", "\"assistant_renew\"",
    ]

    /// The files that may name the token type.
    static let tokenHolders: Set<String> = [
        "AssistantWire.swift", "TokenHandover.swift", "ClipboardClearer.swift", "AssistantSetup.swift",
    ]

    static func text(_ file: String) throws -> String {
        try String(contentsOf: sources.appendingPathComponent(file), encoding: .utf8)
    }

    static func allSwiftFiles() throws -> [String] {
        try FileManager.default.contentsOfDirectory(atPath: sources.path).filter { $0.hasSuffix(".swift") }.sorted()
    }

    static func hits(_ needles: [String], in text: String) -> [String] {
        needles.filter { text.contains($0) }
    }

    static func matches(_ pattern: String, in text: String) -> Bool {
        text.range(of: pattern, options: .regularExpression) != nil
    }

    static func matchersOutside(_ allowed: Set<String>, pattern: String, files: [String: String]) -> [String] {
        files.filter { !allowed.contains($0.key) && matches(pattern, in: $0.value) }.map(\.key).sorted()
    }

    /// True when `#if CHRONICLE_ASSISTANTS` is first and its `#endif` last, with no `#else` of its own.
    /// Lines are trimmed because Swift ignores a directive's indent.
    static func gatedWhole(_ text: String) -> Bool {
        let lines = text.split(separator: "\n", omittingEmptySubsequences: true)
            .map { $0.trimmingCharacters(in: .whitespaces) }
        guard lines.first == "#if CHRONICLE_ASSISTANTS", lines.last == "#endif" else { return false }
        var depth = 0
        for (index, line) in lines.enumerated() {
            if line.hasPrefix("#if") {
                depth += 1
            } else if line.hasPrefix("#else") {
                if depth == 1 { return false }
            } else if line.hasPrefix("#endif") {
                depth -= 1
                if depth == 0 && index != lines.count - 1 { return false }
            }
        }
        return depth == 0
    }

    static func callersOutside(_ allowed: Set<String>, needle: String, files: [String: String]) -> [String] {
        files.filter { !allowed.contains($0.key) && $0.value.contains(needle) }.map(\.key).sorted()
    }
}
#endif

#if CHRONICLE_ASSISTANTS
@Suite("Assistant entry-point, defaults, caller and token guards", .timeLimit(.minutes(1)), .watchdog)
struct AssistantGuardTests {
    typealias G = AssistantGuards

    /// Each `.take()` and `takeToken(` call in `text`. In `LookbackWindow.swift` only, its one
    /// `requests.take()` is not counted.
    static func tokenTakes(_ text: String, file: String = "") -> [String] {
        let cleaned = file == "LookbackWindow.swift" ? text.replacingOccurrences(of: "requests.take()", with: "") : text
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
        #expect(Self.tokenTakes("guard let target = requests.take() else { return }", file: "LookbackWindow.swift").isEmpty)
        #expect(!Self.tokenTakes("let t = requests.take()", file: "Other.swift").isEmpty)
        #expect(G.matches(G.openDelegatePattern, in: "func application(_: NSApplication, open urls: [URL])"))
        #expect(G.matches(G.openDelegatePattern, in: "func application(_ a: AppKit.NSApplication, open urls: [URL])"))
        #expect(!G.hits(G.defaultsReads, in: "@SwiftUI.AppStorage(\"x\") var x = 1").isEmpty)
        #expect(!G.hits(G.approvedRequests, in: "try await connection.assistantRenew(id: 1)").isEmpty)
        #expect(!G.gatedWhole("#if CHRONICLE_ASSISTANTS\nlet x = 1\n#else\nlet x = 2\n#endif\n"))
        #expect(!G.gatedWhole("#if CHRONICLE_ASSISTANTS\nlet x = 1\n#endif\nlet y = 2\n#if X\n#endif\n"))
        #expect(!Self.tokenTakes("let t = services.setup?.handover?.take()").isEmpty)
        #expect(!Self.tokenTakes("let t = setup.takeToken()").isEmpty)
        #expect(G.refusedKeys(in: ["CFBundleURLTypes": [Any](), "CFBundleName": "x"]) == ["CFBundleURLTypes"])
        #expect(G.callersOutside(G.tokenHolders, needle: "AssistantToken",
                                 files: ["V.swift": "let t: AssistantToken? = nil"]) == ["V.swift"])
        #expect(!G.gatedWhole("#if CHRONICLE_ASSISTANTS\nlet x = 1\n    #else\nlet leak = 1\n#endif\n"))
        #expect(!G.gatedWhole("#if CHRONICLE_ASSISTANTS\n  #endif\nlet leak = 1\n  #if CHRONICLE_ASSISTANTS\n#endif\n"))
        #expect(G.gatedWhole("#if CHRONICLE_ASSISTANTS\nfunc f() {\n    #if DEBUG\n    let a = 1\n    #else\n    let a = 2\n    #endif\n}\n#endif\n"))
        #expect(!G.hits(G.entryPoints, in: "DistributedNotificationCenter.default()").isEmpty)
        #expect(!G.hits(G.entryPoints, in: "CFNotificationCenterGetDarwinNotifyCenter()").isEmpty)
        #expect(!G.hits(G.entryPoints, in: "NSUserNotificationCenter.default.delegate = self").isEmpty)
        #expect(!G.hits(G.entryPoints, in: "UNUserNotificationCenter.current().delegate = self").isEmpty)
        #expect(!G.gatedWhole("#if CHRONICLE_ASSISTANTS\nlet x = 1\n#elseif DEBUG\nlet leak = 1\n#endif\n"))
        #expect(G.callersOutside(["A.swift"], needle: "extension ApprovalGate",
                                 files: ["B.swift": "extension ApprovalGate { func f() async { _ = await add(name: n, limits: l) } }"]) == ["B.swift"])
        #expect(G.callersOutside(["A.swift"], needle: ".init(gate:",
                                 files: ["B.swift": "let s: AssistantSetup = .init(gate: g, clearer: c)"]) == ["B.swift"])
        #expect(G.callersOutside(["A.swift"], needle: "AssistantSetup.init(",
                                 files: ["B.swift": "AssistantSetup.init(gate: g, clearer: c)"]) == ["B.swift"])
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
                     "DaemonConnection.swift", "AssistantsModel.swift", "ChronicleApp.swift",
                     "ClientSetup.swift", "DesktopConfigMerge.swift", "ClientConfigFiles.swift",
                     "DesktopConfigWriter.swift", "ProcessRunner.swift", "ClaudeCodeRegistrar.swift"] {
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
        #expect(G.callersOutside([], needle: "AssistantSetup.init(", files: files) == [])
        #expect(G.callersOutside(["AssistantServices.swift"], needle: ".init(gate:", files: files) == [])
        #expect(G.callersOutside(["ApprovalGate.swift"], needle: "extension ApprovalGate", files: files) == [])
        #expect(G.callersOutside(["AssistantSetup.swift"], needle: "extension AssistantSetup", files: files) == [])
        // Anchors: each call or type a needle is built from still exists, so a rename can't leave a scan matching nothing.
        let setup = try #require(files["AssistantSetup.swift"])
        let tab = try #require(files["AssistantsTab.swift"])
        #expect(try #require(files["ApprovalGate.swift"]).contains("final class ApprovalGate"))
        #expect(setup.contains("final class AssistantSetup"))
        #expect(setup.contains("init(gate:"))
        // A row change shows its pick, then the stored limits, and is off while busy or disconnected.
        #expect(tab.contains("pending.pick(next, for: row.id)"))
        #expect(tab.contains("pending.settle(next, for: row.id)"))
        #expect(tab.contains(".disabled(!Self.limitsEnabled(busy: services.gate.isBusy,"))
        #expect(tab.contains("connected: connection.state == .connected))"))
        #expect(G.matches(G.gateCallPatterns[0], in: setup))
        #expect(G.matches(G.gateCallPatterns[1], in: tab))
        #expect(G.matches(G.gateCallPatterns[2], in: tab))
        #expect(tab.contains("startSetup("))
        #expect(try #require(files["AssistantServices.swift"]).contains("AssistantSetup("))
    }

    @Test("only the gate sends a request that needs approval")
    func onlyTheGateSendsApprovedRequests() throws {
        let files = try Self.allFiles()
        for needle in G.approvedRequests {
            #expect(G.callersOutside(["ApprovalGate.swift", "DaemonConnection.swift"], needle: needle, files: files) == [],
                    "\(needle)")
        }
        let gate = try #require(files["ApprovalGate.swift"])
        for call in ["daemon.assistantAdd(", "daemon.assistantChange(", "daemon.assistantRenew("] {
            #expect(gate.contains(call), "\(call)")
        }
        let connection = try #require(files["DaemonConnection.swift"])
        for needle in G.approvedRequests {
            #expect(connection.contains(needle), "\(needle)")
        }
    }

    @Test("nothing outside the hand-over takes the raw token")
    func nothingTakesTheRawToken() throws {
        let files = try Self.allFiles()
        for (name, text) in files where name != "TokenHandover.swift" {
            #expect(Self.tokenTakes(text, file: name).isEmpty, "\(name)")
        }
        let lookback = try #require(files["LookbackWindow.swift"])
        #expect(lookback.components(separatedBy: "requests.take()").count == 2)
        // Anchor: the scan still names the real call.
        #expect(try #require(files["TokenHandover.swift"]).contains("func take()"))
    }

    @Test("only the setup record touches defaults among the client files")
    func onlyTheRecordTouchesDefaults() throws {
        for name in ["ClientSetup.swift", "ClientConfigFiles.swift", "DesktopConfigMerge.swift", "DesktopConfigWriter.swift",
                     "ProcessRunner.swift", "ClaudeCodeRegistrar.swift", "ClientSetupStatus.swift"] {
            #expect(G.hits(G.defaultsReads, in: try G.text(name)).isEmpty, "\(name)")
        }
        #expect(try G.text("ClientSetupRecord.swift").contains("UserDefaults"))
        #expect(try G.text("ChronicleApp.swift").contains("owners: DefaultsClientOwnerStore()"))
        #expect(try G.text("AssistantsTab.swift").contains("locks: services.locks"))
        #expect(try G.text("AssistantsTab.swift").contains("cleanupMessage(model.cleanupFailure)"))
    }

    @Test("the registrar passes the entry only on stdin")
    func registrarPassesTheEntryOnlyOnStdin() throws {
        let text = try G.text("ClaudeCodeRegistrar.swift")
        #expect(text.contains("stdin: entry.secretStdinJSON()"))
        #expect(!text.contains("arguments: [entry"))
        #expect(try G.text("ProcessRunner.swift").contains("for name in Self.strippedVariables { env[name] = nil }"))
    }

    @Test("only the two writers read a server entry's secret")
    func onlyTheWritersReadTheEntrysSecret() throws {
        let files = try Self.allFiles()
        for needle in ["secretJSONObject(", "secretStdinJSON("] {
            let callers = G.callersOutside(["AssistantWire.swift", "DesktopConfigMerge.swift", "ClaudeCodeRegistrar.swift"],
                                           needle: needle, files: files)
            #expect(callers == [], "\(needle)")
        }
        #expect(G.callersOutside(["AssistantWire.swift", "TokenHandover.swift"], needle: "ClientServerEntry(", files: files) == [])
        #expect(G.callersOutside(["AssistantSetup.swift", "TokenHandover.swift"], needle: ".use(command:", files: files) == [])
        #expect(try #require(files["AssistantWire.swift"]).contains("func secretJSONObject("))
        #expect(try #require(files["AssistantWire.swift"]).contains("func secretStdinJSON("))
        #expect(try #require(files["TokenHandover.swift"]).contains("func use(command:"))
        #expect(try #require(files["AssistantSetup.swift"]).contains(".use(command:"))
    }

    @Test("only the clearer and the server entry read the secret")
    func onlyTheClearerAndEntryReadTheSecret() throws {
        let files = try Self.allFiles()
        #expect(G.callersOutside(["AssistantWire.swift", "ClipboardClearer.swift"], needle: "withSecret", files: files) == [])
        #expect(try #require(files["ClipboardClearer.swift"]).contains("withSecret"))
    }

    @Test("only the token's own files name its type")
    func onlyTokenFilesNameTheType() throws {
        let files = try Self.allFiles()
        #expect(G.callersOutside(G.tokenHolders, needle: "AssistantToken", files: files) == [])
        #expect(try #require(files["AssistantWire.swift"]).contains("AssistantToken"))
    }
}
#endif
