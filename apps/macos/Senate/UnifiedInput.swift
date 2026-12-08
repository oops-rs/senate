import AppKit
import SenateCore
import SwiftUI

// The window's one editor, as three independent values (plus one preview):
//
// - Page presence (`CoreStore.inputPresence`): from the page alone.
//   Conversation pages keep the bar; browse pages and a terminal-only
//   session collapse it to nothing until ⌘J or the toolbar's ✦ summon it.
// - The editor (`InputBar.override`, `InputBar.drafts`): whom it addresses
//   and what is written to each, by `DraftKey`.
// - The tasks (`InputBar.tasks`): each tracked request's thread, progress,
//   unread reply and error, whether or not the bar shows.
// - At most one expanded preview (`InputBar.preview`) above the tasks.
// - The Secretary's app control (`SecretaryActions.swift`): one pending
//   confirmation (`InputBar.proposal`) and one short receipt
//   (`InputBar.receipt`), in the same slot as the preview.

/// Whom a tracked task (a request whose thread is followed) is addressed to.
enum TaskRecipient: Hashable {
    case secretary(committee: String?)
    case senator(committee: String, alias: String, senator: String)

    /// With the committee it concerns: `Secretary · payments`, `lead · payments`.
    var title: String {
        switch self {
        case let .secretary(committee):
            committee.map { L("secretary.overlay.context", $0) } ?? L("sidebar.secretary")
        case let .senator(committee, alias, _):
            "\(alias) · \(committee)"
        }
    }

    /// The name alone, for a capsule or the target menu's label.
    var name: String {
        switch self {
        case .secretary: L("sidebar.secretary")
        case let .senator(_, alias, _): alias
        }
    }

    var committee: String? {
        switch self {
        case let .secretary(committee): committee
        case let .senator(committee, _, _): committee
        }
    }

    var isSecretary: Bool {
        if case .secretary = self { return true }
        return false
    }
}

/// What the page is about, frozen into a Secretary request when it is made.
struct SecretaryContext {
    let committee: String
    let detail: String
}

/// Where the one editor sends.
enum InputTarget: Hashable {
    /// A senator's session: a note, with attachments (`say(to:)`).
    case session(String)
    /// The Secretary before it runs here: the first message starts it.
    case secretaryIntro
    /// A reply in a thread, as the person.
    case thread(committee: String, root: UInt64)
    /// Speaking in a conference room.
    case conference(String)
    /// A new tracked request, to the Secretary or a senator.
    case newTask(TaskRecipient)
    /// A follow-up in a tracked task's own thread.
    case task(UUID)

    /// A target that is the Secretary, however it is reached.
    var isSecretaryRequest: Bool {
        switch self {
        case .secretaryIntro: true
        case let .newTask(recipient): recipient.isSecretary
        default: false
        }
    }
}

/// Where a draft lives: the Senate, the page it belongs to, the real target
/// and the thread it continues. A page's own target (a session, a thread, a
/// conference) belongs to that page; a new request to the page it is written
/// on, so ⌘J on Inbox and ⌘J on a committee keep separate drafts; a task's
/// follow-up to the page the task started from, so it reads the same from
/// anywhere.
struct DraftKey: Hashable {
    let senate: String
    let source: CoreStore.Place
    let target: InputTarget
    /// The thread the text continues, when it is a thread reply. A task's
    /// follow-up is keyed by the task itself: its root may not be known yet.
    let root: UInt64?
}

/// What is written to one target: the text, where the cursor was, and the
/// files to send with it (for targets that take them).
struct ComposerDraft: Equatable {
    var text = ""
    var selection: NSRange?
    var attachments: [Attachment] = []

    var isEmpty: Bool { text.isEmpty && attachments.isEmpty }
}

/// Whether the page shows the editor.
enum InputPresence: Equatable {
    /// Nothing at the bottom but the task capsules, if any.
    case collapsed
    /// A conversation page: always there, not focused on entry.
    case persistent
    /// Called up in place on a page that has none, or for another target
    /// than the page's: Esc goes back.
    case summoned
}

/// The one expanded preview above the task capsules.
enum InputPreview: Equatable {
    /// A task's reply, read-only, above its capsule.
    case reply(UUID)
}

/// What the slot above the task capsules shows: a reply the person opened,
/// else a change waiting for their confirmation, else a short receipt.
enum InputSlot: Equatable {
    case reply(UUID)
    case proposal(SecretaryProposal)
    case receipt(ActionReceipt)
}

