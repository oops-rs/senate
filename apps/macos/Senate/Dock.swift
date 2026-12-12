import AppKit
import SenateCore
import SwiftUI

/// Whether Senate shows in the Dock, and what that makes of it.
///
/// The bundle declares `LSUIElement` (menu-bar only), so nothing is in the
/// Dock until the app says so. At launch, in `applicationWillFinishLaunching`
/// (before the Dock is told the app is running), the setting picks the
/// policy: shown in the Dock (on, the default, also when nothing is stored
/// yet) makes it a regular app from its first frame, with a Dock icon, the
/// app switcher and a main menu; off leaves it menu-bar only, with no icon
/// flashing at launch. Changing the setting applies at once.
enum Dock {
    nonisolated static let key = "showInDock"

    /// The setting; on when nothing is stored (people upgrading included).
    nonisolated static func showsInDock(_ defaults: UserDefaults = .standard) -> Bool {
        defaults.object(forKey: key) == nil ? true : defaults.bool(forKey: key)
    }

    /// The activation policy for the setting.
    nonisolated static func policy(showInDock: Bool) -> NSApplication.ActivationPolicy {
        showInDock ? .regular : .accessory
    }

    /// Apply the setting to the running app.
    static func apply(showInDock: Bool) {
        let app = NSApplication.shared
        guard app.activationPolicy() != policy(showInDock: showInDock) else { return }
        app.setActivationPolicy(policy(showInDock: showInDock))
        if showInDock {
            // Made regular while running: come forward, so the menu bar is
            // Senate's and the windows stay in front.
            app.activate()
        }
    }

    /// The number beside the Dock icon: what waits on you, as beside the
    /// status item; none at zero.
    static func badge(_ count: Int) {
        let label = count > 0 ? String(count) : nil
        if NSApplication.shared.dockTile.badgeLabel != label {
            NSApplication.shared.dockTile.badgeLabel = label
        }
    }
}

/// The app's delegate: the policy before launch, the window on a Dock click,
/// and the status item kept when the last window closes.
final class AppDelegate: NSObject, NSApplicationDelegate {
    /// The one delegate. `NSApplication.shared.delegate` is SwiftUI's
    /// adaptor, not this, so the app reaches it here.
    private(set) static weak var shared: AppDelegate?

    override init() {
        super.init()
        Self.shared = self
    }

    /// Set by `SenateApp` once its model exists; links that came first
    /// are routed then.
    var app: AppModel? {
        didSet {
            guard let app, !early.isEmpty else { return }
            let waiting = early
            early = []
            route(waiting, in: app)
        }
    }
    /// `senate://` links delivered before the store was set (a link that
    /// launched the app).
    private var early: [URL] = []

    /// `senate://open/v1/…` links from the system: to the one router.
    /// They carry no proof of a click, so the router bounds activation.
    func application(_ application: NSApplication, open urls: [URL]) {
        guard let app else {
            early.append(contentsOf: urls.prefix(8))
            return
        }
        route(urls, in: app)
    }

    /// Links to the front window's router (a new window's, with none open);
    /// the router brings forward a window already showing where one leads.
    private func route(_ urls: [URL], in app: AppModel) {
        if let front = app.front {
            for url in urls { front.links.open(LinkRouter.delivered(url), provenance: .system) }
            return
        }
        app.withWindow { window in
            for url in urls { window.links.open(LinkRouter.delivered(url), provenance: .system) }
        }
    }

    /// The system's "open this URL" Apple Event, taken here rather than by
    /// SwiftUI (which would not route it to a menu-bar app's one window).
    @objc func openURLEvent(_ event: NSAppleEventDescriptor, reply: NSAppleEventDescriptor) {
        guard let text = event.paramDescriptor(forKeyword: keyDirectObject)?.stringValue,
              let url = URL(string: text) else { return }
        application(NSApplication.shared, open: [url])
    }

    func applicationWillFinishLaunching(_ notification: Notification) {
        NSApplication.shared.setActivationPolicy(Dock.policy(showInDock: !CoreStore.headless && Dock.showsInDock()))
    }

    /// Links: this handler, installed once SwiftUI has set up its own.
    func applicationDidFinishLaunching(_ notification: Notification) {
        NSAppleEventManager.shared().setEventHandler(
            self, andSelector: #selector(openURLEvent(_:reply:)),
            forEventClass: AEEventClass(kInternetEventClass), andEventID: AEEventID(kAEGetURL))
    }

    /// A click on the Dock icon brings the window back.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        if !hasVisibleWindows { app?.withWindow { _ in } }
        return true
    }

    /// Closing the window leaves the app running in the menu bar; ⌘Q quits.
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }
}

/// The main menu, while Senate is in the Dock. About with Senate's own
/// credits and Check for Updates…; the View menu's sections, Refresh and Find; the Session menu's
/// view modes (⌃⌘1–2), Stop (⌘.), Resume (⇧⌘R) and copies. Settings…, Quit,
/// Close, Edit (copy, paste, select all), Window and Help are the system's.
/// The same shortcuts work menu-bar only, from the window's own buttons.
struct SenateCommands: Commands {
    let app: AppModel
    /// The focused main window's store: what these commands act on.
    @FocusedValue(\.windowStore) private var focused
    /// The session page's Chat | Terminal, the one the page reads.
    @AppStorage(SessionViewMode.key) private var sessionMode: SessionViewMode = .chat

    /// The window acted on: the focused one, else the one last used.
    private var store: CoreStore? { focused ?? app.front }

    /// Do `body` in the window acted on, brought forward; with none open,
    /// in a new one.
    private func inWindow(_ body: @escaping (CoreStore) -> Void) {
        if let store {
            body(store)
            store.showWindow()
        } else {
            app.withWindow(body)
        }
    }

