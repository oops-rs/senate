import Foundation
import Network
import SenateCore
import Testing
@testable import Senate

/// The keychain, in memory.
nonisolated final class MemoryKeychain: MachineKeychain, @unchecked Sendable {
    private let lock = NSLock()
    private var items: [String: Machine] = [:]

    func all() -> [Machine] { lock.withLock { Array(items.values) } }
    func save(_ machine: Machine) throws { lock.withLock { items[machine.id] = machine } }
    func delete(_ id: String) { _ = lock.withLock { items.removeValue(forKey: id) } }
}

func machine(pin: String = String(repeating: "ab", count: 32), name: String = "studio",
             speaker: Bool = false, control: Bool = true) -> Machine {
    Machine(enrolled: EnrolledDevice(
        config: RemoteConfig(at: "192.168.1.5:9443", host: "h", cert: "c", key: "k"),
        deviceId: String(repeating: "cd", count: 32), name: "phone", hostPin: pin,
        expires: Int64(Date.now.timeIntervalSince1970) + 3600,
        scopes: RemoteScopes(watch: true, attach: false, appRead: true, appControl: control, appSpeaker: speaker)
    ), name: name)
}

func makeSessionLine(
    id: String = "s-1",
    displayName: String = "commons::main",
    committee: String? = "commons",
    active: Bool = true,
    mention: String = "[senator::main]"
) -> SessionLine {
    SessionLine(
        sessionId: id,
        displayName: displayName,
        mention: mention,
        committee: committee,
        chair: false,
        runtime: "claude",
        model: nil,
        dir: "/tmp/repo",
        branch: "main",
        title: nil,
        status: active ? .idle : .stopped,
        statusLabel: active ? "idle" : "stopped",
        working: false,
        unread: 0,
        lastActivity: .now,
        active: active,
        hosted: nil,
        readable: true
    )
}

func makeInboxThread(
    committee: String = "commons",
    root: UInt64 = 1,
    title: String = "Thread",
    forPerson: Bool = true,
    toDecide: Bool = false
) -> InboxThread {
    InboxThread(
        committee: committee, root: root, updated: root, title: title,
        kind: "question", kindLabel: "Question", state: "suspended", stateLabel: "waiting",
        from: "[senator::main]", onBehalfOf: nil, to: [], since: .now, owner: nil,
        triage: nil, triageLabel: nil, reason: nil, escalatedTo: nil, takeover: nil,
        answered: false, forPerson: forPerson, asker: "[senator::main]", forAgents: [],
        escalated: toDecide, toDecide: toDecide, unread: true,
        newsFrom: nil, newsKind: nil, newsKindLabel: nil, newsLine: nil,
        phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false, linkedDownstream: nil
    )
}

func makeCommission(
    committee: String = "commons",
    root: UInt64 = 1,
    title: String = "Commission"
) -> CommissionThread {
    CommissionThread(
        committee: committee, root: root, updated: root, title: title,
        bucket: "in_progress", bucketLabel: "In progress", state: "processing", stateLabel: "in progress",
        owner: nil, summaryLine: nil, unread: false, since: .now,
        originLabel: nil, phase: nil, artifacts: [], nextOwner: nil,
        awaitingAcceptance: false, linkedDownstream: nil
    )
}

func makeConference(id: String, state: String) -> ConferenceSummaryView {
    ConferenceSummaryView(
        id: id, topic: "Topic \(id)", convener: "[senator::chair]",
        state: state, stateLabel: state, seats: [], linkedThreadsCount: 0,
        round: 1, agentHopsRemaining: 2, createdAt: .now, adjournedAt: nil, report: nil
    )
}

