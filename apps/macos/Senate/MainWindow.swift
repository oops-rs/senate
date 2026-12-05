import SwiftUI
import SenateCore

/// The window: a sidebar with Inbox, Approvals and each committee's
/// sessions on this machine, and beside it what is chosen. Nothing sits
/// above the content but what it needs at its top right.
struct MainWindow: View {
    @Bindable var store: CoreStore

    var body: some View {
        NavigationSplitView {
            Sidebar(store: store)
                .navigationSplitViewColumnWidth(min: 220, ideal: Theme.sidebarWidth, max: 340)
        } detail: {
            // One stack for every page: a link inside a page pushes, the
            // sidebar starts it again, and the system draws Back.
            NavigationStack(path: $store.path) {
                framed(store.root)
                    .navigationDestination(for: CoreStore.Place.self) { framed($0) }
            }
            // Wide enough that nothing in it wraps into a tall column.
            .frame(minWidth: 440, maxWidth: .infinity, maxHeight: .infinity)
            .safeAreaInset(edge: .top, spacing: 0) {
                VStack(spacing: 0) {
                    if store.state.online && store.state.unsafeIgnoreExecutionAuth {
                        UnsafeModeBanner {
                            Task { _ = await store.setUnsafeIgnoreExecutionAuth(false) }
                        }
                    }
                    if store.state.online, let error = store.shownError {
                        ErrorBanner(message: error) { store.actionError = nil }
                    }
                }
            }
            .toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
        }
        // The inspector, at the window's right as Xcode's: what the centre
        // shows in context, and what waits on you (⌥⌘I). On the split view,
        // not inside the detail column: there it stops the column's stack
        // from showing pages pushed on it.
        .inspector(isPresented: $store.inspectorShown) {
            InspectorPanel(store: store)
                .inspectorColumnWidth(min: 260, ideal: 320, max: 460)
        }
        .background { Shortcuts(store: store) }
        // The Quick Jump palette (⌘K), over the whole window.
        .overlay(alignment: .top) {
            if store.quickJumpShown {
                ZStack(alignment: .top) {
                    Color.black.opacity(0.08)
                        .ignoresSafeArea()
                        .contentShape(Rectangle())
                        .onTapGesture { store.quickJumpShown = false }
                        .accessibilityHidden(true)
                    QuickJumpView(store: store)
                        .padding(.top, 72)
                }
            }
        }
    }

    /// A page with what every page has: the window's ground, and its name
    /// for Mission Control and VoiceOver (not drawn).
    private func framed(_ place: CoreStore.Place) -> some View {
        page(place)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Theme.surface.ignoresSafeArea())
            .navigationTitle(title(place))
            .toolbar(removing: .title)
            .toolbar { WorkbenchToolbar(store: store) }
    }

    /// The window's name, for Mission Control and VoiceOver; it is not drawn.
    private func title(_ place: CoreStore.Place) -> String {
        switch place {
        case let .thread(key):
            if let row = store.row(key) { return Mentions.shared.plain(row.title, committee: row.committee) }
        case let .session(id):
            if let s = store.session(id) { return s.displayName }
        case let .committee(name):
            return name.isEmpty ? L("sidebar.no_committee") : name
        case let .conference(id):
            return store.state.conferences.first(where: { $0.id == id })?.topic ?? L("tab.conferences")
        case .section(.senates):
            return store.state.person ?? Section.senates.title
        case let .section(section):
            return section.title
        case .secretary:
            return L("secretary.title")
        case let .scene(id):
            return store.scenes.scene(id)?.displayName ?? L("scenes.title")
        case .scenes:
            return L("scenes.title")
        case let .threads(committee):
            return committee
        case let .past(id):
            return store.history.row(id)?.name ?? L("tab.history")
        case let .desk(item):
            return DeskEntryDetail.title(item)
        case .unavailable:
            return L("link.unavailable")
        case let .confirmSenate(other, _):
            return other.title
        case .item:
            break
        }
        return Section.inbox.title
    }

    private typealias Section = CoreStore.Section

    /// A page of the window, for the stack's root or a page pushed on it.
    @ViewBuilder private func page(_ place: CoreStore.Place) -> some View {
        if let problem = store.setupError {
            SetupProblemView(store: store, message: problem)
        } else if !store.state.online {
            OfflineView(store: store)
        } else {
            switch place {
            case let .thread(key):
                if let row = store.row(key) {
                    ThreadPage(store: store, row: row)
                } else if let error = store.threadError {
                    EmptyState(text: L("inbox.thread_failed"), detail: error)
                } else {
                    ProgressView().controlSize(.small)
                }
            case let .session(id):
                if let session = store.session(id) {
                    SessionPage(store: store, session: session)
                } else {
                    EmptyState(text: L("session.gone"))
                }
            case let .committee(name): CommitteePage(store: store, name: name)
            case .secretary: SecretaryPage(store: store)
            case let .scene(id):
                if let scene = store.scenes.scene(id) {
                    ScenePage(store: store, scene: scene).id(scene.id)
                } else {
                    EmptyState(text: L("scenes.gone"))
                }
            case .scenes: ScenesView(store: store)
            case let .threads(committee): CommitteeThreadsPage(store: store, committee: committee)
            case .section(.history): HistoryView(store: store)
            case let .past(id): PastSessionPage(store: store, sessionId: id)
            case .item, .section(.inbox): InboxView(store: store)
            case .section(.commissions): InboxView(store: store, initialFilter: .commissions)
            case .section(.conferences): ConferencesView(store: store)
            case let .conference(id): ConferenceRoomView(store: store, id: id).id(id)
            case .section(.approvals): InboxView(store: store, initialFilter: .approvals)
            case let .desk(item): DeskEntryDetail(store: store, item: item).id(item.id)
            case .section(.senates): SenatesView(store: store)
            case .unavailable: EmptyState(text: L("link.unavailable"), detail: L("link.unavailable_detail"))
            case let .confirmSenate(other, link): SenateSwitchPage(store: store, other: other, link: link)
            }
        }
    }
}

