import Foundation
import Testing
@testable import Senate
import SenateCore

/// The inspector's tabs, declared by what the centre shows (Xcode's right
/// inspector bar): which tabs each subject offers, the inspector folding
/// away on a page with none without losing the person's choice, and the
/// tab picked kept per family of subject.
@MainActor
@Suite struct InspectorTabsTests {
    let core = FakeCore()
    let defaults: UserDefaults

    init() {
        let suite = "senate-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    /// Online with `lead` and `tester` on `refund-v2`, `ledger` on
    /// `payments`, `loner` on no committee, and a thread on each committee.
    func store() -> CoreStore {
        let store = CoreStore(makeCore: { [core] in core }, defaults: defaults, notifications: false)
        var state = online([
            thread(7, "which env?", committee: "refund-v2"),
            thread(9, "approve the window?", committee: "payments"),
        ])
        state.groups = groups([
            sessionLine("lead", committee: "refund-v2"),
            sessionLine("tester", committee: "refund-v2"),
            sessionLine("ledger", committee: "payments"),
            sessionLine("loner", committee: nil),
        ])
        store.handle(.state(state))
        return store
    }

    // MARK: Tabs per subject

    @Test func aSessionInACommitteeHasSessionCommitteeAndNeedsYou() {
        let store = store()
        store.place = .session("s-lead")
        #expect(store.inspectorLayout == InspectorLayout(family: .session, tabs: [.context, .committee, .needsYou]))
        #expect(InspectorTab.context.title(in: .session) == L("inspector.tab_session"))
    }

    @Test func aSessionWithoutACommitteeHasNoCommitteeTab() {
        let store = store()
        store.place = .session("s-loner")
        #expect(store.inspectorLayout == InspectorLayout(family: .session, tabs: [.context, .needsYou]))
    }

    @Test func aThreadAndADeskItemHaveThreadCommitteeAndNeedsYou() {
        let store = store()
        let three = InspectorLayout(family: .thread, tabs: [.context, .committee, .needsYou])
        store.place = .thread("payments:9")
        #expect(store.inspectorLayout == three)
        store.place = .desk(docketEntry(40, "who signs off?", committee: "payments"))
        #expect(store.inspectorLayout == three)
        #expect(InspectorTab.context.title(in: .thread) == L("inspector.tab_thread"))
    }

    @Test func aCommitteeAConferenceAndHistoryHaveTwoTabs() {
        let store = store()
        store.place = .committee("refund-v2")
        #expect(store.inspectorLayout == InspectorLayout(family: .committee, tabs: [.context, .needsYou]))
        store.place = .threads("refund-v2")
        #expect(store.inspectorLayout == InspectorLayout(family: .committee, tabs: [.context, .needsYou]))
        store.place = .conference("conf-01")
        #expect(store.inspectorLayout == InspectorLayout(family: .conference, tabs: [.context, .needsYou]))
        store.place = .section(.history)
        #expect(store.inspectorLayout == InspectorLayout(family: .history, tabs: [.context, .needsYou]))
    }

    @Test func pagesWithNothingToInspectHaveNoTabs() {
        let store = store()
        for place: CoreStore.Place in [.section(.senates), .scenes, .scene("aquarium"), .unavailable] {
            store.place = place
            #expect(store.inspectorLayout == .empty, "\(place)")
        }
    }

    @Test func aGlobalPageHasOnlyNeedsYou() {
        let store = store()
        store.place = .section(.inbox)
        #expect(store.inspectorLayout == InspectorLayout(family: .global, tabs: [.needsYou]))
        #expect(store.inspectorTab == .needsYou)
    }

    // MARK: Auto-collapse

    @Test func aPageWithNoTabsFoldsTheInspectorAndKeepsTheChoice() {
        let store = store()
        store.place = .session("s-lead")
        store.inspectorShown = true
        #expect(store.inspectorPresented)

        store.place = .section(.senates)
        #expect(!store.inspectorPresented)
        // SwiftUI writing the folded column back is not the person's choice.
        store.inspectorPresented = false
        #expect(store.inspectorShown)

        store.place = .committee("refund-v2")
        #expect(store.inspectorPresented)
    }

    @Test func aClosedInspectorStaysClosedAcrossAPageWithNoTabs() {
        let store = store()
        store.place = .thread("payments:9")
        store.inspectorPresented = false
        #expect(!store.inspectorShown)

        store.place = .scenes
        store.place = .session("s-lead")
        #expect(!store.inspectorPresented)
        store.inspectorPresented = true
        #expect(store.inspectorShown && store.inspectorPresented)
    }

    // MARK: Stickiness

    @Test func theTabPickedIsKeptAcrossSubjectsOfAFamily() {
        let store = store()
        store.place = .session("s-lead")
        #expect(store.inspectorTab == .context)
        store.inspectorTab = .committee
        store.place = .session("s-ledger")
        #expect(store.inspectorTab == .committee)

        store.place = .thread("payments:9")
        #expect(store.inspectorTab == .context)
        store.inspectorTab = .needsYou
        store.place = .thread("refund-v2:7")
        #expect(store.inspectorTab == .needsYou)
        store.place = .session("s-tester")
        #expect(store.inspectorTab == .committee)
    }

    @Test func aTabNotOfferedFallsBackToTheFirstAndKeepsThePick() {
        let store = store()
        store.place = .session("s-lead")
        store.inspectorTab = .committee
        // No committee: no Committee tab; the first is shown.
        store.place = .session("s-loner")
        #expect(store.inspectorTab == .context)
        // Back on a session in a committee, the pick is still there.
        store.place = .session("s-tester")
        #expect(store.inspectorTab == .committee)

        // A page with no tabs takes no pick.
        store.place = .section(.senates)
        store.inspectorTab = .needsYou
        store.place = .session("s-lead")
        #expect(store.inspectorTab == .committee)
    }

    @Test func thePicksAreRememberedForTheNextWindow() {
        let first = store()
        first.place = .session("s-lead")
        first.inspectorTab = .committee
        first.place = .committee("payments")
        first.inspectorTab = .needsYou

        let next = CoreStore(makeCore: { [core] in core }, defaults: defaults, notifications: false)
        #expect(next.inspectorTabs == [.session: .committee, .committee: .needsYou])
    }
}