func makeAppState(
    inbox: [InboxThread] = [],
    commissions: [CommissionThread] = [],
    approvals: [ApprovalRequest] = [],
    docket: [DocketSenate] = [],
    groups: [SessionGroup] = [],
    conferences: [ConferenceSummaryView] = []
) -> AppState {
    let emptyFeed = InboxFeed(
        items: [],
        commissions: [],
        working: [],
        counts: InboxCounts(
            all: 0,
            approvals: 0,
            threads: 0,
            commissions: 0,
            deduplicatedCommissions: 0,
            actionableBadge: 0,
            working: 0
        )
    )
    var state = AppState(
        online: true, offlineReason: nil, person: "wendell", senates: [], agents: [],
        menu: MenuState(title: "", tooltip: "", pending: "", lines: [], docket: nil, prompts: nil, badge: nil),
        inbox: inbox, commissions: commissions, inboxFeed: emptyFeed, approvals: approvals, codex: [],
        docket: docket, sessions: [], groups: groups,
        counts: Counts(threads: UInt32(inbox.count), approvals: UInt32(approvals.count), codex: 0,
                       docket: 0, prompts: 0, forPerson: UInt32(inbox.filter(\.forPerson).count),
                       pending: UInt32(inbox.filter(\.forPerson).count + approvals.count)),
        unsafeIgnoreExecutionAuth: false, conferences: conferences, lastError: nil
    )
    state.inboxFeed = projectInboxFeed(state: state, agentFilter: nil, query: nil)
    return state
}

@MainActor
struct MachineStoreTests {
    @Test func pairingAddsSelectsAndRemembersTheMac() throws {
        let defaults = UserDefaults(suiteName: "machine-tests-\(UUID())")!
        let keychain = MemoryKeychain()
        let store = MachineStore(keychain: keychain, defaults: defaults)
        #expect(store.machines.isEmpty && store.selected == nil)
        let first = machine()
        try store.add(first)
        let second = machine(pin: String(repeating: "ef", count: 32), name: "laptop")
        try store.add(second)
        #expect(store.selected?.id == second.id)
        store.select(first.id)
        // A new store reads the keychain and the last selection back.
        let again = MachineStore(keychain: keychain, defaults: defaults)
        #expect(again.machines.map(\.name) == ["laptop", "studio"])
        #expect(again.selected?.id == first.id)
        #expect(again.matching(pinPrefix: String(repeating: "ef", count: 8))?.name == "laptop")
        again.moved(first.id, to: "10.0.0.7:9443")
        #expect(MachineStore(keychain: keychain, defaults: defaults).selected?.at == "10.0.0.7:9443")
        again.remove(first.id)
        #expect(again.selected?.id == second.id)
        #expect(keychain.all().count == 1)
    }

    @Test func aDeviceNameIsASlugTheMacAccepts() {
        #expect(deviceSlug("Wendell’s iPhone Duo") == "wendells-iphone-duo")
        #expect(deviceSlug("  ") == "iphone")
        #expect(deviceSlug("Ünïcode Pad 2") == "unicode-pad-2")
        #expect(deviceSlug(String(repeating: "a", count: 90)).count == 63)
    }

    @Test func theGrantReadsInAFewWords() {
        #expect(machine(speaker: true).scopes.summary.contains("Speaker"))
        #expect(!machine().scopes.summary.contains("Speaker"))
    }
}