/// Quick Jump and the inspector's toggle, at every page's top right after
/// the page's own buttons.
private struct WorkbenchToolbar: ToolbarContent {
    let store: CoreStore

    var body: some ToolbarContent {
        ToolbarItemGroup(placement: .primaryAction) {
            Button {
                store.quickJumpShown.toggle()
            } label: {
                Label(L("quickjump.title"), systemImage: "command")
            }
            .help(L("quickjump.help"))
            Button {
                store.inspectorShown.toggle()
            } label: {
                Label(L("inspector.toggle"), systemImage: "sidebar.right")
            }
            .help(L("inspector.toggle_help"))
        }
    }
}

/// ⌘1 Inbox, ⌘2 Secretary, ⌘3 Committees; ⌘K Quick Jump; ⌥⌘I the
/// inspector; ⌘⌥↑ and ⌘⌥↓ move between sessions;
/// ⌘R reads everything again, or tries the daemon now while it cannot be reached.
/// (⌘, is the store's: SwiftUI keeps that key for the Settings scene's own
/// menu item, which a menu-bar-only app has no menu bar to reach.)
/// Invisible buttons: the app has no menu bar of its own (it lives in the
/// status item).
private struct Shortcuts: View {
    let store: CoreStore

    var body: some View {
        ZStack {
            // ⌘1 Inbox, ⌘2 Secretary, ⌘3 Committees, ⌘R: the View menu's
            // while Senate is in the Dock; these buttons' in the menu bar only.
            if !store.showInDock {
                Button(CoreStore.Section.inbox.title) { store.select(.section(.inbox)) }
                    .keyboardShortcut("1", modifiers: .command)
                Button(L("sidebar.secretary")) { store.select(.secretary) }
                    .keyboardShortcut("2", modifiers: .command)
                Button(L("sidebar.committees")) { store.focusCommittees() }
                    .keyboardShortcut("3", modifiers: .command)
                Button(L("nav.back")) { store.back() }
                    .keyboardShortcut("[")
                    .disabled(!store.canGoBack)
                Button(L("toolbar.refresh")) {
                    if store.state.online { store.refresh() } else { store.reconnect() }
                }
                .keyboardShortcut("r")
            }
            // ⌘K and ⌥⌘I: the View menu's while Senate is in the Dock.
            if !store.showInDock {
                Button(L("quickjump.title")) { store.quickJumpShown.toggle() }
                    .keyboardShortcut("k")
                Button(L("inspector.toggle")) { store.inspectorShown.toggle() }
                    .keyboardShortcut("i", modifiers: [.command, .option])
            }
            Button(L("sidebar.previous_session")) { store.moveSidebarSession(-1) }
                .keyboardShortcut(.upArrow, modifiers: [.command, .option])
            Button(L("sidebar.next_session")) { store.moveSidebarSession(1) }
                .keyboardShortcut(.downArrow, modifiers: [.command, .option])
        }
        .opacity(0)
        .frame(width: 0, height: 0)
        .accessibilityHidden(true)
    }
}