    var body: some Commands {
        CommandGroup(replacing: .appInfo) {
            Button(L("menu.about")) { About.show() }
            Button(L("update.check")) { Task { await AppUpdater.shared.check(manual: true) } }
                .disabled(AppUpdater.shared.busy)
        }
        CommandGroup(replacing: .help) {
            Button(L("menu.help")) {
                if let url = URL(string: "https://senate.elata.ai/docs/") {
                    NSWorkspace.shared.open(url)
                }
            }
        }
        // File: New Window (⌘N) opens on the Inbox; New Tab (⌘T) beside
        // the window acted on, in its tab bar.
        CommandGroup(replacing: .newItem) {
            Button(L("window.new")) { app.openNewWindow() }
                .keyboardShortcut("n")
            Button(L("window.new_tab")) { app.openNewTab(from: store) }
                .keyboardShortcut("t")
        }
        CommandGroup(before: .sidebar) {
            Button(CoreStore.Section.inbox.title) {
                inWindow { $0.select(.section(.inbox)) }
            }
            .keyboardShortcut("1", modifiers: .command)
            Button(L("sidebar.secretary")) {
                inWindow { $0.select(.secretary) }
            }
            .keyboardShortcut("2", modifiers: .command)
            Button(L("sidebar.committees")) {
                inWindow { $0.focusCommittees() }
            }
            .keyboardShortcut("3", modifiers: .command)
            Button(L("tab.history")) {
                inWindow { $0.select(.section(.history)) }
            }
            .keyboardShortcut("4", modifiers: .command)
            Divider()
            Toggle(L("roster.show_inactive"), isOn: Binding(
                get: { app.showInactive },
                set: { app.showInactive = $0 }
            ))
            Toggle(L("roster.show_archived"), isOn: Binding(
                get: { store?.showArchived ?? false },
                set: { next in inWindow { $0.showArchived = next } }
            ))
            Toggle(L("privacy.hide_private"), isOn: Binding(
                get: { app.hidePrivate },
                set: { app.hidePrivate = $0 }
            ))
            .keyboardShortcut("p", modifiers: [.command, .shift])
            Divider()
            Button(L("nav.back")) { store?.back() }
                .keyboardShortcut("[")
                .disabled(store?.canGoBack != true)
            Divider()
            Button(L("toolbar.refresh")) {
                if app.state.online { app.refresh(report: store) } else { app.reconnect(report: store) }
            }
            .keyboardShortcut("r")
            Button(L("sidebar.search")) {
                inWindow { $0.searchRequests += 1 }
            }
            .keyboardShortcut("f")
            Button(L("quickjump.title")) {
                inWindow { $0.quickJumpShown.toggle() }
            }
            .keyboardShortcut("k")
            Button(LFallback("input.summon", "Ask Secretary")) {
                inWindow { $0.summonSecretary() }
            }
            .keyboardShortcut("j")
            Button(L("inspector.toggle")) { store?.inspectorShown.toggle() }
                .keyboardShortcut("i", modifiers: [.command, .option])
                .disabled(store?.inspectorLayout.tabs.isEmpty ?? true)
            Divider()
        }
        CommandMenu(LFallback("menu.session", "Session")) {
            let active = activeSession
            let hosted = active?.hosted
            let busy = hosted.map { app.isBusy("session:\($0.label)") } ?? false
            let online = app.state.online
            // A session with no running terminal shows its conversation;
            // an A2A seat has none at all: no Chat | Terminal.
            let terminal = online && active?.terminalAvailable == true
            // The focused pane's: a split pane has its own.
            let split = store?.splitFocused == true ? store?.split : nil
            if active?.isA2A != true {
                SessionModeItems(
                    mode: Binding(
                        get: { terminal ? split?.mode ?? sessionMode : .chat },
                        set: { if let split { split.mode = $0 } else { sessionMode = $0 } }
                    ),
                    enabled: terminal
                )
                Divider()
            }
            if let h = hosted {
                if h.running {
                    Button(L("session.stop")) { Task { await store?.activePane.pause(h) } }
                        .keyboardShortcut(SessionShortcut.stop)
                        .disabled(busy || !online)
                    Button(L("session.force_stop")) { Task { await store?.activePane.stop(h) } }
                        .disabled(busy || !online)
                } else {
                    Button(L("session.resume")) { Task { await store?.activePane.resumeAny(h) } }
                        .keyboardShortcut(SessionShortcut.resume)
                        .disabled(busy || !online)
                }
                Divider()
            }
            if let s = active {
                if let label = s.hosted?.label, Mentions.isAlias(label) {
                    Button(L("copy.senator_alias")) { Mentions.copyText(label) }
                        .keyboardShortcut(SessionShortcut.copyAlias)
                }
                Button(L("copy.senator_mention")) { Mentions.copyText(s.mention) }
                Button(L("copy.session_id")) { Mentions.copyText(s.sessionId) }
            } else {
                Button(L("session.stop")) {}
                    .disabled(true)
            }
        }
        CommandMenu(L("scenes.title")) {
            ForEach(app.scenes.scenes) { scene in
                Button(scene.displayName) {
                    inWindow { $0.select(.scene(scene.id)) }
                }
            }
            if !app.scenes.scenes.isEmpty { Divider() }
            Button(L("scenes.manage")) {
                inWindow { $0.select(.scenes) }
            }
        }
    }

    /// The session in the focused pane, split or not.
    private var activeSession: SessionLine? {
        guard let pane = store?.activePane, case let .session(id) = pane.place else { return nil }
        return pane.session(id)
    }
}