/// A core that records what it is asked, for the store's gating.
nonisolated final class FakeCore: AppCoreProtocol, @unchecked Sendable {
    private let lock = NSLock()
    private var _calls: [String] = []
    private var listener: CoreListener?
    var calls: [String] { lock.withLock { _calls } }
    private func record(_ call: String) { lock.withLock { _calls.append(call) } }

    var secretaryToReturn = SecretaryView(
        committee: "office", alias: "secretary", senator: "secretary",
        state: .notRecorded, action: nil
    )
    var stateOnEnsure: AppState?

    func emitState(_ state: AppState) {
        listener?.onState(state: state)
    }

    func start(listener: CoreListener) throws {
        lock.withLock { self.listener = listener }
    }
    func snapshot() -> AppState { fatalError("not used") }
    func restartConnection() { record("restart") }
    func updateEndpoint(at: String) throws -> Bool { record("endpoint \(at)"); return true }
    func isRemote() -> Bool { true }
    func approve(id: String, decision: ApprovalDecision, userVerified: Bool) async throws {
        record("approve \(id) verified=\(userVerified)")
    }
    func reply(committee: String, thread: UInt64, body: String) async throws { record("reply \(body)") }
    func defaultSecretary() async throws -> SecretaryView { secretaryToReturn }
    func ensureSecretary(userVerified: Bool) async throws -> SecretaryView {
        record("ensureSecretary verified=\(userVerified)")
        let running = SecretaryView(committee: "office", alias: "secretary", senator: "secretary",
                                    state: .running, action: "started")
        secretaryToReturn = running
        if let stateOnEnsure { listener?.onState(state: stateOnEnsure) }
        return running
    }
    func say(sessionId: String, body: String) async throws -> SentNote {
        record("say \(sessionId):\(body)")
        return SentNote(committee: "office", seq: 1)
    }

    // Not used by these tests.
    func observeHistorySession(id _: String) async throws -> String? { nil }
    func observeInstallationId() async throws -> String { "" }
    func observeSeatIdentity(id _: String, committee _: String) async throws -> String? { nil }
    func accept(committee _: String, thread _: UInt64) async throws {}
    func adjournConference(id _: String, summary _: String, decisions _: [String]) async throws -> ConferenceSummaryView { fatalError() }
    func approveSession(label _: String, decision _: ApprovalDecision, userVerified _: Bool) async throws {}
    func archivedCommittees() async throws -> [String] { [] }
    func askSession(sessionId _: String, body _: String) async throws -> SentNote { fatalError() }
    func attachTerminal(label _: String) throws -> TerminalCommand { fatalError() }
    func attachTerminalForSession(sessionId _: String) -> TerminalCommand { fatalError() }
    func close(committee _: String, thread _: UInt64) async throws {}
    func codexTerminal(threadId _: String?) throws -> TerminalCommand { fatalError() }
    func committeeThreads(committee _: String, includeArchived _: Bool, limit _: UInt32?, cursor _: String?) async throws -> CommitteeThreadPage { fatalError() }
    func conferenceDetail(id _: String) async throws -> ConferenceDetailView { fatalError() }
    func conveneConference(topic _: String, seats _: [String]) async throws -> ConferenceSummaryView { fatalError() }
    func decideDeskItem(committee _: String, seq _: UInt64, itemId _: String, id _: String, reason _: String?, userVerified _: Bool) async throws -> DeskOutcomeView { fatalError() }
    func deskDecide(committee _: String, seq _: UInt64, itemId _: String, id _: String, decision _: DeskChoice, userVerified _: Bool) async throws -> DeskOutcomeView { fatalError() }
    func deskItem(committee _: String, seq _: UInt64) async throws -> DeskItemView { fatalError() }
    func forgetSession(sessionId _: String) async throws {}
    func history(committee _: String?, before _: String?, limit _: UInt32) async throws -> HistoryPage { fatalError() }
    func launchProfiles() async throws -> [LaunchProfileView] { [] }
    func listConferences() async throws -> [ConferenceSummaryView] { [] }
    func markRead(committee _: String, thread _: UInt64, seen _: UInt64) async throws {}
    func newDeskActionId() -> String { "id" }
    func observeEndpoint() async throws -> ObserveEndpoint { fatalError() }
    func observeGrant(name _: String, topology _: Bool) async throws -> ObserveGrant { fatalError() }
    func observeGrants() async throws -> [ObserveGrantInfo] { [] }
    func observeRevoke(id _: String) async throws {}
    func openAttach(sessionId _: String, rows _: UInt16, cols _: UInt16, listener _: TerminalListener) throws -> TerminalStream { fatalError() }
    func openWatch(sessionId _: String, listener _: TerminalListener) throws -> TerminalStream { fatalError() }
    func pauseSession(label _: String) async throws {}
    func postConferenceMessage(id _: String, body _: String) async throws -> ConferenceDetailView { fatalError() }
    func reconnect() throws {}
    func refresh() throws {}
    func restoreSession(label _: String) async throws {}
    func resumeSession(label _: String) async throws {}
    func searchSessions(query _: String, committee _: String?, cursor _: String?, limit _: UInt32) async throws -> SearchPage { fatalError() }
    func senateHome() -> String { "" }
    func sessionDrop(sessionId _: String, name _: String, bytes _: Data) async throws -> String { "" }
    func setLanguage(language _: String?) {}
    func setProfileCard(document _: String) async throws {}
    func setUnsafeIgnoreExecutionAuth(enabled _: Bool, userVerified _: Bool) async throws -> Bool { false }
    func spawnSession(committee _: String, profile _: String?, runtime _: String?, cwd _: String, alias _: String?, prompt _: String?) async throws -> SpawnedSession { fatalError() }
    func startConference(id _: String) async throws -> ConferenceSummaryView { fatalError() }
    func stats(from _: String, to _: String, tz _: String) async throws -> StatsReport { fatalError() }
    func stopActivity(id _: UInt64) {}
    func stopSession(label _: String) async throws {}
    func stopTimeline(sessionId _: String) {}
    func take(committee _: String, thread _: UInt64) async throws {}
    func thread(committee _: String, thread _: UInt64) async throws -> ThreadView { fatalError() }
    func threadPeek(committee _: String, thread _: UInt64) async throws -> ThreadView { fatalError() }
    func timeline(sessionId _: String, before _: UInt64?, limit _: UInt32?) async throws -> TimelinePage { fatalError() }
    func unarchiveCommittee(committee _: String) async throws {}
    func watchActivity(committees _: [String]?, after _: [String: UInt64], listener _: ActivityListener) throws -> UInt64 { 0 }
    func watchTerminal() -> TerminalCommand { fatalError() }
    func watchTimeline(sessionId _: String, after _: UInt64, listener _: TimelineListener) throws {}
}

