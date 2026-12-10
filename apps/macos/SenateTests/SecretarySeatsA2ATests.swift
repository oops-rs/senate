import Foundation
import Testing
@testable import Senate
import SenateCore

/// The sidebar's Secretary: one row while the personal Secretary is the
/// only one, a Secretaries section once more seats sit on its committee;
/// and A2A seats: recognised, chat only, their threads, their inspector.
@MainActor
@Suite struct SecretarySeatsA2ATests {
    let core = FakeCore()
    let defaults: UserDefaults

    init() {
        let suite = "senate-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    /// A seat whose senator is an A2A agent; hosted and running when
    /// `running` (an A2A seat still has no terminal).
    static func a2a(_ name: String, committee: String? = "office", running: Bool = true,
                    status: SessionStatus = .idle, active: Bool = true) -> SessionLine {
        var line = sessionLine(name, committee: committee, status: status, active: active)
        line.runtime = "a2a"
        if running {
            var hosted = prompting(name)
            hosted.runtime = "a2a"
            hosted.label = "\(committee ?? "")::\(name)"
            hosted.promptSince = nil
            hosted.promptTool = nil
            line.hosted = hosted
            line.sessionId = hosted.sessionId
        }
        return line
    }

    func store(_ sessions: [SessionLine], showInactive: Bool = false) -> CoreStore {
        let store = CoreStore(makeCore: { [core] in core }, defaults: defaults, notifications: false)
        var state = online()
        state.groups = groups(sessions)
        store.handle(.state(state))
        store.showInactive = showInactive
        return store
    }

    // MARK: Secretaries in the sidebar

    @Test func theOnePersonalSecretaryKeepsItsSingleRow() {
        let store = store([sessionLine("secretary", committee: "office"), sessionLine("lead")])
        #expect(store.secretarySession?.displayName == "secretary")
        #expect(store.additionalSecretaries.isEmpty)
    }

    @Test func moreSeatsOnTheSecretarysCommitteeMakeASecretariesSection() {
        let store = store([
            sessionLine("secretary", committee: "office"),
            sessionLine("travel", committee: "office"),
            Self.a2a("bookkeeper"),
            sessionLine("lead"),
        ])
        // The default first (its own row, `.secretary`), then the others by name.
        #expect(store.secretarySession?.displayName == "secretary")
        #expect(store.additionalSecretaries.map(\.displayName) == ["bookkeeper", "travel"])
        // Each opens its own session page, not the default Secretary's place.
        #expect(store.additionalSecretaries.allSatisfy { CoreStore.Place.session($0.sessionId) != .secretary })
        // The Secretary's committee stays out of the Committees list.
        #expect(!store.sidebarGroups.contains { $0.committee == "office" })
    }

    @Test func inactiveSeatsWaitForShowInactiveUnlessTheyNeedYou() {
        let lines = [
            sessionLine("secretary", committee: "office"),
            sessionLine("old", committee: "office", status: .stopped, active: false),
            sessionLine("asking", committee: "office", status: .needsYou, active: false),
        ]
        let hidden = CoreStore.additionalSecretaries(
            groups: groups(lines), committee: "office", primary: "s-secretary", showInactive: false)
        #expect(hidden.map(\.displayName) == ["asking"])
        let shown = CoreStore.additionalSecretaries(
            groups: groups(lines), committee: "office", primary: "s-secretary", showInactive: true)
        #expect(shown.map(\.displayName) == ["asking", "old"])
    }

    @Test func secretariesComeOnlyFromTheSecretarysCommittee() {
        let lines = [sessionLine("secretary", committee: "office"), Self.a2a("remote", committee: "refund-v2")]
        let seats = CoreStore.additionalSecretaries(
            groups: groups(lines), committee: "office", primary: "s-secretary", showInactive: true)
        #expect(seats.isEmpty)
        // Without a seated default, every seat there is listed.
        let all = CoreStore.additionalSecretaries(
            groups: groups([Self.a2a("remote")]), committee: "office", primary: nil, showInactive: false)
        #expect(all.map(\.displayName) == ["remote"])
    }

    // MARK: A2A seats

    @Test func anA2ASeatIsRecognisedWhateverTheCase() {
        #expect(Self.a2a("remote").isA2A)
        var upper = Self.a2a("remote")
        upper.runtime = "A2A"
        #expect(upper.isA2A)
        #expect(!sessionLine("lead").isA2A)
        #expect(RuntimeMark.symbol("a2a") == A2A.symbol)
        #expect(RuntimeMark.symbol("claude") == nil)
        #expect(RuntimeMark.label("a2a") == L("runtime.a2a"))
        #expect(RuntimeMark.label("codex") == "codex")
    }

    @Test func anA2ASeatIsChatOnly() {
        let remote = Self.a2a("remote", running: true)
        #expect(remote.hosted?.running == true)
        #expect(!remote.terminalAvailable)
        let lead = sessionLine("lead", hosted: prompting("lead"))
        #expect(lead.terminalAvailable)
        #expect(!sessionLine("mine").terminalAvailable)
    }

    @Test func anA2ASeatsInspectorIsItsOwn() {
        let store = store([sessionLine("secretary", committee: "office"), Self.a2a("remote", committee: "refund-v2")])
        store.place = .session(Self.a2a("remote", committee: "refund-v2").sessionId)
        #expect(store.inspectorLayout == InspectorLayout(family: .a2a, tabs: [.context, .committee, .needsYou]))
        #expect(InspectorTab.context.title(in: .a2a) == L("inspector.tab_a2a"))
        // A thread focused over it is inspected instead, then it again.
        store.openThreadFocus(committee: "refund-v2", seq: 3)
        #expect(store.inspectorLayout.family == .thread)
        store.closeThreadFocus()
        #expect(store.inspectorLayout.family == .a2a)
    }

    @Test func theComposerStartsANewThreadWithAnA2ASeat() {
        let remote = Self.a2a("remote", committee: "refund-v2")
        let store = store([remote, sessionLine("lead")])
        #expect(store.inputPlaceholder(.session(remote.sessionId)) == L("a2a.new_thread_placeholder", "remote"))
        #expect(store.inputPlaceholder(.session("s-lead")) == L("session.say_placeholder", "lead"))
    }

    @Test func anA2ASeatsTimelineIsTheThreadsItIsIn() {
        let remote = Self.a2a("remote", committee: "refund-v2")
        func listed(_ root: UInt64, opener: String, to: [String], owner: String? = nil, committee: String = "refund-v2",
                    state: String = "active") -> CommitteeThread {
            CommitteeThread(
                committee: committee, root: root, title: "t\(root)", kind: "question", opener: opener,
                addressees: to, owner: owner, state: state, waitsOn: nil, escalatedTo: nil, takeover: nil,
                lastSeq: root, lastAt: nil, lastAuthor: nil, messageCount: 1, otherCommittee: nil)
        }
        let threads = [
            listed(1, opener: "[senator::remote]", to: ["[senator::lead]"]),
            listed(2, opener: "senator::lead", to: ["senator::remote"]),
            listed(3, opener: "lead", to: ["codex"], owner: "remote"),
            listed(4, opener: "lead", to: ["refund-v2::remote"]),
            listed(5, opener: "lead", to: ["codex"]),
            listed(6, opener: "remote", to: [], committee: "payments"),
        ]
        #expect(A2A.threads(for: remote, in: threads).map(\.root) == [4, 3, 2, 1])
        #expect(A2A.bare("[senator::remote]") == "remote")
        #expect(A2A.bare("senator::remote") == "remote")
        #expect(A2A.bare("remote") == "remote")
    }
}
