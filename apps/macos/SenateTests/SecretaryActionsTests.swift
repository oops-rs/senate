import AppKit
import Foundation
import Testing
@testable import Senate
import SenateCore

/// The Secretary's app control: what a request is read as, what is done at
/// once and what waits for the person, and the design's ablation replay
/// (`docs/unified-input.zh-Hans.md`, 设计消融记录).
@MainActor
@Suite struct SecretaryActionsTests {
    let core = FakeCore()
    let defaults: UserDefaults
    /// What was posted to a task's recipient, as it got it.
    let posted = Posted()

    final class Posted {
        var bodies: [String] = []
        var release: AsyncStream<Void>.Continuation?
        var gate: AsyncStream<Void>?
    }

    init() {
        let suite = "senate-actions-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    // MARK: Fixtures

    func hosted(_ alias: String, _ committee: String, running: Bool = true, paused: Bool = false,
                prompt: String? = nil) -> HostedSession {
        HostedSession(
            displayName: alias, active: true, label: "\(committee)::\(alias)", sessionId: "s-\(committee)-\(alias)",
            mention: "[senator::\(committee)-\(alias)]", committee: committee, runtime: "claude", model: nil, dir: "/work",
            running: running, startedAt: nil, attached: false, typedSecsAgo: nil,
            promptTool: prompt, promptSince: prompt == nil ? nil : Date(timeIntervalSince1970: 1000),
            promptAnswerable: prompt != nil, paused: paused, hostWarning: nil)
    }

    /// Online as alice: `payments` (lead, ledger; #184, #191 answered) and
    /// `infra` (another lead; #7), one Codex approval.
    func baseState() -> AppState {
        var answered = thread(191, "Ledger mismatch", committee: "payments")
        answered.answered = true
        var state = online([thread(184, "Refund approval", committee: "payments"), answered,
                            thread(7, "Disk alert", committee: "infra")])
        state.sessions = [hosted("lead", "payments"), hosted("ledger", "payments", prompt: "git push"),
                          hosted("lead", "infra")]
        state.groups = groups(state.sessions.map { sessionLine($0.displayName, committee: $0.committee, hosted: $0) })
        state.approvals = [approval("ap-1", "git status")]
        state.inboxFeed = projectInboxFeed(state: state, agentFilter: nil, query: nil)
        return state
    }

    func store(_ state: AppState? = nil) -> CoreStore {
        let core = self.core
        let store = CoreStore(makeCore: { core }, defaults: defaults, notifications: false)
        store.handle(.state(state ?? baseState()))
        let posted = self.posted
        store.input.transport = TaskTransport(post: { task, prompt in
            posted.bodies.append(CoreStore.taskBody(task, prompt: prompt))
            if let gate = posted.gate {
                var iterator = gate.makeAsyncIterator()
                _ = await iterator.next()
            }
            return SecretaryReceipt(committee: "office", root: 300, seq: 300, recipients: [])
        }, read: { _ in
            SecretaryActivity(progress: nil, steps: [], reason: nil, reply: "Two wait on you.")
        })
        return store
    }

    func context(_ store: CoreStore) -> SecretaryRequestContext { store.freezeRequestContext() }

    func parse(_ text: String, _ store: CoreStore) -> SecretaryAppAction {
        SecretaryCommand.parse(text, catalog: store.secretaryCatalog, context: context(store), identity: store.actionIdentity)
    }

    /// Ask the Secretary `text` from the page shown, as ⌘J and Return do.
    func ask(_ text: String, _ store: CoreStore) {
        store.summonSecretary()
        let target = try! #require(store.inputTarget)
        store.setDraftText(text, for: target)
        store.sendInput()
    }

    func until(_ store: CoreStore, _ ok: @escaping (CoreStore) -> Bool) async throws {
        for _ in 0..<200 where !ok(store) {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(ok(store))
    }

    var pendingProposal: (CoreStore) -> SecretaryProposal? { { $0.input.proposal } }

    // MARK: Reading a request

    @Test func plainCommandsReadAsTypedActionsAndAnythingMoreIsAQuestion() throws {
        let store = store()
        store.select(.committee("payments"))
        let lead = "s-payments-lead"
        #expect(parse("打开 Inbox", store) == .navigate(.inbox))
        #expect(parse("open inbox", store) == .navigate(.inbox))
        #expect(parse("切到 payments 的 lead", store) == .navigate(.session(id: lead, alias: "lead", committee: "payments")))
        #expect(parse("go to payments lead", store) == .navigate(.session(id: lead, alias: "lead", committee: "payments")))
        #expect(parse("打开 #184", store) == .navigate(.thread(committee: "payments", root: 184)))
        #expect(parse("打开 #184 的审批", store) == .navigate(.thread(committee: "payments", root: 184)))
        #expect(parse("open #7", store) == .navigate(.thread(committee: "infra", root: 7)), "the Inbox's own #7")
        #expect(parse("open infra", store) == .navigate(.committee("infra")))
        #expect(parse("只看 payments 待我处理的", store) == .setInboxFilter(.needsMe, committee: "payments"))
        #expect(parse("filter payments needs me", store) == .setInboxFilter(.needsMe, committee: "payments"))
        #expect(parse("only show gates", store) == .setInboxFilter(.gates, committee: nil))
        #expect(parse("把 Inspector 切到 Needs You", store) == .setInspector(shown: true, tab: .needsYou))
        #expect(parse("show inspector needs you", store) == .setInspector(shown: true, tab: .needsYou))
        #expect(parse("hide the inspector", store) == .setInspector(shown: false, tab: nil))

        // Two leads: the choices, not a guess.
        guard case let .choose(choices) = parse("go to lead", store) else {
            Issue.record("two sessions named lead should be offered, not guessed")
            return
        }
        #expect(Set(choices.map(\.title)) == ["payments / lead", "infra / lead"])
        #expect(parse("open #999", store) == .navigate(.thread(committee: "payments", root: 999)),
                "a root not in the Inbox, in the request's committee")
        store.select(.section(.inbox))
        #expect(parse("open #999", store) == .notFound("#999"))

        // More than a command: the Secretary's to answer.
        for question in ["Summarize this page", "open inbox and summarize it", "概括当前页",
                         "这些审批中谁在等我", "why did lead stop?", "go to the lead who fixed payments"] {
            #expect(parse(question, store) == .query(question), "\(question)")
        }
    }

    @Test func changesAreReadAsProposalsWithTheirRealTargets() throws {
        let store = store()
        store.select(.session("s-payments-lead"))
        guard case let .proposeChange(stop) = parse("停止当前会话", store),
              case let .session(session, .stop) = stop.change else {
            Issue.record("stop this session should be a proposal for the session shown")
            return
        }
        #expect(session.label == "payments::lead")
        #expect(stop.verb == LFallback("app.proposal.stop", "Stop Session"))
        #expect(stop.source.place == .session("s-payments-lead"))

        guard case let .proposeChange(allow) = parse("approve ledger", store),
              case let .prompt(prompted, .allow) = allow.change else {
            Issue.record("approve ledger should propose answering its prompt")
            return
        }
        #expect(prompted.promptTool == "git push")
        #expect(allow.verb == LFallback("app.proposal.allow", "Allow Once"))
        guard case let .proposeChange(deny) = parse("拒绝 ap-1", store),
              case .approval(_, .deny) = deny.change else {
            Issue.record("deny ap-1 should propose denying the approval")
            return
        }
        guard case let .proposeChange(archive) = parse("archive answered threads in payments", store),
              case let .archive(threads) = archive.change else {
            Issue.record("archive answered threads should list a fixed batch")
            return
        }
        #expect(threads.map(\.root) == [191])
        #expect(archive.count == 1)
        #expect(parse("resume payments lead", store) == .notFound("payments / lead"), "it is running")
    }

    /// The Secretary speaks the app's two verbs, Stop and Resume, and
    /// reads the old ones as them: "pause" is Stop (a checkpoint first),
    /// "restore" is Resume, which picks a paused session up at its
    /// checkpoint and restores a stopped one. Force Stop is only said
    /// outright.
    @Test func pauseAndRestoreReadAsStopAndResume() async throws {
        var state = baseState()
        state.sessions[0].running = false
        state.sessions[0].paused = true
        state.sessions[2].running = false
        state.groups = groups(state.sessions.map { sessionLine($0.displayName, committee: $0.committee, hosted: $0) })
        let store = store(state)

        func verb(_ text: String) -> SecretaryProposal.SessionVerb? {
            guard case let .proposeChange(proposal) = parse(text, store),
                  case let .session(_, verb) = proposal.change else { return nil }
            return verb
        }
        #expect(verb("stop ledger") == .stop)
        #expect(verb("pause ledger") == .stop)
        #expect(verb("暂停 ledger") == .stop)
        #expect(verb("force stop ledger") == .forceStop)
        #expect(verb("立即强制停止 ledger") == .forceStop)
        #expect(verb("resume payments lead") == .resume)
        #expect(verb("restore infra lead") == .resume)
        #expect(verb("恢复 infra lead") == .resume)
        #expect(parse("pause payments lead", store) == .notFound("payments / lead"), "it is not running")

        ask("restore payments lead", store)
        let paused = try #require(store.input.proposal)
        #expect(paused.verb == LFallback("app.proposal.resume", "Resume Session"))
        await store.confirmProposal(paused.id)
        ask("restore infra lead", store)
        let stopped = try #require(store.input.proposal)
        await store.confirmProposal(stopped.id)
        #expect(core.calls.filter { $0.hasPrefix("resume") || $0.hasPrefix("restore") }
            == ["resume payments::lead", "restore infra::lead"])

        ask("force stop ledger", store)
        let force = try #require(store.input.proposal)
        #expect(force.verb == LFallback("app.proposal.force_stop", "Force Stop Session"))
        await store.confirmProposal(force.id)
        #expect(core.calls.contains("stop payments::ledger"))
        #expect(!core.calls.contains { $0.hasPrefix("pause") })
    }