/// What one Esc undid, innermost first.
enum InputEscape: Equatable {
    case preview
    /// A pending confirmation, cancelled: nothing was done.
    case proposal
    /// The temporary target: the previous one is back, and so should the
    /// keyboard be where it was.
    case temporary
    case none
}

struct InputTask: Identifiable {
    enum Status: Equatable {
        case idle, sending, waiting, replied, error(String)

        var working: Bool { self == .sending || self == .waiting }
        var failed: Bool {
            if case .error = self { return true }
            return false
        }
    }

    let id = UUID()
    let recipient: TaskRecipient
    /// The page it concerned when it was made; Secretary requests carry it.
    let context: String?
    /// The page it was started from.
    let origin: CoreStore.Place
    /// The source frozen when it was submitted (Secretary requests): what
    /// it is about, whatever page is shown when it runs.
    var request: SecretaryRequestContext?
    var receipt: SecretaryReceipt?
    var root: UInt64? { receipt?.root }
    var committee: String? { receipt?.committee }
    var prompt: String?
    var activity: SecretaryActivity?
    var status: Status = .idle
    var unread = false
    /// Taken off the capsule row by the person; still followed. A new reply
    /// or error brings it back.
    var hidden = false

    /// Waiting on the person (an escalation, no reply yet).
    var needsDecision: Bool { activity?.reason != nil && activity?.reply == nil }
}

/// How a task's message is posted and its thread read back: the core's
/// Secretary / senator request paths; the tests' own.
struct TaskTransport {
    var post: (InputTask, String) async throws -> SecretaryReceipt
    var read: (SecretaryReceipt) async throws -> SecretaryActivity
}

/// The window's editor and the tasks it started. Owned by CoreStore, so
/// navigating or collapsing leaves every task running.
@Observable
final class InputBar {
    static let livePeekKey = "secretaryLivePeek"
    /// Thread replies' drafts outlive the app.
    static let persistedKey = "threadDrafts"

    struct Temporary: Equatable {
        /// The target before it, for Esc.
        let restore: InputTarget?
    }

    private(set) var drafts: [DraftKey: ComposerDraft] = [:]
    /// A target chosen over the page's own (⌘J, the target menu, Continue
    /// thread); nil is the page's.
    private(set) var override: InputTarget?
    private(set) var temporary: Temporary?
    private(set) var preview: InputPreview?
    /// A change the Secretary proposed, waiting for the person: one at a
    /// time, until confirmed or cancelled. A routine receipt never takes
    /// its place.
    private(set) var proposal: SecretaryProposal?
    /// The last app-control result, one line; it fades.
    private(set) var receipt: ActionReceipt?
    /// Proposals confirmed or cancelled: a second confirmation of one does
    /// nothing.
    @ObservationIgnored private var spent: Set<UUID> = []
    /// Bumped to move the keyboard into the editor.
    private(set) var focusRequests = 0
    /// The session whose page shows its terminal alone: a browse page for
    /// the bar.
    var terminalSession: String?
    private(set) var tasks: [InputTask] = []
    /// Drafts being posted: Return again does not post them twice.
    private(set) var posting: Set<DraftKey> = []
    private var lastSecretaryActivity: ContinuousClock.Instant?
    @ObservationIgnored private var requests: [UUID: Task<Void, Never>] = [:]
    @ObservationIgnored private let defaults: UserDefaults?
    /// Set by tests: posts instead of the core.
    @ObservationIgnored var transport: TaskTransport?

    init(defaults: UserDefaults? = nil) {
        self.defaults = defaults
        for (key, text) in defaults?.dictionary(forKey: Self.persistedKey) as? [String: String] ?? [:] {
            guard let bar = key.firstIndex(of: "|"), let colon = key.lastIndex(of: ":"), bar < colon,
                  let root = UInt64(key[key.index(after: colon)...]) else { continue }
            let committee = String(key[key.index(after: bar)..<colon])
            let draftKey = DraftKey(senate: String(key[..<bar]), source: .thread("\(committee):\(root)"),
                                    target: .thread(committee: committee, root: root), root: root)
            drafts[draftKey] = ComposerDraft(text: text)
        }
    }

    // MARK: Drafts

    func draft(_ key: DraftKey) -> ComposerDraft { drafts[key] ?? ComposerDraft() }

    func setDraft(_ draft: ComposerDraft, for key: DraftKey) {
        let old = drafts[key]
        guard old != draft else { return }
        drafts[key] = draft.isEmpty ? nil : draft
        if case .thread = key.target, old?.text != draft.text { persist() }
    }

