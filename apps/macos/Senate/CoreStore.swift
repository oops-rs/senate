import AppKit
import Foundation
import Observation
import SwiftUI
import SenateCore

/// The app's one source of truth: the latest `AppState` snapshot from the
/// Rust core, plus what only the UI knows (the tab, the agent filter, reply
/// drafts, buttons in flight). Every action goes to the core; its result
/// comes back as state.
///
/// The core is reached only through `AppCoreProtocol`, UniFFI's protocol
/// for `AppCore`: the app's one door to the daemon (tests pass a fake).
@Observable
final class CoreStore {
    static let windowID = "main"
    /// Set (non-empty) to open the window at launch (development).
    static let showEnv = "SENATE_APP_SHOW"

    /// Makes the core: the real one reads `$SENATE_HOME`, else `~/.senate`.
    typealias MakeCore = () throws -> any AppCoreProtocol

    /// The window's fixed pages. Inbox and Approvals head the sidebar;
    /// Senates opens from the account menu at its foot.
    enum Section: String, CaseIterable, Hashable {
        case inbox, commissions, conferences, approvals, senates, history
    }

    /// What the window shows: a page, a thread, a session, a committee.
    enum Place: Hashable {
        case section(Section)
        /// A thread waiting on you, by `InboxThread.key`.
        case thread(String)
        /// A session on this machine, by its session id.
        case session(String)
        /// A committee's page, by name.
        case committee(String)
        /// A multi-party cross-committee conference room, by `conf-<ulid>`.
        case conference(String)
        /// The machine's default secretary: its session's page once it runs.
        case secretary
        /// An installed scene, by its identity: the Senate's activity as
        /// that scene draws it.
        case scene(String)
        /// The scenes: what they are, adding, updating and removing them.
        case scenes
        /// Every thread of a committee (the sidebar's "Show all").
        case threads(String)
        /// An ended or stopped session from History, read-only, by its id.
        case past(String)
        /// An item on the Speaker's desk, inspected (forward, refuse) or
        /// read where it cannot be acted on.
        case desk(DocketEntry)
        /// A waiting item that is not a thread (a prompt, an approval, an
        /// item for the Speaker), by its `Waiting.id`: choosing it opens
        /// where it is answered.
        case item(String)
        /// What a `senate://` link pointed at is not here (missing,
        /// deleted, unreadable, or on another machine).
        case unavailable
        /// A link for another Senate served here, with the link: the
        /// person confirms before it is shown.
        case confirmSenate(LinkRouter.SenateSwitch, String)
    }

    private(set) var state: AppState = .placeholder {
        didSet {
            if state.lastError != oldValue.lastError { dismissedCoreError = nil }
        }
    }
    /// The core could not start (a bad Senate home); `connect()` retries.
    private(set) var setupError: String?
    private(set) var toast: AppToast?
    private(set) var dismissedCoreError: String?

    /// The error toast, also used by existing action handlers.
    var actionError: String? {
        get { toast?.kind == .error ? toast?.message : nil }
        set {
            if let newValue {
                showToast(newValue)
            } else if toast?.kind == .error {
                dismissToast()
            }
        }
    }

    var activeCoreError: String? {
        state.lastError == dismissedCoreError ? nil : state.lastError
    }

    func dismissCoreError() { dismissedCoreError = state.lastError }

    func showToast(_ message: String, kind: AppToast.Kind = .error) {
        toast = AppToast(kind: kind, message: message)
    }

    func dismissToast() { toast = nil }

    /// The page shown. Set from within a page (a link, a card, a button)
    /// it is pushed on the window's navigation stack; the sidebar sets the
    /// stack's root instead (`select`), and Back pops (`back`).
    var place: Place = .section(.inbox) {
        didSet {
            if !navigating, place != oldValue {
                navigating = true
                path.append(place)
                navigating = false
            }
            placeChanged(from: oldValue)
        }
    }
    /// The stack's root: what the sidebar chose.
    private(set) var root: Place = .section(.inbox)
    /// The pages pushed above the root, the shown one last: the detail
    /// column's NavigationStack path.
    var path: [Place] = [] {
        didSet {
            guard !navigating, path != oldValue else { return }
            // The system's Back (or a pop to the root): show the new top.
            show(path.last ?? root)
        }
    }
    @ObservationIgnored private var navigating = false
    /// Show only the threads for (or escalated past) this agent's path;
    /// `nil` is every agent.
    var agentFilter: String?
    /// The inbox search field.
    var search = ""
    /// The open thread as last read, and a failure to read it.
    private(set) var thread: ThreadView?
    private(set) var threadError: String?
    /// The open conference room as last read, and a failure to read it.
    private(set) var conference: ConferenceDetailView?
    private(set) var conferenceError: String?
    /// The open session's conversation, as read and followed.
    var timeline: SessionTimeline?
    /// Notes sent to a session from its composer, by session id, not yet
    /// in its conversation: shown at its foot until the session's own card
    /// for them (the same committee and seq) arrives. Kept across pages,
    /// not across a restart.
    private(set) var sentNotes: [String: [SentLocal]] = [:]
    /// Sessions' conversations left for a page pushed above them, by
    /// session id: Back shows them as they were.
    @ObservationIgnored var parked: [String: SessionTimeline] = [:]
    /// Committees folded in the sidebar.
    var folded: Set<String> = [] {
        didSet { defaults.set(Array(folded), forKey: Self.foldedKey) }
    }
    private static let foldedKey = "foldedCommittees"
    /// Show agents, sessions and committees that are no longer active
    /// (the roster's own rule, from the core). Off by default; remembered.
    var showInactive = false {
        didSet { defaults.set(showInactive, forKey: Self.showInactiveKey) }
    }
    private static let showInactiveKey = "showInactive"
    /// List the archived committees in the sidebar, dimmed, each with
    /// Unarchive. Off by default; remembered. The roster leaves them out.
    var showArchived = false {
        didSet {
            defaults.set(showArchived, forKey: Self.showArchivedKey)
            if !showArchived { archived = [] }
        }
    }
    private static let showArchivedKey = "showArchived"
    /// The archived committees, by name, read while `showArchived` is on.
    private(set) var archived: [String] = []
    /// Show Senate in the Dock (a regular app with a main menu), or keep it
    /// in the menu bar only. On unless turned off; applies at once.
    var showInDock = true {
        didSet {
            defaults.set(showInDock, forKey: Dock.key)
            if applyDock { Dock.apply(showInDock: showInDock) }
        }
    }
    /// Whether changing `showInDock` changes the running app (not for the
    /// tests' stores).
    @ObservationIgnored private var applyDock = false
    /// The window's inspector (its right column), shown or not;
    /// remembered. Unset, it starts open on a screen wide enough for three
    /// columns.
    var inspectorShown = true {
        didSet { defaults.set(inspectorShown, forKey: Self.inspectorKey) }
    }
    private static let inspectorKey = "inspectorShown"
    /// The inspector's tab; remembered (the key `@AppStorage` used).
    var inspectorTab: InspectorTab = .context {
        didSet { defaults.set(inspectorTab.rawValue, forKey: Self.inspectorTabKey) }
    }
    private static let inspectorTabKey = "inspectorTab"
    /// The Inbox's filter and committee: one value for its toolbar and for
    /// the Secretary's app control. Kept across pages.
    var inboxFilter: InboxView.Filter = .all
    var inboxCommittee: String?
    /// The Inbox filter menu's Type: permissions, escalations or threads.
    var inboxItemType: InboxView.ItemType = .all
    /// The Quick Jump palette (⌘K) is open.
    var quickJumpShown = false
    /// The window's one bottom editor: its target, every target's draft,
    /// and the tasks it started.
    let input: InputBar
    /// Asks the sidebar to open its search (the View menu's Find).
    var searchRequests = 0
    /// Asks the sidebar to focus the Committees list (⌘3).
    var committeeFocusRequests = 0
    /// Keys of rows with an action in flight.
    private(set) var busy: Set<String> = []