/// The sidebar: the app's name, Inbox and Approvals, then one folding
/// group per committee with this machine's sessions on it (searched here),
/// and who you are at its foot.
private struct Sidebar: View {
    @Bindable var store: CoreStore
    @State private var searching = false
    /// The committees as the list shows them: the store's, caught up with
    /// at most one committee gaining rows per turn of the run loop. Rows
    /// inserted under more than one item of the outline in one update
    /// make AppKit re-enter its row-height bookkeeping ("reentrant
    /// operation in its NSTableView delegate"); one at a time it does not.
    @State private var shown: [SessionGroup] = []
    /// The committees shown open (by id), caught up the same way: opening
    /// one inserts its rows.
    @State private var opened: Set<String> = []
    /// The committee a session is being started on (its header's `+`).
    @State private var spawnTarget: SpawnTarget?
    @FocusState private var searchFocused: Bool
    @FocusState private var listFocused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: Theme.Space.s) {
                // The chamber mark, no tile: its seats in the title's colour
                // (rows fading), the Speaker's seat in the icon's amber; as
                // tall as the title's capitals, so the two read as one.
                ZStack {
                    Image("SenateMark")
                        .renderingMode(.template)
                        .resizable()
                        .foregroundStyle(Theme.onSurface)
                    Image("SenateMarkSpeaker")
                        .resizable()
                }
                .aspectRatio(contentMode: .fit)
                .frame(height: 13)
                .accessibilityHidden(true)
                Text(verbatim: "Senate")
                    .font(.system(size: 18, weight: .medium))
                    .foregroundStyle(Theme.onSurface)
            }
            .padding(.horizontal, Theme.Space.l)
            .padding(.top, Theme.Space.xs)
            .padding(.bottom, Theme.Space.m)
            if searching {
                searchField
            }
            // What waits on you, while anything does (nothing at all when
            // nothing waits). Above the list, not in it: rows coming and
            // going there would change the outline beside the committees'
            // staged rows (see `shown`).
            NeedsYouPanel(store: store)
            list
        }
        .background(Theme.sidebar)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            // On the sidebar's tone, so a long list scrolls under it unseen.
            AccountRow(store: store)
                .background(Theme.sidebar)
        }
        .toolbar {
            ToolbarItem {
                Button {
                    if searching { closeSearch() } else { openSearch() }
                } label: {
                    Label(L("sidebar.search"), systemImage: "magnifyingglass")
                }
                .help(L("sidebar.search"))
                // The View menu's Find while in the Dock.
                .keyboardShortcut(store.showInDock ? nil : KeyboardShortcut("f"))
            }
        }
        .sheet(item: $spawnTarget) { target in
            SpawnSessionSheet(store: store, target: target)
        }
        .onChange(of: store.searchRequests) { openSearch() }
        .onChange(of: store.committeeFocusRequests) { listFocused = true }
    }

    private var list: some View {
        List(selection: place) {
            Section {
                // 1. Inbox (⌘1): merged Inbox + Approvals + Commissions.
                let inboxCount = store.state.online ? store.count(.inbox) : 0
                FixedRow(title: CoreStore.Section.inbox.title, count: inboxCount > 0 ? inboxCount : nil) {
                    FixedSymbol(name: CoreStore.Section.inbox.symbol)
                }
                .tag(CoreStore.Place.section(.inbox))
                // 2. Secretary (⌘2): the machine's default secretary.
                SecretaryRow(store: store)
                    .tag(CoreStore.Place.secretary)
                // 3. Installed scenes (Town, etc.); with none, one quiet row to Scenes.
                ForEach(store.scenes.scenes) { scene in
                    FixedRow(title: scene.displayName) { FixedSymbol(name: "square.stack.3d.up") }
                        .tag(CoreStore.Place.scene(scene.id))
                        .contextMenu {
                            Button(L("scenes.manage")) { store.select(.scenes) }
                        }
                }
                if store.scenes.scenes.isEmpty {
                    FixedRow(title: L("scenes.title")) { FixedSymbol(name: "square.stack.3d.up") }
                        .tag(CoreStore.Place.scenes)
                }
            }
            // Offline, nothing is known: say nothing rather than "no sessions".
            if store.state.online {
                let groups = shown
                let conferences = store.sidebarConferences
                Section {
                    ForEach(groups) { group in
                        CommitteeGroup(store: store, group: group, open: opened.contains(group.id),
                                       searching: !store.query.isEmpty) { spawnTarget = SpawnTarget(committee: $0) }
                    }
                    ForEach(conferences) { conf in
                        ConferenceSidebarRow(conference: conf)
                            .tag(CoreStore.Place.conference(conf.id))
                    }
                    if groups.isEmpty && conferences.isEmpty {
                        Text(verbatim: store.query.isEmpty ? L("sidebar.no_sessions") : L("sidebar.no_matches"))
                            .font(Theme.Fonts.row)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .selectionDisabled()
                    }
                } header: {
                    HStack {
                        Text(verbatim: L("sidebar.committees"))
                        Spacer()
                        SidebarFilter(store: store)
                    }
                }
                // Archived committees, when asked for: under their own
                // heading, dimmed, not opened, each with Unarchive.
                if store.showArchived && !store.archived.isEmpty {
                    Section(L("sidebar.archived_heading")) {
                        ForEach(store.archived, id: \.self) { name in
                            ArchivedRow(store: store, committee: name)
                                .selectionDisabled()
                        }
                    }
                }
            }
        }
        .listStyle(.sidebar)
        .scrollContentBackground(.hidden)
        .focused($listFocused)
        .onChange(of: store.sidebarGroups, initial: true) { catchUp() }
        .onChange(of: store.folded) { catchUp() }
        .onChange(of: store.query.isEmpty) { catchUp() }
        .environment(\.defaultMinListRowHeight, Theme.rowHeight)
        // The archived committees: read when asked for, and on reconnecting.
        .task(id: store.showArchived && store.state.online) { await store.loadArchived() }
        // The committees' threads, followed while online (loaded for CommitteePage).
        .task(id: "\(store.state.online) \(store.showInactive) \(store.state.groups.compactMap(\.committee)) \(store.secretaryCommittee)") {
            if store.state.online {
                let committees = nonSecretaryCommittees(
                    committees: store.state.groups.compactMap(\.committee),
                    secretaryCommittee: store.secretaryCommittee
                )
                await store.threads.start(committees: committees, archived: store.showInactive)
            } else {
                store.threads.stop()
            }
        }
    }

    private var searchField: some View {
        HStack(spacing: 6) {
            Image(systemName: "magnifyingglass")
                .foregroundStyle(Theme.onSurfaceVariant)
                .accessibilityHidden(true)
            TextField(L("sidebar.search"), text: $store.search)
                .textFieldStyle(.plain)
                .font(Theme.Fonts.row)
                .focused($searchFocused)
                .onExitCommand { closeSearch() }
            Button {
                closeSearch()
            } label: {
                Image(systemName: "xmark.circle.fill")
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
            .buttonStyle(.plain)
            .accessibilityLabel(L("sidebar.close_search"))
        }
        .padding(.horizontal, 10)
        .frame(height: 30)
        .background(Theme.containerHigh, in: Capsule())
        .padding(.horizontal, Theme.Space.m)
        .padding(.bottom, Theme.Space.s)
    }

    /// Bring the list to the store's committees, a step a turn of the run
    /// loop (`SidebarStaging`).
    private func catchUp() {
        let target = store.sidebarGroups
        let searching = !store.query.isEmpty
        let wantOpen = Set(target.map(\.id).filter { searching || !store.folded.contains($0) })
        let (next, nextOpen) = SidebarStaging.step(shown: shown, opened: opened, target: target, wantOpen: wantOpen)
        shown = next
        opened = nextOpen
        if next != target || nextOpen != wantOpen { DispatchQueue.main.async { catchUp() } }
    }

    private func openSearch() {
        searching = true
        searchFocused = true
    }

    private func closeSearch() {
        store.search = ""
        searching = false
    }

    /// The sidebar shows the stack's root (what was chosen in it; a page
    /// pushed above does not move it, which would start the stack again);
    /// choosing in it starts the window's navigation from there.
    private var place: Binding<CoreStore.Place?> {
        Binding(
            get: { store.root },
            set: { if let place = $0 { store.select(place) } }
        )
    }
}

/// One committee: its name (which opens its page) with what waits on you
/// there, folding its sessions; folded, it shows its most urgent one's
/// status.
private struct CommitteeGroup: View {
    @Bindable var store: CoreStore
    let group: SessionGroup
    /// Shown open (the sidebar staggers opening; see `Sidebar.catchUp`).
    let open: Bool
    /// While searching every group is open.
    let searching: Bool
    /// Start a session on this committee (the header's `+`).
    var spawn: ((String) -> Void)?
    @State private var hovered = false