    /// After a send: clear what was sent and keep what was written since.
    func clearSent(_ key: DraftKey, text: String, attachments: [Attachment] = []) {
        guard var draft = drafts[key] else { return }
        if draft.text == text {
            draft.text = ""
            draft.selection = nil
        }
        let sent = Set(attachments.map(\.id))
        draft.attachments.removeAll { sent.contains($0.id) }
        setDraft(draft, for: key)
    }

    private func persist() {
        guard let defaults else { return }
        var out: [String: String] = [:]
        for (key, draft) in drafts {
            if case let .thread(committee, root) = key.target, !draft.text.isEmpty {
                out["\(key.senate)|\(committee):\(root)"] = draft.text
            }
        }
        defaults.set(out, forKey: Self.persistedKey)
    }

    // MARK: The editor's target

    /// Address `target` for now (nil: the page's own again). The first
    /// change remembers what was there, for Esc.
    func choose(_ target: InputTarget?) {
        guard let target else {
            override = nil
            temporary = nil
            return
        }
        guard target != override else { return }
        if temporary == nil { temporary = Temporary(restore: override) }
        override = target
    }

    func requestFocus() { focusRequests += 1 }

    /// Another page: its own target and presence; drafts and tasks stay,
    /// and so does a pending confirmation (it carries its own source).
    func pageChanged() {
        override = nil
        temporary = nil
        preview = nil
        receipt = nil
    }

    /// The slot above the capsules: an opened reply, else the pending
    /// confirmation, else the receipt.
    var slot: InputSlot? {
        if case let .reply(id) = preview { return .reply(id) }
        if let proposal { return .proposal(proposal) }
        return receipt.map(InputSlot.receipt)
    }

    /// Esc, innermost first: the preview, a pending confirmation (cancelled),
    /// then the temporary target. A receipt fades on its own; what it did
    /// is undone with its Undo / Back, not Esc.
    @discardableResult
    func escape() -> InputEscape {
        if preview != nil {
            preview = nil
            return .preview
        }
        if let proposal, !proposal.confirmed {
            cancel(proposal.id)
            return .proposal
        }
        if let temporary {
            override = temporary.restore
            self.temporary = nil
            return .temporary
        }
        return .none
    }

    // MARK: Tasks

    func task(_ id: UUID) -> InputTask? { tasks.first { $0.id == id } }

    var workingCount: Int { tasks.count { $0.status.working } }
    var unreadCount: Int { tasks.count { $0.unread } }
    var hasAttention: Bool { workingCount > 0 || unreadCount > 0 }

    /// The capsules above the editor, in the order the tasks were made:
    /// what is under way, unread, failed or waiting on the person, and
    /// what is previewed or being continued. Hidden ones stay out.
    var stripTasks: [InputTask] {
        tasks.filter { task in
            !task.hidden && (task.status.working || task.unread || task.status.failed || task.needsDecision
                             || preview == .reply(task.id) || override == .task(task.id))
        }
    }

    /// Tasks off the row (hidden, or done and read): the task menu's.
    var shelvedTasks: [InputTask] {
        let shown = Set(stripTasks.map(\.id))
        return tasks.filter { !shown.contains($0.id) }
    }

    var recentlyActive: Bool {
        tasks.contains { $0.recipient.isSecretary && $0.status.working }
            || lastSecretaryActivity.map { $0.duration(to: .now) <= .seconds(15) } == true
    }

    @discardableResult
    func addTask(_ recipient: TaskRecipient, context: String?, origin: CoreStore.Place,
                 request: SecretaryRequestContext? = nil) -> UUID {
        let task = InputTask(recipient: recipient, context: context, origin: origin, request: request)
        tasks.append(task)
        return task.id
    }

    /// Open a task's reply above its capsule (again: close it). Shown is
    /// read: the reply is marked read only here or when it arrives while
    /// shown.
    func togglePreview(_ id: UUID) {
        if preview == .reply(id) {
            preview = nil
            return
        }
        guard let index = tasks.firstIndex(where: { $0.id == id }) else { return }
        preview = .reply(id)
        tasks[index].hidden = false
        tasks[index].unread = false
    }

    func closePreview() { preview = nil }

    /// Off the row, still followed.
    func hide(_ id: UUID) {
        updateTask(id) { $0.hidden = true }
        if preview == .reply(id) { preview = nil }
    }

