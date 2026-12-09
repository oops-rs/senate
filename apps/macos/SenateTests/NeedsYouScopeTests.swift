import Foundation
import Testing
@testable import Senate
import SenateCore

/// The inspector's *Needs You*: scoped to the committee (and senator) the
/// centre shows, everything on a global page; and the row helpers that
/// replaced the pill tags.
@MainActor
@Suite struct NeedsYouScopeTests {
    let core = FakeCore()
    let defaults: UserDefaults

    init() {
        let suite = "senate-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    /// Online with a prompt on `refund-v2` and one on `payments`, a thread
    /// on each, and an item for the Speaker on `payments`; `lead` runs on
    /// `refund-v2`, `ledger` on `payments`.
    func store() -> CoreStore {
        let store = CoreStore(makeCore: { [core] in core }, defaults: defaults, notifications: false)
        var state = online([
            thread(7, "which env?", committee: "refund-v2"),
            thread(9, "approve the window?", committee: "payments"),
        ])
        var tester = prompting("tester")
        tester.committee = "refund-v2"
        var auditor = prompting("auditor", tool: "rm -rf ledger")
        auditor.committee = "payments"
        auditor.label = "payments::auditor"
        state.sessions = [tester, auditor]
        state.docket = docket([docketEntry(40, "who signs off?", committee: "payments")])
        state.groups = groups([
            sessionLine("lead", committee: "refund-v2"),
            sessionLine("ledger", committee: "payments"),
            sessionLine("auditor", committee: "payments", hosted: auditor),
        ])
        store.handle(.state(state))
        return store
    }

    private func ids(_ items: [Waiting]) -> Set<String> { Set(items.map(\.id)) }

    @Test func aCommitteeShowsOnlyWhatWaitsThere() {
        let store = store()
        store.place = .committee("refund-v2")
        let scoped = store.needsYou()
        #expect(ids(scoped.permissions) == ["prompt:refund-v2::tester"])
        #expect(ids(scoped.others) == ["thread:refund-v2:7"])
    }

    @Test func aThreadAndTheCommitteesThreadsScopeToTheirCommittee() {
        let store = store()
        store.place = .thread("payments:9")
        #expect(NeedsYouScope.of(store.place, in: store) == NeedsYouScope(committee: "payments"))
        let list = store.needsYou()
        #expect(ids(list.permissions) == ["prompt:payments::auditor"])
        #expect(ids(list.others) == ["thread:payments:9", "docket:payments:40"])

        store.place = .threads("refund-v2")
        #expect(NeedsYouScope.of(store.place, in: store)?.committee == "refund-v2")
    }

    @Test func aSessionScopesToItsCommitteeAndItsSenator() {
        let store = store()
        store.place = .session("s-auditor")
        let scope = NeedsYouScope.of(store.place, in: store)
        #expect(scope == NeedsYouScope(committee: "payments", senator: "[senator::auditor]", sessionId: "s-auditor"))
        let list = store.needsYou()
        #expect(ids(list.permissions) == ["prompt:payments::auditor"])
        #expect(ids(list.others) == ["thread:payments:9", "docket:payments:40"])

        // Without a committee, its own prompt and what its senator asked still belong to it.
        let unbound = NeedsYouScope(committee: nil, senator: "[senator::claude]", sessionId: "s-tester")
        let waiting = store.waiting
        #expect(ids(waiting.filter(unbound.contains)) == [
            "prompt:refund-v2::tester", "thread:refund-v2:7", "thread:payments:9",
        ])
    }

    @Test func globalPagesShowEverything() {
        let store = store()
        for place: CoreStore.Place in [.section(.inbox), .secretary, .scenes, .conference("conf-1")] {
            store.place = place
            #expect(NeedsYouScope.of(store.place, in: store) == nil)
            let list = store.needsYou()
            #expect(list.permissions.count == 2)
            #expect(list.others.count == 3)
        }
    }

    /// A committee with nothing of its own is calmly empty: what waits
    /// elsewhere is the Inbox's, not offered here.
    @Test func anEmptyScopeIsEmpty() {
        let store = store()
        store.place = .committee("docs")
        #expect(NeedsYouScope.of(store.place, in: store) == NeedsYouScope(committee: "docs"))
        let list = store.needsYou()
        #expect(list.isEmpty)
        #expect(L("inspector.scope_clear", "docs").contains("docs"))
    }

    @Test func theNeedsYouTabSaysItsCountOnlyInWords() {
        let title = InspectorTab.needsYou.title
        #expect(InspectorTabBar.needsYouLabel(waiting: 0) == title)
        #expect(InspectorTabBar.needsYouLabel(waiting: 3) == "\(title) (3)")
        #expect(InspectorTabBar.needsYouLabel(waiting: 140) == "\(title) (99+)")
    }

    @Test func rowMetadataIsPlainTextSeparatedByDots() {
        #expect(GateMeta.line(committee: "refund-v2", agent: "codex") == "refund-v2 · codex")
        #expect(GateMeta.line(committee: nil, agent: "codex") == "codex")
        #expect(GateMeta.line(committee: "", agent: nil) == "")
        #expect(UnifiedThreadRow.meta(committee: "refund-v2", seq: 57, status: "request") == "refund-v2 · #57 · request")
        #expect(UnifiedThreadRow.meta(committee: "refund-v2", seq: nil, status: "") == "refund-v2")
    }

    @Test func thePromptAboveTheInputCardTakesTheCardsMarginsAndCorner() {
        #expect(UnifiedBottomBar.maxWidth == 732)
        #expect(UnifiedBottomBar.cardRadius == 22)
        #expect(UnifiedBottomBar.margin(width: 400) == 12)
        #expect(UnifiedBottomBar.margin(width: 900) == 20)
        // Before the first layout pass: the wide margin.
        #expect(UnifiedBottomBar.margin(width: 0) == 20)
    }
}