    var body: some View {
        DisclosureGroup(isExpanded: expanded) {
            ForEach(group.sessions) { session in
                SessionRow(session: session, committee: group.committee)
                    .tag(CoreStore.Place.session(session.sessionId))
                    .contextMenu { SessionMenu(store: store, session: session) }
            }
        } label: {
            HStack(spacing: 6) {
                Text(verbatim: group.title)
                    .font(Theme.Fonts.row.weight(.semibold))
                    .foregroundStyle(group.committee == nil ? Theme.onSurfaceVariant : Theme.onSurface)
                    .lineLimit(1)
                Spacer(minLength: Theme.Space.xs)
                if !expanded.wrappedValue, let status = group.status {
                    StatusMark(status: status)
                }
                if group.waiting > 0 {
                    Text(verbatim: "\(group.waiting)")
                        .font(Theme.Fonts.meta.weight(.semibold))
                        .monospacedDigit()
                        .foregroundStyle(Theme.attention)
                        .accessibilityLabel(L("sidebar.waiting_count", Int64(group.waiting)))
                }
                // Hovered, a `+` starts a session on the committee.
                if let committee = group.committee, let spawn {
                    Button {
                        spawn(committee)
                    } label: {
                        Image(systemName: "plus")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .frame(width: 18, height: 18)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .opacity(hovered ? 1 : 0)
                    .help(L("sidebar.new_session", committee))
                    .accessibilityLabel(L("sidebar.new_session", committee))
                    .disabled(!store.state.online)
                }
            }
            .onHover { hovered = $0 }
            .help(group.committee.map { L("committees.open", $0) } ?? "")
            .contextMenu {
                if let committee = group.committee, let spawn {
                    Button(L("sidebar.new_session_menu")) { spawn(committee) }
                        .disabled(!store.state.online)
                }
            }
        }
        .tag(CoreStore.Place.committee(group.committee ?? ""))
    }

    private var expanded: Binding<Bool> {
        Binding(
            get: { open },
            // The person's choice; the sidebar opens it in its own update.
            set: { open in
                guard !searching, store.folded.contains(group.id) == open else { return }
                if open { store.folded.remove(group.id) } else { store.folded.insert(group.id) }
            }
        )
    }
}

/// An active (or adjourned, with Show inactive) conference shown alongside
/// Committees in the sidebar, opening its conference room directly.
private struct ConferenceSidebarRow: View {
    let conference: ConferenceSummaryView

    private var symbol: String {
        switch conference.state {
        case "in_session": "person.3.fill"
        case "convening": "person.3"
        default: "archivebox"
        }
    }

    private var tint: Color {
        switch conference.state {
        case "in_session": Theme.primary
        case "convening": Theme.attention
        default: Theme.onSurfaceVariant
        }
    }

    var body: some View {
        HStack(spacing: 7) {
            Image(systemName: symbol)
                .font(.system(size: 13))
                .foregroundStyle(tint)
                .frame(width: 20, height: 20)
                .accessibilityHidden(true)
            Text(verbatim: conference.topic)
                .font(Theme.Fonts.row.weight(.semibold))
                .foregroundStyle(conference.state == "adjourned" ? Theme.onSurfaceVariant : Theme.onSurface)
                .lineLimit(1)
            Spacer(minLength: Theme.Space.xs)
            if conference.state != "adjourned" {
                Circle()
                    .fill(tint)
                    .frame(width: 7, height: 7)
                    .accessibilityHidden(true)
            }
        }
        .help("\(conference.topic) · \(conference.stateLabel)")
        .accessibilityElement(children: .ignore)
        .accessibilityAddTraits(.isStaticText)
        .accessibilityLabel(conference.topic)
        .accessibilityValue("\(L("tab.conferences")), \(conference.stateLabel)")
    }
}

/// One session: its status, its short name, its runtime, and how long since it
/// last did something. Its title and directory are in the tooltip.
private struct SessionRow: View {
    let session: SessionLine
    let committee: String?

    private var shownName: String {
        session.shortDisplayName(in: committee)
    }

    var body: some View {
        let waits = session.status == .needsYou
        let resting = session.status == .paused || session.status == .stopped
        HStack(spacing: 7) {
            SessionMark(runtime: session.runtime, status: session.status)
            Text(verbatim: shownName)
                .font(Theme.Fonts.row.weight(session.status == .unread || waits ? .semibold : .regular))
                .foregroundStyle(waits ? Theme.attention : session.active ? Theme.onSurface : Theme.onSurfaceVariant)
                .opacity(resting ? 0.7 : 1)
                .lineLimit(1)
            if session.chair {
                Text(verbatim: L("committees.chair"))
                    .font(.system(size: 9.5, weight: .semibold))
                    .foregroundStyle(Theme.onPrimaryContainer)
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1)
                    .background(Theme.primaryContainer, in: Capsule())
                    .fixedSize()
            }
            if session.hosted?.attached == true {
                Image(systemName: "link")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(Theme.primary)
                    .help(L("sessions.attached"))
            }
            if waits {
                Image(systemName: "hand.raised.fill")
                    .font(.system(size: 10))
                    .foregroundStyle(Theme.attention)
            }
            if session.hosted?.hostWarning != nil {
                Image(systemName: "exclamationmark.triangle")
                    .foregroundStyle(Theme.attention)
            }
            Spacer(minLength: Theme.Space.xs)
            Ago(date: session.lastActivity)
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
        }
        .help(tooltip)
        // One element, read as text as the sidebar's other rows are: its
        // name, then its state, runtime and how long since it did anything.
        .accessibilityElement(children: .ignore)
        .accessibilityAddTraits(.isStaticText)
        .accessibilityLabel(shownName)
        .accessibilityValue(accessibilityStatus)
    }