    // MARK: Invariant 6: the local fast path

    /// Open, filter and the inspector are done here: nothing is posted,
    /// the Secretary is neither asked nor started, and no task is made.
    @Test func localCommandsNeverReachTheSecretary() async throws {
        let store = store()
        store.select(.committee("payments"))
        store.inspectorShown = false

        ask("只看 payments 待我处理的", store)
        #expect(store.place == .section(.inbox))
        #expect(store.inboxFilter == .needsMe)
        #expect(store.inboxCommittee == "payments")
        ask("把 Inspector 切到 Needs You", store)
        #expect(store.inspectorShown)
        #expect(store.inspectorTab == .needsYou)
        ask("切到 payments 的 lead", store)
        #expect(store.place == .session("s-payments-lead"))
        ask("打开 Inbox", store)
        #expect(store.place == .section(.inbox))

        // The Secretary's own page before it runs: its first message would
        // start it; a navigation does not.
        store.select(.secretary)
        #expect(store.inputTarget == .secretaryIntro)
        store.setDraftText("open inbox", for: .secretaryIntro)
        store.sendInput()
        #expect(store.place == .section(.inbox))
        #expect(store.draft(for: .secretaryIntro).isEmpty)

        try await Task.sleep(for: .milliseconds(20))
        #expect(posted.bodies.isEmpty)
        #expect(store.input.tasks.isEmpty)
        #expect(!core.calls.contains("ensure secretary"))

        // A question is posted, with its frozen source.
        ask("Summarize these requests", store)
        try await until(store) { _ in posted.bodies.count == 1 }
        #expect(store.input.tasks.count == 1)
    }

