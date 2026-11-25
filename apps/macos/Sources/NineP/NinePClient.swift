import Darwin
import Foundation

/// A handle to an open file on a `NinePClient` connection, used for streaming reads.
public struct NinePFid: Sendable {
    public let rawValue: UInt32
    fileprivate init(_ rawValue: UInt32) {
        self.rawValue = rawValue
    }
}

/// Closes a client's socket from another thread so a blocking stream read unblocks immediately.
public final class NinePInterrupter: @unchecked Sendable {
    private let fd: Int32
    private let lock = NSLock()
    private var closed = false

    fileprivate init(fd: Int32) {
        self.fd = fd
    }

    public func interrupt() {
        lock.lock()
        defer { lock.unlock() }
        guard !closed else { return }
        closed = true
        Darwin.shutdown(fd, SHUT_RDWR)
    }
}

/// Synchronous 9P2000.L client over a Unix domain socket (`ansi`'s single client protocol).
///
/// Mirrors `crates/ninep/src/client.rs`: one connection per thread/actor, speaking directly
/// to the runtime socket with no database access and no FFI.
public final class NinePClient: @unchecked Sendable {
    private var fd: Int32
    private var nextFid: UInt32 = 2
    private var isClosed = false

    private init(fd: Int32) {
        self.fd = fd
    }

    deinit {
        closeConnection()
    }

    /// Connects to the runtime socket and attaches at `aname` (empty string for root, or a session ID).
    public static func attach(socketPath: String, aname: String = "") throws -> NinePClient {
        let fd = try Self.openUnixSocket(path: socketPath)
        let client = NinePClient(fd: fd)
        do {
            try client.negotiateVersion()
            try client.attachRoot(aname: aname)
            try client.walk(from: 0, to: 1, names: [])
            client.nextFid = 2
            return client
        } catch {
            client.closeConnection()
            throw error
        }
    }

