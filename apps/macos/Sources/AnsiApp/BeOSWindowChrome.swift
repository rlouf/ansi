import AppKit
import SwiftUI

/// Custom borderless transparent NSWindow allowing iconic BeOS yellow folder tabs
/// to physically protrude above the main window rectangle.
final class BeOSWindow: NSWindow {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }

    convenience init(contentRect: NSRect) {
        self.init(
            contentRect: contentRect,
            styleMask: [.borderless, .resizable, .miniaturizable],
            backing: .buffered,
            defer: false
        )
        isOpaque = false
        backgroundColor = .clear
        hasShadow = true
        isMovableByWindowBackground = false
        minSize = NSSize(width: 680, height: 460)
        collectionBehavior = [.moveToActiveSpace, .managed]
    }
}

/// Transparent drag handle that triggers native macOS window dragging from the BeOS tab strip.
struct WindowDragHandle: NSViewRepresentable {
    func makeNSView(context: Context) -> NSView {
        DragView()
    }

    func updateNSView(_ nsView: NSView, context: Context) {}

    private final class DragView: NSView {
        override func mouseDown(with event: NSEvent) {
            window?.performDrag(with: event)
        }
    }
}

enum AppTab: String, CaseIterable {
    case attention = "Attention"
    case agents = "Agents"
    case shell = "Shell"
}

/// Protruding BeOS R5 Stack & Tile folder tab bar sitting atop the window frame.
struct BeOSTabBar: View {
    @Binding var selectedTab: AppTab
    @Binding var isDark: Bool
    let attentionCount: Int
    let agentCount: Int
    let shellTitle: String?
    let palette: BeOSPalette
    let onSpawn: () -> Void
    let onClose: () -> Void

    var body: some View {
        ZStack(alignment: .bottomLeading) {
            // Invisible full-width drag region behind the protruding tabs
            WindowDragHandle()
                .frame(height: 30)

            HStack(alignment: .bottom, spacing: 0) {
                HStack(alignment: .bottom, spacing: 4) {
                    tabButton(
                        tab: .attention,
                        title: "ATTENTION",
                        count: attentionCount > 0 ? "\(attentionCount)" : nil
                    )
                    tabButton(
                        tab: .agents,
                        title: "AGENTS",
                        count: agentCount > 0 ? "\(agentCount)" : nil
                    )
                    tabButton(
                        tab: .shell,
                        title: shellTitle.map { "SHELL · \($0.uppercased())" } ?? "SHELL",
                        count: nil
                    )
                }

                Spacer(minLength: 16)

                HStack(spacing: 12) {
                    Button("+ Spawn") { onSpawn() }
                        .buttonStyle(.plain)
                        .font(.system(size: 11, weight: .semibold, design: .monospaced))
                        .foregroundStyle(palette.ink)

                    Button(isDark ? "Light" : "Dark") { isDark.toggle() }
                        .buttonStyle(.plain)
                        .font(.system(size: 11, weight: .regular, design: .monospaced))
                        .foregroundStyle(palette.inkSecondary)

                    Button(action: onClose) {
                        Rectangle()
                            .stroke(palette.inkSecondary, lineWidth: 1)
                            .frame(width: 9, height: 9)
                    }
                    .buttonStyle(.plain)
                    .help("Hide to menu bar")
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 5)
                .background(palette.windowBackground.opacity(0.92))
                .overlay(Rectangle().stroke(palette.rule, lineWidth: 1))
                .padding(.bottom, 3)
            }
        }
        .frame(height: 30)
    }

    private func tabButton(tab: AppTab, title: String, count: String?) -> some View {
        let isActive = selectedTab == tab
        return Button {
            selectedTab = tab
        } label: {
            HStack(spacing: 7) {
                Rectangle()
                    .stroke(isActive ? palette.yellowInk.opacity(0.75) : palette.inkSecondary.opacity(0.6), lineWidth: 1)
                    .frame(width: 7, height: 7)

                Text(title)
                    .font(.system(size: 11, weight: .bold))
                    .tracking(0.8)

                if let count {
                    Text(count)
                        .font(.system(size: 11, weight: .semibold, design: .monospaced))
                        .opacity(isActive ? 0.8 : 0.6)
                }
            }
            .foregroundStyle(isActive ? palette.yellowInk : palette.inkSecondary)
            .padding(.leading, 9)
            .padding(.trailing, 13)
            .padding(.vertical, 6)
            .background(isActive ? palette.yellow : palette.subtleBackground)
            .overlay(alignment: .top) { Rectangle().fill(palette.rule).frame(height: 1) }
            .overlay(alignment: .leading) { Rectangle().fill(palette.rule).frame(width: 1) }
            .overlay(alignment: .trailing) { Rectangle().fill(palette.rule).frame(width: 1) }
            .overlay(alignment: .bottom) {
                if !isActive {
                    Rectangle().fill(palette.rule).frame(height: 1)
                }
            }
        }
        .buttonStyle(.plain)
        .offset(y: 1)
        .zIndex(isActive ? 2 : 0)
    }
}
