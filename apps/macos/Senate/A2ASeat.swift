import SenateCore
import SwiftUI

/// A seat whose senator is a remote agent reached over the A2A protocol
/// (`runtime == "a2a"`): no terminal runs for it here, so its page is its
/// conversation only, read as the threads it is in.
nonisolated enum A2A {
    static let runtime = "a2a"
    /// Its mark, in place of a runtime glyph.
    static let symbol = "point.3.connected.trianglepath.dotted"

    nonisolated static func isA2A(runtime: String) -> Bool {
        runtime.lowercased() == Self.runtime
    }

    /// A participant as threads name it (`[senator::x]`, `senator::x`,
    /// `x`): its bare id.
    nonisolated static func bare(_ participant: String) -> String {
        var s = participant.trimmingCharacters(in: .whitespaces)
        if s.hasPrefix("["), s.hasSuffix("]") { s = String(s.dropFirst().dropLast()) }
        if s.hasPrefix("senator::") { s = String(s.dropFirst("senator::".count)) }
        return s
    }

    /// What a seat answers to in a thread: its senator id, its alias label
    /// (`committee::alias`) and its name.
    nonisolated static func names(of session: SessionLine) -> Set<String> {
        var names: Set<String> = [bare(session.mention), session.displayName]
        if let label = session.hosted?.label { names.insert(label) }
        return names.filter { !$0.isEmpty }
    }

    /// Whether the seat opened the thread, is addressed in it, or owns it.
    nonisolated static func involves(_ thread: CommitteeThread, names: Set<String>) -> Bool {
        ([thread.opener] + thread.addressees + [thread.owner, thread.waitsOn].compactMap { $0 })
            .contains { names.contains(bare($0)) }
    }

    /// The seat's threads on its committee, the latest activity first.
    nonisolated static func threads(for session: SessionLine, in threads: [CommitteeThread]) -> [CommitteeThread] {
        let names = names(of: session)
        return threads.filter { $0.committee == session.committee && involves($0, names: names) }
            .sorted { $0.lastSeq > $1.lastSeq }
    }
}

extension SessionLine {
    /// The senator is an A2A agent: no terminal, chat only.
    nonisolated var isA2A: Bool { A2A.isA2A(runtime: runtime) }

    /// It has a terminal to show here: hosted, running, and not an A2A seat.
    nonisolated var terminalAvailable: Bool { hosted?.running == true && !isA2A }
}

// MARK: - The thread-centric Timeline

/// An A2A seat's Timeline: the threads it is in, each with how it stands
/// and its replies; one opens over the page (`ThreadFocusOverlay`). The
/// composer below starts a new thread addressed to the seat.
struct A2AThreadTimeline: View {
    let store: CoreStore
    let session: SessionLine
    /// The committee's threads read whole (beyond the sidebar's page),
    /// read again whenever the committee's list moves.
    @State private var all: [CommitteeThread]?

    var body: some View {
        let committee = session.committee ?? ""
        let rows = A2A.threads(for: session, in: all ?? store.threads.threads(committee))
        let open = rows.filter { $0.state != "archived" }.count
        ScrollView {
            LazyVStack(alignment: .leading, spacing: Theme.Space.xs) {
                HStack(spacing: Theme.Space.xs) {
                    Image(systemName: A2A.symbol)
                        .foregroundStyle(Theme.primary)
                        .accessibilityHidden(true)
                    Text(verbatim: L("a2a.threads_title"))
                        .font(Theme.Fonts.heading)
                        .foregroundStyle(Theme.onSurface)
                    if !rows.isEmpty {
                        Text(verbatim: L("a2a.threads_open", Int64(open)))
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                    }
                    Spacer(minLength: 0)
                }
                .padding(.horizontal, Theme.Space.s)
                .padding(.bottom, Theme.Space.xs)
                .accessibilityAddTraits(.isHeader)
                if rows.isEmpty {
                    VStack(alignment: .leading, spacing: Theme.Space.xs) {
                        Text(verbatim: L("a2a.threads_empty"))
                            .font(Theme.Fonts.label)
                            .foregroundStyle(Theme.onSurface)
                        Text(verbatim: L("a2a.threads_empty_detail"))
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .padding(Theme.Space.m)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Theme.container, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                } else {
                    ForEach(rows, id: \.root) { thread in
                        A2AThreadRow(store: store, thread: thread)
                    }
                }
            }
            .frame(maxWidth: Theme.readingWidth, alignment: .leading)
            .padding(.horizontal, Theme.Space.xl)
            .padding(.vertical, Theme.Space.l)
            .frame(maxWidth: .infinity)
        }
        .task(id: "\(committee)@\(store.threads.revisions[committee] ?? 0)") {
            guard !committee.isEmpty else { return }
            await store.threads.loadIfNeeded(committee)
            let read = await store.threads.all(committee)
            if !read.isEmpty || all == nil { all = read }
        }
        .accessibilityIdentifier("a2a-thread-timeline")
    }
}

/// One of an A2A seat's threads: its state, title and parties, and its
/// replies as a pill; a click opens it over the page.
private struct A2AThreadRow: View {
    let store: CoreStore
    let thread: CommitteeThread
    @State private var hovered = false

    var body: some View {
        let t = thread
        let summary = ThreadSummary(t)
        let pill = ThreadPill(committee: t.committee, root: t.root, summary: summary,
                              unread: store.threads.unread(t))
        Button {
            store.openThreadFocus(committee: t.committee, seq: t.root)
        } label: {
            HStack(alignment: .center, spacing: Theme.Space.s) {
                ThreadStateMark(state: t.state, waiting: t.waitsOn != nil)
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: Mentions.shared.plain(t.title, committee: t.committee))
                        .font(Theme.Fonts.row)
                        .foregroundStyle(t.state == "archived" ? Theme.onSurfaceVariant : Theme.onSurface)
                        .lineLimit(2)
                    HStack(spacing: 4) {
                        Text(verbatim: "#\(t.root) · " + ThreadParties.line(t))
                            .lineLimit(1)
                            .truncationMode(.middle)
                        if let at = t.lastAt {
                            Text(verbatim: "·")
                            Ago(date: at)
                        }
                    }
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                }
                Spacer(minLength: Theme.Space.s)
                HStack(spacing: 3) {
                    if pill.unread {
                        Circle().fill(Theme.primary).frame(width: 6, height: 6)
                    }
                    Text(verbatim: pill.label)
                    Image(systemName: "chevron.right")
                        .font(.system(size: 9, weight: .bold))
                }
                .font(.system(size: 11.5, weight: .medium))
                .foregroundStyle(summary.replies > 0 ? Theme.primary : Theme.onSurfaceVariant)
                .padding(.horizontal, 9)
                .padding(.vertical, 3)
                .background(Theme.containerHigh.opacity(hovered ? 1 : 0.6), in: Capsule())
                .fixedSize()
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, 8)
            .background(hovered ? Theme.container : .clear, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            .contentShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
        .accessibilityElement(children: .combine)
        .accessibilityHint(L("thread_focus.open_hint"))
    }
}
