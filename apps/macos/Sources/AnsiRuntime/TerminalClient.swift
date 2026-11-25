import Darwin
import Foundation

public enum TerminalClientError: Error, LocalizedError, Sendable {
    case socketUnavailable(String)
    case remoteError(String)
    case closed

    public var errorDescription: String? {
        switch self {
        case .socketUnavailable(let path):
            return "VM terminal socket not reachable (\(path)). Run at least one Bash turn in this session first."
        case .remoteError(let msg):
            return msg
        case .closed:
            return "VM terminal connection closed"
        }
    }
}

/// NDJSON Unix-socket client matching `src/host/terminal.rs` (`attach`, `poll`, `detach`).
public final class TerminalClient: @unchecked Sendable {
    private let lock = NSLock()
    private var fd: Int32 = -1
    private var generation: UInt64 = 0
    private var pendingInput: [UInt8] = []
    private var detaching = false
    private var running = false
    private var rows: UInt16 = 28
    private var columns: UInt16 = 96

    public init() {}

    deinit {
        disconnect()
    }

    public func attach(
        socketPath: String,
        session: String,
        rows: UInt16 = 28,
        columns: UInt16 = 96,
        onOutput: @escaping @Sendable (String) -> Void,
        onStateChange: @escaping @Sendable (Bool, UInt64?, String?) -> Void
    ) {
        disconnect()
        self.rows = rows
        self.columns = columns

        DispatchQueue.global(qos: .userInteractive).async { [weak self] in
            guard let self else { return }
            do {
                let fd = try Self.connectUnix(path: socketPath)
                self.lock.lock()
                self.fd = fd
                self.running = true
                self.detaching = false
                self.pendingInput.removeAll()
                self.lock.unlock()

                // Send attach frame
                let attachReq: [String: Any] = [
                    "action": "attach",
                    "session": session,
                    "rows": Int(rows),
                    "columns": Int(columns),
                ]
                let initial = try self.exchange(fd: fd, object: attachReq)
                guard let gen = initial["generation"] as? UInt64 ?? (initial["generation"] as? Int).map(UInt64.init) else {
                    throw TerminalClientError.remoteError("Missing shell lease generation")
                }

                self.lock.lock()
                self.generation = gen
                self.lock.unlock()

                if let bytes = Self.extractBytes(initial) {
                    onOutput(Self.cleanANSI(bytes))
                }
                onStateChange(true, gen, nil)

                // Poll loop (matching src/cli/terminal.rs cadence)
                while true {
                    self.lock.lock()
                    let isRunning = self.running
                    let wantDetach = self.detaching
                    let genNow = self.generation
                    let chunk = wantDetach ? [] : self.pendingInput
                    if !wantDetach { self.pendingInput.removeAll() }
                    let r = self.rows
                    let c = self.columns
                    self.lock.unlock()

                    if !isRunning { break }

                    let frame: [String: Any] = [
                        "action": wantDetach ? "detach" : "poll",
                        "generation": genNow,
                        "data": chunk.map(Int.init),
                        "rows": Int(r),
                        "columns": Int(c),
                    ]
                    let reply = try self.exchange(fd: fd, object: frame)
                    if let bytes = Self.extractBytes(reply), !bytes.isEmpty {
                        onOutput(Self.cleanANSI(bytes))
                    }
                    if (reply["detached"] as? Bool) == true {
                        self.disconnect()
                        onStateChange(false, genNow, "Lease returned to agent.")
                        return
                    }

                    Thread.sleep(forTimeInterval: 0.03)
                }
            } catch {
                self.disconnect()
                onStateChange(false, nil, error.localizedDescription)
            }
        }
    }

    public func sendText(_ text: String) {
        let bytes = Array(text.utf8)
        lock.lock()
        pendingInput.append(contentsOf: bytes)
        lock.unlock()
    }

    public func sendCtrlC() {
        lock.lock()
        pendingInput.append(3)
        lock.unlock()
    }

    /// Requests an orderly `Ctrl-]` handoff at the next command boundary.
    public func requestDetach() {
        lock.lock()
        detaching = true
        lock.unlock()
    }

    public func disconnect() {
        lock.lock()
        running = false
        let current = fd
        fd = -1
        lock.unlock()
        if current >= 0 {
            Darwin.shutdown(current, SHUT_RDWR)
            Darwin.close(current)
        }
    }

    // MARK: - Wire helpers

    private func exchange(fd: Int32, object: [String: Any]) throws -> [String: Any] {
        var line = try JSONSerialization.data(withJSONObject: object, options: [])
        line.append(UInt8(ascii: "\n"))
        try Self.writeExact(fd: fd, data: line)

        let responseLine = try Self.readLine(fd: fd)
        guard let parsed = try JSONSerialization.jsonObject(with: responseLine) as? [String: Any] else {
            throw TerminalClientError.remoteError("Invalid terminal response")
        }
        if let err = parsed["error"] as? String {
            throw TerminalClientError.remoteError(err)
        }
        return parsed
    }

    private static func extractBytes(_ dict: [String: Any]) -> [UInt8]? {
        guard let arr = dict["data"] as? [Int] else { return nil }
        return arr.map { UInt8(clamping: $0) }
    }

    /// Strips basic ANSI CSI/OSC escape sequences for clean display in the v1 native terminal view.
    public static func cleanANSI(_ bytes: [UInt8]) -> String {
        let raw = String(decoding: bytes, as: UTF8.self)
        let pattern = #"\x1B(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07\x1B]*(?:\x07|\x1B\\))"#
        let stripped = raw.replacingOccurrences(of: pattern, with: "", options: .regularExpression)
        return stripped.replacingOccurrences(of: "\r\n", with: "\n")
    }

    private static func connectUnix(path: String) throws -> Int32 {
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw TerminalClientError.socketUnavailable(path)
        }
        var noSigPipe: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))

        var tv = timeval(tv_sec: 10, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8)
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        guard bytes.count < maxLen else {
            Darwin.close(fd)
            throw TerminalClientError.socketUnavailable(path)
        }
        withUnsafeMutableBytes(of: &addr.sun_path) { buf in
            for i in 0..<bytes.count { buf[i] = bytes[i] }
            buf[bytes.count] = 0
        }
        let rc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard rc == 0 else {
            Darwin.close(fd)
            throw TerminalClientError.socketUnavailable(path)
        }
        return fd
    }

    private static func writeExact(fd: Int32, data: Data) throws {
        try data.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            var offset = 0
            while offset < raw.count {
                let n = Darwin.write(fd, base.advanced(by: offset), raw.count - offset)
                if n > 0 { offset += n }
                else if n < 0 && errno == EINTR { continue }
                else { throw TerminalClientError.closed }
            }
        }
    }

    private static func readLine(fd: Int32) throws -> Data {
        var buf = Data()
        var byte: UInt8 = 0
        while buf.count < 65_536 {
            let n = Darwin.read(fd, &byte, 1)
            if n == 1 {
                buf.append(byte)
                if byte == UInt8(ascii: "\n") {
                    return buf
                }
            } else if n == 0 {
                throw TerminalClientError.closed
            } else if errno == EINTR {
                continue
            } else {
                throw TerminalClientError.closed
            }
        }
        throw TerminalClientError.remoteError("Oversized terminal frame")
    }
}