    /// A note to a senator is sent as written: never read as app control.
    @Test func onlyTheSecretaryIsReadForAppControl() throws {
        let store = store()
        store.select(.session("s-payments-lead"))
        #expect(store.inputTarget == .session("s-payments-lead"))
        store.setDraftText("open inbox", for: .session("s-payments-lead"))
        #expect(!store.runAppControl(.session("s-payments-lead")))
        let senator = InputTarget.newTask(.senator(committee: "payments", alias: "lead", senator: "senator::payments-lead"))
        store.chooseInputTarget(senator)
        store.setDraftText("open inbox", for: senator)
        #expect(!store.runAppControl(senator))
        #expect(store.place == .session("s-payments-lead"))
        #expect(store.draft(for: senator).text == "open inbox")
    }

    /// Undo / Back puts the view back as it was; a change by hand since
    /// makes the old Undo stale. The same command twice is the same state,
    /// and zero matches are said.
    @Test func undoRestoresTheViewUntilItIsChangedByHand() throws {
        let store = store()
        store.select(.committee("payments"))
        ask("filter payments needs me", store)
        let receipt = try #require(store.input.receipt)
        #expect(receipt.text.contains("payments"))
        #expect(store.canUndo(receipt))
        store.undo(receipt)
        #expect(store.place == .committee("payments"))
        #expect(store.inboxFilter == .all)
        #expect(store.inboxCommittee == nil)
        #expect(store.input.receipt == nil)

        ask("filter payments needs me", store)
        ask("filter payments needs me", store)
        #expect(store.inboxFilter == .needsMe && store.inboxCommittee == "payments", "idempotent")
        let again = try #require(store.input.receipt)
        store.inboxFilter = .sent
        #expect(!store.canUndo(again), "changed by hand: the old Undo is stale")
        store.undo(again)
        #expect(store.inboxFilter == .sent, "a stale Undo changes nothing")

        ask("only show infra gates", store)
        #expect(store.inboxCommittee == "infra")
        #expect(store.input.receipt?.text.contains("0") == true, "zero is said")

        // Back from a navigation pops what it pushed.
        store.select(.committee("payments"))
        ask("open #184", store)
        #expect(store.place == .thread("payments:184"))
        let opened = try #require(store.input.receipt)
        #expect(opened.undo?.label == LFallback("app.back", "Back"))
        store.undo(opened)
        #expect(store.place == .committee("payments"))
        #expect(!store.canGoBack)

        ask("show inspector needs you", store)
        let tab = store.viewSnapshot
        ask("show inspector needs you", store)
        #expect(store.viewSnapshot == tab, "idempotent")
    }

