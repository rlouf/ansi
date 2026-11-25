import AnsiRuntime
import SwiftUI

/// Quiet list of background sessions and declared workspace agents (`agents/*.md`).
struct AgentsView: View {
    @Bindable var store: RuntimeStore
    let palette: BeOSPalette
    let onOpenShell: (String, String) -> Void
    let onSpawn: () -> Void

    var body: some View {
        VStack(spacing: 0) {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if !store.sessions.isEmpty {
                        sectionHeader("SESSIONS")
                        ForEach(store.sessions) { session in
                            sessionRow(session)
                            Rectangle().fill(palette.ruleSoft).frame(height: 1)
                        }
                    }

                    if !store.activeAgents.isEmpty {
                        sectionHeader("DECLARED AGENTS (agents/*.md)")
                        ForEach(store.activeAgents) { agent in
                            declaredAgentRow(agent)
                            Rectangle().fill(palette.ruleSoft).frame(height: 1)
                        }
                    }

                    if store.sessions.isEmpty && store.activeAgents.isEmpty {
                        VStack(spacing: 6) {
                            Text("No active sessions or declared agents")
                                .font(.system(size: 13, weight: .medium))
                                .foregroundStyle(palette.ink)
                            Text("Spawn a background session or run `ansi serve` in a workspace.")
                                .font(.system(size: 12))
                                .foregroundStyle(palette.inkSecondary)
                        }
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 64)
                    }
                }
            }

            Rectangle().fill(palette.ruleSoft).frame(height: 1)

            // Bottom Control Strip
            HStack(spacing: 10) {
                Button("Reload agents/") {
                    Task { await store.reloadWorkspaceAgents() }
                }
                .buttonStyle(BeOSQuietButtonStyle(palette: palette))

                Button("Serve schedules") {
                    Task { await store.activateSchedules() }
                }
                .buttonStyle(BeOSQuietButtonStyle(palette: palette))

                Spacer()

                Button("+ Spawn session") {
                    onSpawn()
                }
                .buttonStyle(BeOSPrimaryButtonStyle(palette: palette))
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 12)
        }
    }

    private func sectionHeader(_ title: String) -> some View {
        Text(title)
            .font(.system(size: 10, weight: .bold, design: .monospaced))
            .tracking(1.0)
            .foregroundStyle(palette.inkTertiary)
            .padding(.horizontal, 18)
            .padding(.top, 14)
            .padding(.bottom, 8)
    }

    private func sessionRow(_ session: SessionSummary) -> some View {
        HStack(spacing: 12) {
            Circle()
                .fill(statusColor(session.status))
                .frame(width: 7, height: 7)

            VStack(alignment: .leading, spacing: 2) {
                Text(session.displayName)
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(palette.ink)
                Text(session.objective ?? (session.agent.isEmpty ? "session" : session.agent))
                    .font(.system(size: 11))
                    .foregroundStyle(palette.inkSecondary)
                    .lineLimit(1)
            }

            Spacer()

            Text("\(session.status) · T\(session.turns)")
                .font(.system(size: 11, design: .monospaced))
                .foregroundStyle(statusColor(session.status))

            if session.isRunning {
                Button("Cancel") {
                    Task { await store.cancelSession(sessionId: session.id) }
                }
                .buttonStyle(BeOSQuietButtonStyle(palette: palette))
            }

            Button("Shell") {
                onOpenShell(session.id, session.displayName)
            }
            .buttonStyle(BeOSQuietButtonStyle(palette: palette))
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 11)
    }

    private func declaredAgentRow(_ agent: ActiveAgent) -> some View {
        HStack(spacing: 12) {
            Circle()
                .fill(agent.scheduleCount > 0 ? palette.ok : palette.inkTertiary)
                .frame(width: 7, height: 7)

            VStack(alignment: .leading, spacing: 2) {
                Text(agent.slug)
                    .font(.system(size: 12, weight: .semibold, design: .monospaced))
                    .foregroundStyle(palette.ink)
                if !agent.description.isEmpty {
                    Text(agent.description)
                        .font(.system(size: 11))
                        .foregroundStyle(palette.inkSecondary)
                        .lineLimit(1)
                }
            }

            Spacer()

            Text(agent.scheduleCount > 0 ? "\(agent.scheduleCount) schedule(s)" : "on-demand")
                .font(.system(size: 11, design: .monospaced))
                .foregroundStyle(palette.inkTertiary)
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 11)
    }

    private func statusColor(_ status: String) -> Color {
        switch status {
        case "running", "queued": return palette.ok
        case "waiting": return palette.error
        case "failed", "interrupted", "blocked": return palette.warn
        default: return palette.inkTertiary
        }
    }
}