    @ObservationIgnored private let makeCore: MakeCore
    @ObservationIgnored private(set) var core: (any AppCoreProtocol)?
    @ObservationIgnored private var events: Task<Void, Never>?
    @ObservationIgnored private var openWindow: OpenWindowAction?
    @ObservationIgnored private(set) var openSettings: OpenSettingsAction?
    @ObservationIgnored private let notifier = Notifier()
    /// History: ended and stopped sessions, and the search.
    let history = HistoryModel()
    /// The committees' threads, for the sidebar.
    let threads: ThreadsModel
    /// A search match to show once its session is open.
    var reveal: Reveal?
    /// The name and picture set in this app.
    let profile = LocalProfile()
    /// `senate://open/v1/…` links: the one validator and router.
    let links = LinkRouter()
    /// The installed scenes.
    let scenes: SceneLibrary
    /// Each scene's page, kept while it stays installed (by scene id).
    @ObservationIgnored var scenePages: [String: (page: SceneWebPage, list: ObserveList)] = [:]
    /// The conversation page: one web view, kept, for sessions and threads.
    @ObservationIgnored lazy var page = ConversationPage(store: self)
    @ObservationIgnored private let defaults: UserDefaults

    init(
        makeCore: @escaping MakeCore = CoreStore.realCore,
        defaults: UserDefaults = .standard,
        notifications: Bool = true,
        scenes: SceneLibrary? = nil
    ) {
        self.makeCore = makeCore
        self.scenes = scenes ?? CoreStore.defaultScenes()
        threads = ThreadsModel(defaults: defaults)
        self.defaults = defaults
        input = InputBar(defaults: defaults)
        showInactive = defaults.bool(forKey: Self.showInactiveKey)
        showArchived = defaults.bool(forKey: Self.showArchivedKey)
        showInDock = Dock.showsInDock(defaults)
        applyDock = notifications
        folded = Set(defaults.stringArray(forKey: Self.foldedKey) ?? [])
        inspectorShown = defaults.object(forKey: Self.inspectorKey) != nil
            ? defaults.bool(forKey: Self.inspectorKey)
            : (NSScreen.main?.visibleFrame.width ?? 0) >= 1440
        inspectorTab = defaults.string(forKey: Self.inspectorTabKey).flatMap(InspectorTab.init(rawValue:)) ?? .context
        history.store = self
        threads.store = self
        links.store = self
        if notifications {
            notifier.handle = { [weak self] action in await self?.perform(action) }
            notifier.setUp()
        }
        connect()
    }

    /// Set to `1` for a run that only connects to its daemon
    /// (deploy/stage-check.sh runs the release's app beside the installed
    /// one so): no Dock icon, no notifications, and an empty scene folder of
    /// its own, so it changes nothing of the installed app's.
    nonisolated static let headlessEnv = "SENATE_APP_HEADLESS"
    nonisolated static var headless: Bool { ProcessInfo.processInfo.environment[headlessEnv] == "1" }

    /// The person's scenes; under test or headless, an empty folder of the
    /// run's own.
    static func defaultScenes() -> SceneLibrary {
        if ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil || headless {
            let dir = FileManager.default.temporaryDirectory.appendingPathComponent("senate-scenes-\(UUID().uuidString)", isDirectory: true)
            return SceneLibrary(root: dir, development: nil)
        }
        let library = SceneLibrary(builtIn: SceneLibrary.builtInFolder())
        library.loadBuiltIn()
        return library
    }

    /// A scene's page (made once, kept), with its list.
    func scenePage(_ scene: InstalledScene) -> (page: SceneWebPage, list: ObserveList) {
        if let kept = scenePages[scene.id], kept.page.scene == scene { return kept }
        scenePages[scene.id]?.page.close()
        let storage = SceneStorage(folder: scenes.storageFolder(scene.id), senate: state.senates.first?.key ?? "local")
        let made = (page: SceneWebPage(scene: scene, store: self, storage: storage), list: ObserveList())
        scenePages[scene.id] = made
        return made
    }

    /// Close the page of a scene that changed or went.
    func dropScenePage(_ id: String) {
        scenePages.removeValue(forKey: id)?.page.close()
    }

    /// Settings' Senate home; empty or unset is `$SENATE_HOME`, else
    /// `~/.senate`.
    nonisolated static let homeKey = "senateHome"

    /// The app's store. As the unit tests' host, the app connects to
    /// nothing and posts nothing: the tests make their own stores.
    static func forApp() -> CoreStore {
        if ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil {
            return CoreStore(makeCore: { throw CoreError.Setup(message: "testing") }, notifications: false)
        }
        return CoreStore(notifications: !headless)
    }

    /// The real core. The Senate home: `$SENATE_HOME` when set (development
    /// runs), else the one chosen in Settings, else `~/.senate`. The
    /// language is the one the bundle was localized into, so the core's
    /// sentences and the app's labels agree.
    nonisolated static func realCore() throws -> any AppCoreProtocol {
        let env = ProcessInfo.processInfo.environment["SENATE_HOME"].flatMap { $0.isEmpty ? nil : $0 }
        let chosen = UserDefaults.standard.string(forKey: homeKey).flatMap { $0.isEmpty ? nil : $0 }
        return try AppCore(senateHome: env == nil ? chosen : nil, language: appLanguage())
    }

    /// The Senate home the core uses.
    var senateHome: String? { core?.senateHome() }

