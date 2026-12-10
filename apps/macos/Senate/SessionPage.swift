import AppKit
import SenateCore
import SwiftUI

/// One session on this machine: who and where it is, what can be done with
/// it, and its conversation as the runtime's transcript has it, followed
/// live, or its embedded terminal for hosted sessions.
struct SessionPage: View {
    @Bindable var store: CoreStore
    let session: SessionLine

    /// Short display name with any leading `committee::` qualifier stripped
    /// (e.g. `commons::main` -> `main`), keeping `displayName` when `committee == nil`.
    nonisolated static func shortName(for session: SessionLine) -> String {
        shortSessionName(displayName: session.displayName, committee: session.committee)
    }

    var body: some View {
        SessionPageContent(store: store, session: session)
            .id(session.sessionId)
    }
}

/// How a hosted session's page shows it: its conversation, the
/// conversation and its terminal side by side, or the terminal alone.
/// Remembered across sessions and launches; a session with no running
/// terminal shows its conversation.
enum SessionViewMode: String, CaseIterable, Identifiable {
    case chat, split, terminal

    static let key = "sessionViewMode"

    var id: String { rawValue }

    var title: String {
        switch self {
        case .chat: L("session.mode_chat")
        case .split: L("session.mode_split")
        case .terminal: L("session.mode_terminal")
        }
    }

    var symbol: String {
        switch self {
        case .chat: "bubble.left.and.bubble.right"
        case .split: "rectangle.split.2x1"
        case .terminal: "apple.terminal"
        }
    }

    var showsTerminal: Bool { self != .chat }

    /// ⌃⌘1 Chat, ⌃⌘2 Split, ⌃⌘3 Terminal: the Session menu's and the
    /// page's view menu's.
    var shortcut: KeyboardShortcut {
        switch self {
        case .chat: KeyboardShortcut("1", modifiers: [.control, .command])
        case .split: KeyboardShortcut("2", modifiers: [.control, .command])
        case .terminal: KeyboardShortcut("3", modifiers: [.control, .command])
        }
    }
}

/// The session's keys, shown beside its items in the Session menu and the
/// page's menus: ⌘. Stop (as Xcode's), ⇧⌘R Resume, ⇧⌘C Copy Senator Alias.
/// Force Stop has none: it does not wait for a checkpoint.
enum SessionShortcut {
    static let stop = KeyboardShortcut(".", modifiers: .command)
    static let resume = KeyboardShortcut("r", modifiers: [.command, .shift])
    static let copyAlias = KeyboardShortcut("c", modifiers: [.command, .shift])
}

/// Chat, Split and Terminal as menu items, the one shown checked, each
/// with its key: in the Session menu and the page's view menu.
struct SessionModeItems: View {
    @Binding var mode: SessionViewMode
    let enabled: Bool

    var body: some View {
        ForEach(SessionViewMode.allCases) { m in
            Toggle(isOn: Binding(get: { mode == m }, set: { if $0 { mode = m } })) {
                Label(m.title, systemImage: m.symbol)
            }
            .keyboardShortcut(m.shortcut)
            .disabled(!enabled)
        }
    }
}

/// The Senate-themed working verbs the TUI shows (`Deliberating…`,
/// `审议中…`), from the core so both say the same. The step counts 15-second
/// periods of the clock, so a view drawn again keeps its verb.
enum WorkingVerb {
    static let period: TimeInterval = 15

    static func step(at date: Date) -> UInt64 {
        UInt64(max(date.timeIntervalSinceReferenceDate, 0) / period)
    }

    static func text(seed: String, at date: Date = .now) -> String {
        workingVerb(seed: seed, step: step(at: date), locale: appLanguage())
    }

    /// When the current period began: what a periodic timeline starts from
    /// so it ticks as the verb changes.
    static func periodStart(at date: Date = .now) -> Date {
        Date(timeIntervalSinceReferenceDate: Double(step(at: date)) * period)
    }
}

/// A working verb that moves on every 15 seconds.
struct WorkingVerbText: View {
    let seed: String

    var body: some View {
        TimelineView(.periodic(from: WorkingVerb.periodStart(), by: WorkingVerb.period)) { context in
            Text(verbatim: WorkingVerb.text(seed: seed, at: context.date))
        }
    }
}