    func reset() {
        for request in requests.values { request.cancel() }
        requests.removeAll()
        tasks.removeAll()
        posting.removeAll()
        override = nil
        temporary = nil
        preview = nil
        proposal = nil
        receipt = nil
        lastSecretaryActivity = nil
    }

    // MARK: Receipts and confirmations

    /// Show a receipt. It never displaces a pending confirmation: it waits
    /// behind it, and shows once that is handled.
    func show(_ receipt: ActionReceipt) {
        self.receipt = receipt
    }

    /// Fade the receipt, if it is still this one.
    func dismissReceipt(_ id: UUID) {
        if receipt?.id == id { receipt = nil }
    }

    /// Put a change to the person. A newer proposal replaces an older one
    /// that was not confirmed: the older is spent, never run.
    func propose(_ proposal: SecretaryProposal) {
        if let old = self.proposal, !old.confirmed { spent.insert(old.id) }
        self.proposal = proposal
        preview = nil
    }

    /// Confirm: the proposal is spent at once (its button disabled) and
    /// returned for running, once. Nil when it is not the pending one or
    /// was already confirmed or cancelled.
    func consume(_ id: UUID) -> SecretaryProposal? {
        guard var proposal, proposal.id == id, !proposal.confirmed, !spent.contains(id) else { return nil }
        spent.insert(id)
        proposal.confirmed = true
        self.proposal = proposal
        return proposal
    }

    /// Cancel (or Esc): the proposal goes; nothing was done.
    func cancel(_ id: UUID) {
        guard let proposal, proposal.id == id, !proposal.confirmed else { return }
        spent.insert(id)
        self.proposal = nil
    }

    /// A confirmed proposal has run (or was found stale): its result
    /// replaces it.
    func finish(_ id: UUID, with receipt: ActionReceipt?) {
        if proposal?.id == id { proposal = nil }
        if let receipt { self.receipt = receipt }
    }

    /// Post `prompt` in a task's thread (its first message starts one),
    /// then follow the thread until a reply. `key` is the draft it came
    /// from: cleared once posted, kept when posting fails. A new request's
    /// editor then continues the task's thread.
    @discardableResult
    func send(
        _ id: UUID,
        prompt: String,
        from key: DraftKey,
        submitted: String,
        post: @escaping (InputTask, String) async throws -> SecretaryReceipt,
        readActivity: @escaping (SecretaryReceipt) async throws -> SecretaryActivity
    ) -> Task<Void, Never>? {
        guard let task = tasks.first(where: { $0.id == id }), !task.status.working,
              !posting.contains(key), !prompt.isEmpty else { return nil }
        updateTask(id) {
            $0.prompt = prompt
            $0.activity = nil
            $0.status = .sending
            $0.unread = false
            $0.hidden = false
        }
        posting.insert(key)
        recordActivity(task.recipient)
        let request = Task { [weak self] in
            defer { self?.requests[id] = nil }
            do {
                try Task.checkCancellation()
                let receipt: SecretaryReceipt
                do {
                    receipt = try await post(task, prompt)
                } catch {
                    self?.posting.remove(key)
                    throw error
                }
                try Task.checkCancellation()
                self?.posted(id, receipt: receipt, from: key, submitted: submitted)
                let deadline = ContinuousClock.now.advanced(by: .seconds(900))
                while !Task.isCancelled, self != nil, ContinuousClock.now < deadline {
                    let next = try await readActivity(receipt)
                    try Task.checkCancellation()
                    self?.receive(next, id: id)
                    if next.reply != nil { return }
                    try await Task.sleep(for: .seconds(1))
                }
                try Task.checkCancellation()
                self?.fail(id, L("secretary.overlay.timeout"))
            } catch {
                guard !Task.isCancelled else { return }
                self?.fail(id, describe(error))
            }
        }
        requests[id] = request
        return request
    }

    private func posted(_ id: UUID, receipt: SecretaryReceipt, from key: DraftKey, submitted: String) {
        posting.remove(key)
        updateTask(id) {
            $0.receipt = receipt
            $0.status = .waiting
        }
        clearSent(key, text: submitted)
        // A new request's editor now follows up in its thread.
        if case .newTask = key.target, override == key.target { override = .task(id) }
    }

    private func fail(_ id: UUID, _ message: String) {
        updateTask(id) {
            $0.status = .error(message)
            $0.hidden = false
        }
        if let task = task(id) { recordActivity(task.recipient) }
    }

