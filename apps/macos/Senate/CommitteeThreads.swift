import Foundation
import SenateCore

/// The committees' open threads, for the sidebar: the conversations
/// between senators (and with chairs, the Speaker, other committees), not
/// only what waits on the person. Read a page per committee, kept live
/// from the committees' activity, newest first. Which threads have news
/// since the person last opened them is remembered on this Mac.
@MainActor
@Observable
final class ThreadsModel {
    /// Each committee's threads as read, newest activity first.
    private(set) var rows: [String: [CommitteeThread]] = [:]
    /// Each successful reload can also change threads outside the sidebar page.
    private(set) var revisions: [String: UInt64] = [:]
    /// Committees with more threads than read.
    private(set) var more: Set<String> = []
    /// The last seq the person saw of each thread (`committee:root`).
    private(set) var seen: [String: UInt64] = [:]
    /// Threads read whole for their reply pills because no first page
    /// listed them, by `committee:root`; read again when they move.
    private(set) var peeked: [String: ThreadSummary] = [:]

    @ObservationIgnored weak var app: AppModel?
    @ObservationIgnored private var watch: UInt64?
    @ObservationIgnored private var cursors: [String: UInt64] = [:]
    @ObservationIgnored private var pending: Set<String> = []
    @ObservationIgnored private var reload: Task<Void, Never>?
    @ObservationIgnored private var archived = false
    @ObservationIgnored private var peeking: Set<String> = []
    /// Threads whose whole read failed: not asked for again.
    @ObservationIgnored private var unreadable: Set<String> = []
    /// At most so many threads read whole per request, one at a time.
    static let peekBatch = 16
    @ObservationIgnored private let defaults: UserDefaults
    private static let seenKey = "seenThreads"
    /// Shown under a committee before "Show all".
    static let shown = 5
    static let page: UInt32 = 6

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        seen = (defaults.dictionary(forKey: Self.seenKey) as? [String: NSNumber])?
            .mapValues(\.uint64Value) ?? [:]
    }

    static func key(_ t: CommitteeThread) -> String { "\(t.committee):\(t.root)" }

    /// A committee's threads as the sidebar shows them, newest first. A
    /// thread between two committees is in both their logs, so each lists
    /// its side of it.
    func threads(_ committee: String) -> [CommitteeThread] {
        (rows[committee] ?? []).sorted { $0.lastSeq > $1.lastSeq }
    }

    /// Something was said since the person last opened it.
    func unread(_ t: CommitteeThread) -> Bool {
        guard let last = seen[Self.key(t)] else { return false }
        return t.lastSeq > last
    }

    /// Something was said in the thread `key` (as of `lastSeq`) since the
    /// person last opened it.
    func unread(_ key: String, lastSeq: UInt64) -> Bool {
        guard let last = seen[key] else { return false }
        return lastSeq > last
    }

    /// What a thread's reply pill says of it: from its committee's first
    /// page when listed there, else from a whole read (`peek`), else nil.
    func summary(committee: String, root: UInt64) -> ThreadSummary? {
        if let listed = rows[committee]?.first(where: { $0.root == root }) { return ThreadSummary(listed) }
        return peeked["\(committee):\(root)"]
    }

    /// A thread read here (opened, focused): its pill says what it says.
    func remember(_ view: ThreadView) {
        let summary = ThreadSummary(view)
        let key = "\(view.committee):\(view.root)"
        guard rows[view.committee]?.contains(where: { $0.root == view.root }) != true,
              peeked[key] != summary else { return }
        peeked[key] = summary
    }

    /// Read whole, a few at a time, the threads named here that no page
    /// lists and that were not read yet: their pills' reply counts.
    func peek(_ threads: [(committee: String, root: UInt64)]) {
        let wanted = threads.filter { t in
            let key = "\(t.committee):\(t.root)"
            return summary(committee: t.committee, root: t.root) == nil && !peeking.contains(key)
                && !unreadable.contains(key)
        }
        readWhole(Array(wanted.prefix(Self.peekBatch)))
    }

    private func readWhole(_ threads: [(committee: String, root: UInt64)]) {
        guard !threads.isEmpty, let core = app?.core else { return }
        for t in threads { peeking.insert("\(t.committee):\(t.root)") }
        Task { [weak self] in
            for t in threads {
                let view = try? await core.threadPeek(committee: t.committee, thread: t.root)
                guard let self else { return }
                let key = "\(t.committee):\(t.root)"
                self.peeking.remove(key)
                if let view { self.peeked[key] = ThreadSummary(view) } else { self.unreadable.insert(key) }
            }
        }
    }

    /// Opened: what it says now is seen.
    func markSeen(_ key: String) {
        let latest = rows.values.lazy.flatMap { $0 }.first { Self.key($0) == key }?.lastSeq
        guard let latest, (seen[key] ?? 0) < latest else { return }
        seen[key] = latest
        save()
    }

    // MARK: Reading

    /// Read every committee's first page and follow their activity.
    func start(committees: [String], archived: Bool) async {
        guard let core = app?.core else { return }
        if archived != self.archived {
            self.archived = archived
            rows = [:]
        }
        for c in committees where rows[c] == nil { await read(c) }
        guard watch == nil else { return }
        watch = try? core.watchActivity(committees: nil, after: cursors, listener: ActivityEvents { [weak self] batch in
            Task { @MainActor in self?.heard(batch) }
        })
    }

    func stop() {
        if let watch { app?.core?.stopActivity(id: watch) }
        watch = nil
        reload?.cancel()
    }

    /// Load a committee's first page of threads if not yet read.
    func loadIfNeeded(_ committee: String) async {
        guard !committee.isEmpty, rows[committee] == nil else { return }
        await read(committee)
    }

    /// Re-read a committee's first page of threads (e.g. after closing a thread).
    func refresh(_ committee: String) async {
        guard !committee.isEmpty else { return }
        await read(committee)
    }

    private func read(_ committee: String) async {
        guard let core = app?.core else { return }
        guard let page = try? await core.committeeThreads(
            committee: committee, includeArchived: archived, limit: Self.page, cursor: nil
        ) else { return }
        rows[committee] = page.rows
        revisions[committee, default: 0] += 1
        if page.nextCursor != nil { more.insert(committee) } else { more.remove(committee) }
        // First seen: a baseline, so only what is said from now is news.
        var changed = false
        for t in page.rows where seen[Self.key(t)] == nil {
            seen[Self.key(t)] = t.lastSeq
            changed = true
        }
        if changed { save() }
    }

    /// The committees' activity: read again the committees it touched
    /// (all of them after a reset), a moment later, once.
    private func heard(_ batch: ActivityBatch) {
        for (c, seq) in batch.cursors { cursors[c] = max(cursors[c] ?? 0, seq) }
        for e in batch.events { cursors[e.committee] = max(cursors[e.committee] ?? 0, e.seq) }
        if batch.reset {
            cursors = [:]
            pending.formUnion(rows.keys)
        }
        pending.formUnion(batch.events.map(\.committee).filter { rows[$0] != nil })
        // Threads read whole for their pills that moved: read again.
        let moved = Set(batch.events.compactMap { e in e.thread.map { "\(e.committee):\($0)" } })
            .filter { peeked[$0] != nil && !peeking.contains($0) }
        readWhole(moved.compactMap { key -> (committee: String, root: UInt64)? in
            guard let colon = key.lastIndex(of: ":"), let root = UInt64(key[key.index(after: colon)...]) else { return nil }
            return (committee: String(key[..<colon]), root: root)
        })
        guard !pending.isEmpty, reload == nil else { return }
        reload = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(300))
            guard let self, !Task.isCancelled else { return }
            let touched = self.pending
            self.pending = []
            self.reload = nil
            for c in touched { await self.read(c) }
        }
    }

    /// The rest of a committee's threads ("Show all").
    func all(_ committee: String) async -> [CommitteeThread] {
        guard let core = app?.core else { return [] }
        var out: [CommitteeThread] = []
        var cursor: String?
        repeat {
            guard let page = try? await core.committeeThreads(
                committee: committee, includeArchived: archived, limit: 100, cursor: cursor
            ) else { break }
            out += page.rows
            cursor = page.nextCursor
        } while cursor != nil && out.count < 1000 && !Task.isCancelled
        return out
    }

    private func save() {
        defaults.set(seen.mapValues { NSNumber(value: $0) }, forKey: Self.seenKey)
    }
}

