import Foundation

/// The questions of the window "Share" to the DriveCraft engine
/// (crates/core/src/share.rs). One connection is one question: one JSON line
/// out, one JSON line in. The port and a token are in a private folder
/// (`scripts/package.sh` writes its name in the Info.plist).
struct ShareClient {
    /// `account` and `id`, or `path`.
    let item: [String: String]

    struct Failure: LocalizedError {
        /// Empty: DriveCraft does not run.
        let message: String
        var errorDescription: String? { message }
    }

    /// In a sandbox, the home folder of Foundation is the container.
    static let endpoint: URL? = {
        guard let name = Bundle.main.object(forInfoDictionaryKey: "DriveCraftFinderFolder") as? String,
            let home = getpwuid(getuid())?.pointee.pw_dir
        else { return nil }
        return URL(fileURLWithPath: String(cString: home))
            .appendingPathComponent(name).appendingPathComponent("endpoint")
    }()

    func ask<T: Decodable & Sendable>(_ op: String, _ values: [String: Any] = [:]) async throws -> T {
        var request = values.merging(item) { _, item in item }
        request["op"] = op
        let body = request
        return try await withCheckedThrowingContinuation { done in
            DispatchQueue.global(qos: .userInitiated).async {
                done.resume(with: Result { try Self.run(body) })
            }
        }
    }

    private struct Status: Decodable {
        let ok: Bool
        let message: String?
    }

    private static func run<T: Decodable>(_ request: [String: Any]) throws -> T {
        let offline = Failure(message: "")
        guard let file = endpoint,
            let parts = (try? String(contentsOf: file, encoding: .utf8))?.split(separator: " "),
            parts.count == 2, let port = UInt16(parts[0])
        else { throw offline }
        var request = request
        request["token"] = String(parts[1])
        var line = try JSONSerialization.data(withJSONObject: request)
        line.append(0x0A)

        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { throw offline }
        defer { close(fd) }
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
        // The engine stops each request to OneDrive after one minute.
        var limit = timeval(tv_sec: 240, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &limit, socklen_t(MemoryLayout<timeval>.size))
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
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: false)
        do { try handle.write(contentsOf: line) } catch { throw offline }

        var answer = Data()
        var chunk = [UInt8](repeating: 0, count: 64 * 1024)
        while answer.last != 0x0A {
            let count = chunk.withUnsafeMutableBytes { read(fd, $0.baseAddress, $0.count) }
            if count < 0 && errno == EINTR { continue }
            guard count > 0 else { throw offline }
            answer.append(contentsOf: chunk[..<count])
        }
        let status = try JSONDecoder().decode(Status.self, from: answer)
        guard status.ok else { throw Failure(message: status.message ?? "DriveCraft") }
        return try JSONDecoder().decode(T.self, from: answer)
    }
}