    /// Sets socket read timeout in seconds (`nil` disables timeout for blocking stream reads).
    public func setReadTimeout(seconds: Double?) throws {
        var tv = timeval()
        if let seconds {
            tv.tv_sec = Int(seconds)
            tv.tv_usec = __darwin_suseconds_t((seconds - Double(Int(seconds))) * 1_000_000)
        }
        let rc = withUnsafePointer(to: &tv) { ptr in
            setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, ptr, socklen_t(MemoryLayout<timeval>.size))
        }
        if rc != 0 {
            throw NinePError.socketFailed(Self.lastErrnoString())
        }
    }

    /// Returns a thread-safe handle that interrupts any blocked read on this connection.
    public func interrupter() -> NinePInterrupter {
        NinePInterrupter(fd: fd)
    }

    public func closeConnection() {
        guard !isClosed else { return }
        isClosed = true
        Darwin.shutdown(fd, SHUT_RDWR)
        Darwin.close(fd)
        fd = -1
    }

    /// Reads an entire file through EOF.
    public func read(path: String) throws -> Data {
        let fid = try open(path: path, flags: NinePProtocol.OpenFlags.readOnly)
        defer { clunkQuietly(fid) }
        return try readAll(fid: fid)
    }

    /// Convenience UTF-8 string read.
    public func readString(path: String) throws -> String {
        let data = try read(path: path)
        return String(decoding: data, as: UTF8.self)
    }

    /// Opens a file for repeated streaming reads at advancing offsets.
    public func openForReading(path: String) throws -> NinePFid {
        let fid = try open(path: path, flags: NinePProtocol.OpenFlags.readOnly)
        return NinePFid(fid)
    }

    /// Performs a single read at `offset`; blocks on `ansi` stream files until new data commits.
    public func readFid(_ fid: NinePFid, at offset: UInt64) throws -> Data {
        let reply = try exchange(.tRead(fid: fid.rawValue, offset: offset, count: NinePProtocol.maxChunk))
        guard case .rRead(let data) = reply else {
            throw NinePError.malformedFrame("expected RRead")
        }
        return data
    }

    /// Closes an open streaming fid.
    public func close(_ fid: NinePFid) {
        clunkQuietly(fid.rawValue)
    }

    /// Writes one complete line to a control file and reads its reply.
    /// If the control file refuses the command, reads its explanatory error text from the same fid.
    public func call(path: String, line: Data) throws -> Data {
        let fid = try open(path: path, flags: NinePProtocol.OpenFlags.readWrite)
        defer { clunkQuietly(fid) }

        var payload = line
        if payload.last != UInt8(ascii: "\n") {
            payload.append(UInt8(ascii: "\n"))
        }

        do {
            try writeAll(fid: fid, data: payload)
            return try readAll(fid: fid)
        } catch let writeErr as NinePError {
            if let reasonData = try? readAll(fid: fid), !reasonData.isEmpty {
                let text = String(decoding: reasonData, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
                if case .remoteErrno(let code, _) = writeErr {
                    throw NinePError.remoteErrno(code, text)
                }
                throw NinePError.remoteErrno(EINVAL, text)
            }
            throw writeErr
        }
    }

    /// Convenience control-file call with a JSON-encodable dictionary or string line.
    public func callJSON(path: String, object: [String: Any]) throws -> Data {
        let json = try JSONSerialization.data(withJSONObject: object, options: [])
        return try call(path: path, line: json)
    }

    /// Lists entry names in a directory (excluding `.` and `..`).
    public func list(path: String) throws -> [String] {
        let fid = try open(path: path, flags: NinePProtocol.OpenFlags.directory)
        defer { clunkQuietly(fid) }

        var names: [String] = []
        var offset: UInt64 = 0
        while true {
            let reply = try exchange(.tReadDir(fid: fid, offset: offset, count: NinePProtocol.maxChunk))
            guard case .rReadDir(let entries) = reply else {
                throw NinePError.malformedFrame("expected RReadDir")
            }
            if entries.isEmpty {
                return names
            }
            for entry in entries {
                offset = entry.offset
                if entry.name != "." && entry.name != ".." {
                    names.append(entry.name)
                }
            }
        }
    }

    // MARK: - Protocol internals

    private func negotiateVersion() throws {
        let reply = try exchange(
            .tVersion(msize: NinePProtocol.defaultMSize, version: NinePProtocol.version9P2000L),
            tag: NinePProtocol.noTag
        )
        guard case .rVersion(_, let version) = reply, version == NinePProtocol.version9P2000L else {
            throw NinePError.malformedFrame("server rejected 9P2000.L")
        }
    }

    private func attachRoot(aname: String) throws {
        let reply = try exchange(
            .tAttach(fid: 0, afid: NinePProtocol.noFid, uname: "host", aname: aname, nUname: 0)
        )
        guard case .rAttach = reply else {
            throw NinePError.malformedFrame("expected RAttach")
        }
    }

    private func walk(from fid: UInt32, to newFid: UInt32, names: [String]) throws {
        let reply = try exchange(.tWalk(fid: fid, newFid: newFid, names: names))
        guard case .rWalk(let qids) = reply else {
            throw NinePError.malformedFrame("expected RWalk")
        }
        if qids.count != names.count {
            throw NinePError.notFound(names.joined(separator: "/"))
        }
    }

    private func open(path: String, flags: UInt32) throws -> UInt32 {
        let trimmed = path.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        var components: [String] = []
        if !trimmed.isEmpty {
            for part in trimmed.split(separator: "/", omittingEmptySubsequences: false) {
                let s = String(part)
                if s.isEmpty || s == "." || s == ".." {
                    throw NinePError.invalidPath(path)
                }
                components.append(s)
            }
        }

        let fid = nextFid
        nextFid &+= 1
        if nextFid < 2 { nextFid = 2 }

        try walk(from: 1, to: fid, names: components)
        do {
            let reply = try exchange(.tlOpen(fid: fid, flags: flags))
            guard case .rlOpen = reply else {
                throw NinePError.malformedFrame("expected RlOpen")
            }
            return fid
        } catch {
            clunkQuietly(fid)
            throw error
        }
    }

    private func readAll(fid: UInt32) throws -> Data {
        var result = Data()
        while true {
            let reply = try exchange(.tRead(fid: fid, offset: UInt64(result.count), count: NinePProtocol.maxChunk))
            guard case .rRead(let chunk) = reply else {
                throw NinePError.malformedFrame("expected RRead")
            }
            if chunk.isEmpty {
                break
            }
            result.append(chunk)
        }
        return result
    }

    private func writeAll(fid: UInt32, data: Data) throws {
        var offset: UInt64 = 0
        var idx = data.startIndex
        let chunkSize = Int(NinePProtocol.maxChunk)
        while idx < data.endIndex {
            let end = data.index(idx, offsetBy: chunkSize, limitedBy: data.endIndex) ?? data.endIndex
            let slice = data[idx..<end]
            let reply = try exchange(.tWrite(fid: fid, offset: offset, data: Data(slice)))
            guard case .rWrite(let written) = reply else {
                throw NinePError.malformedFrame("expected RWrite")
            }
            if Int(written) != slice.count {
                throw NinePError.writeShort
            }
            offset += UInt64(written)
            idx = end
        }
    }

    private func clunkQuietly(_ fid: UInt32) {
        _ = try? exchange(.tClunk(fid: fid))
    }

    private func exchange(_ request: NinePRequest, tag: UInt16 = 1) throws -> NinePReply {
        guard !isClosed, fd >= 0 else {
            throw NinePError.closed
        }
        let frame = NinePWireCodec.encodeFrame(tag: tag, request: request)
        try writeExact(frame)

        let sizeHeader = try readExact(count: 4)
        let size = UInt32(sizeHeader[0])
            | (UInt32(sizeHeader[1]) << 8)
            | (UInt32(sizeHeader[2]) << 16)
            | (UInt32(sizeHeader[3]) << 24)
        guard size >= 7 && size <= NinePProtocol.defaultMSize else {
            throw NinePError.malformedFrame("invalid frame size \(size)")
        }

        let payload = try readExact(count: Int(size - 4))
        let (_, reply) = try NinePWireCodec.decodePayload(payload)
        switch reply {
        case .rlError(let code):
            let msg = String(cString: strerror(Int32(code)))
            throw NinePError.remoteErrno(Int32(code), msg)
        case .rError(let msg):
            throw NinePError.remoteErrno(EIO, msg)
        default:
            return reply
        }
    }

    // MARK: - POSIX Unix socket I/O

    private static func openUnixSocket(path: String) throws -> Int32 {
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw NinePError.socketFailed(lastErrnoString())
        }

        // Disable SIGPIPE on macOS sockets.
        var noSigPipe: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = Array(path.utf8)
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        guard pathBytes.count < maxLen else {
            Darwin.close(fd)
            throw NinePError.socketFailed("socket path too long: \(path)")
        }

        withUnsafeMutableBytes(of: &addr.sun_path) { rawBuf in
            for i in 0..<pathBytes.count {
                rawBuf[i] = pathBytes[i]
            }
            rawBuf[pathBytes.count] = 0
        }

        let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)
        let rc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.connect(fd, sockPtr, addrLen)
            }
        }
        guard rc == 0 else {
            let reason = lastErrnoString()
            Darwin.close(fd)
            throw NinePError.socketFailed("\(reason) (\(path))")
        }
        return fd
    }

    private func writeExact(_ data: Data) throws {
        try data.withUnsafeBytes { raw in
            guard let base = raw.baseAddress else { return }
            var written = 0
            while written < raw.count {
                let n = Darwin.write(fd, base.advanced(by: written), raw.count - written)
                if n > 0 {
                    written += n
                } else if n < 0 && errno == EINTR {
                    continue
                } else {
                    throw NinePError.socketFailed(Self.lastErrnoString())
                }
            }
        }
    }

    private func readExact(count: Int) throws -> Data {
        var buffer = Data(count: count)
        try buffer.withUnsafeMutableBytes { raw in
            guard let base = raw.baseAddress else { return }
            var received = 0
            while received < count {
                let n = Darwin.read(fd, base.advanced(by: received), count - received)
                if n > 0 {
                    received += n
                } else if n == 0 {
                    throw NinePError.closed
                } else if errno == EINTR {
                    continue
                } else {
                    throw NinePError.socketFailed(Self.lastErrnoString())
                }
            }
        }
        return buffer
    }

    private static func lastErrnoString() -> String {
        String(cString: strerror(errno))
    }
}