@MainActor
struct SpeakerGateTests {
    struct Refused: Error {}

    func store(speaker: Bool, control: Bool = true, verify: @escaping CoreStore.VerifyUser) -> (CoreStore, FakeCore) {
        let core = FakeCore()
        let store = CoreStore(
            makeCore: { _ in core },
            verifyUser: verify,
            notifier: nil,
            defaults: UserDefaults(suiteName: "store-tests-\(UUID())")!
        )
        store.connect(machine(speaker: speaker, control: control))
        return (store, core)
    }

    @Test func aSpeakerActNeedsTheGrantThenTheDevicesVerification() async {
        var asked: [String] = []
        let (granted, core) = store(speaker: true) { asked.append($0) }
        #expect(await granted.speaker(reason: "Allow it") { try await $0.approve(id: "a", decision: .allow, userVerified: true) })
        #expect(asked == ["Allow it"])
        #expect(core.calls.contains("approve a verified=true"))

        let (refused, refusedCore) = store(speaker: true) { _ in throw Refused() }
        #expect(!(await refused.speaker(reason: "Allow it") { try await $0.approve(id: "b", decision: .allow, userVerified: true) }))
        #expect(!refusedCore.calls.contains { $0.hasPrefix("approve b") })
        #expect(refused.banner != nil)

        var neverAsked = true
        let (ungranted, ungrantedCore) = store(speaker: false) { _ in neverAsked = false }
        #expect(!(await ungranted.speaker(reason: "Allow it") { try await $0.approve(id: "c", decision: .allow, userVerified: true) }))
        #expect(neverAsked, "no Face ID prompt for a device that may not act")
        #expect(ungrantedCore.calls.isEmpty)
        #expect(ungranted.banner?.contains("--app-speaker") == true)
    }

    @Test func aReadOnlyDeviceWritesNothing() async {
        let (store, core) = store(speaker: false, control: false) { _ in }
        #expect(!(await store.control { try await $0.reply(committee: "c", thread: 1, body: "hi") }))
        #expect(core.calls.isEmpty)
    }

    @Test func comingBackToTheForegroundAndMovingReconnect() {
        let (store, core) = store(speaker: false) { _ in }
        store.foreground()
        #expect(store.moved(to: "10.0.0.9:9443"))
        #expect(core.calls == ["restart", "endpoint 10.0.0.9:9443"])
        #expect(store.machine?.at == "10.0.0.9:9443")
    }

    @Test func startingSecretaryVerifiesUserThenSaysMessage() async {
        var asked: [String] = []
        let (store, core) = store(speaker: true) { asked.append($0) }
        let seat = makeSessionLine(id: "s-sec", displayName: "office::secretary", committee: "office", mention: "[senator::secretary]")
        core.stateOnEnsure = makeAppState(groups: [
            SessionGroup(committee: "office", title: "office", waiting: 0, status: .idle, active: true, sessions: [seat]),
        ])
        store.secretaryDraft = "Check status"
        await store.askSecretary()
        #expect(!asked.isEmpty)
        #expect(core.calls.contains("ensureSecretary verified=true"))
        #expect(core.calls.contains("say s-sec:Check status"))
        #expect(store.secretaryDraft.isEmpty)
    }
}

