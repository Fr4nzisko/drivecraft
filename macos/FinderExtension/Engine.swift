import FileProvider
import Foundation

/// The connection to the DriveCraft engine (crates/core/src/ondemand): a TCP
/// port on 127.0.0.1. The port and a token are in a folder of the app that the
/// sandbox opens for this extension (its entitlements). Not an app group: without a team certificate, macOS then
/// stops the app with a question after each build. One
/// connection is one request: one JSON line out, then JSON lines in.
struct Engine {
    let account: String

    /// The shared folder. `scripts/package.sh` writes its name in the Info.plist.
    /// In a sandbox, the home folder of Foundation is the container.
    static let folder: URL? = {
        guard let name = Bundle.main.object(forInfoDictionaryKey: "DriveCraftFinderFolder") as? String,
            let home = getpwuid(getuid())?.pointee.pw_dir
        else { return nil }
        return URL(fileURLWithPath: String(cString: home)).appendingPathComponent(name)
    }()

    struct Answer: Decodable {
        var ok: Bool?
        var code: String?
        var progress: Int64?
        var item: Entry?
        var items: [Entry]?
        var deleted: [String]?
        var anchor: String?
        var more: Bool?
        var bytes: Int64?
        var refetch: Bool?
        var pictures: [String: String]?
    }

    /// Sends a request on a background thread, with the content of `upload`.
    /// The content of a downloaded file goes to `file`. Then `done` gets the last line.
    @discardableResult
    func ask(
        _ op: String, _ values: [String: Any] = [:],
        progress: @escaping (Int64) -> Void = { _ in },
        file: URL? = nil, upload: URL? = nil,
        done: @escaping (Result<Answer, Error>) -> Void
    ) -> Connection {
        let connection = Connection()
        var request = values
        request["op"] = op
        request["account"] = account
        DispatchQueue.global(qos: .userInitiated).async {
            done(Result { try connection.run(request, progress: progress, file: file, upload: upload) })
        }
        return connection
    }
}

final class Connection: @unchecked Sendable {
    private let lock = NSLock()
    private var descriptor: Int32 = -1
    private var cancelled = false

    /// Closes the connection. The engine then stops the download.
    func cancel() {
        lock.withLock {
            cancelled = true
            if descriptor >= 0 { shutdown(descriptor, SHUT_RDWR) }
        }
    }

    fileprivate func run(
        _ request: [String: Any], progress: (Int64) -> Void, file target: URL?, upload: URL?
    ) throws -> Engine.Answer {
        // DriveCraft does not run: macOS tries again later.
        let offline = NSFileProviderError(.serverUnreachable)
        // DriveCraft writes a new file at each start.
        guard let file = Engine.folder?.appendingPathComponent("endpoint"),
            let parts = (try? String(contentsOf: file, encoding: .utf8))?.split(separator: " "),
            parts.count == 2, let port = UInt16(parts[0])
        else { throw offline }
        var request = request
        request["token"] = String(parts[1])
        let input = try upload.map { try FileHandle(forReadingFrom: $0) }
        defer { try? input?.close() }
        var size: UInt64 = 0
        if let input {
            size = try input.seekToEnd()
            try input.seek(toOffset: 0)
            request["size"] = size
        }
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { throw offline }
        let stopped = lock.withLock { () -> Bool in
            descriptor = fd
            return cancelled
        }
        defer {
            lock.withLock { descriptor = -1 }
            close(fd)
        }
        if stopped { throw CocoaError(.userCancelled) }
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))

        var address = sockaddr_in()
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = port.bigEndian
        address.sin_addr.s_addr = INADDR_LOOPBACK.bigEndian
        let connected = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                connect(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard connected == 0 else { throw offline }

        var line = try JSONSerialization.data(withJSONObject: request)
        line.append(0x0A)
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: false)
        do {
            try handle.write(contentsOf: line)
            var left = size
            while let input, left > 0 {
                let more = try autoreleasepool { () -> Int in
                    let part = try input.read(upToCount: Int(min(left, 1024 * 1024))) ?? Data()
                    try handle.write(contentsOf: part)
                    return part.count
                }
                // The engine refuses content that is too short.
                if more == 0 { throw offline }
                left -= UInt64(more)
            }
        } catch {
            if lock.withLock({ cancelled }) { throw CocoaError(.userCancelled) }
            throw offline
        }

        var buffer = Data()
        var chunk = [UInt8](repeating: 0, count: 64 * 1024)
        while true {
            // `FileHandle.read` waits until the buffer is full, but the engine
            // sends each answer when it has it.
            let count = chunk.withUnsafeMutableBytes { read(fd, $0.baseAddress, $0.count) }
            if count < 0 && errno == EINTR { continue }
            guard count > 0 else {
                if lock.withLock({ cancelled }) { throw CocoaError(.userCancelled) }
                throw offline
            }
            buffer.append(contentsOf: chunk[..<count])
            while let end = buffer.firstIndex(of: 0x0A) {
                let answer = try JSONDecoder().decode(Engine.Answer.self, from: buffer[..<end])
                buffer = Data(buffer[(end + 1)...])
                if let bytes = answer.progress {
                    progress(bytes)
                    continue
                }
                if answer.ok == true {
                    if let size = answer.bytes {
                        guard let target else { throw offline }
                        try save(size, from: fd, first: buffer, to: target, offline: offline)
                    }
                    return answer
                }
                switch answer.code {
                case "not_found": throw NSFileProviderError(.noSuchItem)
                case "sign_in": throw NSFileProviderError(.notAuthenticated)
                case "expired": throw NSFileProviderError(.syncAnchorExpired)
                case "denied": throw NSFileProviderError(.cannotSynchronize)
                case "full": throw NSFileProviderError(.insufficientQuota)
                case "excluded": throw NSFileProviderError(.excludedFromSync)
                case "rejected": throw NSFileProviderError(.deletionRejected)
                case "not_empty": throw NSFileProviderError(.directoryNotEmpty)
                default: throw offline
                }
            }
        }
    }

    /// Writes the content that follows the answer. `first` is the part that
    /// came together with the answer.
    private func save(
        _ size: Int64, from fd: Int32, first: Data, to file: URL, offline: Error
    ) throws {
        guard FileManager.default.createFile(atPath: file.path, contents: nil)
        else { throw CocoaError(.fileWriteUnknown) }
        let output = try FileHandle(forWritingTo: file)
        defer { try? output.close() }
        try output.write(contentsOf: first)
        var written = Int64(first.count)
        var chunk = [UInt8](repeating: 0, count: 1024 * 1024)
        while written < size {
            let count = chunk.withUnsafeMutableBytes { read(fd, $0.baseAddress, $0.count) }
            if count < 0 && errno == EINTR { continue }
            guard count > 0 else {
                if lock.withLock({ cancelled }) { throw CocoaError(.userCancelled) }
                throw offline
            }
            try output.write(contentsOf: chunk[..<count])
            written += Int64(count)
        }
        guard written == size else { throw offline }
    }
}