    /// The app itself, not the unit tests' host and not a headless run:
    /// what may install a daemon or look for updates.
    nonisolated static var isAppRun: Bool {
        ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] == nil && !headless
    }

    // MARK: The daemon Senate.app manages (ManagedDaemon)

    /// Install and start the daemon from the app's own binaries (or start
    /// an app-managed one again), then reach it.
    func installManagedDaemon(_ managed: ManagedDaemon = .forApp()) async throws {
        let person = ManagedDaemon.handle(NSUserName())
        try await Task.detached {
            try managed.install(path: ManagedDaemon.loginPath(), person: person)
        }.value
        reconnect()
    }

    /// At launch: when the app's binaries changed since it installed its
    /// daemon (the app was updated), put the new ones in and restart the
    /// service on them.
    func syncManagedDaemon(_ managed: ManagedDaemon = .forApp()) async {
        guard managed.needsSync, managed.manages(homeInUse: senateHome) else { return }
        do {
            try await Task.detached { try managed.sync(path: ManagedDaemon.loginPath()) }.value
            reconnect()
        } catch {
            Log.app.error("managed daemon sync: \(error.localizedDescription, privacy: .public)")
            actionError = error.localizedDescription
        }
    }

    /// Start over with another Senate home (Settings): the old core and its
    /// connection go, a new one connects.
    func restart() {
        input.reset()
        events?.cancel()
        events = nil
        // Scene pages hold the old Senate's grants and storage: closed.
        for id in Array(scenePages.keys) { dropScenePage(id) }
        core = nil
        state = .placeholder
        thread = nil
        place = .section(.inbox)
        connect()
    }

    /// Make and start the core. After a setup error, tries again.
    func connect() {
        guard core == nil else { return }
        let (stream, continuation) = AsyncStream.makeStream(of: CoreEvent.self)
        do {
            let core = try makeCore()
            state = core.snapshot()
            try core.start(listener: CoreEvents(continuation))
            self.core = core
            setupError = nil
        } catch {
            continuation.finish()
            setupError = describe(error)
            Log.app.error("the core could not start: \(self.setupError ?? "", privacy: .public)")
            return
        }
        // The core's callbacks, in the order it made them, on the main actor.
        events = Task { [weak self] in
            for await event in stream {
                guard let self else { return }
                self.handle(event)
            }
        }
    }

    deinit {
        events?.cancel()
    }

    /// The agents whose inbox the app can read: the active ones, and any
    /// with something waiting, unless inactive ones are shown too.
    var inboxAgents: [AgentInfo] {
        state.agents.filter { $0.inbox && (showInactive || $0.active || $0.pending > 0) }
    }

    /// Every committee of the primary Senate with its chair and members,
    /// as the core's roster reads them. A daemon too old to read the roster
    /// gives the chairs alone.
    var roster: [RosterCommittee] {
        guard let senate = state.senates.first else { return [] }
        if !senate.roster.isEmpty { return senate.roster }
        return senate.chairs.map { chair in
            RosterCommittee(
                committee: chair.committee,
                chairId: chair.chair.map(Mentions.id),
                chairDisplayName: nil, chairLive: false, activeMembers: 0, pending: 0, members: []
            )
        }
    }

    /// Whether a committee is worth showing without "Show inactive": an
    /// active member or chair, or something waiting on the person there.
    func isActive(_ committee: RosterCommittee) -> Bool {
        committee.activeMembers > 0 || committee.chairLive
            || waitingByCommittee.contains { $0.committee == committee.committee }
    }

    /// The search, trimmed; empty when not searching.
    var query: String { search.trimmingCharacters(in: .whitespaces) }

    /// The `committee:root` keys of the threads escalated to the person,
    /// which the Inbox's Type filter counts as escalations.
    var escalatedThreadKeys: Set<String> {
        Set(state.inbox.lazy.filter(\.escalated).map(\.key))
    }

    /// The inbox, narrowed to one agent when a filter is set and to what
    /// matches the search. A thread put to the person waits on them
    /// whichever agent it was for, so it stays in every agent's view.
    var inbox: [InboxThread] {
        var threads = state.inbox
        if let filter = agentFilter {
            threads = threads.filter { $0.forAgents.contains(filter) || $0.escalated }
        }
        let query = search.trimmingCharacters(in: .whitespaces)
        if !query.isEmpty {
            threads = threads.filter { t in
                [t.title, t.committee, t.from, t.newsLine ?? "", String(t.root)]
                    .contains { $0.localizedStandardContains(query) }
            }
        }
        return threads
    }

    /// Open an item that is not a thread where it is answered.
    /// Choose from the sidebar: a new root, nothing above it.
    func select(_ p: Place) {
        navigating = true
        defer { navigating = false }
        root = p
        path = []
        place = p
    }

    /// Back one page; past entries for what no longer exists. False when
    /// there is nowhere to go back to.
    @discardableResult
    func back() -> Bool {
        guard !path.isEmpty else { return false }
        navigating = true
        path.removeLast()
        while let top = path.last, !exists(top) { path.removeLast() }
        navigating = false
        show(path.last ?? root)
        return true
    }

    var canGoBack: Bool { !path.isEmpty }

    private func show(_ p: Place) {
        navigating = true
        defer { navigating = false }
        place = p
    }

    /// Whether a page still has something to show (a session gone from
    /// this machine and from History, say, has not).
    func exists(_ p: Place) -> Bool {
        switch p {
        case let .session(id): session(id) != nil
        case let .past(id): history.row(id) != nil || session(id) != nil
        case let .scene(id): scenes.scene(id) != nil
        case .item: false
        default: true
        }
    }

    private func placeChanged(from old: Place) {
        if case let .item(id) = place {
            // A waiting item is not a page: it opens where it is answered,
            // and is not kept on the stack.
            navigating = true
            path.removeAll { if case .item = $0 { true } else { false } }
            if root == place { root = old }
            navigating = false
            if let item = waiting.first(where: { $0.id == id }) {
                open(item)
            } else {
                show(old)
            }
            return
        }
        // Anywhere else, the next thread the person opens is theirs to read.
        if case let .thread(key) = place, key == unreadShown {} else { unreadShown = nil }
        if case let .thread(key) = place, !state.inbox.contains(where: { $0.key == key }),
           thread.map({ "\($0.committee):\($0.root)" }) != key,
           let colon = key.lastIndex(of: ":"), let root = UInt64(key[key.index(after: colon)...]) {
            threadError = nil
            Task { await loadThread(committee: String(key[..<colon]), root: root) }
        }
        if case let .thread(key) = place, unreadShown != key { threads.markSeen(key) }
        if case let .conference(id) = place {
            conferenceError = nil
            if conference?.summary.id != id { conference = nil }
            Task { await loadConference(id) }
        }
        if old != place {
            input.pageChanged()
            syncTimeline()
        }
    }

    /// The open thread, while it is in the inbox.
    var selectedThread: String? {
        if case let .thread(key) = place { return key }
        return nil
    }

    /// The selected thread's row: its inbox row, else one made from what
    /// was read of it (a thread no longer, or never, in the inbox).
    var selectedRow: InboxThread? {
        selectedThread.flatMap(row)
    }

    /// A thread's row by its key: its inbox row, else one made from what
    /// was read of it.
    func row(_ key: String) -> InboxThread? {
        if let row = state.inbox.first(where: { $0.key == key }) { return row }
        guard let thread, "\(thread.committee):\(thread.root)" == key else { return nil }
        return InboxThread(read: thread)
    }

    /// Open a thread by its committee and root, whether or not it waits on
    /// you: what is not in the inbox is read first (`placeChanged`).
    func openThread(committee: String, root: UInt64) {
        place = .thread("\(committee):\(root)")
    }

    /// The open session, while this machine has it.
    var selectedSession: SessionLine? {
        switch place {
        case let .session(id): session(id)
        case .secretary:
            secretary?.state == .running && !secretaryStarting ? secretarySession : nil
        default: nil
        }
    }

    func session(_ id: String) -> SessionLine? {
        for group in state.groups {
            if let s = group.sessions.first(where: { $0.sessionId == id }) { return s }
        }
        return nil
    }

    /// The fixed pages at the head of the sidebar.
    var sections: [Section] { [.inbox] }

    /// The committee that hosts the machine's default secretary (`"office"` by
    /// default), hidden from the sidebar's Committees list because Secretary
    /// lives in its own top row.
    var secretaryCommittee: String {
        secretary?.committee ?? secretarySession?.committee ?? "office"
    }

    /// The sidebar's committees, with temporary delegates filed under their
    /// active conference. The full session tree still backs SessionPage.
    var sidebarGroups: [SessionGroup] {
        let delegates = Set(state.conferences.lazy.filter(\.isActive)
            .flatMap(\.seats).filter(\.ephemeral).compactMap(\.participant))
        let groups = delegates.isEmpty ? state.groups : state.groups.map { group in
            var group = group
            let remaining = group.sessions.filter { !delegates.contains($0.mention) }
            if remaining.count != group.sessions.count {
                group.sessions = remaining
                let statuses = Set(remaining.map(\.status))
                group.status = [.needsYou, .notResponding, .working, .unread, .idle, .paused, .stopped]
                    .first { statuses.contains($0) }
            }
            return group
        }
        return visibleCommitteeGroups(
            groups: groups,
            secretaryCommittee: secretaryCommittee,
            showInactive: showInactive,
            query: query.isEmpty ? nil : query
        )
    }

    /// Canonical prioritized, deduplicated unified Inbox projection from `senate-app-core`.
    var inboxFeed: InboxFeed {
        if agentFilter == nil && query.isEmpty {
            return state.inboxFeed
        }
        return projectInboxFeed(
            state: state,
            agentFilter: agentFilter,
            query: query.isEmpty ? nil : query
        )
    }

    /// Active conferences and, with Show inactive, their archives.
    var sidebarConferences: [ConferenceSummaryView] {
        let q = query
        return state.conferences.filter { conf in
            (showInactive || conf.isActive)
                && (q.isEmpty
                    || conf.topic.localizedCaseInsensitiveContains(q)
                    || conf.id.localizedCaseInsensitiveContains(q)
                    || conf.convener.localizedCaseInsensitiveContains(q)
                    || conf.seats.contains {
                        $0.target.localizedCaseInsensitiveContains(q)
                            || ($0.committee?.localizedCaseInsensitiveContains(q) ?? false)
                            || ($0.participant?.localizedCaseInsensitiveContains(q) ?? false)
                    })
        }
    }

    /// Match the wire identity used by both the seat and the session tree.
    /// Session IDs are the navigation keys, and only readable sessions have chat.
    func conferenceDelegateSession(for seat: ConferenceSeatView) -> SessionLine? {
        guard seat.ephemeral || seat.status == "delegate", let participant = seat.participant else { return nil }
        return state.groups.lazy.flatMap(\.sessions).first { $0.readable && $0.mention == participant }
    }

    /// Every session visible in the sidebar's Committees list, top to bottom.
    var sidebarSessions: [SessionLine] {
        sidebarGroups.flatMap(\.sessions)
    }

    /// Focus and open Committees (⌘3): selects the current committee or first
    /// visible committee, unfolds it, and focuses the sidebar list.
    func focusCommittees() {
        let currentCommittee: String? = switch place {
        case let .committee(name): name
        case let .session(id): session(id)?.committee
        case let .threads(name): name
        case let .thread(key): key.split(separator: ":").first.map(String.init)
        default: nil
        }
        let hidden = secretaryCommittee
        if let currentCommittee, currentCommittee != hidden,
           sidebarGroups.contains(where: { ($0.committee ?? "") == currentCommittee }) {
            folded.remove(currentCommittee)
            select(.committee(currentCommittee))
        } else if let first = sidebarGroups.first(where: { $0.committee != nil }) ?? sidebarGroups.first {
            folded.remove(first.id)
            select(.committee(first.committee ?? ""))
        } else if let firstRoster = roster.first(where: { $0.committee != hidden && isActive($0) })
                    ?? roster.first(where: { $0.committee != hidden }) {
            select(.committee(firstRoster.committee))
        } else if let firstConf = sidebarConferences.first {
            select(.conference(firstConf.id))
        }
        committeeFocusRequests += 1
    }

    /// The session above (`-1`) or below (`+1`) the open one in the sidebar's
    /// visible Committees list; from anywhere else, the first or the last.
    func moveSidebarSession(_ step: Int) {
        let all = sidebarSessions
        guard !all.isEmpty else { return }
        if case let .session(id) = place, let i = all.firstIndex(where: { $0.sessionId == id }) {
            let j = min(max(i + step, 0), all.count - 1)
            place = .session(all[j].sessionId)
        } else {
            place = .session((step > 0 ? all.first : all.last)!.sessionId)
        }
        if let key = all.first(where: { if case let .session(id) = place { $0.sessionId == id } else { false } })?.committee {
            folded.remove(key)
        }
    }

    /// The number of items that need attention in each section.
    func count(_ section: Section) -> Int {
        switch section {
        case .inbox: Int(state.inboxFeed.counts.needsMe)
        case .commissions: state.commissions.filter { $0.bucket != "in_progress" }.count
        case .conferences: state.conferences.count(where: \.isActive)
        case .approvals: approvalsCount
        case .senates, .history: 0
        }
    }

    // MARK: From the core

    func handle(_ event: CoreEvent) {
        switch event {
        case let .state(next): Perf.measure("apply", "\(next.inbox.count) threads") { apply(next) }
        case let .approval(approval): notifier.approvalRequested(approval)
        case let .person(note): notifier.forPerson(note)
        case let .prompt(session): notifier.promptWaiting(session)
        }
    }

    private func apply(_ next: AppState) {
        Mentions.shared.update()
        // An approval answered anywhere takes its banner down.
        let still = Set(next.approvals.map(\.id))
        for gone in state.approvals.map(\.id) where !still.contains(gone) {
            notifier.withdrawApproval(gone)
        }
        state = next
        if next.online { Perf.online() }
        if applyDock { Dock.badge(state.online ? waitingCount : 0) }
        if let filter = agentFilter, !state.agents.contains(where: { $0.path == filter }) {
            agentFilter = nil
        }
        if let timeline, let line = session(timeline.sessionId) {
            timeline.working = line.working || timeline.working && line.status == .working
        }
        // The secretary read again when its session comes, goes or changes.
        let seat = secretaryLine(in: next).map { "\($0.sessionId) \($0.status)" } ?? "none"
        if state.online, seat != secretarySeat || secretary == nil {
            secretarySeat = seat
            Task { await refreshSecretary() }
        }
        if case .secretary = place { syncTimeline() }
        if case let .conference(id) = place {
            Task { await loadConference(id) }
        }
    }

    // MARK: The default secretary

    /// The machine's default secretary, as last read (nil: not read yet).
    private(set) var secretary: SecretaryView?
    /// A first message on its way: the secretary started, then seated.
    private(set) var secretaryStarting = false
    /// Why it could not be started, in the daemon's words.
    private(set) var secretaryError: String?
    @ObservationIgnored private var secretarySeat = ""

    /// Its session on this machine, when it has one.
    var secretarySession: SessionLine? { secretaryLine(in: state) }

    private func secretaryLine(in state: AppState) -> SessionLine? {
        let committee = secretary?.committee ?? "office"
        let alias = secretary?.alias ?? "secretary"
        guard secretary?.state != .elsewhere else { return nil }
        for group in state.groups {
            if let line = group.sessions.first(where: { line in
                line.committee == committee
                    && (secretary?.senator.map { line.mention.contains($0) } ?? false || line.displayName == alias)
            }) {
                return line
            }
        }
        return nil
    }

    func refreshSecretary() async {
        guard let core, state.online else { return }
        if let read = try? await core.defaultSecretary() {
            secretary = read
            syncTimeline()
        }
    }

    /// Ask the secretary what the person wrote: start it first when it does
    /// not run (the daemon's ensure, as the person), wait for its session to
    /// be seated here, then say it as the composer does.
    func askSecretary() async {
        let key = draftKey(.secretaryIntro)
        let body = input.draft(key).text
        guard !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            actionError = L("error.empty_reply")
            return
        }
        guard let core else { return }
        secretaryError = nil
        if secretary?.state != .running || secretarySession == nil {
            secretaryStarting = true
            defer {
                secretaryStarting = false
                syncTimeline()
            }
            do {
                secretary = try await core.ensureSecretary(userVerified: false)
            } catch {
                secretaryError = describe(error)
                await refreshSecretary()
                return
            }
            // The daemon publishes the sessions after it; a minute at most.
            for _ in 0..<600 where secretarySession == nil {
                try? await Task.sleep(for: .milliseconds(100))
            }
        }
        guard let line = secretarySession else {
            secretaryError = L("secretary.not_seated")
            return
        }
        if await run("say:\(line.sessionId)", { core in
            try await core.say(sessionId: line.sessionId, body: body)
        }) {
            input.clearSent(key, text: body)
        }
    }

    /// Bring back a secretary stopped on purpose.
    func restoreSecretary() async {
        secretaryError = nil
        if let hosted = secretarySession?.hosted {
            await restore(hosted)
        } else {
            await run("session:office::secretary") { core in
                try await core.restoreSession(label: "\(self.secretary?.committee ?? "office")::\(self.secretary?.alias ?? "secretary")")
            }
        }
        await refreshSecretary()
    }

    // MARK: Notifications

    /// What a person did with a notification.
    func perform(_ action: NotificationAction) async {
        switch action {
        case let .openThread(committee, root):
            place = .thread("\(committee):\(root)")
            showWindow()
        case let .reply(committee, root, body):
            await reply(committee: committee, root: root, body: body, key: "\(committee):\(root)")
        case let .take(committee, root):
            await run("\(committee):\(root)") { core in
                try await core.take(committee: committee, thread: root)
            }
        case .openApprovals:
            show(.approvals)
        case let .approve(id, allow):
            await run("approval:\(id)") { core in
                try await core.approve(id: id, decision: allow ? .allow : .deny, userVerified: false)
            }
        case let .openSession(sessionId):
            // That exact session's page; if it has gone, the approvals, and why.
            if session(sessionId) != nil {
                place = .session(sessionId)
                showWindow()
            } else {
                actionError = L("error.prompt_gone")
                show(.approvals)
            }
        case let .attach(sessionId):
            // That exact session, and only while its prompt still waits:
            // never whatever holds its alias now.
            guard let session = waitingSession(sessionId) else {
                actionError = L("error.prompt_gone")
                show(.approvals)
                return
            }
            attach(session)
        }
    }

    /// The hosted session with this id, if a prompt still waits in it.
    func waitingSession(_ sessionId: String) -> HostedSession? {
        state.sessions.first { $0.sessionId == sessionId && $0.promptSince != nil }
    }

    /// Ask for notification permission (Settings).
    func requestNotifications() async -> Bool {
        await notifier.requestAuthorization()
    }

    func notificationsAuthorized() async -> Bool {
        await notifier.authorized()
    }

    // MARK: Window

    func attach(openWindow: OpenWindowAction, openSettings: OpenSettingsAction) {
        let first = self.openWindow == nil
        self.openWindow = openWindow
        self.openSettings = openSettings
        guard first else { return }
        // ⌘, opens Settings from any of the app's windows.
        NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            let command = event.modifierFlags.intersection(.deviceIndependentFlagsMask) == .command
            // The comma key by its place too: an input method may type "，" there.
            guard command, event.charactersIgnoringModifiers == "," || event.keyCode == 43 else { return event }
            MainActor.assumeIsolated { self?.openSettings?() }
            return nil
        }
        if let v = ProcessInfo.processInfo.environment[Self.showEnv], !v.isEmpty {
            show(.inbox)
        }
        // The Markdown store, warmed off the main thread. (The page itself
        // loads when first shown: a web view loaded outside a window does
        // not draw once it is put in one.)
        _ = ConversationPage.markdown
        Perf.tour(self)
        Perf.sessionTour(self)
        #if DEBUG
        if let dir = Snapshot.directory {
            show(.inbox)
            Snapshot.run(self, into: dir)
        }
        #endif
    }

    func show(_ section: Section) {
        place = .section(section)
        showWindow()
    }

    /// Bring the window forward, on whatever it last showed.
    func showWindow() {
        openWindow?(id: Self.windowID)
        NSApplication.shared.activate()
    }

    /// The home view itself: everything that waits, no thread open.
    func showHome() {
        place = .section(.inbox)
        showWindow()
    }

    // MARK: Actions

    /// Try to reach the daemon now rather than after the current wait.
    func reconnect() {
        guard let core else {
            connect()
            return
        }
        do { try core.reconnect() } catch { actionError = describe(error) }
    }

    func refresh() {
        guard let core else { return }
        do { try core.refresh() } catch { actionError = describe(error) }
    }

    /// Read the open thread (which marks it seen). Called when it is
    /// chosen and whenever its row says something new was said.
    func deskItem(_ entry: DocketEntry) async throws -> DeskItemView {
        guard let core else { throw CoreError.NotStarted }
        return try await core.deskItem(committee: entry.committee, seq: entry.seq)
    }

    func newDeskActionId() throws -> String {
        guard let core else { throw CoreError.NotStarted }
        return core.newDeskActionId()
    }

    /// Decide an item on the Speaker's desk: forward, refuse, answer as the
    /// Speaker, or close. A retry sends the same `id`.
    func decideDeskItem(_ entry: DocketEntry, itemId: String, id: String, choice: DeskChoice) async throws -> DeskOutcomeView {
        guard let core else { throw CoreError.NotStarted }
        return try await core.deskDecide(committee: entry.committee, seq: entry.seq, itemId: itemId, id: id, decision: choice, userVerified: false)
    }

    /// Toggle local receiver-side opt-in bypass for unverified cross-committee execution requests.
    func setUnsafeIgnoreExecutionAuth(_ enabled: Bool) async -> Bool {
        guard let core else { return false }
        return await run("unsafe-mode") { core in
            _ = try await core.setUnsafeIgnoreExecutionAuth(enabled: enabled, userVerified: false)
        }
    }

    func loadThread(_ row: InboxThread) async {
        await loadThread(committee: row.committee, root: row.root)
    }

    /// A thread a link showed without the person's click: read without
    /// moving its read marker, until they open it themselves.
    @ObservationIgnored var unreadShown: String?

    func loadThread(committee: String, root: UInt64) async {
        guard let core else { return }
        let key = "\(committee):\(root)"
        let peek = unreadShown == key
        do {
            let view = try await Perf.measure("thread", "#\(root)") {
                peek ? try await core.threadPeek(committee: committee, thread: root)
                    : try await core.thread(committee: committee, thread: root)
            }
            guard selectedThread == key else { return }
            thread = view
            threadError = nil
        } catch {
            guard selectedThread == key else { return }
            threadError = describe(error)
        }
    }

    /// The thread shown for `row`: the one read for it, if that is it.
    func threadView(for row: InboxThread) -> ThreadView? {
        guard let thread, thread.committee == row.committee, thread.root == row.root else {
            return nil
        }
        return thread
    }

    func sendReply(_ thread: InboxThread) async {
        await sendReply(committee: thread.committee, root: thread.root)
    }

    /// Reply in a thread with what is written to it.
    func sendReply(committee: String, root: UInt64) async {
        let key = draftKey(.thread(committee: committee, root: root))
        let body = input.draft(key).text
        if await reply(committee: committee, root: root, body: body, key: "\(committee):\(root)") {
            input.clearSent(key, text: body)
            if let row = row("\(committee):\(root)") {
                await loadThread(row)
            } else {
                await loadThread(committee: committee, root: root)
            }
        }
    }

    /// Reply in a thread as the person; `key` is the row that waits.
    @discardableResult
    func reply(committee: String, root: UInt64, body: String, key: String) async -> Bool {
        guard !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            actionError = L("error.empty_reply")
            return false
        }
        return await run(key) { core in
            try await core.reply(committee: committee, thread: root, body: body)
        }
    }

    func take(_ thread: InboxThread) async {
        await take(committee: thread.committee, root: thread.root)
    }

    func take(committee: String, root: UInt64) async {
        await run("\(committee):\(root)") { core in
            try await core.take(committee: committee, thread: root)
        }
    }

    func close(_ thread: InboxThread) async {
        await close(committee: thread.committee, root: thread.root)
    }

    @discardableResult
    func close(committee: String, root: UInt64) async -> Bool {
        let ok = await run("\(committee):\(root)") { core in
            try await core.close(committee: committee, thread: root)
        }
        if ok { await threads.refresh(committee) }
        return ok
    }

    @discardableResult
    func markRead(committee: String, root: UInt64, seen: UInt64) async -> Bool {
        let ok = await run("\(committee):\(root)") { core in
            try await core.markRead(committee: committee, thread: root, seen: seen)
        }
        if ok { threads.markSeen("\(committee):\(root)") }
        return ok
    }

    func accept(_ thread: InboxThread) async {
        await accept(committee: thread.committee, root: thread.root)
    }

    func accept(committee: String, root: UInt64) async {
        await run("\(committee):\(root)") { core in
            try await core.accept(committee: committee, thread: root)
        }
    }

    func loadConference(_ id: String) async {
        guard let core else { return }
        do {
            let detail = try await core.conferenceDetail(id: id)
            guard case let .conference(current) = place, current == id else { return }
            conference = detail
            conferenceError = nil
        } catch {
            guard case let .conference(current) = place, current == id else { return }
            conferenceError = describe(error)
        }
    }

    func startConference(_ id: String) async {
        await run("conf:\(id)") { core in
            _ = try await core.startConference(id: id)
        }
        await loadConference(id)
    }

    func sendConferenceMessage(_ id: String) async {
        let key = draftKey(.conference(id))
        let body = input.draft(key).text
        guard !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            actionError = L("error.empty_reply")
            return
        }
        var updated: ConferenceDetailView?
        let ok = await run("conf:\(id)") { core in
            updated = try await core.postConferenceMessage(id: id, body: body)
        }
        if ok {
            input.clearSent(key, text: body)
            if let updated { conference = updated }
        }
    }

    func adjournConference(_ id: String, summary: String, decisions: [String]) async {
        let ok = await run("conf:\(id)") { core in
            _ = try await core.adjournConference(id: id, summary: summary, decisions: decisions)
        }
        if ok {
            await loadConference(id)
        }
    }

    @discardableResult
    func decide(_ approval: ApprovalRequest, _ decision: ApprovalDecision) async -> Bool {
        await run("approval:\(approval.id)") { core in
            try await core.approve(id: approval.id, decision: decision, userVerified: false)
        }
    }

    /// Open a hosted session's built-in terminal inside Senate.
    func attach(_ session: HostedSession) {
        let current = UserDefaults.standard.string(forKey: SessionViewMode.key)
            .flatMap(SessionViewMode.init(rawValue:)) ?? .chat
        if current == .chat {
            UserDefaults.standard.set(SessionViewMode.terminal.rawValue, forKey: SessionViewMode.key)
        }
        select(.session(session.sessionId))
        showWindow()
    }

    /// Force Stop: end its terminal now, without waiting for a checkpoint.
    @discardableResult
    func stop(_ session: HostedSession) async -> Bool {
        await run("session:\(session.label)") { core in
            try await core.stopSession(label: session.label)
        }
    }

    /// Answer the permission prompt waiting in a hosted terminal, as the
    /// person: the daemon answers it as they would there, and notes it in
    /// the committee log.
    @discardableResult
    func decide(_ session: HostedSession, _ decision: ApprovalDecision) async -> Bool {
        await run("session:\(session.label)") { core in
            try await core.approveSession(label: session.label, decision: decision, userVerified: false)
        }
    }

    /// Stop, as the person sees it: ask it for a checkpoint, then stop it;
    /// `resumeAny` brings it back where it was.
    @discardableResult
    func pause(_ session: HostedSession) async -> Bool {
        await run("session:\(session.label)") { core in
            try await core.pauseSession(label: session.label)
        }
    }

    /// Say what the person wrote to a session's senator, as them: a note in
    /// its committee's log, delivered to the session.
    func say(to session: SessionLine) async {
        let key = draftKey(.session(session.sessionId))
        let draft = input.draft(key)
        let text = draft.text
        let files = draft.attachments
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !files.isEmpty else {
            actionError = L("error.empty_reply")
            return
        }
        if await sendSessionNote(to: session, text: text, files: files) {
            input.clearSent(key, text: text, attachments: files)
        }
    }

    /// Post the session composer’s note, including any staged attachments.
    func sendSessionNote(to session: SessionLine, text: String, files: [Attachment]) async -> Bool {
        let id = session.sessionId
        let key = "say:\(id)"
        guard !isBusy(key) else { return false }
        var sent: SentNote?
        var body = text
        guard await run(key, { core in
            // Each file staged in the session's drops, one after another;
            // the note names where the agent reads them.
            var paths: [String] = []
            for file in files {
                let path = try await core.sessionDrop(sessionId: id, name: file.name, bytes: file.data)
                if file.thumbnail != nil { Thumbnails.remember(path: path, data: file.data) }
                paths.append(path)
            }
            body = Attachment.noteBody(text, paths: paths)
            sent = try await core.say(sessionId: id, body: body)
        }), let sent else { return false }
        sentNotes[id, default: []].append(
            SentLocal(committee: sent.committee, seq: sent.seq, text: body, at: Date())
        )
        // Not delivered by then: shown as queued.
        Task { @MainActor [weak self] in
            try? await Task.sleep(for: .seconds(21))
            if let notes = self?.sentNotes[id] { self?.sentNotes[id] = notes }
        }
        return true
    }

    /// The notes sent to a session still to show: those its conversation
    /// does not carry yet (as a card with the same committee and seq).
    /// What it carries is dropped.
    func unconfirmed(_ sessionId: String, in items: [TimelineEntry]) -> [SentLocal] {
        guard let notes = sentNotes[sessionId], !notes.isEmpty else { return [] }
        let carried = Set(items.compactMap { item -> String? in
            guard case let .senate(m) = item.body, let c = m.committee, let seq = m.seq else { return nil }
            return "\(c)#\(seq)"
        })
        let left = notes.filter { !carried.contains("\($0.committee)#\($0.seq)") }
        if left.count != notes.count {
            // Not during the view update that asked: on the next turn.
            Task { @MainActor in self.sentNotes[sessionId] = left.isEmpty ? nil : left }
        }
        return left
    }

    @discardableResult
    func restore(_ session: HostedSession) async -> Bool {
        await run("session:\(session.label)") { core in
            try await core.restoreSession(label: session.label)
        }
    }

    @discardableResult
    func resume(_ session: HostedSession) async -> Bool {
        await run("session:\(session.label)") { core in
            try await core.resumeSession(label: session.label)
        }
    }

    /// The one Resume a stopped session offers: a paused one resumes at its
    /// checkpoint, a stopped or ended one is restored.
    @discardableResult
    func resumeAny(_ session: HostedSession) async -> Bool {
        if session.paused { return await resume(session) }
        return await restore(session)
    }

    /// The launch profiles the daemon's machine has (none when it cannot say).
    func launchProfiles() async -> [LaunchProfileView] {
        guard let core else { return [] }
        return (try? await core.launchProfiles()) ?? []
    }

    /// Start a hosted session on `committee` in `cwd`, as the person: with a
    /// launch profile or a runtime, an optional alias and first prompt. Nil
    /// when it did not start (`actionError` says why).
    func spawnSession(
        committee: String, profile: String?, runtime: String?, cwd: String, alias: String?, prompt: String?
    ) async -> SpawnedSession? {
        var spawned: SpawnedSession?
        _ = await run("spawn:\(committee)") { core in
            spawned = try await core.spawnSession(
                committee: committee, profile: profile, runtime: runtime, cwd: cwd, alias: alias, prompt: prompt)
        }
        if let warning = spawned?.modelWarning { actionError = warning }
        return spawned
    }

    /// Open a session just started once this machine lists it (the daemon
    /// publishes its sessions a moment after it starts one; ten seconds at
    /// most).
    func openWhenListed(_ sessionId: String) async {
        for _ in 0..<100 where session(sessionId) == nil {
            try? await Task.sleep(for: .milliseconds(100))
        }
        if session(sessionId) != nil { place = .session(sessionId) }
    }

    /// Every directory a session on this machine runs in, for choosing
    /// where a new one starts.
    var sessionDirectories: [String] {
        Array(Set(state.sessions.map(\.dir))).sorted()
    }

    private func runInTerminal(_ command: (any AppCoreProtocol) throws -> TerminalCommand) {
        guard let core else { return }
        do {
            try Terminal.run(command(core))
            actionError = nil
        } catch {
            actionError = describe(error)
        }
    }

    func isBusy(_ key: String) -> Bool { busy.contains(key) }

    @discardableResult
    /// Read the archived committees (while "Show archived" is on).
    func loadArchived() async {
        guard showArchived, let core else { return }
        do {
            let names = try await core.archivedCommittees()
            if showArchived { archived = names.sorted() }
        } catch {
            actionError = describe(error)
        }
    }

    /// Unarchive a committee: the Speaker in person only, which the server
    /// checks; a refusal is shown as it says. It comes back among the
    /// committees with the core's next state.
    @discardableResult
    func unarchive(_ committee: String) async -> Bool {
        let ok = await run("unarchive:\(committee)") { core in
            try await core.unarchiveCommittee(committee: committee)
        }
        if ok { archived.removeAll { $0 == committee } }
        await loadArchived()
        return ok
    }

    @discardableResult
    func run(_ key: String, _ op: (any AppCoreProtocol) async throws -> Void) async -> Bool {
        guard let core else { return false }
        busy.insert(key)
        defer { busy.remove(key) }
        do {
            try await op(core)
            actionError = nil
            return true
        } catch {
            actionError = describe(error)
            Log.app.notice("\(key, privacy: .public): \(self.actionError ?? "", privacy: .public)")
            return false
        }
    }
}

