import Foundation
import Observation
import SenateCore

// The conversation's model, shared by the Mac and iOS apps: a session's
// timeline read as a tail and paged back, the turns the person took, and
// who wrote a Senate message.

extension SenateLine {
    /// Whether this Senate-relayed message was written by the local user
    /// (e.g. sent from Senate.app's Composer), so it renders as a right-aligned
    /// user bubble and appears as a turn in `TurnScrubber`.
    func isFromPerson(_ person: String?) -> Bool {
        guard let from = from?.trimmingCharacters(in: .whitespacesAndNewlines), !from.isEmpty else {
            return false
        }
        if from.contains("(your user)") { return true }
        guard let person = person?.trimmingCharacters(in: .whitespacesAndNewlines), !person.isEmpty else {
            return false
        }
        let senderId = Mentions.id(from)
        let personId = Mentions.id(person)
        return !senderId.isEmpty && senderId.caseInsensitiveCompare(personId) == .orderedSame
    }
}

struct TurnMarker: Identifiable, Equatable {
    let id: UInt64
    let prompt: String
    var replyPreview: String?
    let timestamp: Date?

    static func timeline(
        _ entries: [TimelineEntry],
        person: String? = nil,
        nameMentions: (String) -> String
    ) -> [Self] {
        var markers: [Self] = []
        for entry in entries {
            switch entry.body {
            case let .user(text):
                // ConversationRows uses the entry's seq for every user row.
                markers.append(.init(id: entry.seq, prompt: excerpt(text, lines: 1), timestamp: entry.at))
            case let .senate(message) where message.isFromPerson(person):
                markers.append(.init(
                    id: entry.seq,
                    prompt: nameMentions(excerpt(message.text, lines: 1)),
                    timestamp: entry.at
                ))
            case let .assistant(text):
                addReply(text, to: &markers, nameMentions: nameMentions)
            default:
                break
            }
        }
        return markers
    }

    static func thread(_ events: some Sequence<ThreadEvent>, nameMentions: (String) -> String) -> [Self] {
        var markers: [Self] = []
        for event in events where event.status == nil {
            switch (event.mine, event.kind) {
            case (true, "question"), (true, "request"), (true, "answer"):
                markers.append(.init(id: event.seq, prompt: nameMentions(excerpt(event.body, lines: 1)),
                                     timestamp: event.at))
            case (false, "answer"):
                addReply(event.body, to: &markers, nameMentions: nameMentions)
            default:
                break
            }
        }
        return markers
    }

    private static func addReply(_ text: String, to markers: inout [Self], nameMentions: (String) -> String) {
        guard let last = markers.indices.last, markers[last].replyPreview == nil else { return }
        let preview = excerpt(text, lines: 2)
        if !preview.isEmpty { markers[last].replyPreview = nameMentions(preview) }
    }

    static func plainMarkdown(_ text: String) -> String {
        let parsed = try? AttributedString(markdown: text, options: .init(
            interpretedSyntax: .inlineOnlyPreservingWhitespace
        ))
        return parsed.map { String($0.characters) } ?? text
    }

    static func excerpt(_ text: String, lines: Int) -> String {
        // Bound the work even for very large messages. Keep the first nonblank lines.
        text.prefix(2_048).split(whereSeparator: \.isNewline).lazy
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
            .prefix(lines)
            .map { String($0.prefix(180)) }
            .joined(separator: "\n")
    }
}

/// The open session's conversation: the items read so far (oldest first,
/// one per seq), whether more lie before them, and whether the runtime is
/// at work. Read as a tail, paged back on demand, and kept current by the
/// core's watch while the page is open.
@Observable
final class SessionTimeline {
    let sessionId: String
    private(set) var items: [TimelineEntry] = [] {
        didSet { rows = ConversationRows.rows(items) }
    }
    /// The session's committee: its mentions are named for it.
    var committee: String?
    /// What the page draws: the items, reasoning folded into the rows it
    /// led to.
    private(set) var rows: [ConversationRow] = []
    /// Full-session user turns (lightweight index from Tail read + live updates).
    private(set) var turns: [TimelineTurn] = []
    var available = true
    /// Why there is nothing to read, when there is not.
    var unavailable: String?
    var hasOlder = false
    var working = false
    /// The first read has not come back yet.
    var loading = true
    var loadingOlder = false
    var error: String?

    init(sessionId: String) {
        self.sessionId = sessionId
    }

    var lastSeq: UInt64? { items.last?.seq }
    var firstSeq: UInt64? { items.first?.seq }

    func replace(with page: TimelinePage) {
        items = page.items
        turns = page.turns
        available = page.available
        unavailable = page.unavailable
        hasOlder = page.hasOlder
        working = page.working
        loading = false
        error = nil
    }

    func prepend(_ page: TimelinePage) {
        let known = Set(items.map(\.seq))
        items = page.items.filter { !known.contains($0.seq) } + items
        hasOlder = page.hasOlder
    }

