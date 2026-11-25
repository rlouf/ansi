import Foundation

/// 9P2000.L protocol constants matching `vendor/rs9p`.
public enum NinePProtocol {
    public static let version9P2000L = "9P2000.L"
    public static let noTag: UInt16 = 0xFFFF
    public static let noFid: UInt32 = 0xFFFF_FFFF
    public static let defaultMSize: UInt32 = 65_536
    public static let maxChunk: UInt32 = 60_000

    public enum OpenFlags {
        public static let readOnly: UInt32 = 0
        public static let writeOnly: UInt32 = 1
        public static let readWrite: UInt32 = 2
        public static let directory: UInt32 = 0o200000
    }
}

/// 9P2000.L message type codes matching `rs9p::MsgType`.
public enum NinePMsgType: UInt8, Sendable {
    case rlError = 7
    case tlOpen = 12
    case rlOpen = 13
    case tReadDir = 40
    case rReadDir = 41
    case tVersion = 100
    case rVersion = 101
    case tAttach = 104
    case rAttach = 105
    case rError = 107
    case tWalk = 110
    case rWalk = 111
    case tRead = 116
    case rRead = 117
    case tWrite = 118
    case rWrite = 119
    case tClunk = 120
    case rClunk = 121
}

public struct NinePQId: Equatable, Sendable {
    public let type: UInt8
    public let version: UInt32
    public let path: UInt64

    public init(type: UInt8, version: UInt32, path: UInt64) {
        self.type = type
        self.version = version
        self.path = path
    }
}

public struct NinePDirEntry: Equatable, Sendable {
    public let qid: NinePQId
    public let offset: UInt64
    public let type: UInt8
    public let name: String

    public init(qid: NinePQId, offset: UInt64, type: UInt8, name: String) {
        self.qid = qid
        self.offset = offset
        self.type = type
        self.name = name
    }
}

public enum NinePError: Error, LocalizedError, Equatable, Sendable {
    case invalidPath(String)
    case socketFailed(String)
    case closed
    case malformedFrame(String)
    case remoteErrno(Int32, String)
    case unexpectedReply(UInt8)
    case notFound(String)
    case writeShort

    public var errorDescription: String? {
        switch self {
        case .invalidPath(let path):
            return "Invalid 9P path: \(path)"
        case .socketFailed(let reason):
            return "9P socket error: \(reason)"
        case .closed:
            return "9P connection closed"
        case .malformedFrame(let reason):
            return "Malformed 9P frame: \(reason)"
        case .remoteErrno(let code, let message):
            if message.isEmpty {
                return "9P error (errno \(code))"
            }
            return message
        case .unexpectedReply(let code):
            return "Unexpected 9P reply type \(code)"
        case .notFound(let path):
            return "Not found in namespace: \(path)"
        case .writeShort:
            return "Short 9P write"
        }
    }
}

/// Outgoing 9P2000.L requests used by `ansi` clients.
public enum NinePRequest: Sendable {
    case tVersion(msize: UInt32, version: String)
    case tAttach(fid: UInt32, afid: UInt32, uname: String, aname: String, nUname: UInt32)
    case tWalk(fid: UInt32, newFid: UInt32, names: [String])
    case tlOpen(fid: UInt32, flags: UInt32)
    case tRead(fid: UInt32, offset: UInt64, count: UInt32)
    case tWrite(fid: UInt32, offset: UInt64, data: Data)
    case tClunk(fid: UInt32)
    case tReadDir(fid: UInt32, offset: UInt64, count: UInt32)
}

/// Incoming 9P2000.L replies used by `ansi` clients.
public enum NinePReply: Equatable, Sendable {
    case rVersion(msize: UInt32, version: String)
    case rAttach(qid: NinePQId)
    case rWalk(qids: [NinePQId])
    case rlOpen(qid: NinePQId, ioUnit: UInt32)
    case rRead(data: Data)
    case rWrite(count: UInt32)
    case rClunk
    case rReadDir(entries: [NinePDirEntry])
    case rlError(errno: UInt32)
    case rError(message: String)
}

/// Encodes and decodes 9P2000.L frames using little-endian byte order.
public enum NinePWireCodec {
    public static func encodeFrame(tag: UInt16, request: NinePRequest) -> Data {
        var body = Data()
        let msgType: NinePMsgType

        switch request {
        case .tVersion(let msize, let version):
            msgType = .tVersion
            appendUInt32(msize, to: &body)
            appendString(version, to: &body)

        case .tAttach(let fid, let afid, let uname, let aname, let nUname):
            msgType = .tAttach
            appendUInt32(fid, to: &body)
            appendUInt32(afid, to: &body)
            appendString(uname, to: &body)
            appendString(aname, to: &body)
            appendUInt32(nUname, to: &body)

        case .tWalk(let fid, let newFid, let names):
            msgType = .tWalk
            appendUInt32(fid, to: &body)
            appendUInt32(newFid, to: &body)
            appendUInt16(UInt16(names.count), to: &body)
            for name in names {
                appendString(name, to: &body)
            }

        case .tlOpen(let fid, let flags):
            msgType = .tlOpen
            appendUInt32(fid, to: &body)
            appendUInt32(flags, to: &body)

        case .tRead(let fid, let offset, let count):
            msgType = .tRead
            appendUInt32(fid, to: &body)
            appendUInt64(offset, to: &body)
            appendUInt32(count, to: &body)

        case .tWrite(let fid, let offset, let data):
            msgType = .tWrite
            appendUInt32(fid, to: &body)
            appendUInt64(offset, to: &body)
            appendUInt32(UInt32(data.count), to: &body)
            body.append(data)

        case .tClunk(let fid):
            msgType = .tClunk
            appendUInt32(fid, to: &body)

        case .tReadDir(let fid, let offset, let count):
            msgType = .tReadDir
            appendUInt32(fid, to: &body)
            appendUInt64(offset, to: &body)
            appendUInt32(count, to: &body)
        }

        let totalSize = UInt32(4 + 1 + 2 + body.count)
        var frame = Data(capacity: Int(totalSize))
        appendUInt32(totalSize, to: &frame)
        frame.append(msgType.rawValue)
        appendUInt16(tag, to: &frame)
        frame.append(body)
        return frame
    }