    private var accessibilityStatus: String {
        ["\(session.statusLabel), \(session.runtime), \(session.lastActivity.formatted(.relative(presentation: .named)))",
         session.chair ? L("committees.chair") : nil,
         session.hosted?.attached == true ? L("sessions.attached") : nil,
         session.hosted?.hostWarning].compactMap { $0 }.joined(separator: ", ")
    }

    private var tooltip: String {
        var lines = [session.title.map { "\($0) · \(session.runtime)" } ?? "\(shownName) · \(session.runtime)"]
        var place = session.dir
        if let branch = session.branch { place += " · \(branch)" }
        lines.append(place)
        lines.append(session.statusLabel)
        if let warning = session.hosted?.hostWarning { lines.append(warning) }
        return lines.joined(separator: "\n")
    }
}

/// A session's right-click menu in the sidebar: what its page's buttons do.
private struct SessionMenu: View {
    let store: CoreStore
    let session: SessionLine
    @AppStorage(SessionViewMode.key) private var mode: SessionViewMode = .chat

    var body: some View {
        if let h = session.hosted {
            if h.running {
                ForEach(SessionViewMode.allCases) { m in
                    Button {
                        mode = m
                        store.select(.session(session.sessionId))
                    } label: {
                        Label(L("session.open_\(m.rawValue)"), systemImage: m.symbol)
                    }
                }
                Divider()
                Button(L("session.open_in_terminal")) { store.attach(h) }
            }
            SessionActions(store: store, hosted: h, style: .menu)
            Divider()
        }
        CopySenator(label: session.hosted?.label, mention: session.mention)
    }
}

extension CoreStore.Section {
    var title: String {
        switch self {
        case .inbox: L("tab.inbox")
        case .commissions: L("tab.commissions")
        case .conferences: L("tab.conferences")
        case .approvals: L("tab.approvals")
        case .senates: L("tab.profile")
        case .history: L("tab.history")
        }
    }

    var symbol: String {
        switch self {
        case .inbox: "tray"
        case .commissions: "list.bullet.clipboard"
        case .conferences: "person.3"
        case .approvals: "checkmark.shield"
        case .senates: "person.crop.circle"
        case .history: "clock.arrow.circlepath"
        }
    }
}

/// The sidebar's filter options, on its Committees header: *Show
/// inactive* (stopped sessions, agents and committees no longer active,
/// here and on the pages that list them). Filled while a filter is on.
private struct SidebarFilter: View {
    @Bindable var store: CoreStore

    var body: some View {
        Menu {
            Toggle(L("roster.show_inactive"), isOn: $store.showInactive)
            Toggle(L("roster.show_archived"), isOn: $store.showArchived)
        } label: {
            let on = store.showInactive || store.showArchived
            Image(systemName: on
                ? "line.3.horizontal.decrease.circle.fill"
                : "line.3.horizontal.decrease.circle")
                .foregroundStyle(on ? Theme.primary : Theme.onSurfaceVariant)
                .frame(width: 22, height: 18)
                .contentShape(Rectangle())
        }
        .menuStyle(.button)
        .buttonStyle(.plain)
        .menuIndicator(.hidden)
        .fixedSize()
        .help(L("sidebar.filter"))
        .accessibilityLabel(L("sidebar.filter"))
        .accessibilityValue([
            store.showInactive ? L("roster.show_inactive") : nil,
            store.showArchived ? L("roster.show_archived") : nil,
        ].compactMap { $0 }.joined(separator: ", "))
    }
}

/// Narrow the inbox to one agent's threads (what was put to you stays).
struct AgentFilter: View {
    @Bindable var store: CoreStore

    var body: some View {
        Menu {
            Picker(L("inbox.agent"), selection: $store.agentFilter) {
                Text(verbatim: L("inbox.all_agents")).tag(String?.none)
                ForEach(store.inboxAgents) { agent in
                    Text(verbatim: agent.pending > 0 ? "\(agent.displayName) (\(agent.pending))" : agent.displayName)
                        .help(agent.path)
                        .tag(Optional(agent.path))
                }
            }
            .pickerStyle(.inline)
        } label: {
            Label(L("inbox.agent"), systemImage: store.agentFilter == nil
                ? "line.3.horizontal.decrease.circle"
                : "line.3.horizontal.decrease.circle.fill")
        }
        .menuIndicator(.hidden)
        .help(L("inbox.agent"))
    }
}

/// Who you are, at the sidebar's foot: one row (your initial with the
/// online dot, your name, the Senate's address), shown selected while your
/// profile is open. Choosing it opens the account popover: who you are,
/// then Profile, Watch all, Settings…, Refresh and About Senate.
private struct AccountRow: View {
    let store: CoreStore
    @State private var hovered = false
    @State private var showing = false

    var body: some View {
        let state = store.state
        let name = store.profile.name(state.person)
        let selected = store.place == .section(.senates) || store.place == .section(.history)
        Button {
            showing.toggle()
        } label: {
            // Who you are: your picture (with the online dot) and name; the
            // Senate's address is on the profile page.
            HStack(spacing: 10) {
                Avatar(name: name, online: state.online, size: 28, picture: store.profile.picture)
                Text(verbatim: name)
                    .font(Theme.Fonts.label)
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, 6)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(selected || showing ? Theme.selection : hovered ? Theme.containerHigh : .clear,
                        in: RoundedRectangle(cornerRadius: 8))
            .contentShape(RoundedRectangle(cornerRadius: 8))
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
        .help(state.online ? (state.senates.first?.serverUrl ?? "") : (state.offlineReason ?? ""))
        .accessibilityLabel(L("sidebar.account"))
        .accessibilityValue("\(name), \(state.online ? L("a11y.online") : L("a11y.offline"))")
        .accessibilityHint(L("sidebar.account_hint"))
        .accessibilityAddTraits(selected ? .isSelected : [])
        .popover(isPresented: $showing, arrowEdge: .top) {
            AccountPopover(store: store) { showing = false }
        }
        #if DEBUG
        .onReceive(NotificationCenter.default.publisher(for: Snapshot.openAccount)) { _ in showing = true }
        .onReceive(NotificationCenter.default.publisher(for: Snapshot.closeAccount)) { _ in showing = false }
        #endif
        .padding(.horizontal, Theme.Space.s)
        .padding(.vertical, Theme.Space.s)
    }
}

/// The account popover: who you are and where, then what you can do from
/// here, as a short list. Arrow keys move, Return chooses; choosing one, a
/// click outside or Escape closes it.
private struct AccountPopover: View {
    let store: CoreStore
    let close: () -> Void
    @FocusState private var focused: Int?