/// Chat | Split | Terminal as a native segmented control, for the session
/// page's toolbar. Its keys (⌃⌘1–3) are on `SessionModeItems`.
struct SessionModePicker: View {
    @Binding var mode: SessionViewMode
    let enabled: Bool

    var body: some View {
        Picker(L("session.mode_help"), selection: $mode) {
            ForEach(SessionViewMode.allCases) { m in
                Image(systemName: m.symbol)
                    .accessibilityLabel(m.title)
                    .help(m.title)
                    .tag(m)
            }
        }
        .pickerStyle(.segmented)
        .labelsHidden()
        .fixedSize()
        .disabled(!enabled)
        .help(L("session.mode_help"))
        .accessibilityIdentifier("session-mode")
    }
}

/// Where the panes of a session's page go: full width for one, side by side
/// (inset and apart, each framed) for both.
struct SessionPaneLayout: Equatable {
    var chat: CGRect
    var terminal: CGRect

    static let gap: CGFloat = Theme.Space.s
    static let minFraction = 0.25
    static let maxFraction = 0.75

    init(mode: SessionViewMode, size: CGSize, fraction: Double) {
        let full = CGRect(origin: .zero, size: size)
        guard mode == .split else {
            chat = full
            terminal = full
            return
        }
        let gap = Self.gap
        let height = max(size.height - 2 * gap, 0)
        let shared = max(size.width - 3 * gap, 0)
        let f = min(max(fraction, Self.minFraction), Self.maxFraction)
        let left = (shared * f).rounded()
        chat = CGRect(x: gap, y: gap, width: left, height: height)
        terminal = CGRect(x: 2 * gap + left, y: gap, width: shared - left, height: height)
    }
}

private struct SessionPageContent: View {
    @Bindable var store: CoreStore
    let session: SessionLine

    @AppStorage(SessionViewMode.key) private var storedMode: SessionViewMode = .chat
    /// The conversation's share of the width in Split.
    @AppStorage("sessionSplitFraction") private var splitFraction = 0.5
    /// The share while the divider is dragged, written when it is let go.
    @State private var dragFraction: Double?
    @State private var terminalActivated = false
    @State private var terminalController = EmbeddedTerminalController()
    /// The page's width: the prompt above the input card takes its margins.
    @State private var contentWidth: CGFloat = 0

    /// The session has a terminal to show: hosted, and running.
    private var terminalAvailable: Bool { session.hosted?.running == true }

    /// What the page shows: the mode chosen, while there is a terminal.
    private var mode: SessionViewMode { terminalAvailable ? storedMode : .chat }

    private var modeBinding: Binding<SessionViewMode> {
        Binding(get: { mode }, set: { storedMode = $0 })
    }