    /// Decodes a frame payload (everything *after* the leading 4-byte total size).
    public static func decodePayload(_ payload: Data) throws -> (tag: UInt16, reply: NinePReply) {
        var reader = ByteReader(payload)
        let rawType = try reader.readUInt8()
        let tag = try reader.readUInt16()

        guard let msgType = NinePMsgType(rawValue: rawType) else {
            throw NinePError.unexpectedReply(rawType)
        }

        switch msgType {
        case .rVersion:
            let msize = try reader.readUInt32()
            let version = try reader.readString()
            return (tag, .rVersion(msize: msize, version: version))

        case .rAttach:
            let qid = try reader.readQId()
            return (tag, .rAttach(qid: qid))

        case .rWalk:
            let count = Int(try reader.readUInt16())
            var qids: [NinePQId] = []
            qids.reserveCapacity(count)
            for _ in 0..<count {
                qids.append(try reader.readQId())
            }
            return (tag, .rWalk(qids: qids))

        case .rlOpen:
            let qid = try reader.readQId()
            let ioUnit = try reader.readUInt32()
            return (tag, .rlOpen(qid: qid, ioUnit: ioUnit))

        case .rRead:
            let count = Int(try reader.readUInt32())
            let data = try reader.readBytes(count)
            return (tag, .rRead(data: data))

        case .rWrite:
            let count = try reader.readUInt32()
            return (tag, .rWrite(count: count))

        case .rClunk:
            return (tag, .rClunk)

        case .rReadDir:
            let count = Int(try reader.readUInt32())
            let rawEntries = try reader.readBytes(count)
            var entryReader = ByteReader(rawEntries)
            var entries: [NinePDirEntry] = []
            while entryReader.remaining > 0 {
                let qid = try entryReader.readQId()
                let offset = try entryReader.readUInt64()
                let type = try entryReader.readUInt8()
                let name = try entryReader.readString()
                entries.append(NinePDirEntry(qid: qid, offset: offset, type: type, name: name))
            }
            return (tag, .rReadDir(entries: entries))

        case .rlError:
            let ecode = try reader.readUInt32()
            return (tag, .rlError(errno: ecode))

        case .rError:
            let message = try reader.readString()
            return (tag, .rError(message: message))

        default:
            throw NinePError.unexpectedReply(rawType)
        }
    }

    static func appendUInt16(_ value: UInt16, to data: inout Data) {
        var le = value.littleEndian
        withUnsafeBytes(of: &le) { data.append(contentsOf: $0) }
    }

    static func appendUInt32(_ value: UInt32, to data: inout Data) {
        var le = value.littleEndian
        withUnsafeBytes(of: &le) { data.append(contentsOf: $0) }
    }

    static func appendUInt64(_ value: UInt64, to data: inout Data) {
        var le = value.littleEndian
        withUnsafeBytes(of: &le) { data.append(contentsOf: $0) }
    }

    static func appendString(_ value: String, to data: inout Data) {
        let utf8 = Array(value.utf8)
        appendUInt16(UInt16(utf8.count), to: &data)
        data.append(contentsOf: utf8)
    }
}

private struct ByteReader {
    private let bytes: [UInt8]
    private var index: Int = 0

    init(_ data: Data) {
        self.bytes = Array(data)
    }

    var remaining: Int {
        bytes.count - index
    }

    mutating func readUInt8() throws -> UInt8 {
        guard remaining >= 1 else {
            throw NinePError.malformedFrame("unexpected EOF reading u8")
        }
        defer { index += 1 }
        return bytes[index]
    }

    mutating func readUInt16() throws -> UInt16 {
        guard remaining >= 2 else {
            throw NinePError.malformedFrame("unexpected EOF reading u16")
        }
        let val = UInt16(bytes[index]) | (UInt16(bytes[index + 1]) << 8)
        index += 2
        return val
    }

    mutating func readUInt32() throws -> UInt32 {
        guard remaining >= 4 else {
            throw NinePError.malformedFrame("unexpected EOF reading u32")
        }
        let val = UInt32(bytes[index])
            | (UInt32(bytes[index + 1]) << 8)
            | (UInt32(bytes[index + 2]) << 16)
            | (UInt32(bytes[index + 3]) << 24)
        index += 4
        return val
    }

    mutating func readUInt64() throws -> UInt64 {
        let lo = UInt64(try readUInt32())
        let hi = UInt64(try readUInt32())
        return lo | (hi << 32)
    }

    mutating func readBytes(_ count: Int) throws -> Data {
        guard count >= 0, remaining >= count else {
            throw NinePError.malformedFrame("unexpected EOF reading \(count) bytes")
        }
        let slice = bytes[index..<(index + count)]
        index += count
        return Data(slice)
    }

    mutating func readString() throws -> String {
        let len = Int(try readUInt16())
        let raw = try readBytes(len)
        guard let str = String(data: raw, encoding: .utf8) else {
            throw NinePError.malformedFrame("invalid UTF-8 string")
        }
        return str
    }

    mutating func readQId() throws -> NinePQId {
        let type = try readUInt8()
        let version = try readUInt32()
        let path = try readUInt64()
        return NinePQId(type: type, version: version, path: path)
    }
}
