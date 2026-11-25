import Foundation

/// Mirrors `~/.ansi/runtime.json` (`RuntimeMetadata` in `src/host/runtime_services/lifecycle.rs`).
public struct RuntimeMetadata: Codable, Equatable, Sendable {
    public let schemaVersion: UInt64
    public let ansiVersion: String
    public let vmExecution: Bool?
    public let instanceId: String
    public let pid: UInt32
    public let mode: String
    public let phase: String
    public let projectRoot: String
    public let stateDir: String
    public let socket: String
    public let startedAtMs: Int64

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version"
        case ansiVersion = "ansi_version"
        case vmExecution = "vm_execution"
        case instanceId = "instance_id"
        case pid
        case mode
        case phase
        case projectRoot = "project_root"
        case stateDir = "state_dir"
        case socket
        case startedAtMs = "started_at_ms"
    }
}

/// Mirrors `status` at the root of `ansi-namespace-v0`.
public struct RootStatusDocument: Codable, Equatable, Sendable {
    public let instanceId: String?
    public let pid: UInt32
    public let project: ActiveProjectStatus
    public let runtime: RuntimeStatus
}

public struct ActiveProjectStatus: Codable, Equatable, Sendable {
    public let revisionId: String
    public let agents: [ActiveAgent]

    enum CodingKeys: String, CodingKey {
        case revisionId = "revision_id"
        case agents
    }
}

public struct ActiveAgent: Codable, Equatable, Identifiable, Sendable {
    public var id: String { slug }
    public let slug: String
    public let name: String
    public let description: String
    public let scheduleCount: Int
    public let sourceAddress: String

    enum CodingKeys: String, CodingKey {
        case slug
        case name
        case description
        case scheduleCount = "schedule_count"
        case sourceAddress = "source_address"
    }
}

public struct RuntimeStatus: Codable, Equatable, Sendable {
    public let wakeEpoch: UInt64
    public let queue: [String: Int]
    public let activeAgents: Int
    public let agentCapacity: Int
    public let activeEgress: Int
    public let egressCapacity: Int
    public let pendingEgress: Int
    public let activeWaits: Int
    public let pendingPublications: Int
    public let nextDeadlineMs: Int64?

    enum CodingKeys: String, CodingKey {
        case wakeEpoch = "wake_epoch"
        case queue
        case activeAgents = "active_agents"
        case agentCapacity = "agent_capacity"
        case activeEgress = "active_egress"
        case egressCapacity = "egress_capacity"
        case pendingEgress = "pending_egress"
        case activeWaits = "active_waits"
        case pendingPublications = "pending_publications"
        case nextDeadlineMs = "next_deadline_ms"
    }
}

/// Mirrors one JSONL row in `sessions/index`.
public struct SessionIndexEntry: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let name: String?
    public let agent: String
    public let revisionId: String?
    public let preview: String?
    public let turns: Int
    public let latestCursor: UInt64
    public let workspace: String?

    public var displayName: String {
        if let name, !name.isEmpty { return name }
        if id.count > 16 { return String(id.prefix(16)) }
        return id
    }

    enum CodingKeys: String, CodingKey {
        case id
        case name
        case agent
        case revisionId = "revision_id"
        case preview
        case turns
        case latestCursor = "latest_cursor"
        case workspace
    }
}

/// Decoded question record from `sessions/{id}/questions` or `sessions/{id}/status`.
public struct SessionQuestion: Equatable, Identifiable, Sendable {
    public var id: String { questionId }
    public let questionId: String
    public let text: String
    public let run: String?
    public let actor: String?
    public let isAnswered: Bool
    public let isClosed: Bool

    public var isOpen: Bool { !isAnswered && !isClosed }

    public init(
        questionId: String,
        text: String,
        run: String? = nil,
        actor: String? = nil,
        isAnswered: Bool = false,
        isClosed: Bool = false
    ) {
        self.questionId = questionId
        self.text = text
        self.run = run
        self.actor = actor
        self.isAnswered = isAnswered
        self.isClosed = isClosed
    }

    public static func parseList(from array: [[String: Any]]) -> [SessionQuestion] {
        array.compactMap { dict in
            guard let qid = dict["question_id"] as? String else { return nil }
            let text = (dict["text"] as? String) ?? ""
            let run = dict["run"] as? String
            let actor = dict["actor"] as? String
            let answered = !(dict["answer"] == nil || dict["answer"] is NSNull)
            let closed = (dict["closed"] as? Bool) ?? false
            return SessionQuestion(
                questionId: qid,
                text: text,
                run: run,
                actor: actor,
                isAnswered: answered,
                isClosed: closed
            )
        }
    }
}

/// Combined view of one session from `sessions/index` + `sessions/{id}/status`.
public struct SessionSummary: Equatable, Identifiable, Sendable {
    public let id: String
    public let name: String?
    public let agent: String
    public let status: String
    public let objective: String?
    public let parentSession: String?
    public let queueItemId: String?
    public let answer: String?
    public let turns: Int
    public let latestCursor: UInt64
    public let workspace: String?
    public let questions: [SessionQuestion]

    public var displayName: String {
        if let name, !name.isEmpty { return name }
        if id.count > 18 { return String(id.prefix(18)) }
        return id
    }

    public var openQuestions: [SessionQuestion] {
        questions.filter(\.isOpen)
    }

    public var isRunning: Bool {
        status == "running" || status == "queued"
    }
}

/// One calm, actionable item in the BeOS **Attention** inbox.
public enum AttentionKind: Equatable, Sendable {
    case question(SessionQuestion)
    case failed(queueItemId: String?, reason: String)
    case completed(answer: String)
}

public struct AttentionItem: Equatable, Identifiable, Sendable {
    public let id: String
    public let sessionId: String
    public let displayName: String
    public let subtitle: String
    public let agent: String
    public let parentSession: String?
    public let objective: String?
    public let workspace: String?
    public let latestCursor: UInt64
    public let kind: AttentionKind

    public var shortTag: String {
        switch kind {
        case .question: return "Needs an answer"
        case .failed: return "Needs attention"
        case .completed: return "Completed"
        }
    }
}
