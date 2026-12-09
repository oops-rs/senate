import AppKit
import SwiftUI
import SenateCore

/// The Senate menu-bar app: a status item with the number waiting on you
/// and a menu of just those items, and one window with everything else
/// (the threads, the approvals, the sessions, the docket of a Senate your
/// agent presides over, the Senates served, Settings).
/// Everything shown comes from the Rust core (`CoreStore`).
@main
struct SenateApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @State private var store = CoreStore.forApp()

    init() {
        Diagnostics.shared.start()
        Perf.watchMainThread()
        // Toolbar actions are icons with their titles in tooltips: show
        // those promptly (AppKit's default waits about a second).
        UserDefaults.standard.register(defaults: ["NSInitialToolTipDelay": 350])
    }

    var body: some Scene {
        MenuBarExtra {
            MenuContent(store: store)
        } label: {
            MenuBarLabel(store: store)
        }
        // The window waits to be opened from the menu.
        Window("Senate", id: CoreStore.windowID) {
            // Native scrollers on lists; the conversation, the terminal and
            // scenes hide their own (the turn scrubber stands in for them).
            MainWindow(store: store)
                .frame(minWidth: 760, minHeight: 460)
        }
        .defaultSize(width: 1120, height: 740)
        .windowToolbarStyle(.unified)
        .defaultLaunchBehavior(.suppressed)

        .commands { SenateCommands(store: store) }

        // The daemon's log, live, opened from Settings.
        Window(L("livelog.title"), id: LiveLogView.windowID) {
            LiveLogView(store: store)
        }
        .defaultSize(width: 820, height: 520)
        .windowToolbarStyle(.unifiedCompact)
        .restorationBehavior(.disabled)
        .defaultLaunchBehavior(.suppressed)

        // Software Update: what a check found, and an install's progress.
        Window(L("update.window_title"), id: AppUpdater.windowID) {
            UpdateView(updater: AppUpdater.shared)
        }
        .windowResizability(.contentSize)
        .restorationBehavior(.disabled)
        .defaultLaunchBehavior(.suppressed)

        Settings {
            SettingsView(store: store)
                .onAppear { delegate.store = store }
        }
    }
}

/// The status item: an icon, and the number waiting on you next to it
/// (threads, Codex approvals and terminal prompts) when there is any.
struct MenuBarLabel: View {
    let store: CoreStore
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openSettings) private var openSettings

    var body: some View {
        let count = store.state.online ? store.waitingCount : 0
        HStack(spacing: 3) {
            // The chamber mark, one colour (a template, as the menu bar
            // wants); dimmed while the daemon is out of reach.
            Image("SenateGlyph")
                .renderingMode(.template)
                .opacity(store.state.online ? 1 : 0.45)
            if count > 0 {
                Text(verbatim: String(count))
            }
        }
        .help(store.state.menu.tooltip)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Senate")
        .accessibilityValue(store.waitingMenu().header)
        .task {
            // The label is the one view alive from launch: hand the store
            // the window opener, for notifications and `SENATE_APP_SHOW`,
            // and to the delegate, for a click on the Dock icon.
            store.attach(openWindow: openWindow, openSettings: openSettings)
            AppDelegate.shared?.store = store
        }
        .task { await PersonApprovalPresenter.watch(store: store) }
        .task {
            // Once per launch: keep an app-managed daemon on this app's
            // binaries, then look for a newer Senate.app (when allowed).
            guard CoreStore.isAppRun else { return }
            AppUpdater.shared.present = {
                NSApplication.shared.activate()
                openWindow(id: AppUpdater.windowID)
            }
            await store.syncManagedDaemon()
            await AppUpdater.shared.checkOnLaunch()
        }
    }
}

/// The status item's menu: what waits on you and nothing else. One line
/// saying how much, the first few items (each opens in the window), then
/// Open Senate and Quit. Settings, About and everything about the
/// connection live in the window.
struct MenuContent: View {
    let store: CoreStore

    var body: some View {
        let menu = store.waitingMenu()
        Text(verbatim: menu.header)
        ForEach(menu.rows) { row in
            Button {
                store.open(row.item)
            } label: {
                Text(verbatim: row.title)
                Text(verbatim: row.subtitle)
            }
        }
        if menu.truncated {
            Button(L("menu.show_all", Int64(menu.total))) { store.showHome() }
        }
        Divider()
        Button(L("menu.open")) { store.showWindow() }
            .keyboardShortcut("o")
        Button(L("menu.quit")) { NSApplication.shared.terminate(nil) }
            .keyboardShortcut("q")
    }
}

/// The standard About panel, with what Senate is.
enum About {
    static func show() {
        NSApplication.shared.activate()
        NSApplication.shared.orderFrontStandardAboutPanel(options: [
            .credits: NSAttributedString(
                string: L("about.credits"),
                attributes: [
                    .font: NSFont.systemFont(ofSize: NSFont.smallSystemFontSize),
                    .foregroundColor: NSColor.secondaryLabelColor,
                ]
            ),
        ])
    }
}
