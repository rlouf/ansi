import Foundation

/// Minimal, zero-dependency BLAKE3 hasher for single-chunk messages (<= 1024 bytes),
/// used to derive `ansi`'s terminal socket filename identically to `src/host/terminal.rs`.
public enum Blake3 {
    private static let iv: [UInt32] = [
        0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
        0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
    ]

    private static let msgPermutation: [Int] = [
        2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8,
    ]

    private static let chunkStart: UInt32 = 1 << 0
    private static let chunkEnd: UInt32 = 1 << 1
    private static let rootFlag: UInt32 = 1 << 3

    /// Computes a 32-byte BLAKE3 digest for inputs up to 1024 bytes.
    public static func hash(_ data: Data) -> Data {
        precondition(data.count <= 1024, "Blake3 single-chunk helper expects <= 1024 bytes")
        let bytes = Array(data)
        var cv = iv

        if bytes.isEmpty {
            let blockWords = [UInt32](repeating: 0, count: 16)
            let out = compress(
                cv: cv,
                blockWords: blockWords,
                counter: 0,
                blockLen: 0,
                flags: chunkStart | chunkEnd | rootFlag
            )
            return wordsToData(Array(out[0..<8]))
        }

        let blockCount = (bytes.count + 63) / 64
        for blockIndex in 0..<blockCount {
            let start = blockIndex * 64
            let end = min(start + 64, bytes.count)
            let blockLen = UInt32(end - start)

            var padded = [UInt8](repeating: 0, count: 64)
            for i in 0..<Int(blockLen) {
                padded[i] = bytes[start + i]
            }

            var words = [UInt32](repeating: 0, count: 16)
            for i in 0..<16 {
                let o = i * 4
                words[i] = UInt32(padded[o])
                    | (UInt32(padded[o + 1]) << 8)
                    | (UInt32(padded[o + 2]) << 16)
                    | (UInt32(padded[o + 3]) << 24)
            }

            var flags: UInt32 = 0
            if blockIndex == 0 { flags |= chunkStart }
            if blockIndex == blockCount - 1 { flags |= chunkEnd | rootFlag }

            let out = compress(
                cv: cv,
                blockWords: words,
                counter: 0,
                blockLen: blockLen,
                flags: flags
            )
            cv = Array(out[0..<8])
        }

        return wordsToData(cv)
    }

    public static func hexHash(_ string: String) -> String {
        hash(Data(string.utf8)).map { String(format: "%02x", $0) }.joined()
    }

    private static func g(
        _ state: inout [UInt32],
        _ a: Int, _ b: Int, _ c: Int, _ d: Int,
        _ mx: UInt32, _ my: UInt32
    ) {
        state[a] = state[a] &+ state[b] &+ mx
        state[d] = rotr(state[d] ^ state[a], 16)
        state[c] = state[c] &+ state[d]
        state[b] = rotr(state[b] ^ state[c], 12)
        state[a] = state[a] &+ state[b] &+ my
        state[d] = rotr(state[d] ^ state[a], 8)
        state[c] = state[c] &+ state[d]
        state[b] = rotr(state[b] ^ state[c], 7)
    }

    private static func rotr(_ x: UInt32, _ n: UInt32) -> UInt32 {
        (x >> n) | (x << (32 - n))
    }

    private static func round(_ state: inout [UInt32], _ m: [UInt32]) {
        g(&state, 0, 4, 8, 12, m[0], m[1])
        g(&state, 1, 5, 9, 13, m[2], m[3])
        g(&state, 2, 6, 10, 14, m[4], m[5])
        g(&state, 3, 7, 11, 15, m[6], m[7])
        g(&state, 0, 5, 10, 15, m[8], m[9])
        g(&state, 1, 6, 11, 12, m[10], m[11])
        g(&state, 2, 7, 8, 13, m[12], m[13])
        g(&state, 3, 4, 9, 14, m[14], m[15])
    }

    private static func compress(
        cv: [UInt32],
        blockWords: [UInt32],
        counter: UInt64,
        blockLen: UInt32,
        flags: UInt32
    ) -> [UInt32] {
        var state: [UInt32] = [
            cv[0], cv[1], cv[2], cv[3],
            cv[4], cv[5], cv[6], cv[7],
            iv[0], iv[1], iv[2], iv[3],
            UInt32(truncatingIfNeeded: counter),
            UInt32(truncatingIfNeeded: counter >> 32),
            blockLen,
            flags,
        ]
        var m = blockWords
        for r in 0..<7 {
            round(&state, m)
            if r < 6 {
                var next = [UInt32](repeating: 0, count: 16)
                for i in 0..<16 {
                    next[i] = m[msgPermutation[i]]
                }
                m = next
            }
        }
        for i in 0..<8 {
            state[i] ^= state[i + 8]
            state[i + 8] ^= cv[i]
        }
        return state
    }

    private static func wordsToData(_ words: [UInt32]) -> Data {
        var data = Data(capacity: words.count * 4)
        for word in words {
            var le = word.littleEndian
            withUnsafeBytes(of: &le) { data.append(contentsOf: $0) }
        }
        return data
    }
}