@MainActor
struct LinkTests {
    @Test func linksOpenWhereTheySay() {
        let router = Router()
        #expect(Router.Section.allCases == [.inbox, .secretary, .committees])

        router.open(URL(string: "senate://thread/refund-v2/118")!)
        #expect(router.thread == Router.ThreadRef(committee: "refund-v2", root: 118))
        #expect(router.section == .inbox)

        router.open(URL(string: "senate://session/s-claude")!)
        #expect(router.session == "s-claude" && router.section == .committees)

        router.open(URL(string: "senate://secretary")!)
        #expect(router.section == .secretary)

        router.open(URL(string: "senate://approvals")!)
        #expect(router.section == .inbox && router.inboxFilter == .approvals)

        router.open(URL(string: "senate://commissions")!)
        #expect(router.section == .inbox && router.inboxFilter == .commissions)

        router.open(URL(string: "senate://committee/commons")!)
        #expect(router.section == .committees && router.committee == Router.CommitteeRef(name: "commons"))

        router.open(URL(string: "senate://conference/conf-1")!)
        #expect(router.section == .committees && router.conference == Router.ConferenceRef(id: "conf-1"))

        router.open(URL(string: "senate://machines")!)
        #expect(router.showingAccount)

        router.open(URL(string: "senate://pair?code=abc")!)
        #expect(router.pairing && router.pairingCode == "senate://pair?code=abc")

        router.open(URL(string: "https://example.com/thread/x/1")!)
        #expect(router.section == .committees)
    }

    @Test func aScannedCodeIsOnlyAPairingCode() {
        #expect(ScannerController.looksLikePairing("senate://pair?code=eyJ2Ijo0"))
        #expect(ScannerController.looksLikePairing(String(repeating: "Ab-_9", count: 20)))
        #expect(!ScannerController.looksLikePairing("https://example.com"))
        #expect(!ScannerController.looksLikePairing("short"))
    }

    @Test func aBadPairingCodeIsRefusedByTheCore() {
        #expect(throws: CoreError.self) { try parseOfferCode(code: "senate://pair?code=%%%") }
    }

    @Test func resolvedAddressesAreWhatTheCoreParses() {
        let v4 = NWEndpoint.hostPort(host: .ipv4(IPv4Address("192.168.1.5")!), port: 9443)
        #expect(LANBrowser.address(v4) == "192.168.1.5:9443")
        let v6 = NWEndpoint.hostPort(host: .ipv6(IPv6Address("fd00::5")!), port: 9443)
        #expect(LANBrowser.address(v6) == "[fd00::5]:9443")
        #expect(LANBrowser.address(nil) == nil)
    }

    @Test func blockIdsFromThePageAreChecked() {
        #expect(ConversationPage.isBlockId("12:3"))
        #expect(!ConversationPage.isBlockId("12:"))
        #expect(!ConversationPage.isBlockId("a:3"))
        #expect(!ConversationPage.isBlockId("1:2:3"))
    }
}

struct RedesignModelTests {
    @Test func shortSessionNameStripsCommitteePrefix() {
        let prefixed = makeSessionLine(displayName: "commons::main", committee: "commons")
        #expect(prefixed.shortName == "main")

        let plain = makeSessionLine(displayName: "reviewer", committee: "commons")
        #expect(plain.shortName == "reviewer")

        let noCommittee = makeSessionLine(displayName: "commons::main", committee: nil)
        #expect(noCommittee.shortName == "commons::main")
    }