    private func receive(_ activity: SecretaryActivity, id: UUID) {
        guard let index = tasks.firstIndex(where: { $0.id == id }),
              tasks[index].activity != activity else { return }
        var task = tasks[index]
        task.activity = activity
        if activity.reply != nil {
            task.status = .replied
            task.unread = preview != .reply(id)
            task.hidden = false
        } else if activity.reason != nil {
            task.hidden = false
        }
        tasks[index] = task
        recordActivity(task.recipient)
    }

    private func updateTask(_ id: UUID, _ update: (inout InputTask) -> Void) {
        guard let index = tasks.firstIndex(where: { $0.id == id }) else { return }
        update(&tasks[index])
    }

    private func recordActivity(_ recipient: TaskRecipient) {
        if recipient.isSecretary { lastSecretaryActivity = .now }
    }
}

extension CoreStore {
    /// The Senate the drafts belong to.
    var senateScope: String {
        let senate = state.senates.first(where: \.primary) ?? state.senates.first
        return senate.map(\.key).flatMap { $0.isEmpty ? nil : $0 } ?? "local"
    }

    // MARK: Recipients for new tasks

    var secretaryContext: SecretaryContext? {
        switch place {
        case let .session(id):
            guard let session = session(id), let committee = session.committee, !committee.isEmpty else { return nil }
            return SecretaryContext(committee: committee, detail: "\(committee) · \(session.shortDisplayName)")
        case let .thread(key):
            guard let (committee, root) = Self.threadKey(key) else { return nil }
            return SecretaryContext(committee: committee, detail: "\(committee) #\(root)")
        case let .committee(name), let .threads(name):
            return name.isEmpty ? nil : SecretaryContext(committee: name, detail: name)
        case let .desk(item):
            return SecretaryContext(committee: item.committee, detail: "\(item.committee) #\(item.seq)")
        default:
            return nil
        }
    }

    /// The senator of the session shown, when it can be addressed directly.
    var senatorRecipient: TaskRecipient? {
        guard case let .session(id) = place, let session = session(id),
              let committee = session.committee, !committee.isEmpty,
              session.mention.hasPrefix("[senator::"), session.mention.hasSuffix("]") else { return nil }
        return .senator(committee: committee, alias: session.shortDisplayName,
                        senator: String(session.mention.dropFirst().dropLast()))
    }

    /// The Secretary, about the page shown.
    var secretaryRecipient: TaskRecipient {
        .secretary(committee: secretaryContext?.committee)
    }

    /// The target menu's New task…: the Secretary about this page, the
    /// page's senator, the Secretary about nothing in particular.
    var taskRecipients: [TaskRecipient] {
        var recipients = [secretaryRecipient]
        if let senator = senatorRecipient { recipients.append(senator) }
        if secretaryContext != nil { recipients.append(.secretary(committee: nil)) }
        return recipients
    }

    nonisolated static func threadKey(_ key: String) -> (String, UInt64)? {
        guard let colon = key.lastIndex(of: ":"), colon != key.startIndex,
              let root = UInt64(key[key.index(after: colon)...]) else { return nil }
        return (String(key[..<colon]), root)
    }

    // MARK: Presence and target

    /// The page's own target: whom its editor addresses until something
    /// else is chosen. Nil on browse pages.
    var pageTarget: InputTarget? {
        switch place {
        case let .session(id):
            guard session(id)?.committee != nil else { return nil }
            return .session(id)
        case .secretary:
            if secretary?.state == .running, let line = secretarySession, !secretaryStarting {
                return .session(line.sessionId)
            }
            return .secretaryIntro
        case let .thread(key):
            guard let (committee, root) = Self.threadKey(key) else { return nil }
            return .thread(committee: committee, root: root)
        case let .conference(id):
            return .conference(id)
        default:
            return nil
        }
    }

    var inputPresence: InputPresence {
        if let target = pageTarget, input.terminalSession.map({ target != .session($0) }) ?? true {
            return .persistent
        }
        return input.temporary != nil ? .summoned : .collapsed
    }

    /// Whom the editor addresses; nil while it is collapsed.
    var inputTarget: InputTarget? {
        inputPresence == .collapsed ? nil : input.override ?? pageTarget
    }

    func draftKey(_ target: InputTarget) -> DraftKey {
        let senate = senateScope
        switch target {
        case let .session(id):
            return DraftKey(senate: senate, source: .session(id), target: target, root: nil)
        case .secretaryIntro:
            return DraftKey(senate: senate, source: .secretary, target: target, root: nil)
        case let .thread(committee, root):
            return DraftKey(senate: senate, source: .thread("\(committee):\(root)"), target: target, root: root)
        case let .conference(id):
            return DraftKey(senate: senate, source: .conference(id), target: target, root: nil)
        case .newTask:
            return DraftKey(senate: senate, source: place, target: target, root: nil)
        case let .task(id):
            return DraftKey(senate: senate, source: input.task(id)?.origin ?? place, target: target, root: nil)
        }
    }