    // MARK: Invariants 4 and 5: confirmation

    /// A change is only proposed: Cancel or Esc leaves the Senate as it
    /// was, and Return in the editor never confirms.
    @Test func proposalsNeverRunWithoutTheirButton() async throws {
        let store = store()
        store.select(.committee("payments"))
        ask("stop payments lead", store)
        let proposal = try #require(store.input.proposal)
        #expect(store.input.slot == .proposal(proposal))

        // A routine receipt waits behind it.
        store.input.show(ActionReceipt(tone: .success, text: "Filtered"))
        #expect(store.input.slot == .proposal(proposal))

        // Return in the editor: a question for the Secretary, not a yes.
        let target = try #require(store.inputTarget)
        store.setDraftText("yes, do it", for: target)
        store.sendInput()
        try await until(store) { _ in posted.bodies.count == 1 }
        #expect(store.input.proposal?.confirmed == false)

        #expect(store.input.escape() == .proposal)
        #expect(store.input.proposal == nil)
        await store.confirmProposal(proposal.id)
        #expect(!core.calls.contains { $0.hasPrefix("pause") }, "cancelled: never run")

        ask("stop payments lead", store)
        let second = try #require(store.input.proposal)
        store.cancelProposal(second.id)
        await store.confirmProposal(second.id)
        #expect(!core.calls.contains { $0.hasPrefix("pause") })
    }

    /// Confirming spends the proposal at once: twice, even while the first
    /// is still running, runs it once.
    @Test func aConfirmationIsConsumedOnce() async throws {
        let store = store()
        ask("stop payments lead", store)
        let proposal = try #require(store.input.proposal)
        core.holdActions = true
        let first = Task { await store.confirmProposal(proposal.id) }
        try await until(store) { _ in core.calls.contains("pause payments::lead") }
        #expect(store.input.proposal?.confirmed == true, "its button is spent")
        await store.confirmProposal(proposal.id)
        core.release()
        await first.value
        await store.confirmProposal(proposal.id)
        #expect(core.calls.filter { $0.hasPrefix("pause") } == ["pause payments::lead"])
        #expect(store.input.proposal == nil)
        #expect(store.input.receipt?.text == LFallback("app.receipt.stopped", "Stopped · %@", "payments / lead"))
    }

