import Foundation
import Testing
@testable import Senate
import SenateCore

/// A second senator beside a window's main pane: a store of its own on the
/// window's app model, following its session through the core's one watch,
/// replaced by a drop on its half, and let go of on close.
@MainActor
@Suite struct SplitPaneTests {
    let core = FakeCore()
    let defaults: UserDefaults

    init() {
        let suite = "senate-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    /// Online, with `lead` and `codex` on `refund-v2`, each with a tail.
    func connected() async throws -> AppModel {
        let core = self.core
        let app = AppModel(makeCore: { core }, defaults: defaults, notifications: false)
        var state = online([thread(7, "which env?")])
        state.groups = groups([sessionLine("lead"), sessionLine("codex")])
        for name in ["lead", "codex"] {
            core.timelines["s-\(name)"] = TimelinePage(
                sessionId: "s-\(name)", available: true, unavailable: nil,
                items: [entry(1, "\(name) plan", user: true), entry(2, "\(name) done")], hasOlder: false,
                firstSeq: 1, lastSeq: 2, working: false)
        }
        core.push(state)
        try await until { app.state.groups.count == 1 && app.state.inbox.count == 1 }
        return app
    }

    func until(_ ok: @escaping () -> Bool) async throws {
        for _ in 0..<200 where !ok() {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(ok())
    }

    @Test func aSplitPaneFollowsItsSessionInAStoreOfItsOwn() async throws {
        let app = try await connected()
        let window = CoreStore(app: app, place: .session("s-lead"))
        try await until { window.timeline?.loading == false }
        #expect(window.split == nil)
        #expect(window.activePane === window)

        window.openSplit("s-codex")
        let split = try #require(window.split)
        let pane = split.store
        #expect(pane !== window)
        #expect(pane.splitHost === window)
        #expect(split.side == .trailing)
        #expect(split.mode == .chat)
        #expect(split.sessionId == "s-codex")
        try await until { pane.timeline?.loading == false }
        #expect(pane.timeline?.sessionId == "s-codex")
        #expect(window.timeline?.sessionId == "s-lead")
        #expect(app.timelines.followers == ["s-lead": 1, "s-codex": 1])
        // The split pane takes the focus: the Session menu and the
        // inspector act on it; a click in the main pane takes it back.
        #expect(window.splitFocused)
        #expect(window.activePane === pane)
        window.splitFocused = false
        #expect(window.activePane === window)
    }

    @Test func theSameSessionInBothPanesSharesTheCoresOneWatch() async throws {
        let app = try await connected()
        let window = CoreStore(app: app, place: .session("s-lead"))
        try await until { window.timeline?.loading == false }
        window.openSplit("s-lead")
        let pane = try #require(window.split?.store)
        try await until { pane.timeline?.loading == false && app.timelines.followers["s-lead"] == 2 }
        #expect(pane.timeline !== window.timeline)

        core.timelineListener?.onDelta(delta: TimelineDelta(items: [entry(3, "next")], working: true, reset: false))
        try await until { window.timeline?.items.count == 3 && pane.timeline?.items.count == 3 }

        // Closing the split pane leaves the main pane's watch alone.
        window.closeSplit()
        #expect(!core.calls.contains("unwatch s-lead"))
        #expect(app.timelines.followers == ["s-lead": 1])
    }

    @Test func aDropReplacesTheHalfItLandsOn() async throws {
        let app = try await connected()
        let window = CoreStore(app: app, place: .section(.inbox))

        // Unsplit: a drop on the leading half opens a pane there.
        window.dropSession("s-lead", on: .leading)
        let split = try #require(window.split)
        let pane = split.store
        #expect(split.side == .leading)
        #expect(window.place == .section(.inbox))
        try await until { app.timelines.followers["s-lead"] == 1 }

        // On the split pane's half: it shows the new senator instead, in the
        // same store, and stops following the old one.
        window.dropSession("s-codex", on: .leading)
        #expect(window.split === split)
        #expect(split.store === pane)
        #expect(split.sessionId == "s-codex")
        #expect(pane.path.isEmpty)
        try await until { app.timelines.followers == ["s-codex": 1] }
        #expect(core.calls.contains("unwatch s-lead"))
        #expect(window.splitFocused)

        // On the main pane's half: the main pane shows it.
        window.dropSession("s-lead", on: .trailing)
        #expect(window.place == .session("s-lead"))
        #expect(window.root == .session("s-lead"))
        #expect(split.sessionId == "s-codex")
        #expect(!window.splitFocused)
        try await until { app.timelines.followers == ["s-codex": 1, "s-lead": 1] }

        // Open in Split Pane (the sidebar's menu) on an open split pane
        // replaces its senator too, on the same half.
        window.openSplit("s-lead")
        #expect(window.split === split)
        #expect(split.side == .leading)
        #expect(split.sessionId == "s-lead")
        try await until { app.timelines.followers == ["s-lead": 2] }
    }

    @Test func closingTheSplitPaneLetsGoOfItsStore() async throws {
        let app = try await connected()
        let window = CoreStore(app: app, place: .session("s-lead"))
        window.openSplit("s-codex")
        let pane = try #require(window.split?.store)
        try await until { app.timelines.followers == ["s-lead": 1, "s-codex": 1] }
        _ = pane.page
        #expect(app.windows.contains { $0 === pane })

        window.closeSplit()
        #expect(window.split == nil)
        #expect(!window.splitFocused)
        #expect(window.activePane === window)
        #expect(pane.closed)
        #expect(pane.timeline == nil)
        #expect(core.calls.contains("unwatch s-codex"))
        #expect(!core.calls.contains("unwatch s-lead"))
        #expect(app.timelines.followers == ["s-lead": 1])
        #expect(!app.windows.contains { $0 === pane })
        // Closing again does nothing.
        window.closeSplit()
        #expect(window.split == nil)
    }

    @Test func closingTheWindowClosesItsSplitPane() async throws {
        let app = try await connected()
        let window = CoreStore(app: app, place: .session("s-lead"))
        window.openSplit("s-codex")
        let pane = try #require(window.split?.store)
        try await until { app.timelines.followers.count == 2 }

        window.close()
        #expect(pane.closed)
        #expect(window.split == nil)
        #expect(app.timelines.followers.isEmpty)
        #expect(app.windows.isEmpty)
    }

    @Test func aSplitPaneOpensOtherPagesInTheMainPane() async throws {
        let app = try await connected()
        let window = CoreStore(app: app, place: .session("s-lead"))
        window.openSplit("s-codex")
        let pane = try #require(window.split?.store)
        try await until { pane.timeline?.loading == false }

        // A thread or committee linked from the split pane's conversation
        // opens in the main pane; the split pane stays on its session.
        pane.place = .thread("refund-v2:7")
        #expect(window.place == .thread("refund-v2:7"))
        #expect(pane.place == .session("s-codex"))
        #expect(pane.root == .session("s-codex"))
        #expect(pane.path.isEmpty)
        #expect(pane.timeline?.sessionId == "s-codex")
        pane.place = .committee("refund-v2")
        #expect(window.place == .committee("refund-v2"))
        #expect(pane.place == .session("s-codex"))

        // A link to another session replaces its own, nothing stacked.
        pane.place = .session("s-lead")
        #expect(pane.place == .session("s-lead"))
        #expect(pane.root == .session("s-lead"))
        #expect(pane.path.isEmpty)
        #expect(window.place == .committee("refund-v2"))
    }
}