    func draft(for target: InputTarget) -> ComposerDraft { input.draft(draftKey(target)) }

    func setDraft(_ draft: ComposerDraft, for target: InputTarget) {
        input.setDraft(draft, for: draftKey(target))
    }

    /// Set a target's text, keeping its attachments.
    func setDraftText(_ text: String, for target: InputTarget) {
        var draft = draft(for: target)
        draft.text = text
        setDraft(draft, for: target)
    }

    /// Why the editor cannot send to `target` now (a sentence for its
    /// tooltip), or nil. Writing stays possible.
    func inputBlockReason(_ target: InputTarget) -> String? {
        if !state.online { return LFallback("input.offline", "Offline: your draft is kept until Senate is back.") }
        switch target {
        case let .conference(id):
            let state = conference.flatMap { $0.summary.id == id ? $0.summary.state : nil }
                ?? self.state.conferences.first { $0.id == id }?.state
            if state == "adjourned" { return LFallback("input.adjourned", "Conference adjourned") }
            if state != nil, state != "in_session" {
                return LFallback("input.conference_closed", "The conference is not in session.")
            }
        case .secretaryIntro:
            if secretary?.state == .stopped { return L("secretary.stopped") }
            if secretary?.state == .elsewhere { return L("secretary.elsewhere") }
        case let .session(id):
            if session(id) == nil { return L("session.gone") }
        default:
            break
        }
        return nil
    }

    func inputBusy(_ target: InputTarget) -> Bool {
        if input.posting.contains(draftKey(target)) { return true }
        switch target {
        case let .session(id): return isBusy("say:\(id)")
        case .secretaryIntro: return secretaryStarting || secretarySession.map { isBusy("say:\($0.sessionId)") } ?? false
        case let .thread(committee, root): return isBusy("\(committee):\(root)")
        case let .conference(id): return isBusy("conf:\(id)")
        case .newTask: return false
        case let .task(id): return input.task(id)?.status.working ?? false
        }
    }

    // MARK: Labels

    /// The target menu's label: `lead`, `Secretary`, `#184`, `lead · #191`.
    func inputTitle(_ target: InputTarget) -> String {
        switch target {
        case let .session(id):
            if let line = secretarySession, line.sessionId == id { return L("sidebar.secretary") }
            return session(id)?.shortDisplayName ?? id
        case .secretaryIntro:
            return L("sidebar.secretary")
        case let .thread(_, root):
            return "#\(root)"
        case let .conference(id):
            return state.conferences.first { $0.id == id }?.topic ?? L("tab.conferences")
        case let .newTask(recipient):
            return recipient.name
        case let .task(id):
            guard let task = input.task(id) else { return L("sidebar.secretary") }
            return task.root.map { "\(task.recipient.name) · #\($0)" } ?? task.recipient.name
        }
    }

    /// The menu's full line for a target: with its committee and thread.
    func inputDetail(_ target: InputTarget) -> String {
        switch target {
        case let .session(id):
            guard let line = session(id) else { return inputTitle(target) }
            return line.committee.map { "\(line.shortDisplayName) · \($0)" } ?? line.shortDisplayName
        case let .thread(committee, root):
            return "\(committee) · #\(root)"
        case let .newTask(recipient):
            return recipient.title
        case let .task(id):
            guard let task = input.task(id) else { return inputTitle(target) }
            let committee = task.committee ?? task.recipient.committee
            return [task.recipient.name, committee, task.root.map { "#\($0)" }].compactMap { $0 }.joined(separator: " · ")
        default:
            return inputTitle(target)
        }
    }

    func inputShowsSparkle(_ target: InputTarget) -> Bool {
        switch target {
        case .secretaryIntro: return true
        case let .newTask(recipient): return recipient.isSecretary
        case let .task(id): return input.task(id)?.recipient.isSecretary ?? false
        case let .session(id): return secretarySession?.sessionId == id
        default: return false
        }
    }

