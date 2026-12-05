import SwiftUI
import SenateCore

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
    @State private var showSummary = false
    @State private var terminalController = EmbeddedTerminalController()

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

            if showSummary {
                SessionSummaryPanel(session: session, isPresented: $showSummary)
            }
        }
        .environment(\.mentionCommittee, session.committee)
        .toolbar {
            SessionToolbar(
                store: store,
                session: session,
                mode: modeBinding,
                showSummary: $showSummary
            )
        }
        .onAppear { follow(mode) }
        .onChange(of: mode) { _, next in follow(next) }
        .onChange(of: terminalAvailable) { _, available in
            if !available {
                terminalActivated = false
                terminalController.terminate()
            }
        }
        .onDisappear {
            terminalController.terminate()
        }
    }

    /// The conversation, what waits in it, and the composer.
    private var conversation: some View {
        VStack(spacing: 0) {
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
            if let hosted = session.hosted, hosted.promptSince != nil {
                PromptBlock(store: store, session: hosted, tinted: true)
                    .frame(maxWidth: Theme.composerWidth - 2 * Theme.Space.s)
                    .padding(.horizontal, Theme.Space.l)
                    .padding(.bottom, Theme.Space.xs)
                    .frame(maxWidth: .infinity)
            }
            if session.committee != nil {
                MessageComposer(
                    text: Binding(
                        get: { store.sessionDrafts[session.sessionId] ?? "" },
                        set: { store.sessionDrafts[session.sessionId] = $0.isEmpty ? nil : $0 }
                    ),
                    label: L("session.say"),
                    placeholder: L("session.say_placeholder", SessionPage.shortName(for: session)),
                    hint: L("session.saying_as", store.state.person ?? "?", session.committee ?? ""),
                    attachments: Binding(
                        get: { store.sessionAttachments[session.sessionId] ?? [] },
                        set: { store.sessionAttachments[session.sessionId] = $0.isEmpty ? nil : $0 }
                    ),
                    refused: { store.actionError = $0 },
                    busy: store.isBusy("say:\(session.sessionId)"),
                    online: store.state.online
                ) {
                    Task { await store.say(to: session) }
                }
            }
        }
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

/// Floating top-trailing summary card for lower-frequency session metadata.
private struct SessionSummaryPanel: View {
    let session: SessionLine
    @Binding var isPresented: Bool

    var body: some View {
        FloatingSummaryPanel(
            title: LFallback("summary.session_title", "Session"),
            isPresented: $isPresented
        ) {
            if let warning = session.hosted?.hostWarning {
                HStack(alignment: .top, spacing: Theme.Space.s) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(Theme.attention)
                        .font(.system(size: 13))
                    Text(verbatim: warning)
                        .font(Theme.Fonts.row)
                        .foregroundStyle(Theme.attention)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(Theme.Space.s)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Theme.attentionContainer, in: RoundedRectangle(cornerRadius: Theme.Radius.code))
                .help(L("session.outdated_restart_help"))
            }

            if let title = session.title {
                SummaryRow(label: LFallback("summary.session_title", "Session")) {
                    Text(verbatim: title)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
            }

            let runtimeModel = [session.runtime, session.model].compactMap { $0 }.joined(separator: " · ")
            SummaryRow(label: LFallback("summary.runtime_model", "Runtime")) {
                Text(verbatim: runtimeModel)
                    .textSelection(.enabled)
            }

            SummaryCopyRow(
                label: LFallback("summary.directory", "Directory"),
                value: session.dir,
                monospaced: true,
                truncateMiddle: true
            )

            if let branch = session.branch {
                SummaryRow(label: LFallback("summary.branch", "Branch")) {
                    Label(branch, systemImage: "arrow.triangle.branch")
                        .labelStyle(.titleAndIcon)
                        .font(Theme.Fonts.code)
                        .textSelection(.enabled)
                }
            }

            SummaryRow(label: LFallback("summary.last_activity", "Last activity")) {
                TimedMention(date: session.lastActivity) { L("session.active_ago", $0) }
            }

            SummaryCopyRow(
                label: LFallback("summary.session_id", "Session ID"),
                value: session.sessionId,
                monospaced: true,
                truncateMiddle: true
            )
        }
    }
}

/// Stop, Pause, Resume or Restore, as the hosted session's state allows:
/// pill buttons in the page's header, items in the sidebar's menu.
struct SessionActions: View {
    enum Style { case buttons, menu, toolbar }

    let store: CoreStore
    let hosted: HostedSession
    let style: Style

    var body: some View {
        let h = hosted
        if h.running {
            action(L("session.pause"), "pause", help: L("session.pause_help")) { await store.pause(h) }
            // On the toolbar, Stop sits in the session's menu, not as a button.
            if style != .toolbar {
                action(L("sessions.stop"), "stop", help: L("sessions.stop_help"), danger: true) { await store.stop(h) }
            }
        } else if h.paused {
            action(L("sessions.resume"), "play", help: L("sessions.resume_help"), filled: true) { await store.resume(h) }
        } else {
            action(L("sessions.restore"), "arrow.counterclockwise", help: L("sessions.restore_help"), filled: true, decisive: true) {
                await store.restore(h)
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
            // Every action is its icon, its title in the tooltip; the
            // page's one decisive action (Restore) is tinted.
            if decisive {
                Button { Task { await run() } } label: { Label(title, systemImage: symbol) }
                    .buttonStyle(.borderedProminent)
                    .help(title)
            } else {
                Button { Task { await run() } } label: { Label(title, systemImage: symbol) }
                    .help(title)
            }
        case .buttons:
            Button(title) { Task { await run() } }
                .buttonStyle(.pill(danger ? .danger : filled ? .filled : .tonal))
                .help(help)
        case .menu:
            Button(title, role: danger ? .destructive : nil) { Task { await run() } }
        }
    }
}

/// A session's status as one small mark, most urgent first: a prompt waits
/// (attention), a message for it is not getting through (an attention
/// ring), it works (a turning ring), it said something you have not read
/// (accent), idle, paused, stopped.
struct StatusMark: View {
    let status: SessionStatus

    var body: some View {
        Group {
            switch status {
            case .needsYou:
                Circle().fill(Theme.attention)
                    .frame(width: 8, height: 8)
                    .padding(2)
                    .overlay { Circle().stroke(Theme.attention.opacity(0.35), lineWidth: 2) }
            case .notResponding:
                Circle().stroke(Theme.attention, lineWidth: 1.6).frame(width: 8, height: 8)
            case .working:
                WorkingRing()
            case .unread:
                Circle().fill(Theme.primary).frame(width: 8, height: 8)
            case .idle:
                Circle().fill(Theme.onSurfaceVariant.opacity(0.45)).frame(width: 7, height: 7)
            case .paused:
                Image(systemName: "pause.fill")
                    .font(.system(size: 8, weight: .bold))
                    .foregroundStyle(Theme.onSurfaceVariant)
            case .stopped:
                Circle().stroke(Theme.onSurfaceVariant.opacity(0.6), lineWidth: 1.2).frame(width: 7, height: 7)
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
}

/// A quiet ring that turns while a session works.
private struct WorkingRing: View {
    @State private var turning = false

    var body: some View {
        Circle()
            .trim(from: 0, to: 0.72)
            .stroke(Theme.primary, style: StrokeStyle(lineWidth: 1.6, lineCap: .round))
            .frame(width: 9, height: 9)
            .rotationEffect(.degrees(turning ? 360 : 0))
            .animation(.linear(duration: 1.1).repeatForever(autoreverses: false), value: turning)
            .onAppear { turning = true }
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

    var body: some View {
        Group {
            if status == .working {
                WorkingRuntimeMark(runtime: runtime)
            } else {
                RuntimeMark(runtime: runtime, tint: tint)
            }
        }
            .opacity(status == .stopped ? 0.4 : status == .paused ? 0.6 : 1)
            .frame(width: 20, height: 20)
            .overlay(alignment: .topTrailing) { badge.offset(x: 2, y: -1) }
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("\(runtime), \(status.label)")
    }

    private var tint: Color {
        switch status {
        case .needsYou, .notResponding: Theme.attention
        case .working, .unread: Theme.primary
        case .idle, .paused, .stopped: Theme.onSurfaceVariant
        }
    }

    @ViewBuilder private var badge: some View {
        switch status {
        case .needsYou, .notResponding: dot(Theme.attention)
        case .unread: dot(Theme.primary)
        case .paused:
            Image(systemName: "pause.fill")
                .font(.system(size: 5, weight: .black))
                .foregroundStyle(Theme.sidebar)
                .frame(width: 9, height: 9)
                .background(Theme.onSurfaceVariant, in: Circle())
                .overlay { Circle().stroke(Theme.sidebar, lineWidth: 1.5) }
        case .working, .idle, .stopped: EmptyView()
        }
    }

    private func dot(_ color: Color) -> some View {
        Circle().fill(color)
            .frame(width: 7, height: 7)
            .overlay { Circle().stroke(Theme.sidebar, lineWidth: 1.5) }
    }
}

/// The runtime a session runs, as a small glyph in the text's colour
/// (`RuntimeClaude`, `RuntimeCodex`, `RuntimeAgy`, else a terminal); its
/// name is in the tooltip. One asset per runtime, so a real mark can
/// replace a glyph by swapping its file (Assets.xcassets/RUNTIME-ICONS.md).
struct RuntimeMark: View {
    let runtime: String
    var tint: Color = Theme.onSurfaceVariant

    var body: some View {
        Image(Self.asset(runtime))
            .renderingMode(.template)
            .resizable()
            .interpolation(.high)
            .frame(width: 14, height: 14)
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

/// Compact session toolbar: Chat | Split | Terminal (hosted), mark, short
/// name, inline chips on the leading edge; lifecycle actions, menu, and
/// info summary toggle on the trailing edge.
struct SessionToolbar: ToolbarContent {
    let store: CoreStore
    let session: SessionLine
    @Binding var mode: SessionViewMode
    @Binding var showSummary: Bool

    var body: some ToolbarContent {
        let s = session
        ToolbarItem(placement: .navigation) {
            HStack(spacing: Theme.Space.s) {
                if s.hosted != nil {
                    Picker(L("session.mode"), selection: $mode) {
                        ForEach(SessionViewMode.allCases) { m in
                            Label(m.title, systemImage: m.symbol)
                                .help(m.title)
                                .tag(m)
                        }
                    }
                    .pickerStyle(.segmented)
                    .labelStyle(.iconOnly)
                    .labelsHidden()
                    .fixedSize()
                    .help(L("session.mode_help"))
                    .disabled(!store.state.online || s.hosted?.running != true)
                    .accessibilityIdentifier("session-mode")
                }
                SessionMark(runtime: s.runtime, status: s.status)
                VStack(alignment: .leading, spacing: 0) {
                    SenatorName(name: SessionPage.shortName(for: s), id: Mentions.id(s.mention))
                        .font(.headline)
                        .lineLimit(1)
                    Text(verbatim: s.statusLabel)
                        .font(.caption)
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
                HStack(spacing: Theme.Space.xs) {
                    if let committee = s.committee {
                        Button {
                            store.place = .committee(committee)
                        } label: {
                            Chip(text: committee)
                        }
                        .buttonStyle(.plain)
                        .help(L("committees.open", committee))
                    }
                    if s.chair {
                        Chip(text: L("committees.chair"), tone: .accent)
                    }
                    if s.hosted?.attached == true {
                        Chip(text: L("sessions.attached"), tone: .accent)
                    } else if s.hosted == nil {
                        Chip(text: L("session.yours"))
                    }
                }
            }
            .padding(.horizontal, Theme.Space.xs)
        }
        .sharedBackgroundVisibility(.hidden)
        ToolbarSpacer(.flexible)
        if let h = s.hosted {
            ToolbarItemGroup(placement: .primaryAction) {
                if store.isBusy("session:\(h.label)") { ProgressView().controlSize(.small) }
                SessionActions(store: store, hosted: h, style: .toolbar)
                    .disabled(store.isBusy("session:\(h.label)") || !store.state.online)
            }
        }
        ToolbarItemGroup(placement: .primaryAction) {
            Menu {
                if let h = s.hosted {
                    if h.running {
                        Button(role: .destructive) { Task { await store.stop(h) } } label: {
                            Label(L("sessions.stop"), systemImage: "stop")
                        }
                        .disabled(store.isBusy("session:\(h.label)") || !store.state.online)
                    }
                    Button { store.attach(h) } label: {
                        Label(
                            LFallback("session.open_in_terminal", "Open in Terminal.app"),
                            systemImage: "apple.terminal"
                        )
                    }
                    .disabled(!store.state.online)
                    Divider()
                }
                CopySenator(label: s.hosted?.label, mention: s.mention)
                Button(L("copy.session_id")) { Mentions.copyText(s.sessionId) }
            } label: {
                Label(L("thread.more"), systemImage: "ellipsis")
            }
            .menuIndicator(.hidden)

            SummaryToggleButton(
                isPresented: $showSummary,
                hasAttention: s.hosted?.hostWarning != nil
            )
        }
    }
}
