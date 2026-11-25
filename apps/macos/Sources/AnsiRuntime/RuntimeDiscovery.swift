import Darwin
import Foundation

/// Locates `ansi`'s state directory, `runtime.json`, sockets, and CLI binary.
public struct RuntimeDiscovery: Sendable {
    public let stateDirectory: URL

    public init(stateDirectory: URL? = nil) {
        if let stateDirectory {
            self.stateDirectory = stateDirectory
        } else if let override = ProcessInfo.processInfo.environment["ANSI_STATE_DIR"], !override.isEmpty {
            self.stateDirectory = URL(fileURLWithPath: override)
        } else {
            self.stateDirectory = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".ansi")
        }
    }

    public var metadataURL: URL {
        stateDirectory.appendingPathComponent("runtime.json")
    }

    public var databaseURL: URL {
        stateDirectory.appendingPathComponent("ansi.sqlite")
    }

    /// Reads `~/.ansi/runtime.json` if present.
    public func readMetadata() -> RuntimeMetadata? {
        guard let data = try? Data(contentsOf: metadataURL) else {
            return nil
        }
        return try? JSONDecoder().decode(RuntimeMetadata.self, from: data)
    }

    /// Derives the local terminal socket path matching `src/host/terminal.rs::socket_path`.
    public func terminalSocketPath(for databasePath: String? = nil) -> String {
        let rawPath = databasePath ?? databaseURL.path
        let canonical = URL(fileURLWithPath: rawPath).resolvingSymlinksInPath().path
        let digest = Blake3.hexHash(canonical)
        let prefix = String(digest.prefix(32))
        let uid = Darwin.geteuid()
        return "/tmp/ansi-terminal-\(uid)/\(prefix).sock"
    }

    /// Locates the `ansi` binary for spawning sessions or starting `ansi serve`.
    public func findAnsiBinary() -> String? {
        let fm = FileManager.default
        let home = fm.homeDirectoryForCurrentUser.path
        let candidates = [
            ProcessInfo.processInfo.environment["ANSI_BIN"],
            "\(home)/.local/bin/ansi",
            "\(home)/.cargo/bin/ansi",
            "/opt/homebrew/bin/ansi",
            "/usr/local/bin/ansi",
        ].compactMap { $0 }

        for candidate in candidates where fm.isExecutableFile(atPath: candidate) {
            return candidate
        }

        if let pathEnv = ProcessInfo.processInfo.environment["PATH"] {
            for dir in pathEnv.split(separator: ":") {
                let candidate = "\(dir)/ansi"
                if fm.isExecutableFile(atPath: candidate) {
                    return candidate
                }
            }
        }
        return nil
    }
}
