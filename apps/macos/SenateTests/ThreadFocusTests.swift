import AppKit
import Foundation
import Testing
@testable import Senate
import SenateCore

/// Threads opened over a senator's page (iMessage-style focus): the state's
/// lifecycle, the inspector following the focused thread and coming back,
/// each split pane's focus its own; the reply pills under Timeline cards.
@MainActor
@Suite(.serialized)
struct ThreadFocusTests {
    let core = FakeCore()
    let defaults: UserDefaults

    init() {
        let suite = "senate-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    /// `refund-v2:42`, read whole: its root and two replies, and a status
    /// update that is not a reply.
    static func readThread(_ root: UInt64 = 42, committee: String = "refund-v2") -> ThreadView {
        let event = { (seq: UInt64, body: String, status: Bool) in
            ThreadEvent(
                seq: seq, kind: "note", kindLabel: "Note", by: "[senator::lead]", via: nil, to: [], body: body,
                at: Date(), mine: false,
                status: status ? StatusLine(
                    state: "processing", line: "working", reason: nil, steps: [], links: [], phase: nil,
                    artifacts: [], nextOwner: nil, awaitingAcceptance: false) : nil,
                executionAuthBadge: nil, executionAuthMode: nil)
        }
        return ThreadView(
            committee: committee, root: root, title: "Ship the refund window?", state: "active",
            stateLabel: "Active", kindLabel: "Question", phase: nil, artifacts: [], nextOwner: nil,
            awaitingAcceptance: false,
            events: [event(root, "Ship it?", false), event(root + 1, "yes", false),
                     event(root + 2, "working", true), event(root + 3, "after the tests", false)])
    }

    func connected() async throws -> AppModel {
        let core = self.core
        core.threadView = Self.readThread()
        let app = AppModel(makeCore: { core }, defaults: defaults, notifications: false)
        var state = online([thread(7, "which env?")])
        state.groups = groups([sessionLine("lead"), sessionLine("codex")])
        core.push(state)
        try await until { app.state.groups.count == 1 }
        return app
    }

    func until(_ ok: @escaping () -> Bool) async throws {
        for _ in 0..<300 where !ok() {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(ok())
    }

    // MARK: Lifecycle

    @Test func focusingAThreadKeepsThePageAndInspectsTheThreadUntilClosed() async throws {
        let app = try await connected()
        let store = CoreStore(app: app, place: .session("s-lead"))
        let session = InspectorLayout(family: .session, tabs: [.context, .committee, .needsYou])
        #expect(store.inspectorLayout == session)
        #expect(store.focusedThread == nil)

        store.openThreadFocus(committee: "refund-v2", seq: 42)
        #expect(store.focusedThread == FocusedThread(committee: "refund-v2", seq: 42))
        #expect(store.focusedThread?.key == "refund-v2:42")
        // Nothing pushed: the senator's page is still the page.
        #expect(store.place == .session("s-lead"))
        #expect(store.path.isEmpty)
        // The inspector inspects the focused thread: ⓘ Thread, Committee, Needs You.
        #expect(store.inspectorLayout == InspectorLayout(family: .thread, tabs: [.context, .committee, .needsYou]))
        if case let .thread(committee, root) = InspectorSubject.of(store) {
            #expect(committee == "refund-v2" && root == 42)
        } else {
            Issue.record("the inspector's subject is not the focused thread")
        }

        // Read (and marked read: the person opened it).
        try await until { store.focusedThreadView != nil }
        #expect(core.calls.contains("thread refund-v2 42"))
        #expect(store.readThread("refund-v2:42")?.root == 42)
        // Not in the inbox: its row is made from the read.
        #expect(store.row("refund-v2:42")?.title == "Ship the refund window?")
        // Its replies: the messages after the root, not the status update.
        #expect(store.threads.summary(committee: "refund-v2", root: 42)?.replies == 2)

        store.closeThreadFocus()
        #expect(store.focusedThread == nil)
        #expect(store.focusedThreadView == nil)
        #expect(store.readThread("refund-v2:42") == nil)
        // The senator's inspector, as it was.
        #expect(store.inspectorLayout == session)
        #expect(store.place == .session("s-lead"))
    }

    @Test func focusingTheSameThreadAgainReadsItOnce() async throws {
        let app = try await connected()
        let store = CoreStore(app: app, place: .session("s-lead"))
        store.openThreadFocus(committee: "refund-v2", seq: 42)
        try await until { store.focusedThreadView != nil }
        store.openThreadFocus(committee: "refund-v2", seq: 42)
        try await Task.sleep(for: .milliseconds(30))
        #expect(core.calls.filter { $0 == "thread refund-v2 42" }.count == 1)
    }

    @Test func leavingThePageClosesItsFocusedThread() async throws {
        let app = try await connected()
        let store = CoreStore(app: app, place: .session("s-lead"))
        store.openThreadFocus(committee: "refund-v2", seq: 42)
        store.place = .session("s-codex")
        #expect(store.focusedThread == nil)
        #expect(store.inspectorLayout.family == .session)
    }

    @Test func openFullPageLeavesTheOverlayForTheThreadsPage() async throws {
        let app = try await connected()
        let store = CoreStore(app: app, place: .session("s-lead"))
        store.openThreadFocus(committee: "refund-v2", seq: 42)
        store.expandThreadFocus()
        #expect(store.focusedThread == nil)
        #expect(store.place == .thread("refund-v2:42"))
        // Back returns to the senator's page.
        #expect(store.back())
        #expect(store.place == .session("s-lead"))
    }

    @Test func aReplyInTheOverlayGoesToTheThreadAndClearsItsDraft() async throws {
        let app = try await connected()
        let store = CoreStore(app: app, place: .session("s-lead"))
        store.openThreadFocus(committee: "refund-v2", seq: 42)
        try await until { store.focusedThreadView != nil }
        let key = store.draftKey(.thread(committee: "refund-v2", root: 42))
        store.input.setDraft(ComposerDraft(text: "ship after the tests"), for: key)
        await store.sendFocusedReply()
        #expect(core.calls.contains("reply refund-v2 42 ship after the tests"))
        #expect(store.input.draft(key).text.isEmpty)
        // Still focused, still on the page.
        #expect(store.focusedThread?.seq == 42)
        #expect(store.place == .session("s-lead"))
    }

    @Test func aThreadThatCannotBeReadSaysWhy() async throws {
        let app = try await connected()
        core.missingThreads = [43]
        let store = CoreStore(app: app, place: .session("s-lead"))
        store.openThreadFocus(committee: "refund-v2", seq: 43)
        try await until { store.focusedThreadError != nil }
        #expect(store.focusedThreadView == nil)
        #expect(store.focusedThread?.seq == 43)
    }

    // MARK: Split panes

    @Test func eachSplitPaneFocusesAThreadOfItsOwn() async throws {
        let app = try await connected()
        let window = CoreStore(app: app, place: .session("s-lead"))
        window.openSplit("s-codex")
        let pane = try #require(window.split?.store)

        pane.openThreadFocus(committee: "refund-v2", seq: 42)
        #expect(pane.focusedThread?.seq == 42)
        #expect(window.focusedThread == nil)
        // The window's inspector follows the focused pane: the thread.
        #expect(window.splitFocused)
        #expect(window.activePane.inspectorLayout.family == .thread)
        #expect(window.inspectorLayout.family == .session)
        window.splitFocused = false
        #expect(window.activePane.inspectorLayout.family == .session)

        window.openThreadFocus(committee: "refund-v2", seq: 7)
        #expect(window.focusedThread?.seq == 7)
        #expect(pane.focusedThread?.seq == 42)
        pane.closeThreadFocus()
        #expect(pane.focusedThread == nil)
        #expect(window.focusedThread?.seq == 7)
        window.splitFocused = true
        #expect(window.activePane.inspectorLayout.family == .session)
    }

    // MARK: Pills

    @Test func aPillSaysItsRepliesOrInvitesOne() {
        let listed = CommitteeThread(
            committee: "refund-v2", root: 42, title: "Ship?", kind: "question", opener: "senator::lead",
            addressees: ["senator::codex"], owner: nil, state: "active", waitsOn: nil, escalatedTo: nil,
            takeover: nil, lastSeq: 50, lastAt: Date(), lastAuthor: nil, messageCount: 5, otherCommittee: nil)
        let four = ThreadPill(committee: "refund-v2", root: 42, summary: ThreadSummary(listed), unread: true)
        #expect(four.replies == 4)
        #expect(four.label == L("thread_focus.replies", Int64(4)))
        #expect(four.encoded["count"] as? Int == 4)
        #expect(four.encoded["unread"] as? Bool == true)
        #expect(four.encoded["state"] as? String == "active")

        var lone = listed
        lone.messageCount = 1
        let none = ThreadPill(committee: "refund-v2", root: 42, summary: ThreadSummary(lone), unread: false)
        #expect(none.replies == 0)
        #expect(none.label == L("thread_focus.reply_in_thread"))

        let unknown = ThreadPill(committee: "refund-v2", root: 42, summary: nil, unread: false)
        #expect(unknown.replies == nil)
        #expect(unknown.label == L("thread_focus.view_thread"))
        #expect(unknown.encoded["count"] as? Int == -1)
    }

    @Test func aTimelineCardShowsAPillThatOpensItsThreadOverThePage() async throws {
        let app = try await connected()
        let store = CoreStore(app: app, place: .session("s-lead"))
        let page = ConversationPage(store: store)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        try #require(page.isReady, "the page did not load")
        ConversationPage.fixtureRows["pill"] = ConversationRows.rows([
            TimelineEntry(seq: 1, at: nil, truncated: false, body: .senate(message: SenateLine(
                committee: "refund-v2", seq: 42, thread: 42, from: "[senator::codex]", kind: "question",
                kindLabel: "question", text: "Ship it?"))),
            entry(2, "on it"),
        ])
        page.show(.fixtureRows("pill"))
        // Not listed on a page: read whole, then its count shows.
        for _ in 0..<300 {
            if await page.evaluate("return document.querySelectorAll('.thread-pill').length") as? Int == 1,
               store.threads.summary(committee: "refund-v2", root: 42) != nil { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(core.calls.contains("peek refund-v2 42"))
        page.pushFixture()
        var label: String?
        for _ in 0..<200 {
            label = await page.evaluate("return document.querySelector('.thread-pill .label').textContent") as? String
            if label == L("thread_focus.replies", Int64(2)) { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(label == L("thread_focus.replies", Int64(2)))
        // Only the card's row has one; the pill is chrome, not copied text.
        #expect(await page.evaluate("return document.querySelectorAll('.k-assistant .thread-pill').length") as? Int == 0)

        _ = await page.evaluate("document.querySelector('.thread-pill').click(); return true")
        try await until { store.focusedThread != nil }
        #expect(store.focusedThread == FocusedThread(committee: "refund-v2", seq: 42))
        #expect(store.place == .session("s-lead"))
        ConversationPage.fixtureRows["pill"] = nil
    }

    @Test func aPillForAThreadTheCardDoesNotNameIsRefused() async throws {
        let app = try await connected()
        let store = CoreStore(app: app, place: .session("s-lead"))
        let page = ConversationPage(store: store)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        try #require(page.isReady, "the page did not load")
        ConversationPage.fixtureRows["forged"] = ConversationRows.rows([entry(1, "hello")])
        page.show(.fixtureRows("forged"))
        _ = await page.evaluate("""
            window.webkit.messageHandlers.senate.postMessage({action: "openThreadFocus", committee: "payments", thread: 9});
            return true
            """)
        try await Task.sleep(for: .milliseconds(100))
        #expect(store.focusedThread == nil)
        ConversationPage.fixtureRows["forged"] = nil
    }
}