    func inputPlaceholder(_ target: InputTarget) -> String {
        if let reason = inputBlockReason(target), state.online { return reason }
        switch target {
        case let .session(id):
            if secretarySession?.sessionId == id { return L("secretary.placeholder") }
            return L("session.say_placeholder", session(id)?.shortDisplayName ?? id)
        case .secretaryIntro:
            return L("secretary.placeholder")
        case .thread:
            return L("inbox.reply_placeholder")
        case .conference:
            return L("conference.reply_placeholder")
        case let .newTask(recipient):
            switch recipient {
            case let .secretary(committee?):
                return LFallback("input.ask_secretary_about", "Ask Secretary about %@…", committee)
            case .secretary:
                return LFallback("input.ask_secretary", "Ask Secretary…")
            case let .senator(_, alias, _):
                return L("session.say_placeholder", alias)
            }
        case let .task(id):
            let root = input.task(id)?.root.map { "#\($0)" } ?? ""
            return LFallback("input.follow_up", "Follow up %@…", root)
        }
    }

    /// The editor's VoiceOver name (the UI tests find a session's by it).
    func inputLabel(_ target: InputTarget) -> String {
        switch target {
        case .session: L("session.say")
        case .thread, .conference: L("inbox.reply")
        case .secretaryIntro: L("secretary.ask")
        case let .newTask(recipient): recipient.isSecretary ? L("secretary.ask") : L("session.say")
        case .task: L("inbox.reply")
        }
    }

    /// A line above the text, only when it says what is not otherwise seen:
    /// where a continued task came from, or that a first message starts
    /// the Secretary.
    func inputCaption(_ target: InputTarget) -> String? {
        switch target {
        case .secretaryIntro:
            return secretarySession == nil ? L("secretary.footnote", state.person ?? "?") : nil
        case let .task(id):
            guard let task = input.task(id), task.origin != place else { return nil }
            let from = [task.context ?? task.recipient.committee, task.root.map { "#\($0)" }]
                .compactMap { $0 }.joined(separator: " / ")
            return from.isEmpty ? nil : LFallback("input.from", "From %@", from)
        default:
            return nil
        }
    }

    func inputTakesAttachments(_ target: InputTarget) -> Bool {
        if case .session = target { return true }
        return false
    }

    // MARK: Actions

    /// ⌘J and the toolbar's ✦: the Secretary, about this page, in the
    /// editor, focused. Again on the same target keeps what is written. On
    /// the Secretary's own page, its editor.
    func summonSecretary(text: String? = nil) {
        quickJumpShown = false
        let target: InputTarget
        if place == .secretary, let own = pageTarget {
            input.choose(nil)
            target = own
        } else {
            target = .newTask(secretaryRecipient)
            input.choose(target)
        }
        if let text, !text.isEmpty {
            let current = draft(for: target).text
            setDraftText(current.isEmpty ? text : current + "\n" + text, for: target)
        }
        input.requestFocus()
    }

    /// The target menu: a target, or the page's own (nil).
    func chooseInputTarget(_ target: InputTarget?) {
        if target == nil || (target == pageTarget && inputPresence == .persistent) {
            input.choose(nil)
        } else {
            input.choose(target)
        }
        input.requestFocus()
    }

    /// Continue thread: the editor follows up in the task's thread; the
    /// preview closes.
    func continueTask(_ id: UUID) {
        input.closePreview()
        input.choose(.task(id))
        input.requestFocus()
    }

    /// ⌥⌘1…9: the preview of the n-th capsule (or menu item past them).
    func previewTask(at index: Int) {
        let tasks = input.stripTasks + input.shelvedTasks
        guard tasks.indices.contains(index) else { return }
        input.togglePreview(tasks[index].id)
    }

    /// Open a task's thread.
    func openTaskThread(_ id: UUID) {
        guard let task = input.task(id), let committee = task.committee, let root = task.root else { return }
        input.closePreview()
        openThread(committee: committee, root: root)
    }

    /// `@sec…` at the start of the editor: what Tab completes to the
    /// Secretary.
    nonisolated static func secretaryMention(in text: String) -> Range<String.Index>? {
        guard text.hasPrefix("@") else { return nil }
        let end = text.firstIndex(where: \.isWhitespace) ?? text.endIndex
        let token = text[..<end].lowercased()
        guard token.count >= 4, "@secretary".hasPrefix(token) else { return nil }
        return text.startIndex..<end
    }

