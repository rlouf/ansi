import Foundation
import NineP
import Observation

/// Snapshot fetched off the main actor over `ansi`'s 9P root socket.
private struct RuntimeSnapshot: Sendable {
    let metadata: RuntimeMetadata
    let rootStatus: RootStatusDocument
    let sessions: [SessionSummary]
}

/// Live reactive store driving the Modern BeOS R5 macOS app.
///
/// Follows `ansi`'s architecture directly:
/// - Reads snapshots through 9P root files (`status`, `sessions/index`, `sessions/{id}/status`).
/// - Listens for real-time commits via a blocking read on `journal/stream` (zero polling).
/// - Sends all mutations through 9P control files (`ctl`, `sessions/{id}/ctl`, `journal/requeue`).
@Observable
@MainActor
public final class RuntimeStore {
    public enum ConnectionState: Equatable {
        case disconnected(String)
        case connecting
        case connected(RuntimeMetadata)
    }

    public var connectionState: ConnectionState = .disconnected("Looking for ~/.ansi/runtime.json…")
    public var rootStatus: RootStatusDocument?
    public var sessions: [SessionSummary] = []
    public var dismissedCompletedIds: Set<String> = []
    public var lastNotice: String?
    public var errorBanner: String?

    // Live VM Shell state
    public var activeShellSessionId: String?
    public var activeShellDisplayName: String?
    public var shellOutput: String = ""
    public var shellAttached: Bool = false
    public var shellGeneration: UInt64?
    public var shellNotice: String?

    public let discovery: RuntimeDiscovery
    private let terminalClient = TerminalClient()
    private var streamTask: Task<Void, Never>?
    private var streamInterrupter: NinePInterrupter?
    private var discoveryTimer: Timer?

    public init(discovery: RuntimeDiscovery = RuntimeDiscovery()) {
        self.discovery = discovery
    }

    // MARK: - Derived Views

    public var activeAgents: [ActiveAgent] {
        rootStatus?.project.agents ?? []
    }

    public var runningSessionCount: Int {
        sessions.filter(\.isRunning).count
    }

    /// Quiet, focused inbox of only what needs the human's decision or review.
    public var attentionItems: [AttentionItem] {
        var items: [AttentionItem] = []

        for session in sessions {
            // 1. Open questions (highest priority)
            for q in session.openQuestions {
                items.append(
                    AttentionItem(
                        id: "q:\(session.id):\(q.questionId)",
                        sessionId: session.id,
                        displayName: session.displayName,
                        subtitle: session.parentSession.map { "Child of \($0)" } ?? session.agent,
                        agent: session.agent,
                        parentSession: session.parentSession,
                        objective: session.objective,
                        workspace: session.workspace,
                        latestCursor: session.latestCursor,
                        kind: .question(q)
                    )
                )
            }

            // 2. Failed / interrupted / blocked sessions
            if session.status == "failed" || session.status == "interrupted" || session.status == "blocked" {
                let reason = session.status == "failed"
                    ? "Turn failed or hit step budget."
                    : "Session \(session.status)."
                items.append(
                    AttentionItem(
                        id: "fail:\(session.id)",
                        sessionId: session.id,
                        displayName: session.displayName,
                        subtitle: session.agent.isEmpty ? "background" : session.agent,
                        agent: session.agent,
                        parentSession: session.parentSession,
                        objective: session.objective,
                        workspace: session.workspace,
                        latestCursor: session.latestCursor,
                        kind: .failed(queueItemId: session.queueItemId, reason: reason)
                    )
                )
            }

            // 3. Recently completed sessions (not yet dismissed)
            if session.status == "completed",
               let answer = session.answer,
               !answer.isEmpty,
               !dismissedCompletedIds.contains(session.id)
            {
                items.append(
                    AttentionItem(
                        id: "done:\(session.id)",
                        sessionId: session.id,
                        displayName: session.displayName,
                        subtitle: session.parentSession.map { "Child of \($0)" } ?? session.agent,
                        agent: session.agent,
                        parentSession: session.parentSession,
                        objective: session.objective,
                        workspace: session.workspace,
                        latestCursor: session.latestCursor,
                        kind: .completed(answer: answer)
                    )
                )
            }
        }

        // Priority: Questions first, then Failures, then Completed (newest cursor first within each tier)
        return items.sorted { a, b in
            let pa = priority(a.kind)
            let pb = priority(b.kind)
            if pa != pb { return pa < pb }
            return a.latestCursor > b.latestCursor
        }
    }