    var body: some View {
        ZStack(alignment: .topTrailing) {
            GeometryReader { geometry in
                let fraction = dragFraction ?? splitFraction
                let layout = SessionPaneLayout(mode: mode, size: geometry.size, fraction: fraction)
                // One tree for every mode: the panes move and resize, and
                // the terminal's view is never made again by a switch.
                ZStack(alignment: .topLeading) {
                    conversation
                        .background(Theme.surface)
                        .paneCard(mode == .split)
                        .frame(width: layout.chat.width, height: layout.chat.height)
                        .offset(x: layout.chat.minX, y: layout.chat.minY)
                        .opacity(mode == .terminal ? 0 : 1)
                        .allowsHitTesting(mode != .terminal)
                        .accessibilityHidden(mode == .terminal)

                    if let hosted = session.hosted, terminalActivated {
                        EmbeddedTerminalView(
                            controller: terminalController,
                            isActive: mode.showsTerminal,
                            onShowConversation: { storedMode = .chat },
                            onReconnect: { terminalController.reconnect(core: store.core, label: hosted.label) }
                        )
                        .paneCard(mode == .split)
                        .frame(width: layout.terminal.width, height: layout.terminal.height)
                        .offset(x: layout.terminal.minX, y: layout.terminal.minY)
                        .opacity(mode.showsTerminal ? 1 : 0)
                        .allowsHitTesting(mode.showsTerminal)
                        .accessibilityHidden(!mode.showsTerminal)
                    }

                    if mode == .split {
                        SplitHandle(width: geometry.size.width, fraction: fraction) { next, done in
                            if done {
                                splitFraction = next
                                dragFraction = nil
                            } else {
                                dragFraction = next
                            }
                        }
                        .frame(width: SessionPaneLayout.gap, height: layout.chat.height)
                        .offset(x: layout.chat.maxX, y: layout.chat.minY)
                    }
                }
                .frame(width: geometry.size.width, height: geometry.size.height, alignment: .topLeading)
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if mode == .terminal, store.place == .session(session.sessionId) {
                UnifiedBottomBar(store: store)
            }
        }
        .environment(\.mentionCommittee, session.committee)
        // The Session menu's keys while Senate is in the Dock; these
        // buttons' in the menu bar only.
        .background {
            if !store.showInDock {
                SessionKeys(store: store, session: session, mode: modeBinding, terminalAvailable: terminalAvailable)
            }
        }
        .toolbar {
            SessionToolbar(
                store: store,
                session: session,
                mode: modeBinding
            )
        }
        .onAppear { follow(mode) }
        .onChange(of: mode) { _, next in follow(next) }
        // The terminal alone is a browse page for the bottom editor: ⌘J
        // summons it, Esc gives the keyboard back to the terminal.
        .onChange(of: mode, initial: true) { _, next in
            if next == .terminal {
                store.input.terminalSession = session.sessionId
            } else if store.input.terminalSession == session.sessionId {
                store.input.terminalSession = nil
            }
        }
        .onChange(of: terminalAvailable) { _, available in
            if !available {
                terminalActivated = false
                terminalController.terminate()
            }
        }
        .onDisappear {
            terminalController.terminate()
            if store.input.terminalSession == session.sessionId { store.input.terminalSession = nil }
        }
    }

    /// The conversation and what waits in it; the window's bottom editor
    /// says things to the session.
    private var conversation: some View {
        let liveWork = store.timeline?.sessionId == session.sessionId && store.timeline?.working == true
        let isWorking = session.status == .working
            || (liveWork && (session.status == .idle || session.status == .unread))
        return VStack(spacing: 0) {
            SessionConversation(
                store: store,
                session: session,
                onOpenTerminal: terminalAvailable ? { storedMode = .terminal } : nil
            )
            .overlay(alignment: .bottom) {
                LinearGradient(
                    colors: [Theme.surface.opacity(0), Theme.surface],
                    startPoint: .top,
                    endPoint: .bottom
                )
                .frame(height: Theme.Space.xl)
                .allowsHitTesting(false)
                .accessibilityHidden(true)
            }
            // Reserved fixed-height status slot right above the composer so
            // users see working state without looking up to the title bar,
            // and the timeline never shifts or flickers when turns start/end.
            HStack(spacing: 6) {
                if isWorking {
                    WorkingRing()
                        .frame(width: 12, height: 12)
                    WorkingVerbText(seed: session.sessionId)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
                Spacer(minLength: 0)
            }
            .frame(height: 28)
            .frame(maxWidth: UnifiedBottomBar.maxWidth)
            .padding(.horizontal, UnifiedBottomBar.margin(width: contentWidth) + 6)
            .frame(maxWidth: .infinity)
            .accessibilityElement(children: .combine)
            .accessibilityHidden(!isWorking)
            if let hosted = session.hosted, hosted.promptSince != nil {
                // Edge to edge and curve for curve with the input card below.
                PromptBlock(store: store, session: hosted, tinted: true)
                    .frame(maxWidth: UnifiedBottomBar.maxWidth)
                    .padding(.horizontal, UnifiedBottomBar.margin(width: contentWidth))
                    .padding(.bottom, Theme.Space.s)
                    .frame(maxWidth: .infinity)
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if mode != .terminal, store.place == .session(session.sessionId) {
                UnifiedBottomBar(store: store)
            }
        }
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { contentWidth = $0 }
    }

    /// Start the terminal the first time a mode shows it (it then stays
    /// attached while the page is open), and give it the keyboard while it
    /// shows.
    private func follow(_ mode: SessionViewMode) {
        if mode.showsTerminal, let hosted = session.hosted {
            terminalActivated = true
            terminalController.ensureStarted(core: store.core, label: hosted.label)
            terminalController.setFocused(true)
        } else {
            terminalController.setFocused(false)
        }
    }
}

/// The session's keys as invisible buttons, for a menu-bar-only Senate,
/// which has no Session menu to carry them.
private struct SessionKeys: View {
    let store: CoreStore
    let session: SessionLine
    @Binding var mode: SessionViewMode
    let terminalAvailable: Bool

    var body: some View {
        ZStack {
            SessionModeItems(mode: $mode, enabled: store.state.online && terminalAvailable)
            if let h = session.hosted, store.state.online, !store.isBusy("session:\(h.label)") {
                if h.running {
                    Button(L("session.stop")) { Task { await store.pause(h) } }
                        .keyboardShortcut(SessionShortcut.stop)
                } else {
                    Button(L("session.resume")) { Task { await store.resumeAny(h) } }
                        .keyboardShortcut(SessionShortcut.resume)
                }
            }
            if let label = session.hosted?.label, Mentions.isAlias(label) {
                Button(L("copy.senator_alias")) { Mentions.copyText(label) }
                    .keyboardShortcut(SessionShortcut.copyAlias)
            }
        }
        .opacity(0)
        .frame(width: 0, height: 0)
        .accessibilityHidden(true)
    }
}

/// The handle between Split's panes: drag it to share the width.
private struct SplitHandle: View {
    let width: CGFloat
    let fraction: Double
    let changed: (Double, Bool) -> Void
    @State private var start: Double?
    @State private var hovered = false

    var body: some View {
        Capsule()
            .fill(hovered || start != nil ? Theme.onSurfaceVariant.opacity(0.5) : Theme.outline)
            .frame(width: 3, height: 36)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .contentShape(Rectangle())
            .onHover { hovered = $0 }
            .pointerStyle(.columnResize)
            .gesture(
                DragGesture(minimumDistance: 1, coordinateSpace: .global)
                    .onChanged { drag in
                        let from = start ?? fraction
                        if start == nil { start = from }
                        changed(clamp(from + drag.translation.width / max(width, 1)), false)
                    }
                    .onEnded { drag in
                        let from = start ?? fraction
                        start = nil
                        changed(clamp(from + drag.translation.width / max(width, 1)), true)
                    }
            )
            .accessibilityElement()
            .accessibilityLabel(L("session.split_handle"))
            .accessibilityValue(Text(verbatim: "\(Int((fraction * 100).rounded()))%"))
            .accessibilityAdjustableAction { direction in
                switch direction {
                case .increment: changed(clamp(fraction + 0.05), true)
                case .decrement: changed(clamp(fraction - 0.05), true)
                @unknown default: break
                }
            }
    }

    private func clamp(_ f: Double) -> Double {
        min(max(f, SessionPaneLayout.minFraction), SessionPaneLayout.maxFraction)
    }
}

/// Stop or Resume, as the hosted session's state allows: pill buttons in
/// the page's header, icons on its toolbar, items in the sidebar's menu.
/// Stop asks for a checkpoint first; Force Stop, which does not wait, is
/// only in menus. Resume picks up a paused session at its checkpoint and
/// restores a stopped one: one verb either way.
struct SessionActions: View {
    enum Style { case buttons, menu, toolbar }

    let store: CoreStore
    let hosted: HostedSession
    let style: Style
    @State private var optionHeld = false

    var body: some View {
        let h = hosted
        if h.running {
            if style == .toolbar {
                let forcing = optionHeld
                Button(role: forcing ? .destructive : nil) {
                    let force = NSEvent.modifierFlags.contains(.option)
                    Task {
                        if force {
                            await store.stop(h)
                        } else {
                            await store.pause(h)
                        }
                    }
                } label: {
                    Label(
                        forcing ? L("session.force_stop") : L("session.stop"),
                        systemImage: forcing ? "xmark.octagon.fill" : "stop.fill"
                    )
                    .foregroundStyle(forcing ? Color.red : Color.primary)
                }
                .help(forcing ? L("session.force_stop_help") : L("session.stop_help"))
                .onModifierKeysChanged(mask: .option) { _, new in
                    optionHeld = new.contains(.option)
                }
            } else {
                action(L("session.stop"), "stop.fill", help: L("session.stop_help")) { await store.pause(h) }
                if style == .menu {
                    action(L("session.force_stop"), "xmark.octagon.fill", help: L("session.force_stop_help"), danger: true) {
                        await store.stop(h)
                    }
                }
            }
        } else {
            action(L("session.resume"), "play.fill", help: L("session.resume_help"), filled: true, decisive: true) {
                await store.resumeAny(h)
            }
        }
    }

    @ViewBuilder
    private func action(
        _ title: String, _ symbol: String, help: String, filled: Bool = false, danger: Bool = false,
        decisive: Bool = false,
        _ run: @escaping () async -> Void
    ) -> some View {
        switch style {
        case .toolbar:
            // Every action is its icon, what it does in the tooltip; the
            // page's one decisive action (Resume) is tinted.
            if decisive {
                Button { Task { await run() } } label: { Label(title, systemImage: symbol) }
                    .buttonStyle(.borderedProminent)
                    .help(help)
            } else {
                Button { Task { await run() } } label: { Label(title, systemImage: symbol) }
                    .help(help)
            }
        case .buttons:
            Button(title) { Task { await run() } }
                .buttonStyle(.pill(danger ? .danger : filled ? .filled : .tonal))
                .help(help)
        case .menu:
            Button(role: danger ? .destructive : nil) { Task { await run() } } label: {
                Label(title, systemImage: symbol)
            }
            .help(help)
        }
    }
}

/// A session's status as one small mark, most urgent first: a prompt waits
/// (attention), a message for it is not getting through (an attention
/// ring), it works (a turning ring), it said something you have not read
/// (accent), idle, paused, stopped.
struct StatusMark: View {
    let status: SessionStatus
    @Environment(\.backgroundProminence) private var backgroundProminence

    var body: some View {
        let onAccent = backgroundProminence == .increased
        Group {
            switch status {
            case .needsYou:
                Circle().fill(onAccent ? Color.white : Theme.attention)
                    .frame(width: 8, height: 8)
                    .padding(2)
                    .overlay { Circle().stroke((onAccent ? Color.white : Theme.attention).opacity(0.35), lineWidth: 2) }
            case .notResponding:
                Circle().stroke(onAccent ? Color.white : Theme.attention, lineWidth: 1.6).frame(width: 8, height: 8)
            case .working:
                WorkingRing()
            case .unread:
                Circle().fill(onAccent ? Color.white : Theme.primary).frame(width: 8, height: 8)
            case .idle:
                Circle().fill((onAccent ? Color.white : Theme.onSurfaceVariant).opacity(0.45)).frame(width: 7, height: 7)
            case .paused:
                Image(systemName: "pause.fill")
                    .font(.system(size: 8, weight: .bold))
                    .foregroundStyle(.secondary)
            case .stopped:
                Circle().stroke((onAccent ? Color.white : Theme.onSurfaceVariant).opacity(0.6), lineWidth: 1.2).frame(width: 7, height: 7)
            }
        }
        .frame(width: 12, height: 12)
        .accessibilityLabel(status.label)
    }
}

extension SessionStatus {
    var label: String {
        switch self {
        case .needsYou: L("status.needs_you")
        case .notResponding: L("status.not_responding")
        case .working: L("status.working")
        case .unread: L("status.unread")
        case .idle: L("status.idle")
        case .paused: L("status.paused")
        case .stopped: L("status.stopped")
        }
    }

    var tint: Color {
        switch self {
        case .needsYou, .notResponding: Theme.attention
        case .working, .unread: Theme.primary
        case .idle, .paused, .stopped: Theme.onSurfaceVariant
        }
    }
}

/// A quiet ring that turns while a session works.
private struct WorkingRing: View {
    var body: some View {
        TimelineView(.animation) { context in
            let angle = (context.date.timeIntervalSinceReferenceDate / 1.1)
                .truncatingRemainder(dividingBy: 1) * 360
            Circle()
                .trim(from: 0, to: 0.72)
                .stroke(Theme.primary, style: StrokeStyle(lineWidth: 1.6, lineCap: .round))
                .frame(width: 9, height: 9)
                .rotationEffect(.degrees(angle))
        }
    }
}

/// A session's one leading mark: its runtime glyph, carrying its status.
/// Needs you: the glyph in the attention colour with a dot at its corner.
/// Working: the glyph's own frame carries the progress, a segment of its
/// outline travelling round it (WorkingRuntimeMark). Unread: an accent dot
/// at its corner.
/// Idle: the glyph as it is. Paused: dimmed, with a pause badge. Stopped:
/// faint. The names after it line up in one column.
struct SessionMark: View {
    let runtime: String
    let status: SessionStatus
    /// Its square; the glyph inside keeps its 14-in-20 proportion.
    var size: CGFloat = 20
    @Environment(\.backgroundProminence) private var backgroundProminence
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let glyph = size * 14 / 20
        let onAccent = backgroundProminence == .increased
        let isWorking = status == .working
        ZStack {
            RuntimeMark(runtime: runtime, tint: onAccent ? .white : status.tint, side: glyph)
                .opacity(isWorking ? 0 : 1)
            if isWorking {
                WorkingRuntimeMark(runtime: runtime, side: glyph)
                    .transition(.opacity)
            }
        }
        .opacity(status == .stopped ? 0.4 : status == .paused ? 0.6 : 1)
        .frame(width: size, height: size)
        .overlay(alignment: .topTrailing) {
            badge(onAccent: onAccent)
                .offset(x: 2, y: -1)
                .transition(.scale(scale: 0.6).combined(with: .opacity))
        }
        .animation(reduceMotion ? nil : .easeInOut(duration: 0.32), value: status)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(runtime), \(status.label)")
    }

    @ViewBuilder private func badge(onAccent: Bool) -> some View {
        switch status {
        case .needsYou, .notResponding: dot(onAccent ? .white : Theme.attention, onAccent: onAccent)
        case .unread: dot(onAccent ? .white : Theme.primary, onAccent: onAccent)
        case .paused:
            Image(systemName: "pause.fill")
                .font(.system(size: 5, weight: .black))
                .foregroundStyle(onAccent ? Color.accentColor : Theme.sidebar)
                .frame(width: 9, height: 9)
                .background(onAccent ? Color.white : Theme.onSurfaceVariant, in: Circle())
                .overlay { Circle().stroke(onAccent ? Color.accentColor : Theme.sidebar, lineWidth: 1.5) }
        case .working, .idle, .stopped: EmptyView()
        }
    }

    private func dot(_ color: Color, onAccent: Bool) -> some View {
        Circle().fill(color)
            .frame(width: 7, height: 7)
            .overlay { Circle().stroke(onAccent ? Color.accentColor : Theme.sidebar, lineWidth: 1.5) }
    }
}

/// The runtime a session runs, as a small glyph in the text's colour
/// (`RuntimeClaude`, `RuntimeCodex`, `RuntimeAgy`, else a terminal); its
/// name is in the tooltip. One asset per runtime, so a real mark can
/// replace a glyph by swapping its file (Assets.xcassets/RUNTIME-ICONS.md).
struct RuntimeMark: View {
    let runtime: String
    var tint: Color = Theme.onSurfaceVariant
    var side: CGFloat = 14

    var body: some View {
        Image(Self.asset(runtime))
            .renderingMode(.template)
            .resizable()
            .interpolation(.high)
            .frame(width: side, height: side)
            .foregroundStyle(tint)
            .help(runtime)
            .accessibilityLabel(runtime)
    }

    static func asset(_ runtime: String) -> String {
        switch runtime {
        case "claude": "RuntimeClaude"
        case "codex": "RuntimeCodex"
        case "agy": "RuntimeAgy"
        default: "RuntimeTerminal"
        }
    }
}

// MARK: - The conversation

/// The conversation: the window's one web page (`ConversationPage`), shown for
/// this session, filling the full vertical height cleanly.
private struct SessionConversation: View {
    @Bindable var store: CoreStore
    let session: SessionLine
    var onOpenTerminal: (() -> Void)?

    var body: some View {
        let t = store.timeline.flatMap { $0.sessionId == session.sessionId ? $0 : nil }
        VStack(spacing: 0) {
            if let t, !t.loading, !t.available || !session.readable {
                Nothing(
                    text: t.unavailable ?? L("session.unreadable"),
                    hosted: session.hosted,
                    store: store,
                    onOpenTerminal: onOpenTerminal
                )
                .frame(maxWidth: Theme.readingWidth)
                .padding(Theme.Space.xl)
                Spacer()
            } else {
                ConversationPane(store: store, source: .session(session.sessionId))
            }
        }
    }
}

/// Why there is nothing to read, and the way to see it anyway.
struct Nothing: View {
    let text: String
    let hosted: HostedSession?
    let store: CoreStore
    var onOpenTerminal: (() -> Void)? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            Text(verbatim: text)
                .font(Theme.Fonts.text)
                .foregroundStyle(Theme.onSurfaceVariant)
                .fixedSize(horizontal: false, vertical: true)
            if let hosted {
                HStack(spacing: Theme.Space.s) {
                    if let onOpenTerminal {
                        Button(L("sessions.attach"), action: onOpenTerminal)
                            .buttonStyle(.pill(.filled))
                    } else {
                        Button(L("sessions.attach")) { store.attach(hosted) }
                            .buttonStyle(.pill(.filled))
                    }
                }
            }
        }
        .card()
    }
}

