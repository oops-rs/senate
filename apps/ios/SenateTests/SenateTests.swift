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
    var calls: [String] { lock.withLock { _calls } }
    private func record(_ call: String) { lock.withLock { _calls.append(call) } }

    func start(listener _: CoreListener) throws {}
    func snapshot() -> AppState { fatalError("not used") }
    func restartConnection() { record("restart") }
    func updateEndpoint(at: String) throws -> Bool { record("endpoint \(at)"); return true }
    func isRemote() -> Bool { true }
    func approve(id: String, decision: ApprovalDecision, userVerified: Bool) async throws {
        record("approve \(id) verified=\(userVerified)")
    }
    func reply(committee: String, thread: UInt64, body: String) async throws { record("reply \(body)") }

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
    func defaultSecretary() async throws -> SecretaryView { fatalError() }
    func deskDecide(committee _: String, seq _: UInt64, itemId _: String, id _: String, decision _: DeskChoice, userVerified _: Bool) async throws -> DeskOutcomeView { fatalError() }
    func deskItem(committee _: String, seq _: UInt64) async throws -> DeskItemView { fatalError() }
    func ensureSecretary(userVerified _: Bool) async throws -> SecretaryView { fatalError() }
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
    func say(sessionId _: String, body _: String) async throws -> SentNote { fatalError() }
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
        let store = CoreStore(makeCore: { _ in core }, verifyUser: verify, notifier: nil)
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
}

@MainActor
struct LinkTests {
    @Test func linksOpenWhereTheySay() {
        let router = Router()
        router.open(URL(string: "senate://thread/refund-v2/118")!)
        #expect(router.thread == Router.ThreadRef(committee: "refund-v2", root: 118))
        #expect(router.section == .inbox)
        router.open(URL(string: "senate://session/s-claude")!)
        #expect(router.session == "s-claude" && router.section == .sessions)
        router.open(URL(string: "senate://pair?code=abc")!)
        #expect(router.pairing && router.pairingCode == "senate://pair?code=abc")
        router.open(URL(string: "https://example.com/thread/x/1")!)
        #expect(router.section == .sessions)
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