    private struct Action {
        let title: String
        let symbol: String
        let shortcut: String?
        let enabled: Bool
        let run: () -> Void
    }

    private var actions: [Action] {
        let state = store.state
        return [
            Action(title: L("account.profile"), symbol: "person.crop.circle", shortcut: nil, enabled: state.online) {
                store.select(.section(.senates))
            },
            Action(title: L("tab.history"), symbol: "clock.arrow.circlepath", shortcut: nil, enabled: state.online) {
                store.select(.section(.history))
            },
            Action(title: L("sessions.watch"), symbol: "rectangle.split.3x1", shortcut: nil,
                   enabled: state.online && state.sessions.contains { $0.running }) {
                store.openWatch()
            },
            Action(title: L("menu.settings"), symbol: "gearshape", shortcut: "⌘,", enabled: true) {
                store.openSettings?()
            },
            Action(title: L("toolbar.refresh"), symbol: "arrow.clockwise", shortcut: "⌘R", enabled: state.online) {
                store.refresh()
            },
            Action(title: L("menu.about"), symbol: "info.circle", shortcut: nil, enabled: true) {
                About.show()
            },
        ]
    }

    var body: some View {
        let state = store.state
        let name = store.profile.name(state.person)
        let actions = actions
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            HStack(spacing: Theme.Space.m) {
                Avatar(name: name, online: state.online, size: 36, picture: store.profile.picture)
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: name)
                        .font(Theme.Fonts.heading)
                        .foregroundStyle(Theme.onSurface)
                    Text(verbatim: state.online
                        ? L("profile.online_at", Profile.place(state))
                        : (state.offlineReason ?? L("a11y.offline")))
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.top, Theme.Space.xs)
            .accessibilityElement(children: .combine)
            Divider()
            VStack(spacing: 2) {
                ForEach(Array(actions.enumerated()), id: \.offset) { i, action in
                    Button {
                        guard action.enabled else { return }
                        close()
                        action.run()
                    } label: {
                        HStack(spacing: Theme.Space.s) {
                            Image(systemName: action.symbol)
                                .frame(width: 18)
                                .foregroundStyle(Theme.onSurfaceVariant)
                                .accessibilityHidden(true)
                            Text(verbatim: action.title)
                                .foregroundStyle(action.enabled ? Theme.onSurface : Theme.onSurfaceVariant)
                            Spacer(minLength: Theme.Space.m)
                            if let shortcut = action.shortcut {
                                Text(verbatim: shortcut)
                                    .foregroundStyle(Theme.onSurfaceVariant)
                                    .accessibilityHidden(true)
                            }
                        }
                        .font(Theme.Fonts.row)
                        .padding(.horizontal, Theme.Space.s)
                        .frame(height: 28)
                        .background(focused == i ? Theme.containerHigh : .clear, in: RoundedRectangle(cornerRadius: 6))
                        .contentShape(RoundedRectangle(cornerRadius: 6))
                    }
                    .buttonStyle(.plain)
                    .disabled(!action.enabled)
                    .focusable()
                    .focused($focused, equals: i)
                    .onHover { if $0 { focused = i } }
                    .accessibilityAddTraits(.isButton)
                }
            }
            .accessibilityElement(children: .contain)
            .accessibilityLabel(L("sidebar.account_menu"))
            .onMoveCommand { direction in
                let enabled = actions.indices.filter { actions[$0].enabled }
                guard !enabled.isEmpty else { return }
                let at = enabled.firstIndex(of: focused ?? -1)
                switch direction {
                case .down: focused = enabled[at.map { min($0 + 1, enabled.count - 1) } ?? 0]
                case .up: focused = enabled[at.map { max($0 - 1, 0) } ?? enabled.count - 1]
                default: break
                }
            }
            .onKeyPress(.return) {
                guard let i = focused, actions[i].enabled else { return .ignored }
                close()
                actions[i].run()
                return .handled
            }
        }
        .padding(Theme.Space.s)
        .frame(width: 260)
        .onAppear { focused = actions.firstIndex { $0.enabled } }
    }
}

/// The person's initial on the accent, with a dot for online or not.
struct Avatar: View {
    let name: String
    /// The online dot; nil: none.
    let online: Bool?
    var size: CGFloat = 28
    /// The picture set in the app (LocalProfile); nil: the initial.
    var picture: NSImage?

    var body: some View {
        Group {
            if let picture {
                Image(nsImage: picture)
                    .resizable()
                    .interpolation(.high)
                    .clipShape(Circle())
            } else {
                Text(verbatim: String(name.prefix(1)).uppercased())
                    .font(.system(size: size * 0.46, weight: .semibold))
                    .foregroundStyle(Theme.onPrimaryContainer)
                    .frame(width: size, height: size)
                    .background(Theme.primaryContainer, in: Circle())
            }
        }
        .frame(width: size, height: size)
        .overlay(alignment: .bottomTrailing) {
            if let online {
                StatusDot(online: online, size: size * 0.32)
                    .overlay { Circle().stroke(Theme.sidebar, lineWidth: 2) }
                    .offset(x: 2, y: 2)
            }
        }
        .accessibilityHidden(true)
    }
}

enum Profile {
    /// Where you are: the Senate's address while online.
    static func place(_ state: AppState) -> String {
        guard state.online else { return L("a11y.offline") }
        guard let address = state.senates.first?.serverUrl else { return L("a11y.online") }
        guard let url = URL(string: address), let host = url.host() else { return address }
        return url.port.map { "\(host):\($0)" } ?? host
    }
}