extension ConferenceSummaryView {
    var isActive: Bool { state == "convening" || state == "in_session" }
    var seatedCount: Int { seats.count { $0.participant != nil } }
}

extension ConferenceSeatView {
    var committeeLabel: String { committee ?? target }
}

/// What the core tells the app, in the order it says it.
enum CoreEvent: Sendable {
    case state(AppState)
    case approval(ApprovalRequest)
    case person(PersonNote)
    case prompt(HostedSession)
}

/// The core's listener: called on the core's threads, it only yields each
/// callback into the stream `CoreStore` reads on the main actor.
nonisolated final class CoreEvents: CoreListener {
    private let continuation: AsyncStream<CoreEvent>.Continuation

    init(_ continuation: AsyncStream<CoreEvent>.Continuation) {
        self.continuation = continuation
    }

    func onState(state: AppState) { continuation.yield(.state(state)) }
    func onApprovalRequested(approval: ApprovalRequest) { continuation.yield(.approval(approval)) }
    func onForPerson(note: PersonNote) { continuation.yield(.person(note)) }
    func onPromptWaiting(session: HostedSession) { continuation.yield(.prompt(session)) }
}

/// An error as the user should read it. What the core words (`Invalid`,
/// `Failed`) is already in the app's language.
func describe(_ error: Error) -> String {
    switch error {
    case let e as CoreError:
        switch e {
        case .NotStarted: L("error.not_started")
        case .AlreadyStarted: L("error.already_started")
        case let .Invalid(message), let .Failed(message), let .Setup(message): message
        }
    default:
        error.localizedDescription
    }
}