/// Compact session toolbar: mark, short name and inline chips on the
/// leading edge; on the trailing edge the Chat | Split | Terminal segmented
/// control on its own, then lifecycle actions and the ⋯ menu. The menus
/// show the session's keys.
struct SessionToolbar: ToolbarContent {
    let store: CoreStore
    let session: SessionLine
    @Binding var mode: SessionViewMode

    var body: some ToolbarContent {
        let s = session
        let liveWork = store.timeline?.sessionId == s.sessionId && store.timeline?.working == true
        let status = liveWork && (s.status == .idle || s.status == .unread) ? SessionStatus.working : s.status
        ToolbarItem(placement: .navigation) {
            HStack(spacing: Theme.Space.s) {
                SessionMark(runtime: s.runtime, status: status, size: 28)
                VStack(alignment: .leading, spacing: 1) {
                    SenatorName(name: SessionPage.shortName(for: s), id: Mentions.id(s.mention))
                        .font(.headline)
                        .lineLimit(1)
                    HStack(spacing: 4) {
                        if let committee = s.committee {
                            Button {
                                store.place = .committee(committee)
                            } label: {
                                Text(verbatim: committee)
                                    .lineLimit(1)
                            }
                            .buttonStyle(.plain)
                            .help(L("committees.open", committee))
                            Text(verbatim: "·")
                        }
                        if s.chair {
                            Text(L("committees.chair"))
                            Text(verbatim: "·")
                        }
                        if status == .working {
                            WorkingVerbText(seed: s.sessionId)
                                .lineLimit(1)
                        } else {
                            Text(verbatim: status == s.status ? s.statusLabel : status.label)
                                .lineLimit(1)
                        }
                        if s.hosted == nil {
                            Text(verbatim: "·")
                            Text(L("session.yours"))
                        }
                    }
                    .font(.caption)
                    .foregroundStyle(Theme.onSurfaceVariant)
                }
            }
            .padding(.horizontal, Theme.Space.xs)
        }
        .sharedBackgroundVisibility(.hidden)
        ToolbarSpacer(.flexible)
        if let h = s.hosted {
            // Chat | Split | Terminal, a segmented control on its own: the
            // ⌃⌘1–3 keys are the Session menu's and the page's.
            ToolbarItem(placement: .primaryAction) {
                SessionModePicker(mode: $mode, enabled: store.state.online && h.running)
            }
            ToolbarSpacer(.fixed)
        }
        ToolbarItemGroup(placement: .primaryAction) {
            if let h = s.hosted {
                if store.isBusy("session:\(h.label)") { ProgressView().controlSize(.small) }
                SessionActions(store: store, hosted: h, style: .toolbar)
                    .disabled(store.isBusy("session:\(h.label)") || !store.state.online)
            }
            Menu {
                // Stop / Resume is already on the toolbar beside ⋯ (with
                // Option-click for Force Stop); only non-toolbar actions live here.
                if let h = s.hosted, h.running {
                    let disabled = store.isBusy("session:\(h.label)") || !store.state.online
                    Button(role: .destructive) { Task { await store.stop(h) } } label: {
                        Label(L("session.force_stop"), systemImage: "xmark.octagon.fill")
                    }
                    .help(L("session.force_stop_help"))
                    .disabled(disabled)
                    Divider()
                }
                if let label = s.hosted?.label, Mentions.isAlias(label) {
                    Button { Mentions.copyText(label) } label: {
                        Label(L("copy.senator_alias"), systemImage: "at")
                    }
                    .keyboardShortcut(SessionShortcut.copyAlias)
                }
                Button { Mentions.copyText(Mentions.id(s.mention)) } label: {
                    Label(L("copy.senator_id"), systemImage: "person.text.rectangle")
                }
                Button { Mentions.copyText(s.sessionId) } label: {
                    Label(L("copy.session_id"), systemImage: "doc.on.doc")
                }
            } label: {
                Label(L("thread.more"), systemImage: "ellipsis")
            }
            .menuIndicator(.hidden)
        }
    }
}