/// Persistent warning shown whenever local `[desk].unsafe_ignore_execution_auth`
/// bypass is enabled.
private struct UnsafeModeBanner: View {
    let turnOff: () -> Void

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: Theme.Space.s) {
            Image(systemName: "shield.slash.fill")
                .foregroundStyle(Theme.attention)
                .accessibilityHidden(true)
            Text(verbatim: L("banner.unsafe_mode"))
                .font(Theme.Fonts.text)
                .foregroundStyle(Theme.onSurface)
                .lineLimit(3)
            Spacer(minLength: Theme.Space.s)
            Button(L("banner.unsafe_turn_off"), action: turnOff)
                .buttonStyle(.pill)
        }
        .padding(.horizontal, Theme.Space.l)
        .padding(.vertical, Theme.Space.s)
        .background(Theme.attentionContainer, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .frame(maxWidth: Theme.composerWidth)
        .padding(.horizontal, Theme.Space.xl)
        .padding(.bottom, Theme.Space.s)
        .frame(maxWidth: .infinity)
    }
}

/// What went wrong with the last action, until dismissed.
private struct ErrorBanner: View {
    let message: String
    let dismiss: () -> Void

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: Theme.Space.s) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(Theme.attention)
                .accessibilityHidden(true)
            MentionText(message)
                .font(Theme.Fonts.text)
                .foregroundStyle(Theme.onSurface)
                .lineLimit(4)
                .textSelection(.enabled)
            Spacer(minLength: Theme.Space.s)
            Button(action: dismiss) {
                Image(systemName: "xmark")
                    .frame(width: 24, height: 24)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .foregroundStyle(Theme.onSurfaceVariant)
            .accessibilityLabel(L("a11y.dismiss"))
        }
        .padding(.horizontal, Theme.Space.l)
        .padding(.vertical, Theme.Space.s)
        .background(Theme.attentionContainer, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .frame(maxWidth: Theme.composerWidth)
        .padding(.horizontal, Theme.Space.xl)
        .padding(.bottom, Theme.Space.s)
        .frame(maxWidth: .infinity)
    }
}

/// The pinned Secretary row: its glyph carries its state as a session's
/// does (working, needs you, paused, stopped), "starting" while a first
/// message starts it.
private struct SecretaryRow: View {
    let store: CoreStore

    var body: some View {
        let line = store.secretarySession
        let state = store.secretary?.state
        FixedRow(
            title: L("sidebar.secretary"),
            count: line.flatMap { $0.unread > 0 ? Int($0.unread) : nil },
            busy: store.secretaryStarting,
            value: store.secretaryStarting ? L("secretary.starting") : line?.status.label ?? state?.label
        ) {
            if let line {
                SessionMark(runtime: line.runtime, status: line.status)
            } else {
                FixedSymbol(name: "person.crop.circle")
            }
        }
    }
}

/// A fixed row at the sidebar's top (Secretary, Inbox, Approvals): its
/// icon centred in the same 20-point column as the session rows' runtime
/// glyph, so every label starts on one line; its count right-aligned.
struct FixedRow<Icon: View>: View {
    let title: String
    var count: Int?
    var busy = false
    /// What VoiceOver reads after the name; the count when nil.
    var value: String?
    @ViewBuilder let icon: Icon