    @Test func visibleGroupsHidesOfficeAndFiltersInactive() {
        let office = SessionGroup(committee: "office", title: "office", waiting: 0, status: .idle, active: true,
                                  sessions: [makeSessionLine(id: "sec", displayName: "office::secretary", committee: "office")])
        let commons = SessionGroup(committee: "commons", title: "commons", waiting: 0, status: .idle, active: true,
                                   sessions: [
                                       makeSessionLine(id: "s1", displayName: "commons::main", committee: "commons", active: true),
                                       makeSessionLine(id: "s2", displayName: "commons::old", committee: "commons", active: false),
                                   ])
        let dormant = SessionGroup(committee: "dormant", title: "dormant", waiting: 0, status: .stopped, active: false,
                                   sessions: [makeSessionLine(id: "s3", displayName: "dormant::bot", committee: "dormant", active: false)])
        let state = makeAppState(
            groups: [office, commons, dormant],
            conferences: [makeConference(id: "c1", state: "in_session"), makeConference(id: "c2", state: "adjourned")]
        )

        let activeOnly = state.visibleGroups(excluding: "office", showInactive: false)
        #expect(activeOnly.map(\.committee) == ["commons"])
        #expect(activeOnly.first?.sessions.map(\.shortName) == ["main"])

        let withInactive = state.visibleGroups(excluding: "office", showInactive: true)
        #expect(withInactive.map(\.committee) == ["commons", "dormant"])
        #expect(withInactive.first?.sessions.map(\.shortName) == ["main", "old"])

        #expect(state.activeConferences.map(\.id) == ["c1"])
        #expect(state.adjournedConferences.map(\.id) == ["c2"])
    }

    @Test func mergedInboxDeduplicatesAndFiltersCleanly() {
        let approval = ApprovalRequest(id: "ap-1", thread: "t1", kind: "command", summary: "Run test",
                                       command: "cargo test", cwd: "/tmp", reason: nil, files: [], receivedAt: .now)
        let desk = makeInboxThread(committee: "commons", root: 10, title: "Escalate", forPerson: true, toDecide: true)
        let waiting = makeInboxThread(committee: "commons", root: 20, title: "Question", forPerson: true, toDecide: false)
        let agentOnly = makeInboxThread(committee: "commons", root: 30, title: "Agent work", forPerson: false, toDecide: false)
        let overlappingCommission = makeCommission(committee: "commons", root: 20, title: "Question")
        let distinctCommission = makeCommission(committee: "senate", root: 40, title: "Build iOS")

        let state = makeAppState(
            inbox: [desk, waiting, agentOnly],
            commissions: [overlappingCommission, distinctCommission],
            approvals: [approval]
        )

        let all = InboxSections.build(state: state, filter: .all)
        #expect(all.approvals.map(\.id) == ["ap-1"])
        #expect(all.deskThreads.map(\.root) == [10])
        #expect(all.waitingThreads.map(\.root) == [20])
        #expect(all.commissions.map(\.root) == [40])
        #expect(all.approvalsCount == 2)
        #expect(all.threadsCount == 1)
        #expect(all.commissionsCount == 2)

        let approvals = InboxSections.build(state: state, filter: .approvals)
        #expect(approvals.approvals.count == 1 && approvals.deskThreads.count == 1)
        #expect(approvals.waitingThreads.isEmpty && approvals.commissions.isEmpty)

        let threads = InboxSections.build(state: state, filter: .threads)
        #expect(threads.isApprovalsEmpty && threads.waitingThreads.map(\.root) == [20] && threads.commissions.isEmpty)

        let commissions = InboxSections.build(state: state, filter: .commissions)
        #expect(commissions.isApprovalsEmpty && commissions.waitingThreads.isEmpty)
        #expect(commissions.commissions.map(\.root) == [40, 20])
    }
}

struct ConversationRowsTests {
    @Test func reasoningRidesOnWhatItLedToAndCallsGroup() {
        func entry(_ seq: UInt64, _ body: EntryBody) -> TimelineEntry {
            TimelineEntry(seq: seq, at: nil, truncated: false, body: body)
        }
        let call = { (id: String) in
            ToolCall(callId: id, name: "bash", kind: "exec", status: "ok", statusLabel: "done", title: id,
                     cwd: nil, output: nil, exitCode: 0, diff: nil, mcp: nil)
        }
        let rows = ConversationRows.rows([
            entry(1, .user(text: "go")),
            entry(2, .reasoning(text: "plan")),
            entry(3, .tool(call: call("a"))),
            entry(4, .tool(call: call("b"))),
            entry(5, .reasoning(text: "so")),
            entry(6, .assistant(text: "done")),
        ])
        #expect(rows.map(\.id) == [1, 3, 6])
        #expect(rows[1].thinking == ["plan"])
        #expect(rows[2].thinking == ["so"])
        if case let .tools(members) = rows[1].kind {
            #expect(members.map(\.id) == [3, 4])
        } else {
            Issue.record("two calls back to back are one group")
        }
    }
}
