import AnsiRuntime
import Foundation
import Testing
@testable import NineP

@Suite("NineP & AnsiRuntime")
struct WireCodecTests {
    @Test("Encodes TVersion 9P2000.L frame layout")
    func encodeTVersionFrameLayout() {
        let frame = NinePWireCodec.encodeFrame(
            tag: NinePProtocol.noTag,
            request: .tVersion(msize: 65_536, version: "9P2000.L")
        )
        // size(4) + type(1) + tag(2) + msize(4) + strlen(2) + "9P2000.L"(8) = 21
        #expect(frame.count == 21)
        #expect(frame[0] == 21)
        #expect(frame[4] == NinePMsgType.tVersion.rawValue)
        #expect(frame[5] == 0xFF)
        #expect(frame[6] == 0xFF)
    }

    @Test("Decodes RReadDir packed entries")
    func decodeRReadDirEntries() throws {
        var payload = Data()
        payload.append(NinePMsgType.rReadDir.rawValue)
        payload.append(contentsOf: [0x01, 0x00]) // tag = 1

        var entry = Data()
        entry.append(0x00) // qid.type
        entry.append(contentsOf: [0, 0, 0, 0]) // qid.version
        entry.append(contentsOf: [7, 0, 0, 0, 0, 0, 0, 0]) // qid.path = 7
        entry.append(contentsOf: [1, 0, 0, 0, 0, 0, 0, 0]) // offset = 1
        entry.append(8) // DT_REG
        let name = Array("status".utf8)
        entry.append(contentsOf: [UInt8(name.count), 0])
        entry.append(contentsOf: name)

        var count = UInt32(entry.count).littleEndian
        withUnsafeBytes(of: &count) { payload.append(contentsOf: $0) }
        payload.append(entry)

        let (tag, reply) = try NinePWireCodec.decodePayload(payload)
        #expect(tag == 1)
        guard case .rReadDir(let entries) = reply else {
            Issue.record("Expected rReadDir")
            return
        }
        #expect(entries.count == 1)
        #expect(entries[0].name == "status")
        #expect(entries[0].offset == 1)
        #expect(entries[0].qid.path == 7)
    }

    @Test("Decodes RlError errno")
    func decodeRlError() throws {
        let payload = Data([NinePMsgType.rlError.rawValue, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00])
        let (_, reply) = try NinePWireCodec.decodePayload(payload)
        #expect(reply == .rlError(errno: 2))
    }

    @Test("Matches official BLAKE3 test vectors")
    func blake3OfficialVectors() {
        #expect(
            Blake3.hexHash("") ==
                "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        )
        #expect(
            Blake3.hexHash("abc") ==
                "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        )
        let sixtyFiveBytes = Data((0..<65).map { UInt8($0) })
        let hex65 = Blake3.hash(sixtyFiveBytes).map { String(format: "%02x", $0) }.joined()
        #expect(
            hex65 ==
                "de1e5fa0be70df6d2be8fffd0e99ceaa8eb6e8c93a63f2d8d1c30ecb6b263dee"
        )
    }

    @Test("Decodes runtime.json RuntimeMetadata")
    func runtimeMetadataDecoding() throws {
        let json = """
        {
          "schema_version": 1,
          "ansi_version": "0.1.0",
          "vm_execution": true,
          "instance_id": "inst-1",
          "pid": 1234,
          "mode": "detached",
          "phase": "running",
          "project_root": "/tmp/project",
          "state_dir": "/tmp/state",
          "socket": "/tmp/sock/runtime.sock",
          "started_at_ms": 1700000000000
        }
        """
        let meta = try JSONDecoder().decode(RuntimeMetadata.self, from: Data(json.utf8))
        #expect(meta.instanceId == "inst-1")
        #expect(meta.socket == "/tmp/sock/runtime.sock")
        #expect(meta.pid == 1234)
    }

    @Test("Strips ANSI escape sequences cleanly")
    func cleanANSIStripsEscapeCodes() {
        let raw = Array("\u{001B}[32mok\u{001B}[0m\r\nhello".utf8)
        #expect(TerminalClient.cleanANSI(raw) == "ok\nhello")
    }
}
