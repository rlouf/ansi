import AnsiRuntime
import SwiftUI

/// Minimal BeOS-tabbed modal for launching a new background session (`ansi spawn`).
struct SpawnSheet: View {
    @Bindable var store: RuntimeStore
    let palette: BeOSPalette
    let onDismiss: () -> Void

    @State private var name: String = ""
    @State private var model: String = ""
    @State private var prompt: String = ""
    @State private var isSubmitting = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            // Protruding yellow tab header
            HStack(spacing: 7) {
                Rectangle()
                    .stroke(palette.yellowInk.opacity(0.75), lineWidth: 1)
                    .frame(width: 7, height: 7)
                Text("SPAWN BACKGROUND SESSION")
                    .font(.system(size: 11, weight: .bold))
                    .tracking(0.8)
            }
            .foregroundStyle(palette.yellowInk)
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .background(palette.yellow)
            .overlay(alignment: .top) { Rectangle().fill(palette.rule).frame(height: 1) }
            .overlay(alignment: .leading) { Rectangle().fill(palette.rule).frame(width: 1) }
            .overlay(alignment: .trailing) { Rectangle().fill(palette.rule).frame(width: 1) }
            .offset(y: 1)
            .zIndex(2)

            VStack(alignment: .leading, spacing: 14) {
                VStack(alignment: .leading, spacing: 5) {
                    Text("Objective")
                        .font(.system(size: 11, weight: .medium))
                        .foregroundStyle(palette.inkSecondary)
                    TextEditor(text: $prompt)
                        .font(.system(size: 12))
                        .scrollContentBackground(.hidden)
                        .padding(6)
                        .frame(height: 88)
                        .background(palette.subtleBackground)
                        .overlay(Rectangle().stroke(palette.ruleSoft, lineWidth: 1))
                }

                HStack(spacing: 12) {
                    VStack(alignment: .leading, spacing: 5) {
                        Text("Name (optional)")
                            .font(.system(size: 11, weight: .medium))
                            .foregroundStyle(palette.inkSecondary)
                        TextField("e.g. parser-audit", text: $name)
                            .textFieldStyle(.plain)
                            .font(.system(size: 12, design: .monospaced))
                            .padding(8)
                            .background(palette.subtleBackground)
                            .overlay(Rectangle().stroke(palette.ruleSoft, lineWidth: 1))
                    }

                    VStack(alignment: .leading, spacing: 5) {
                        Text("Model profile (optional)")
                            .font(.system(size: 11, weight: .medium))
                            .foregroundStyle(palette.inkSecondary)
                        TextField("default", text: $model)
                            .textFieldStyle(.plain)
                            .font(.system(size: 12, design: .monospaced))
                            .padding(8)
                            .background(palette.subtleBackground)
                            .overlay(Rectangle().stroke(palette.ruleSoft, lineWidth: 1))
                    }
                }

                HStack {
                    Spacer()
                    Button("Cancel") { onDismiss() }
                        .buttonStyle(.plain)
                        .font(.system(size: 12))
                        .foregroundStyle(palette.inkSecondary)
                        .padding(.horizontal, 10)

                    Button(isSubmitting ? "Spawning…" : "Spawn") {
                        isSubmitting = true
                        let n = name
                        let m = model.trimmingCharacters(in: .whitespacesAndNewlines)
                        let p = prompt
                        Task {
                            await store.spawnBackgroundSession(
                                name: n,
                                agent: nil,
                                model: m.isEmpty ? nil : m,
                                prompt: p,
                                workspace: nil
                            )
                            isSubmitting = false
                            onDismiss()
                        }
                    }
                    .buttonStyle(BeOSPrimaryButtonStyle(palette: palette))
                    .disabled(isSubmitting || prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
            .padding(20)
            .background(palette.windowBackground)
            .overlay(Rectangle().stroke(palette.rule, lineWidth: 1))
        }
        .frame(width: 440)
    }
}
