import AnsiRuntime
import SwiftUI

/// Live VM Bash drop-in tab speaking `ansi`'s local terminal socket (`src/host/terminal.rs`).
struct ShellView: View {
    @Bindable var store: RuntimeStore
    let palette: BeOSPalette

    @State private var commandLine: String = ""

    var body: some View {
        VStack(spacing: 0) {
            // Lease control strip
            HStack(spacing: 12) {
                VStack(alignment: .leading, spacing: 1) {
                    Text(store.activeShellDisplayName ?? "No session selected")
                        .font(.system(size: 12, weight: .semibold, design: .monospaced))
                        .foregroundStyle(palette.ink)
                    Text(leaseStatusLine)
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(store.shellAttached ? palette.warn : palette.inkSecondary)
                }

                Spacer()

                if store.shellAttached {
                    Button("Ctrl-C") {
                        store.sendShellCtrlC()
                    }
                    .buttonStyle(BeOSQuietButtonStyle(palette: palette))

                    Button("Return control (Ctrl-])") {
                        store.detachShell(immediate: false)
                    }
                    .buttonStyle(BeOSPrimaryButtonStyle(palette: palette))
                } else {
                    Button("Take control (⌘J)") {
                        store.attachShell()
                    }
                    .buttonStyle(BeOSPrimaryButtonStyle(palette: palette))
                    .disabled(store.activeShellSessionId == nil)
                }
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 11)
            .background(palette.subtleBackground)

            Rectangle().fill(palette.ruleSoft).frame(height: 1)

            // Crisp terminal output surface
            ScrollViewReader { proxy in
                ScrollView {
                    Text(store.shellOutput.isEmpty ? "# Select a session from Attention or Agents and press Shell." : store.shellOutput)
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(palette.terminalInk)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(16)
                        .id("terminal-bottom")
                }
                .background(palette.terminalBackground)
                .onChange(of: store.shellOutput) { _, _ in
                    proxy.scrollTo("terminal-bottom", anchor: .bottom)
                }
            }

            // Command input bar (active when holding VM lease)
            if store.shellAttached {
                HStack(spacing: 8) {
                    Text("vm#")
                        .font(.system(size: 12, weight: .bold, design: .monospaced))
                        .foregroundStyle(palette.yellow)
                    TextField("Enter Bash command…", text: $commandLine)
                        .textFieldStyle(.plain)
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(palette.terminalInk)
                        .onSubmit {
                            let line = commandLine
                            commandLine = ""
                            store.sendShellLine(line)
                        }
                }
                .padding(.horizontal, 16)
                .padding(.vertical, 10)
                .background(palette.terminalBackground)
                .overlay(alignment: .top) { Rectangle().fill(palette.rule).frame(height: 1) }
            }
        }
    }

    private var leaseStatusLine: String {
        if store.shellAttached {
            let gen = store.shellGeneration.map { "gen \($0)" } ?? "active"
            return "human lease \(gen) · agent paused · raw input stays out of prompt"
        }
        if let notice = store.shellNotice {
            return notice
        }
        return "observer · agent holds Bash"
    }
}
