import AnsiRuntime
import AppKit
import SwiftUI

@main
@MainActor
struct AnsiMacApp {
    static func main() {
        let app = NSApplication.shared
        let delegate = AppDelegate()
        app.delegate = delegate
        app.setActivationPolicy(.regular)
        app.run()
    }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    private var window: BeOSWindow?
    private var statusItem: NSStatusItem?
    private let store = RuntimeStore()
    private var menuRefreshTimer: Timer?

    func applicationDidFinishLaunching(_ notification: Notification) {
        setupMainMenu()
        setupStatusItem()
        setupWindow()
        store.start()

        menuRefreshTimer = Timer.scheduledTimer(withTimeInterval: 1.5, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                self?.updateStatusItemTitle()
            }
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        menuRefreshTimer?.invalidate()
        store.stop()
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        showWindow()
        return true
    }

    private func setupWindow() {
        let rect = NSRect(x: 0, y: 0, width: 820, height: 540)
        let win = BeOSWindow(contentRect: rect)
        let rootView = RootBeOSView(
            store: store,
            onHideWindow: { [weak win] in win?.orderOut(nil) }
        )
        let hosting = NSHostingView(rootView: rootView)
        hosting.wantsLayer = true
        hosting.layer?.backgroundColor = NSColor.clear.cgColor
        win.contentView = hosting
        win.center()
        win.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        self.window = win
    }

    private func setupStatusItem() {
        let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        item.button?.target = self
        item.button?.action = #selector(toggleWindow)
        item.button?.font = NSFont.monospacedSystemFont(ofSize: 11, weight: .bold)
        self.statusItem = item
        updateStatusItemTitle()
    }

    private func updateStatusItemTitle() {
        guard let button = statusItem?.button else { return }
        let count = store.attentionItems.count
        if count > 0 {
            button.title = "■ ANSI \(count)"
        } else {
            button.title = "□ ANSI"
        }
    }

    @objc private func toggleWindow() {
        guard let win = window else { return }
        if win.isVisible && NSApp.isActive {
            win.orderOut(nil)
        } else {
            showWindow()
        }
    }

    private func showWindow() {
        window?.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    private func setupMainMenu() {
        let mainMenu = NSMenu()
        let appItem = NSMenuItem()
        mainMenu.addItem(appItem)

        let appMenu = NSMenu()
        appMenu.addItem(withTitle: "Hide to Menu Bar", action: #selector(toggleWindow), keyEquivalent: "w")
        appMenu.addItem(.separator())
        appMenu.addItem(withTitle: "Quit ANSI", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        appItem.submenu = appMenu

        // Minimal Edit menu so Cmd-C / Cmd-V / Cmd-A work in text fields
        let editItem = NSMenuItem()
        mainMenu.addItem(editItem)
        let editMenu = NSMenu(title: "Edit")
        editMenu.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
        editMenu.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
        editMenu.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
        editMenu.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
        editItem.submenu = editMenu

        NSApp.mainMenu = mainMenu
    }
}

struct RootBeOSView: View {
    @Bindable var store: RuntimeStore
    let onHideWindow: () -> Void

    @State private var selectedTab: AppTab = .attention
    @State private var isDark: Bool = false
    @State private var showSpawnSheet: Bool = false

    private var palette: BeOSPalette {
        isDark ? .graphite : .daylight
    }

    var body: some View {
        ZStack {
            VStack(spacing: 0) {
                BeOSTabBar(
                    selectedTab: $selectedTab,
                    isDark: $isDark,
                    attentionCount: store.attentionItems.count,
                    agentCount: store.sessions.count,
                    shellTitle: store.activeShellDisplayName,
                    palette: palette,
                    onSpawn: { showSpawnSheet = true },
                    onClose: onHideWindow
                )

                VStack(spacing: 0) {
                    if let err = store.errorBanner {
                        HStack {
                            Text(err)
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(palette.error)
                            Spacer()
                            Button("Dismiss") { store.errorBanner = nil }
                                .buttonStyle(.plain)
                                .font(.system(size: 11))
                                .foregroundStyle(palette.inkSecondary)
                        }
                        .padding(.horizontal, 16)
                        .padding(.vertical, 7)
                        .background(palette.subtleBackground)
                        .overlay(alignment: .bottom) { Rectangle().fill(palette.ruleSoft).frame(height: 1) }
                    }

                    Group {
                        switch selectedTab {
                        case .attention:
                            AttentionView(
                                store: store,
                                palette: palette,
                                onOpenShell: openShell
                            )
                        case .agents:
                            AgentsView(
                                store: store,
                                palette: palette,
                                onOpenShell: openShell,
                                onSpawn: { showSpawnSheet = true }
                            )
                        case .shell:
                            ShellView(store: store, palette: palette)
                        }
                    }
                    .frame(maxWidth: .infinity, maxHeight: .infinity)

                    Rectangle().fill(palette.ruleSoft).frame(height: 1)

                    footerBar
                }
                .background(palette.windowBackground)
                .overlay(Rectangle().stroke(palette.rule, lineWidth: 1))
            }
            .padding(1) // Keep crisp 1px outer border inside transparent frame

            if showSpawnSheet {
                Color.black.opacity(0.32)
                    .ignoresSafeArea()
                    .onTapGesture { showSpawnSheet = false }
                SpawnSheet(
                    store: store,
                    palette: palette,
                    onDismiss: { showSpawnSheet = false }
                )
            }
        }
        .background(Color.clear)
        .frame(minWidth: 680, minHeight: 460)
    }

    private var footerBar: some View {
        HStack(spacing: 12) {
            Text(footerLeft)
                .font(.system(size: 11, design: .monospaced))
                .foregroundStyle(palette.inkSecondary)
                .lineLimit(1)

            Spacer()

            if let runtime = store.rootStatus?.runtime {
                Text("ACTIVE \(runtime.activeAgents)/\(runtime.agentCapacity) · WAITS \(runtime.activeWaits)")
                    .font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(palette.inkTertiary)
            }

            Button("Refresh") {
                Task { await store.reconnectAndRefresh() }
            }
            .buttonStyle(.plain)
            .font(.system(size: 11, design: .monospaced))
            .foregroundStyle(palette.inkSecondary)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 8)
        .background(palette.subtleBackground)
    }

    private var footerLeft: String {
        if let notice = store.lastNotice {
            return notice
        }
        switch store.connectionState {
        case .disconnected:
            return "runtime offline · waiting for ~/.ansi/runtime.json"
        case .connecting:
            return "connecting over 9P2000.L…"
        case .connected(let meta):
            let dir = URL(fileURLWithPath: meta.projectRoot).lastPathComponent
            return "\(dir) · \(store.runningSessionCount) running · 9P connected"
        }
    }

    private func openShell(sessionId: String, displayName: String) {
        store.selectShellSession(id: sessionId, displayName: displayName)
        selectedTab = .shell
    }
}