    var body: some View {
        HStack(spacing: 7) {
            icon.frame(width: 20, height: 20)
            Text(verbatim: title)
                .font(Theme.Fonts.row)
                .foregroundStyle(Theme.onSurface)
                .lineLimit(1)
            Spacer(minLength: Theme.Space.xs)
            if busy {
                ProgressView().controlSize(.mini)
            } else if let count {
                Text(verbatim: String(count))
                    .font(Theme.Fonts.meta)
                    .monospacedDigit()
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityAddTraits(.isStaticText)
        .accessibilityLabel(title)
        .accessibilityValue(value ?? count.map(String.init) ?? "")
    }
}

/// The fixed rows' symbols: one size, weight and rendering, in the label's
/// quiet colour rather than the sidebar's accent.
struct FixedSymbol: View {
    let name: String

    var body: some View {
        Image(systemName: name)
            .symbolRenderingMode(.monochrome)
            .font(.system(size: 14, weight: .regular))
            .imageScale(.medium)
            .foregroundStyle(Theme.onSurfaceVariant)
            .accessibilityHidden(true)
    }
}

/// An archived committee in the sidebar (with "Show archived" on): its
/// name, dimmed, and Unarchive. It has no page to open.
private struct ArchivedRow: View {
    let store: CoreStore
    let committee: String

    var body: some View {
        let busy = store.isBusy("unarchive:\(committee)")
        HStack(spacing: 6) {
            Image(systemName: "archivebox")
                .font(.system(size: 12))
                .foregroundStyle(Theme.onSurfaceVariant)
                .accessibilityHidden(true)
            Text(verbatim: committee)
                .font(Theme.Fonts.row.weight(.semibold))
                .foregroundStyle(Theme.onSurfaceVariant)
                .lineLimit(1)
            Spacer(minLength: Theme.Space.xs)
            if busy {
                ProgressView().controlSize(.mini)
            } else {
                Button { Task { await store.unarchive(committee) } } label: {
                    Image(systemName: "arrow.uturn.backward.circle")
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
                .buttonStyle(.plain)
                .help(L("committees.unarchive_help", committee))
                .accessibilityLabel(L("committees.unarchive"))
                .disabled(!store.state.online)
            }
        }
        .opacity(0.6)
        .contextMenu {
            Button(L("committees.unarchive")) { Task { await store.unarchive(committee) } }
                .disabled(busy || !store.state.online)
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(committee)
        .accessibilityValue(L("sidebar.archived"))
        .accessibilityIdentifier("archived-\(committee)")
    }
}

/// "codex → lead": who opened a thread and whom it is to, by name.
enum ThreadParties {
    static func line(_ t: CommitteeThread) -> String {
        let name = { (s: String) in
            Mentions.shared.plain(s.hasPrefix("[") ? s : "[\(s)]", committee: t.committee)
        }
        let to = t.addressees.prefix(2).map(name).joined(separator: ", ")
            + (t.addressees.count > 2 ? " +\(t.addressees.count - 2)" : "")
        return to.isEmpty ? name(t.opener) : "\(name(t.opener)) → \(to)"
    }
}

/// A thread's state as one small mark: waiting on a person (attention),
/// in progress, open, archived.
struct ThreadStateMark: View {
    let state: String
    let waiting: Bool

    var body: some View {
        Image(systemName: waiting ? "hand.raised.fill" : state == "processing" ? "ellipsis.bubble" :
                state == "archived" ? "archivebox" : "bubble.left.and.bubble.right")
            .font(.system(size: 12))
            .foregroundStyle(waiting ? Theme.attention : state == "processing" ? Theme.primary : Theme.onSurfaceVariant)
            .accessibilityHidden(true)
    }

    static func label(_ state: String, waiting: Bool) -> String {
        waiting ? L("thread.state_waiting") : L("thread.state_\(state)")
    }
}

/// How the sidebar's committees catch up with the store's: new committees,
/// content changes, removals and closing at once; of the committees that
/// gain rows (new sessions, a new committee with sessions, or opening),
/// one a step. Rows inserted under more than one item of the outline in
/// one update make AppKit re-enter its row-height bookkeeping ("reentrant
/// operation in its NSTableView delegate"); one at a time it does not.
enum SidebarStaging {
    static func step(
        shown: [SessionGroup], opened: Set<String>, target: [SessionGroup], wantOpen: Set<String>
    ) -> (shown: [SessionGroup], opened: Set<String>) {
        let before = Dictionary(shown.map { ($0.id, Set($0.sessions.map(\.sessionId))) }, uniquingKeysWith: { a, _ in a })
        var grew = false
        var next: [SessionGroup] = []
        var nextOpen = opened.intersection(wantOpen)
        for group in target {
            let ids = Set(group.sessions.map(\.sessionId))
            let isOpen = wantOpen.contains(group.id)
            let opens = isOpen && !opened.contains(group.id)
            // Rows inserted: open, with sessions it did not show before
            // (opening an empty one inserts nothing).
            let gains = isOpen && !ids.isEmpty && (opens || before[group.id].map { !ids.isSubset(of: $0) } ?? true)
            if gains && grew {
                // Its turn comes next: as it was for now (not yet, when new).
                if let old = shown.first(where: { $0.id == group.id }) { next.append(old) }
                continue
            }
            if gains { grew = true }
            next.append(group)
            if isOpen { nextOpen.insert(group.id) }
        }
        return (next, nextOpen)
    }
}

/// The sidebar's Needs You panel: the first few things waiting on you,
/// each opening where it is answered, and how many more wait in the Inbox.
/// Hidden while nothing waits.
private struct NeedsYouPanel: View {
    let store: CoreStore

    /// The most items listed; the rest are in the Inbox.
    static let limit = 4

    var body: some View {
        let all = store.state.online ? store.waiting : []
        if !all.isEmpty {
            VStack(alignment: .leading, spacing: 1) {
                Text(verbatim: L("sidebar.needs_you"))
                    .font(Theme.Fonts.meta.weight(.semibold))
                    .foregroundStyle(Theme.attention)
                    .padding(.horizontal, Theme.Space.s)
                    .padding(.bottom, 2)
                    .accessibilityAddTraits(.isHeader)
                ForEach(all.prefix(Self.limit)) { item in
                    NeedsYouRow(
                        title: Mentions.shared.plain(item.title, committee: item.committee),
                        detail: [item.kindLabel, item.committee].compactMap { $0 }.joined(separator: " · "),
                        symbol: item.isPermission ? "\(item.symbol).fill" : item.symbol
                    ) {
                        open(item)
                    }
                }
                if all.count > Self.limit {
                    NeedsYouRow(title: L("sidebar.needs_more", Int64(all.count - Self.limit)), detail: "",
                                symbol: "ellipsis.circle", quiet: true) {
                        store.select(.section(.inbox))
                    }
                }
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.bottom, Theme.Space.s)
            .accessibilityElement(children: .contain)
            .accessibilityLabel(L("sidebar.needs_you"))
        }
    }

    /// Where it is answered, chosen as the sidebar chooses: a new root.
    private func open(_ item: Waiting) {
        let to = store.destination(item)
        if case let .session(id) = to, let committee = store.session(id)?.committee {
            store.folded.remove(committee)
        }
        store.select(to)
    }
}

/// One line of the Needs You panel, lit when hovered.
private struct NeedsYouRow: View {
    let title: String
    let detail: String
    let symbol: String
    var quiet = false
    let action: () -> Void
    @State private var hovered = false

    var body: some View {
        Button(action: action) {
            HStack(spacing: 7) {
                Image(systemName: symbol)
                    .font(.system(size: 13))
                    .foregroundStyle(quiet ? Theme.onSurfaceVariant : Theme.attention)
                    .frame(width: 20, height: 20)
                    .accessibilityHidden(true)
                Text(verbatim: title)
                    .font(Theme.Fonts.row)
                    .foregroundStyle(quiet ? Theme.onSurfaceVariant : Theme.onSurface)
                    .lineLimit(1)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, Theme.Space.s)
            .frame(height: 28)
            .background(hovered ? Theme.containerHigh : .clear, in: RoundedRectangle(cornerRadius: 6))
            .contentShape(RoundedRectangle(cornerRadius: 6))
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
        .help([title, detail].filter { !$0.isEmpty }.joined(separator: "\n"))
        .accessibilityLabel(title)
        .accessibilityValue(quiet ? "" : [L("status.needs_you"), detail].filter { !$0.isEmpty }.joined(separator: ", "))
    }
}