/// What a thread's reply pill says: how many replies, how it stands, when
/// it last moved.
struct ThreadSummary: Equatable {
    var replies: Int
    var state: String
    var lastSeq: UInt64
    var lastAt: Date?

    init(replies: Int, state: String, lastSeq: UInt64, lastAt: Date?) {
        self.replies = replies
        self.state = state
        self.lastSeq = lastSeq
        self.lastAt = lastAt
    }

    /// As its committee lists it: every message but the root is a reply.
    init(_ t: CommitteeThread) {
        self.init(replies: Int(max(t.messageCount ?? 1, 1) - 1), state: t.state, lastSeq: t.lastSeq, lastAt: t.lastAt)
    }

    /// As read whole: its messages (not its status updates) after the root.
    init(_ view: ThreadView) {
        let messages = view.events.filter { $0.status == nil && $0.seq != view.root }
        self.init(
            replies: messages.count, state: view.state ?? "active",
            lastSeq: view.events.last?.seq ?? view.root, lastAt: view.events.last?.at
        )
    }
}

/// The core's activity callbacks, handed to the main actor.
private final class ActivityEvents: ActivityListener, @unchecked Sendable {
    let batch: (ActivityBatch) -> Void
    init(_ batch: @escaping (ActivityBatch) -> Void) { self.batch = batch }
    func onBatch(batch: ActivityBatch) { self.batch(batch) }
    func onEnd(error: String?) {}
}
