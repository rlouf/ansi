import AnsiRuntime
import SwiftUI

/// Calm master-detail inbox: one background-agent decision in focus at a time.
struct AttentionView: View {
    @Bindable var store: RuntimeStore
    let palette: BeOSPalette
    let onOpenShell: (String, String) -> Void

    @State private var selectedItemId: String?
    @State private var replyText: String = ""
    @State private var steerText: String = ""

    private var activeItem: AttentionItem? {
        if let id = selectedItemId, let found = store.attentionItems.first(where: { $0.id == id }) {
            return found
        }
        return store.attentionItems.first
    }

    var body: some View {
        if store.attentionItems.isEmpty {
            emptyState
        } else {
            HStack(spacing: 0) {
                // Quiet Left List
                ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(store.attentionItems) { item in
                            attentionRow(item)
                            Rectangle().fill(palette.ruleSoft).frame(height: 1)
                        }
                    }
                }
                .frame(width: 235)

                Rectangle().fill(palette.ruleSoft).frame(width: 1)

                // Spacious Single-Focus Right Pane
                if let item = activeItem {
                    detailPane(item)
                        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                }
            }
            .onChange(of: store.attentionItems) { _, items in
                if let id = selectedItemId, !items.contains(where: { $0.id == id }) {
                    selectedItemId = items.first?.id
                    replyText = ""
                    steerText = ""
                }
            }
        }
    }

    private func attentionRow(_ item: AttentionItem) -> some View {
        let isSelected = activeItem?.id == item.id
        return Button {
            selectedItemId = item.id
            replyText = ""
            steerText = ""
        } label: {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 8) {
                    Circle()
                        .fill(dotColor(for: item.kind))
                        .frame(width: 7, height: 7)
                    Text(item.displayName)
                        .font(.system(size: 12, weight: .semibold, design: .monospaced))
                        .foregroundStyle(palette.ink)
                        .lineLimit(1)
                    Spacer()
                }
                Text(item.shortTag)
                    .font(.system(size: 11))
                    .foregroundStyle(palette.inkSecondary)
                    .padding(.leading, 15)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(isSelected ? palette.subtleBackground : Color.clear)
            .overlay(alignment: .leading) {
                if isSelected {
                    Rectangle().fill(palette.ink).frame(width: 2)
                }
            }
        }
        .buttonStyle(.plain)
    }

    @ViewBuilder
    private func detailPane(_ item: AttentionItem) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    // Header
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(alignment: .firstTextBaseline) {
                            Text(item.displayName)
                                .font(.system(size: 15, weight: .bold, design: .monospaced))
                                .foregroundStyle(palette.ink)
                            Spacer()
                            Text(item.shortTag.lowercased())
                                .font(.system(size: 11, weight: .medium, design: .monospaced))
                                .foregroundStyle(dotColor(for: item.kind))
                        }
                        Text(item.subtitle)
                            .font(.system(size: 12))
                            .foregroundStyle(palette.inkSecondary)
                    }

                    if let objective = item.objective, !objective.isEmpty {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("OBJECTIVE")
                                .font(.system(size: 10, weight: .bold, design: .monospaced))
                                .tracking(0.8)
                                .foregroundStyle(palette.inkTertiary)
                            Text(objective)
                                .font(.system(size: 12))
                                .foregroundStyle(palette.inkSecondary)
                                .lineLimit(3)
                        }
                    }

                    switch item.kind {
                    case .question(let q):
                        VStack(alignment: .leading, spacing: 12) {
                            Text(q.text)
                                .font(.system(size: 14))
                                .foregroundStyle(palette.ink)
                                .textSelection(.enabled)

                            TextField("Type your answer…", text: $replyText)
                                .textFieldStyle(.plain)
                                .font(.system(size: 12))
                                .padding(9)
                                .background(palette.subtleBackground)
                                .overlay(Rectangle().stroke(palette.ruleSoft, lineWidth: 1))
                                .onSubmit {
                                    let text = replyText
                                    replyText = ""
                                    Task {
                                        await store.answerQuestion(
                                            sessionId: item.sessionId,
                                            questionId: q.questionId,
                                            text: text
                                        )
                                    }
                                }
                        }

                    case .failed(_, let reason):
                        VStack(alignment: .leading, spacing: 12) {
                            Text(reason)
                                .font(.system(size: 13))
                                .foregroundStyle(palette.ink)
                                .padding(12)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(palette.subtleBackground)
                                .overlay(Rectangle().stroke(palette.ruleSoft, lineWidth: 1))

                            TextField("Or send a steering follow-up…", text: $steerText)
                                .textFieldStyle(.plain)
                                .font(.system(size: 12))
                                .padding(9)
                                .background(palette.subtleBackground)
                                .overlay(Rectangle().stroke(palette.ruleSoft, lineWidth: 1))
                        }

                    case .completed(let answer):
                        VStack(alignment: .leading, spacing: 12) {
                            Text(answer)
                                .font(.system(size: 12.5, design: .monospaced))
                                .foregroundStyle(palette.ink)
                                .textSelection(.enabled)
                                .padding(12)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(palette.subtleBackground)
                                .overlay(Rectangle().stroke(palette.ruleSoft, lineWidth: 1))

                            TextField("Send a follow-up turn to steer…", text: $steerText)
                                .textFieldStyle(.plain)
                                .font(.system(size: 12))
                                .padding(9)
                                .background(palette.subtleBackground)
                                .overlay(Rectangle().stroke(palette.ruleSoft, lineWidth: 1))
                        }
                    }
                }
                .padding(24)
            }

            Rectangle().fill(palette.ruleSoft).frame(height: 1)

            // Focused Action Footer
            actionBar(for: item)
                .padding(.horizontal, 24)
                .padding(.vertical, 14)
        }
    }

    @ViewBuilder
    private func actionBar(for item: AttentionItem) -> some View {
        HStack(spacing: 10) {
            switch item.kind {
            case .question(let q):
                Button("Send Answer") {
                    let text = replyText
                    replyText = ""
                    Task {
                        await store.answerQuestion(
                            sessionId: item.sessionId,
                            questionId: q.questionId,
                            text: text
                        )
                    }
                }
                .buttonStyle(BeOSPrimaryButtonStyle(palette: palette))
                .disabled(replyText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)

            case .failed(let queueItemId, _):
                if let qid = queueItemId {
                    Button("Requeue") {
                        Task { await store.requeueItem(queueItemId: qid) }
                    }
                    .buttonStyle(BeOSPrimaryButtonStyle(palette: palette))
                }
                if !steerText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Button("Steer") {
                        let text = steerText
                        steerText = ""
                        Task { await store.steerSession(sessionId: item.sessionId, text: text) }
                    }
                    .buttonStyle(BeOSQuietButtonStyle(palette: palette))
                }

            case .completed:
                Button("Mark Reviewed") {
                    store.dismissCompleted(sessionId: item.sessionId)
                }
                .buttonStyle(BeOSPrimaryButtonStyle(palette: palette))

                if !steerText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Button("Send Follow-Up") {
                        let text = steerText
                        steerText = ""
                        Task { await store.steerSession(sessionId: item.sessionId, text: text) }
                    }
                    .buttonStyle(BeOSQuietButtonStyle(palette: palette))
                }
            }

            Button("Shell") {
                onOpenShell(item.sessionId, item.displayName)
            }
            .buttonStyle(BeOSQuietButtonStyle(palette: palette))

            Spacer()

            if case .question = item.kind {
                Button("Cancel") {
                    Task { await store.cancelSession(sessionId: item.sessionId) }
                }
                .buttonStyle(.plain)
                .font(.system(size: 12))
                .foregroundStyle(palette.error)
            }
        }
    }

    private var emptyState: some View {
        VStack(spacing: 8) {
            Text("All clear")
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(palette.ink)
            Text(emptySubtitle)
                .font(.system(size: 12))
                .foregroundStyle(palette.inkSecondary)
                .multilineTextAlignment(.center)
                .frame(maxWidth: 340)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .padding(32)
    }

    private var emptySubtitle: String {
        switch store.connectionState {
        case .disconnected(let reason):
            return reason
        case .connecting:
            return "Connecting to ansi 9P runtime…"
        case .connected:
            return store.runningSessionCount > 0
                ? "\(store.runningSessionCount) background session(s) running quietly."
                : "No questions, failures, or finished runs need your attention."
        }
    }

    private func dotColor(for kind: AttentionKind) -> Color {
        switch kind {
        case .question: return palette.error
        case .failed: return palette.warn
        case .completed: return palette.ok
        }
    }
}
