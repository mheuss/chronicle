#if CHRONICLE_ASSISTANTS
import AppKit

@MainActor
protocol RunningAppCheck: AnyObject {
    func isRunning(bundleId: String) -> Bool
}

@MainActor
final class WorkspaceRunningAppCheck: RunningAppCheck {
    func isRunning(bundleId: String) -> Bool {
        !NSRunningApplication.runningApplications(withBundleIdentifier: bundleId).isEmpty
    }
}

/// Writes Chronicle's entry into Claude Desktop's config, only while Claude Desktop is quit.
@MainActor
final class DesktopConfigWriter: ClientWriter {
    static let bundleId = "com.anthropic.claudefordesktop"
    static let fileName = "claude_desktop_config.json"

    let client = AssistantClient.claudeDesktop
    private let folder: String
    private let files: any ConfigFileOps
    private let running: any RunningAppCheck

    init(folder: String = DesktopConfigWriter.defaultFolder(), files: any ConfigFileOps = PosixConfigFileOps(),
         running: any RunningAppCheck = WorkspaceRunningAppCheck()) {
        self.folder = folder
        self.files = files
        self.running = running
    }

    nonisolated static func defaultFolder() -> String {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Claude").path
    }

    var path: String { (folder as NSString).appendingPathComponent(Self.fileName) }

    func write(_ entry: ClientServerEntry) async -> ClientWriteResult {
        guard !running.isRunning(bundleId: Self.bundleId) else { return .failed(.desktopRunning) }
        let files = self.files, folder = self.folder, path = self.path
        return await ClientConfigFiles.offMain {
            guard files.folderExists(folder) else { return .failed(.desktopNotFound) }
            let existing: Data?
            let mode: mode_t
            switch files.read(path, limit: ClientConfigFiles.readLimit) {
            case .missing: existing = nil; mode = 0o600
            case .data(let data, let m): existing = data; mode = m
            case .refused(let failure): return .failed(failure)
            }
            switch DesktopConfigMerge.merge(existing: existing, entry: entry) {
            case .failure(let failure): return .failed(failure)
            // A file past the read limit couldn't be read back for status or Remove.
            case .success(let data) where data.count > ClientConfigFiles.readLimit: return .failed(.fileTooLarge)
            case .success(let data): return files.replace(path, with: data, mode: mode) ? .written : .failed(.saveFailed)
            }
        }
    }

    func removeEntry() async -> Bool {
        let files = self.files, path = self.path
        let plan: Result<(Data, mode_t)?, ClientWriteFailure> = await ClientConfigFiles.offMain {
            switch files.read(path, limit: ClientConfigFiles.readLimit) {
            case .missing: return .success(nil)
            case .refused(let failure): return .failure(failure)
            case .data(let data, let mode):
                switch DesktopConfigMerge.removing(existing: data) {
                case .failure(let failure): return .failure(failure)
                case .success(nil): return .success(nil)
                case .success(let updated?): return .success((updated, mode))
                }
            }
        }
        guard case .success(let change) = plan else { return false }
        guard change != nil else { return true }
        guard !running.isRunning(bundleId: Self.bundleId) else { return false }
        // Read and merge again. This keeps a save made before the running check.
        return await ClientConfigFiles.offMain {
            let read = files.read(path, limit: ClientConfigFiles.readLimit)
            if read == .missing { return true }
            guard case .data(let data, let mode) = read,
                  case .success(let fresh) = DesktopConfigMerge.removing(existing: data) else { return false }
            guard let fresh else { return true }
            return files.replace(path, with: fresh, mode: mode)
        }
    }
}
#endif
