#if CHRONICLE_ASSISTANTS
import Foundation

enum ConfigRead: Equatable, Sendable {
    case missing
    case data(Data, mode: mode_t)
    case refused(ClientWriteFailure)
}

/// The file calls a client config needs. They block. Callers run them through `ClientConfigFiles.offMain`.
protocol ConfigFileOps: Sendable {
    func read(_ path: String, limit: Int) -> ConfigRead
    /// Writes `data` to a temp file beside `path` with `mode`, then renames it over `path`.
    func replace(_ path: String, with data: Data, mode: mode_t) -> Bool
    func folderExists(_ path: String) -> Bool
}

enum ClientConfigFiles {
    static let readLimit = 1_048_576

    /// A zero-byte or whitespace-only file. Every reader counts it as no config.
    static func isBlank(_ data: Data) -> Bool { data.allSatisfy { [0x20, 0x09, 0x0A, 0x0D].contains($0) } }
    private static let queue = DispatchQueue(label: "dev.heuss.chronicle.client-config")

    /// Runs blocking file work on a queue outside the cooperative pool.
    static func offMain<T: Sendable>(_ work: @escaping @Sendable () -> T) async -> T {
        await withCheckedContinuation { (c: CheckedContinuation<T, Never>) in
            queue.async { c.resume(returning: work()) }
        }
    }
}

struct PosixConfigFileOps: ConfigFileOps {
    func folderExists(_ path: String) -> Bool {
        var isDir: ObjCBool = false
        return FileManager.default.fileExists(atPath: path, isDirectory: &isDir) && isDir.boolValue
    }

    func read(_ path: String, limit: Int) -> ConfigRead {
        var info = stat()
        if lstat(path, &info) != 0 { return errno == ENOENT ? .missing : .refused(.fileUnreadable) }
        if (info.st_mode & S_IFMT) == S_IFLNK { return .refused(.fileIsLink) }
        // O_NONBLOCK keeps a FIFO swapped in after the lstat from blocking the open. The checks run again on what opened.
        let fd = open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
        guard fd >= 0 else {
            if errno == ELOOP { return .refused(.fileIsLink) }
            return errno == ENOENT ? .missing : .refused(.fileUnreadable)
        }
        defer { close(fd) }
        if fstat(fd, &info) != 0 { return .refused(.fileUnreadable) }
        if (info.st_mode & S_IFMT) != S_IFREG { return .refused(.fileNotRegular) }
        if info.st_size > off_t(limit) { return .refused(.fileTooLarge) }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 65_536)
        while true {
            let n = Darwin.read(fd, &buffer, buffer.count)
            if n < 0 { return .refused(.fileUnreadable) }
            if n == 0 { break }
            data.append(buffer, count: n)
            if data.count > limit { return .refused(.fileTooLarge) }
        }
        return .data(data, mode: info.st_mode & 0o7777)
    }

    func replace(_ path: String, with data: Data, mode: mode_t) -> Bool {
        let url = URL(fileURLWithPath: path)
        let temp = url.deletingLastPathComponent()
            .appendingPathComponent(".\(url.lastPathComponent).chronicle-\(UUID().uuidString).tmp").path
        let fd = open(temp, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW, mode)
        guard fd >= 0 else { return false }
        var ok = fchmod(fd, mode) == 0
        if ok {
            ok = data.withUnsafeBytes { raw in
                var offset = 0
                while offset < raw.count {
                    let n = write(fd, raw.baseAddress!.advanced(by: offset), raw.count - offset)
                    if n <= 0 { return false }
                    offset += n
                }
                return true
            }
        }
        // F_FULLFSYNC flushes the drive's cache too. Some file systems refuse it, so fall back to fsync.
        if ok { ok = fcntl(fd, F_FULLFSYNC) == 0 || fsync(fd) == 0 }
        close(fd)
        if ok { ok = rename(temp, path) == 0 }
        if !ok { unlink(temp) }
        return ok
    }
}
#endif