extension AppState {
    /// Before the core's first snapshot.
    nonisolated static let placeholder = AppState(
        online: false,
        offlineReason: nil,
        person: nil,
        senates: [],
        agents: [],
        menu: MenuState(
            title: L("menu.offline"),
            tooltip: L("menu.offline"),
            pending: L("menu.daemon_down"),
            lines: [],
            docket: nil,
            prompts: nil,
            badge: nil
        ),
        inbox: [],
        commissions: [],
        inboxFeed: InboxFeed(items: [], counts: InboxCounts(all: 0, needsMe: 0, sent: 0, gates: 0)),
        approvals: [],
        codex: [],
        docket: [],
        sessions: [],
        groups: [],
        counts: Counts(threads: 0, approvals: 0, codex: 0, docket: 0, prompts: 0, forPerson: 0, pending: 0),
        unsafeIgnoreExecutionAuth: false,
        conferences: [],
        lastError: nil
    )
}

extension ConferenceSummaryView: @retroactive Identifiable {}

extension InboxThread {
    /// A thread that is in no inbox, as its read says: its title, kind and
    /// state, and nothing waiting on anyone.
    init(read view: ThreadView) {
        let root = view.events.first { $0.seq == view.root } ?? view.events.first
        self.init(
            committee: view.committee, root: view.root, updated: view.events.last?.seq ?? view.root,
            title: view.title, kind: root?.kind ?? "", kindLabel: view.kindLabel,
            state: view.state ?? "active", stateLabel: view.stateLabel ?? "",
            from: root?.by ?? "", onBehalfOf: nil, to: root?.to ?? [], since: root?.at ?? .now,
            owner: nil, triage: nil, triageLabel: nil, reason: nil, escalatedTo: nil, takeover: nil,
            answered: false, forPerson: false, asker: root?.by ?? "", forAgents: [], escalated: false,
            toDecide: false, unread: false, newsFrom: nil, newsKind: nil, newsKindLabel: nil, newsLine: nil,
            phase: view.phase, artifacts: view.artifacts, nextOwner: view.nextOwner,
            awaitingAcceptance: view.awaitingAcceptance, linkedDownstream: nil)
    }
}