    private func priority(_ kind: AttentionKind) -> Int {
        switch kind {
        case .question: return 0
        case .failed: return 1
        case .completed: return 2
        }
    }

    // MARK: - Lifecycle

    public func start() {
        Task { await reconnectAndRefresh() }
        discoveryTimer?.invalidate()
        discoveryTimer = Timer.scheduledTimer(withTimeInterval: 3.0, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self else { return }
                if case .disconnected = self.connectionState {
                    await self.reconnectAndRefresh()
                }
            }
        }
    }

    public func stop() {
        discoveryTimer?.invalidate()
        discoveryTimer = nil
        stopStream()
        terminalClient.disconnect()
    }

    public func reconnectAndRefresh() async {
        guard let meta = discovery.readMetadata() else {
            stopStream()
            connectionState = .disconnected("No running ansi runtime found at \(discovery.metadataURL.path).")
            rootStatus = nil
            sessions = []
            return
        }

        connectionState = .connecting
        do {
            let snapshot = try await fetchSnapshot(metadata: meta)
            connectionState = .connected(meta)
            rootStatus = snapshot.rootStatus
            sessions = snapshot.sessions
            errorBanner = nil
            startJournalStream(socketPath: meta.socket, startAfter: highestCursor(in: snapshot.sessions))
        } catch {
            stopStream()
            connectionState = .disconnected("Runtime offline (\(error.localizedDescription))")
        }
    }

    public func refresh() async {
        guard case .connected(let meta) = connectionState else {
            await reconnectAndRefresh()
            return
        }
        do {
            let snapshot = try await fetchSnapshot(metadata: meta)
            rootStatus = snapshot.rootStatus
            sessions = snapshot.sessions
            errorBanner = nil
        } catch {
            stopStream()
            connectionState = .disconnected("Lost connection to runtime.")
        }
    }

    // MARK: - 9P Actions

    public func answerQuestion(sessionId: String, questionId: String, text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        await runControlCall(
            path: "sessions/\(sessionId)/ctl",
            payload: ["op": "answer", "question_id": questionId, "text": trimmed],
            successNotice: "Answered question and resumed session."
        )
    }

    public func steerSession(sessionId: String, text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        await runControlCall(
            path: "sessions/\(sessionId)/ctl",
            payload: ["op": "send", "text": trimmed],
            successNotice: "Queued follow-up turn."
        )
    }

    public func cancelSession(sessionId: String, cascade: Bool = true) async {
        await runControlCall(
            path: "sessions/\(sessionId)/ctl",
            payload: ["op": "cancel", "cascade": cascade],
            successNotice: "Cancelled active turn."
        )
    }

    public func requeueItem(queueItemId: String) async {
        await runControlCall(
            path: "journal/requeue",
            payload: ["queue_item_id": queueItemId, "force": true],
            successNotice: "Requeued item \(queueItemId)."
        )
    }

    public func reloadWorkspaceAgents() async {
        await runControlCall(
            path: "ctl",
            payload: ["op": "reload"],
            successNotice: "Reloaded agents/ manifests."
        )
    }

    public func activateSchedules() async {
        await runControlCall(
            path: "ctl",
            payload: ["op": "serve"],
            successNotice: "Activated workspace schedules."
        )
    }

    public func dismissCompleted(sessionId: String) {
        dismissedCompletedIds.insert(sessionId)
        lastNotice = "Marked reviewed."
    }

    /// Spawns a new background session via `ansi spawn`, preserving revision compilation and VM startup.
    public func spawnBackgroundSession(
        name: String,
        agent: String?,
        model: String?,
        prompt: String,
        workspace: String?
    ) async {
        let trimmedPrompt = prompt.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedPrompt.isEmpty else { return }
        guard let binary = discovery.findAnsiBinary() else {
            errorBanner = "Could not find `ansi` binary in PATH, ~/.local/bin, or ~/.cargo/bin."
            return
        }

        let workDir = workspace
            ?? (connectionState.metadata?.projectRoot)
            ?? FileManager.default.currentDirectoryPath

        var args = ["spawn"]
        let cleanName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        if !cleanName.isEmpty {
            args.append(contentsOf: ["--name", cleanName])
        }
        if let agent, !agent.isEmpty {
            args.append(contentsOf: ["--agent", agent])
        }
        if let model, !model.isEmpty {
            args.append(contentsOf: ["--model", model])
        }
        args.append(trimmedPrompt)

        do {
            let output = try await Task.detached(priority: .userInitiated) {
                try Self.runProcess(binary: binary, arguments: args, cwd: workDir)
            }.value
            let sessionId = output.trimmingCharacters(in: .whitespacesAndNewlines)
            lastNotice = "Spawned \(cleanName.isEmpty ? sessionId : cleanName)."
            errorBanner = nil
            await reconnectAndRefresh()
        } catch {
            errorBanner = "Spawn failed: \(error.localizedDescription)"
        }
    }

    // MARK: - Live VM Shell Drop-in

    public func selectShellSession(id: String, displayName: String) {
        if activeShellSessionId != id {
            detachShell(immediate: true)
            activeShellSessionId = id
            activeShellDisplayName = displayName
            shellOutput = "# Ready to attach to VM Bash for \(displayName)\n# Press \"Take control\" (⌘J) to lease its live shell.\n"
            shellNotice = nil
        }
    }

    public func attachShell() {
        guard let sessionId = activeShellSessionId else { return }
        let dbPath = connectionState.metadata.map { "\($0.stateDir)/ansi.sqlite" }
        let sock = discovery.terminalSocketPath(for: dbPath)
        shellNotice = "Waiting for command boundary…"

        terminalClient.attach(
            socketPath: sock,
            session: sessionId,
            onOutput: { [weak self] chunk in
                Task { @MainActor [weak self] in
                    guard let self else { return }
                    self.shellOutput.append(chunk)
                    if self.shellOutput.count > 48_000 {
                        self.shellOutput = String(self.shellOutput.suffix(36_000))
                    }
                }
            },
            onStateChange: { [weak self] attached, gen, notice in
                Task { @MainActor [weak self] in
                    guard let self else { return }
                    self.shellAttached = attached
                    self.shellGeneration = gen
                    if let notice { self.shellNotice = notice }
                }
            }
        )
    }

    public func sendShellLine(_ line: String) {
        guard shellAttached else { return }
        terminalClient.sendText(line + "\n")
    }

    public func sendShellCtrlC() {
        guard shellAttached else { return }
        terminalClient.sendCtrlC()
    }

    public func detachShell(immediate: Bool = false) {
        if immediate {
            terminalClient.disconnect()
            shellAttached = false
            shellGeneration = nil
        } else if shellAttached {
            shellNotice = "Returning control at next prompt boundary…"
            terminalClient.requestDetach()
        }
    }

    // MARK: - Internals

    private func runControlCall(path: String, payload: [String: Any], successNotice: String) async {
        guard case .connected(let meta) = connectionState else {
            errorBanner = "Not connected to an ansi runtime."
            return
        }
        let socketPath = meta.socket
        let line: Data
        do {
            line = try JSONSerialization.data(withJSONObject: payload, options: [])
        } catch {
            errorBanner = error.localizedDescription
            return
        }
        do {
            try await Task.detached(priority: .userInitiated) {
                let client = try NinePClient.attach(socketPath: socketPath, aname: "")
                defer { client.closeConnection() }
                try client.setReadTimeout(seconds: 8)
                _ = try client.call(path: path, line: line)
            }.value
            lastNotice = successNotice
            errorBanner = nil
            await refresh()
        } catch {
            errorBanner = error.localizedDescription
        }
    }

    private func fetchSnapshot(metadata: RuntimeMetadata) async throws -> RuntimeSnapshot {
        let socketPath = metadata.socket
        return try await Task.detached(priority: .userInitiated) {
            let client = try NinePClient.attach(socketPath: socketPath, aname: "")
            defer { client.closeConnection() }
            try client.setReadTimeout(seconds: 5)

            let statusData = try client.read(path: "status")
            let rootStatus = try JSONDecoder().decode(RootStatusDocument.self, from: statusData)

            let indexRaw = try client.readString(path: "sessions/index")
            let decoder = JSONDecoder()
            var entries: [SessionIndexEntry] = []
            for line in indexRaw.split(separator: "\n") where !line.isEmpty {
                if let entry = try? decoder.decode(SessionIndexEntry.self, from: Data(line.utf8)) {
                    entries.append(entry)
                }
            }
            entries.sort { $0.latestCursor > $1.latestCursor }

            // Fetch detailed status for the 24 most recent sessions
            var summaries: [SessionSummary] = []
            for entry in entries.prefix(24) {
                let detail = Self.readSessionDetail(client: client, entry: entry)
                summaries.append(detail)
            }

            return RuntimeSnapshot(metadata: metadata, rootStatus: rootStatus, sessions: summaries)
        }.value
    }

    private nonisolated static func readSessionDetail(
        client: NinePClient,
        entry: SessionIndexEntry
    ) -> SessionSummary {
        guard let raw = try? client.read(path: "sessions/\(entry.id)/status"),
              let obj = (try? JSONSerialization.jsonObject(with: raw)) as? [String: Any]
        else {
            return SessionSummary(
                id: entry.id,
                name: entry.name,
                agent: entry.agent,
                status: entry.turns > 0 ? "idle" : "bound",
                objective: entry.preview,
                parentSession: nil,
                queueItemId: nil,
                answer: nil,
                turns: entry.turns,
                latestCursor: entry.latestCursor,
                workspace: entry.workspace,
                questions: []
            )
        }

        let status = (obj["status"] as? String) ?? "unknown"
        let objective = (obj["objective"] as? String) ?? entry.preview
        let parent = obj["parent_session"] as? String
        let queueItemId = obj["queue_item_id"] as? String
        let answer = obj["answer"] as? String
        let rawQuestions = (obj["questions"] as? [[String: Any]]) ?? []
        let questions = SessionQuestion.parseList(from: rawQuestions)

        return SessionSummary(
            id: entry.id,
            name: entry.name,
            agent: (obj["agent"] as? String) ?? entry.agent,
            status: status,
            objective: objective,
            parentSession: parent,
            queueItemId: queueItemId,
            answer: answer,
            turns: entry.turns,
            latestCursor: entry.latestCursor,
            workspace: entry.workspace,
            questions: questions
        )
    }

    private func startJournalStream(socketPath: String, startAfter: UInt64) {
        stopStream()
        streamTask = Task.detached(priority: .utility) { [weak self] in
            guard let client = try? NinePClient.attach(socketPath: socketPath, aname: "") else {
                return
            }
            let interrupter = client.interrupter()
            await MainActor.run { [weak self] in
                self?.streamInterrupter = interrupter
            }
            defer { client.closeConnection() }

            guard let fid = try? client.openForReading(path: "journal/stream") else {
                return
            }
            defer { client.close(fid) }

            var offset = startAfter
            while !Task.isCancelled {
                do {
                    let chunk = try client.readFid(fid, at: offset)
                    if chunk.isEmpty { break }
                    offset += UInt64(chunk.count)
                    await self?.refresh()
                } catch {
                    break
                }
            }
        }
    }

    private func stopStream() {
        streamInterrupter?.interrupt()
        streamInterrupter = nil
        streamTask?.cancel()
        streamTask = nil
    }

    private func highestCursor(in sessions: [SessionSummary]) -> UInt64 {
        sessions.map(\.latestCursor).max() ?? 0
    }

    private nonisolated static func runProcess(
        binary: String,
        arguments: [String],
        cwd: String
    ) throws -> String {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: binary)
        proc.arguments = arguments
        proc.currentDirectoryURL = URL(fileURLWithPath: cwd)
        let outPipe = Pipe()
        let errPipe = Pipe()
        proc.standardOutput = outPipe
        proc.standardError = errPipe
        try proc.run()
        proc.waitUntilExit()
        let stdout = String(decoding: outPipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        let stderr = String(decoding: errPipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
        guard proc.terminationStatus == 0 else {
            throw NSError(
                domain: "AnsiSpawn",
                code: Int(proc.terminationStatus),
                userInfo: [NSLocalizedDescriptionKey: stderr.isEmpty ? "exit \(proc.terminationStatus)" : stderr.trimmingCharacters(in: .whitespacesAndNewlines)]
            )
        }
        return stdout
    }
}

private extension RuntimeStore.ConnectionState {
    var metadata: RuntimeMetadata? {
        if case .connected(let m) = self { return m }
        return nil
    }
}