    /// Tab after `@sec…`: the editor addresses the Secretary, and the text
    /// after the mention is its draft. False when there is no mention to
    /// accept.
    @discardableResult
    func acceptSecretaryMention() -> Bool {
        guard let target = inputTarget, !target.isSecretaryRequest, !inputShowsSparkle(target) else { return false }
        let text = draft(for: target).text
        guard let mention = Self.secretaryMention(in: text) else { return false }
        let rest = String(text[mention.upperBound...].drop { $0.isWhitespace })
        setDraftText("", for: target)
        let secretary = InputTarget.newTask(secretaryRecipient)
        input.choose(secretary)
        let current = draft(for: secretary).text
        setDraft(ComposerDraft(text: current.isEmpty ? rest : current + "\n" + rest), for: secretary)
        input.requestFocus()
        return true
    }

    /// Return in the editor, or its send button. Addressed to the
    /// Secretary, what is plainly app control (open, filter, the
    /// inspector, a change to confirm) is done here first: the Secretary is
    /// not asked, nor started. Return never confirms a proposal.
    func sendInput() {
        guard let target = inputTarget, !inputBusy(target) else { return }
        if runAppControl(target) { return }
        guard inputBlockReason(target) == nil else { return }
        switch target {
        case let .session(id):
            guard let line = session(id) else { return }
            Task { await say(to: line) }
        case .secretaryIntro:
            Task { await askSecretary() }
        case let .thread(committee, root):
            Task { await sendReply(committee: committee, root: root) }
        case let .conference(id):
            Task { await sendConferenceMessage(id) }
        case .newTask, .task:
            sendTask(target)
        }
    }

    /// A new request (a task made for it) or a task's follow-up. A new
    /// Secretary request freezes the page it is asked from; a follow-up
    /// keeps its task's.
    func sendTask(_ target: InputTarget) {
        guard state.online, let transport = input.transport ?? coreTransport else { return }
        let key = draftKey(target)
        let submitted = input.draft(key).text
        let prompt = submitted.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !prompt.isEmpty else {
            actionError = L("error.empty_reply")
            return
        }
        let id: UUID
        switch target {
        case let .newTask(recipient):
            let context: String? = switch recipient {
            case let .secretary(committee?):
                secretaryContext.flatMap { $0.committee == committee ? $0.detail : nil } ?? committee
            case .secretary: nil
            case .senator: secretaryContext?.detail
            }
            id = input.addTask(recipient, context: context, origin: place,
                               request: recipient.isSecretary ? freezeRequestContext() : nil)
        case let .task(task):
            id = task
        default:
            return
        }
        input.send(id, prompt: prompt, from: key, submitted: submitted, post: transport.post,
                   readActivity: transport.read)
    }

    /// The prompt as a task's recipient gets it: a Secretary request with
    /// the source frozen when it was made.
    static func taskBody(_ task: InputTask, prompt: String) -> String {
        guard task.recipient.isSecretary else { return prompt }
        if let request = task.request { return request.body(prompt) }
        return task.context.map { "\(prompt)\n\n[ctx: \($0)]" } ?? prompt
    }

    /// The core's request paths.
    private var coreTransport: TaskTransport? {
        guard let core = core as? AppCore else { return nil }
        return TaskTransport(post: { task, prompt in
            let body = CoreStore.taskBody(task, prompt: prompt)
            switch task.recipient {
            case .secretary:
                return try await sendSecretaryPrompt(core: core, body: body, thread: task.root)
            case let .senator(committee, _, senator):
                return try await sendSenatorOverlayPrompt(core: core, committee: committee, senator: senator,
                                                          body: body, thread: task.root)
            }
        }, read: { receipt in
            try await secretaryActivity(core: core, receipt: receipt)
        })
    }
}

/// The toolbar's ✦: summons the Secretary into the bottom editor (⌘J), and
/// shows when tasks are under way or have replied.
struct SecretaryToolbarItem: View {
    let store: CoreStore

    var body: some View {
        let input = store.input
        Button { store.summonSecretary() } label: {
            Label(L("sidebar.secretary"), systemImage: "sparkle")
                .labelStyle(.iconOnly)
                .foregroundStyle(input.hasAttention ? Theme.primary : .primary)
                .overlay(alignment: .topTrailing) {
                    if input.hasAttention {
                        Circle().fill(Theme.primary).frame(width: 5, height: 5)
                            .offset(x: 3, y: -2)
                    }
                }
        }
        .help(LFallback("input.summon", "Ask Secretary (⌘J)"))
        .accessibilityValue(input.unreadCount > 0 ? L("secretary.overlay.reply_ready")
                            : input.workingCount > 0 ? L("status.working") : "")
        .accessibilityIdentifier("secretary-summon")
    }
}