extension InboxThread: @retroactive Identifiable {
    /// Unique across committees: what drafts and busy rows are keyed by.
    var key: String { "\(committee):\(root)" }
    public var id: String { key }
}

extension ApprovalRequest: @retroactive Identifiable {}

extension CodexThreadInfo: @retroactive Identifiable {
    public var id: String { thread }
}

extension SenateInfo: @retroactive Identifiable {
    public var id: String { key }
}

extension AgentInfo: @retroactive Identifiable {
    public var id: String { "\(senate)|\(path)" }
}

extension CommitteeLine: @retroactive Identifiable {
    public var id: String { "\(agent)|\(committee)" }
}

extension DocketSenate: @retroactive Identifiable {
    public var id: String { senate }
}

extension DocketCommittee: @retroactive Identifiable {
    public var id: String { committee }
}

extension DocketEntry: @retroactive Identifiable {
    public var id: String { "\(committee):\(seq)" }
}

extension RosterCommittee: @retroactive Identifiable {
    public var id: String { committee }
}

extension RosterMember: @retroactive Identifiable {
    public var id: String { senatorId }
}

extension SeatLine: @retroactive Identifiable {
    public var id: String { agent }
}

extension SessionLine {
    /// Short session name inside a committee section (e.g. `main` instead of
    /// `commons::main` when inside `commons`; falls back to `displayName` if
    /// there is no committee or no matching prefix).
    var shortDisplayName: String {
        shortSessionName(displayName: displayName, committee: committee)
    }

    func shortDisplayName(in groupCommittee: String?) -> String {
        shortSessionName(displayName: displayName, committee: groupCommittee ?? committee)
    }
}

/// A note sent to a session from the app, until its conversation shows it.
struct SentLocal: Equatable {
    let committee: String
    let seq: UInt64
    let text: String
    let at: Date

    /// Not delivered after a little while: the session is not taking it
    /// now (stopped, busy); it waits in its queue.
    func queued(now: Date) -> Bool { now.timeIntervalSince(at) > 20 }
}