    /// What changed since it was shown is not run: already handled is
    /// said; changed is shown again under a new id; another person is
    /// refused.
    @Test func aStaleProposalIsRefusedOrShownAgain() async throws {
        let store = store()
        ask("stop payments lead", store)
        let stop = try #require(store.input.proposal)
        var state = store.state
        state.sessions[0].running = false
        store.handle(.state(state))
        await store.confirmProposal(stop.id)
        #expect(!core.calls.contains { $0.hasPrefix("pause") })
        #expect(store.input.receipt?.text == LFallback("app.receipt.stale", "Already handled · %@", "payments / lead"))

        ask("approve ledger", store)
        let allow = try #require(store.input.proposal)
        state.sessions[1].promptTool = "rm -rf build"
        store.handle(.state(state))
        await store.confirmProposal(allow.id)
        let shownAgain = try #require(store.input.proposal)
        #expect(shownAgain.id != allow.id)
        #expect(shownAgain.note != nil)
        #expect(shownAgain.target.contains("rm -rf build"))
        await store.confirmProposal(allow.id)
        #expect(!core.calls.contains { $0.hasPrefix("approve-session") })
        await store.confirmProposal(shownAgain.id)
        #expect(core.calls.filter { $0.hasPrefix("approve-session") } == ["approve-session payments::ledger allow"])

        ask("deny ap-1", store)
        let deny = try #require(store.input.proposal)
        state.person = "bob"
        store.handle(.state(state))
        await store.confirmProposal(deny.id)
        #expect(!core.calls.contains { $0.hasPrefix("approve ap-1") })
        #expect(store.input.receipt?.tone == .failure)
    }

    /// A batch is the fixed list it showed; what fails is named.
    @Test func aBatchArchiveReportsWhatFailed() async throws {
        var state = baseState()
        for index in state.inbox.indices { state.inbox[index].answered = true }
        let store = store(state)
        ask("archive #184 #191", store)
        let archive = try #require(store.input.proposal)
        #expect(archive.verb == LFallback("app.proposal.archive", "Archive %lld Threads", 2))
        core.failNext = .Failed(message: "Refused")
        await store.confirmProposal(archive.id)
        #expect(core.calls.filter { $0.hasPrefix("close") } == ["close payments 184", "close payments 191"])
        #expect(store.input.receipt?.tone == .failure)
        #expect(store.input.receipt?.text.contains("#184") == true)
        #expect(store.input.receipt?.text.contains("#191") == false)
    }

    // MARK: The ablation replay

    /// The design's replay, all rules in place: a draft for lead, a
    /// question to the Secretary about payments, a move to infra, a look
    /// at the old task, proposal A cancelled and proposal B confirmed
    /// twice.
    @Test func theAblationReplayHoldsAllFiveInvariants() async throws {
        let store = store()
        let lead = InputTarget.session("s-payments-lead")
        store.select(.session("s-payments-lead"))
        store.setDraft(ComposerDraft(text: "Ship the hotfix", selection: NSRange(location: 5, length: 3)), for: lead)

        // The question, held in flight while the person moves on.
        let gate = AsyncStream<Void>.makeStream()
        posted.gate = gate.stream
        ask("Which refunds wait on me?", store)
        let task = try #require(store.input.tasks.first)
        #expect(task.request?.committee == "payments")
        #expect(task.request?.session == "s-payments-lead")
        store.select(.committee("infra"))
        gate.continuation.yield()
        gate.continuation.finish()
        try await until(store) { $0.input.task(task.id)?.status == .replied }

        // 2. The frozen source: payments, though infra is shown.
        let body = try #require(posted.bodies.first)
        #expect(body.contains("payments · lead"))
        #expect(!body.contains("infra"))

        // 1. Per-target drafts: lead's text is where it was left.
        store.select(.session("s-payments-lead"))
        #expect(store.draft(for: lead).text == "Ship the hotfix")
        #expect(store.draft(for: lead).selection == NSRange(location: 5, length: 3))

        // 3. Previewing the old task leaves the editor on lead.
        store.input.togglePreview(task.id)
        #expect(store.inputTarget == lead)
        #expect(store.input.escape() == .preview)

        // 4. Proposal A, cancelled: nothing runs.
        store.select(.committee("infra"))
        ask("stop payments lead", store)
        let proposalA = try #require(store.input.proposal)
        #expect(proposalA.source.committee == "infra", "from where it was asked")
        #expect(store.input.escape() == .proposal)
        #expect(!core.calls.contains { $0.hasPrefix("pause") })

        // 5. Proposal B, confirmed twice: run once.
        ask("stop payments lead", store)
        let proposalB = try #require(store.input.proposal)
        #expect(proposalB.id != proposalA.id)
        async let one: Void = store.confirmProposal(proposalB.id)
        async let two: Void = store.confirmProposal(proposalB.id)
        _ = await (one, two)
        await store.confirmProposal(proposalA.id)
        #expect(core.calls.filter { $0.hasPrefix("pause") } == ["pause payments::lead"])
    }
}