    /// Merge what a watch said: an item with a known seq is replaced in
    /// place (a tool call completing), a new one is appended in order.
    func merge(_ delta: TimelineDelta, person: String? = nil) {
        working = delta.working
        for item in delta.items {
            if let i = items.lastIndex(where: { $0.seq == item.seq }) {
                items[i] = item
            } else if let last = items.last, item.seq < last.seq {
                let at = items.firstIndex { $0.seq > item.seq } ?? items.endIndex
                items.insert(item, at: at)
            } else {
                items.append(item)
            }
            if !turns.isEmpty {
                updateTurns(with: item, person: person)
            }
        }
    }

    private func updateTurns(with item: TimelineEntry, person: String?) {
        switch item.body {
        case let .user(text):
            let prompt = TurnMarker.excerpt(text, lines: 1)
            upsertTurn(seq: item.seq, prompt: prompt, at: item.at)
        case let .senate(message) where message.isFromPerson(person):
            let prompt = TurnMarker.excerpt(message.text, lines: 1)
            upsertTurn(seq: item.seq, prompt: prompt, at: item.at)
        case let .assistant(text):
            guard let lastIndex = turns.indices.last,
                  turns[lastIndex].replyPreview == nil,
                  item.seq > turns[lastIndex].seq
            else { return }
            let preview = TurnMarker.excerpt(text, lines: 2)
            if !preview.isEmpty {
                turns[lastIndex].replyPreview = preview
            }
        default:
            break
        }
    }

    private func upsertTurn(seq: UInt64, prompt: String, at: Date?) {
        if let idx = turns.lastIndex(where: { $0.seq == seq }) {
            turns[idx].prompt = prompt
            turns[idx].at = at
        } else if let last = turns.last, seq < last.seq {
            let idx = turns.firstIndex { $0.seq > seq } ?? turns.endIndex
            turns.insert(TimelineTurn(seq: seq, prompt: prompt, replyPreview: nil, at: at), at: idx)
        } else {
            turns.append(TimelineTurn(seq: seq, prompt: prompt, replyPreview: nil, at: at))
        }
    }
}

/// What the core's timeline watch says, in order, on the main actor.
enum TimelineEvent: Sendable {
    case delta(TimelineDelta)
    case end(String?)
}

/// The core's timeline listener: it only yields into a stream the store
/// reads on the main actor.
nonisolated final class TimelineEvents: TimelineListener {
    private let continuation: AsyncStream<TimelineEvent>.Continuation

    init(_ continuation: AsyncStream<TimelineEvent>.Continuation) {
        self.continuation = continuation
    }

    func onDelta(delta: TimelineDelta) { continuation.yield(.delta(delta)) }
    func onEnd(error: String?) {
        continuation.yield(.end(error))
        continuation.finish()
    }
}


// MARK: Paging

extension SessionTimeline {
    /// How many items a page reads.
    static let page: UInt32 = 60
    /// Minimum folded visible rows after an initial tail read before we stop
    /// pulling extra older pages (prevents a long run of tool calls that
    /// collapses into one pill from leaving the initial viewport nearly empty).
    static let minInitialVisibleRows = 8
    /// Minimum net new folded rows when the user clicks "Show earlier".
    static let minLoadOlderVisibleRows = 4
    /// Hard cap on automatic extra pages per load so extreme tool loops stay fast.
    static let maxAutoPages = 5

    /// Reads the page before a seq (`nil`: the tail).
    typealias ReadPage = (_ before: UInt64?) async throws -> TimelinePage

    /// Read the tail, then older pages while it folds into too few rows
    /// to fill a screen (a run of tool calls is one row), a few at most.
    /// `current` says whether this timeline is still the one shown; when it
    /// is not, nothing more is read or applied and the result is nil.
    /// Otherwise the result is whether the session can be read (and so
    /// followed).
    func readTail(_ read: ReadPage, current: () -> Bool) async throws -> Bool? {
        let page = try await read(nil)
        guard current() else { return nil }
        replace(with: page)
        var extraPages = 0
        while page.available,
              hasOlder,
              rows.count < Self.minInitialVisibleRows,
              extraPages < Self.maxAutoPages,
              let first = firstSeq
        {
            let older = try await read(first)
            guard current() else { return nil }
            prepend(older)
            extraPages += 1
            if firstSeq == first { break }
        }
        return page.available
    }

    /// The pages before the first item read, until a few more rows show
    /// (or none are left, or a few pages were read).
    func loadOlder(_ read: ReadPage, current: () -> Bool) async throws {
        guard hasOlder, !loadingOlder, let first = firstSeq else { return }
        loadingOlder = true
        defer { loadingOlder = false }
        let startRows = rows.count
        var cursor = first
        var pages = 0
        while hasOlder, pages < Self.maxAutoPages {
            let page = try await read(cursor)
            guard current() else { return }
            prepend(page)
            pages += 1
            guard let nextFirst = firstSeq, nextFirst != cursor else { break }
            cursor = nextFirst
            if rows.count - startRows >= Self.minLoadOlderVisibleRows { break }
        }
    }
}
