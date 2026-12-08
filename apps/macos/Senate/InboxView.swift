import SwiftUI
import SenateCore

struct InboxView: View {
    enum Filter: String, CaseIterable, Hashable {
        case all, needsMe, sent, gates

        var title: String { L("inbox.filter.\(rawValue)") }

        var core: InboxFilter {
            switch self {
            case .all: .all
            case .needsMe: .needsMe
            case .sent: .sent
            case .gates: .gates
            }
        }

        func count(in counts: InboxCounts) -> Int {
            switch self {
            case .all: Int(counts.all)
            case .needsMe: Int(counts.needsMe)
            case .sent: Int(counts.sent)
            case .gates: Int(counts.gates)
            }
        }

        var empty: String {
            switch self {
            case .all: L("inbox.empty.all")
            case .needsMe: L("inbox.empty.needsMe")
            case .sent: L("commissions.empty")
            case .gates: L("inbox.empty.gates")
            }
        }
    }

    let store: CoreStore
    var initialFilter: Filter = .all
    @State private var filter: Filter
    @State private var committee: String?

    init(store: CoreStore, initialFilter: Filter = .all) {
        self.store = store
        self.initialFilter = initialFilter
        _filter = State(initialValue: initialFilter)
    }

    var body: some View {
        let feed = store.inboxFeed
        let codex = store.state.codex
        let committees = store.state.inboxFeed.committees(codex: codex)
        let selectedCommittee = committee.flatMap { selection in
            committees.count > 1 && committees.contains(selection) ? selection : nil
        }
        let items = feed.items(matching: filter.core, committee: selectedCommittee, codex: codex)
        ReadingColumn(spacing: Theme.Space.xs) {
            Text(verbatim: L("tab.inbox"))
                .font(Theme.Fonts.display)
                .foregroundStyle(Theme.onSurface)
                .accessibilityAddTraits(.isHeader)
                .padding(.top, Theme.Space.xxxl)
                .padding(.leading, Theme.Space.xs)
            filterBar(counts: feed.counts, committees: committees)
                .padding(.vertical, Theme.Space.s)
                .padding(.leading, Theme.Space.xs)

            if items.isEmpty {
                Text(verbatim: store.query.isEmpty && selectedCommittee == nil ? filter.empty : L("inbox.empty.no_matches"))
                    .font(Theme.Fonts.heading)
                    .foregroundStyle(Theme.onSurface)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: .infinity)
                    .padding(.top, Theme.Space.xxl)
            } else {
                LazyVStack(alignment: .leading, spacing: Theme.Space.xs) {
                    ForEach(items, id: \.id) { item in
                        switch item.payload {
                        case let .gate(gate):
                            switch gate.kind {
                            case let .prompt(hosted):
                                TerminalPromptCard(store: store, session: hosted, gate: gate)
                            case let .toolApproval(approval):
                                ApprovalCard(store: store, approval: approval, gate: gate)
                            }
                        case let .thread(thread):
                            UnifiedThreadRow(store: store, item: thread)
                        }
                    }
                }
            }
        }
        .onChange(of: initialFilter) { _, next in filter = next }
        .onChange(of: selectedCommittee) { _, next in committee = next }
        .toolbar {
            ToolbarSpacer(.flexible)
            if store.inboxAgents.count > 1 {
                ToolbarItem(placement: .primaryAction) { AgentFilter(store: store) }
            }
            ToolbarItem(placement: .primaryAction) { RefreshButton(store: store) }
        }
    }

    private func filterBar(counts: InboxCounts, committees: [String]) -> some View {
        HStack(spacing: Theme.Space.s) {
            ForEach(Filter.allCases, id: \.self) { item in
                let selected = filter == item
                let count = item.count(in: counts)
                Button {
                    filter = item
                } label: {
                    HStack(spacing: 5) {
                        Text(verbatim: item.title)
                        if count > 0 {
                            Text(verbatim: "\(count)")
                                .font(Theme.Fonts.meta.weight(.semibold))
                                .monospacedDigit()
                                .foregroundStyle(selected ? Theme.onPrimaryContainer : Theme.onSurfaceVariant)
                        }
                    }
                    .font(Theme.Fonts.label)
                    .padding(.horizontal, Theme.Space.m)
                    .frame(height: 28)
                    .foregroundStyle(selected ? Theme.onPrimaryContainer : Theme.onSurfaceVariant)
                    .background(selected ? Theme.primaryContainer : Theme.container, in: Capsule())
                    .contentShape(Capsule())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(selected ? .isSelected : [])
                .accessibilityIdentifier("inbox-filter-\(item.rawValue)")
            }
            Spacer(minLength: 0)
            if committees.count > 1 {
                Picker(L("sidebar.committees"), selection: $committee) {
                    Text(verbatim: L("inbox.filter.all_committees")).tag(nil as String?)
                    ForEach(committees, id: \.self) { name in
                        Text(verbatim: name).tag(Optional(name))
                    }
                }
                .pickerStyle(.menu)
                .labelsHidden()
                .controlSize(.small)
                .accessibilityIdentifier("inbox-committee-filter")
            }
        }
    }
}

extension InboxFeed {
    func committees(codex: [CodexThreadInfo]) -> [String] {
        Set(items.compactMap { $0.committee(codex: codex) }).sorted()
    }

    func items(matching filter: InboxFilter, committee: String?, codex: [CodexThreadInfo]) -> [InboxItem] {
        let items = filterInboxItems(feed: self, filter: filter)
        guard let committee else { return items }
        return items.filter { $0.committee(codex: codex) == committee }
    }
}

private extension InboxItem {
    func committee(codex: [CodexThreadInfo]) -> String? {
        switch payload {
        case let .thread(thread): thread.committee
        case let .gate(gate):
            switch gate.kind {
            case let .prompt(hosted): hosted.committee
            case let .toolApproval(approval): codex.first { $0.thread == approval.thread }?.committee
            }
        }
    }
}

/// Context menu for a thread in Inbox: Take, Accept & Close / Mark Done, Archive/Close.
struct InboxThreadContextMenu: View {
    let store: CoreStore
    let thread: InboxThread

    var body: some View {
        let busy = store.isBusy(thread.key)
        if thread.awaitingAcceptance {
            Button(L("commissions.accept_close")) { Task { await store.accept(thread) } }
                .disabled(busy || !store.state.online)
        }
        if thread.unread {
            Button(L("inbox.done")) {
                Task { await store.markRead(committee: thread.committee, root: thread.root, seen: thread.updated) }
            }
            .disabled(busy || !store.state.online)
        }
        Button(L("inbox.take")) { Task { await store.take(thread) } }
            .disabled(thread.takeover != nil || busy || !store.state.online)
        Button(L("inbox.archive"), role: .destructive) { Task { await store.close(thread) } }
            .disabled(busy || !store.state.online)
    }
}

/// A committee's name over what waits on you there, with its chair; it
/// opens the committee.
struct CommitteeHeader: View {
    let store: CoreStore
    let committee: String
    let count: Int

    var body: some View {
        let chair = store.roster.first { $0.committee == committee }
        Button {
            store.place = .committee(committee)
        } label: {
            HStack(spacing: 6) {
                Text(verbatim: committee)
                    .font(Theme.Fonts.row.weight(.semibold))
                    .foregroundStyle(Theme.onSurface)
                Text(verbatim: "\(count)")
                    .font(Theme.Fonts.row)
                    .foregroundStyle(Theme.onSurfaceVariant)
                if let chair, let id = chair.chairId {
                    Text(verbatim: "·").foregroundStyle(Theme.onSurfaceVariant)
                    ChairName(name: chair.chairDisplayName, id: id, live: chair.chairLive, committee: committee,
                              copyable: false)
                        .font(Theme.Fonts.row)
                }
                Spacer(minLength: 0)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .padding(.top, Theme.Space.l)
        .padding(.leading, Theme.Space.xs)
        .help(L("committees.open", committee))
        .accessibilityAddTraits(.isHeader)
    }
}

/// One waiting item: what it is, what it asks or what was last said, where
/// and for how long. The whole row opens it, with quick Done/Archive actions
/// on thread rows.
struct WaitingRow: View {
    let store: CoreStore
    let item: Waiting
    /// Say which committee it is on (where rows are not grouped by one).
    var showsCommittee = false
    @State private var hovered = false

    /// What VoiceOver says after the title.
    private var spoken: String {
        var parts = [Mentions.shared.plain(item.detail, committee: item.committee)]
        if let committee = item.committee { parts.append(committee) }
        parts.append(item.since.formatted(.relative(presentation: .named)))
        if item.unread { parts.append(L("a11y.unread")) }
        return parts.joined(separator: ", ")
    }

    var body: some View {
        HStack(alignment: .top, spacing: Theme.Space.s) {
            Button {
                store.open(item)
            } label: {
                HStack(alignment: .top, spacing: Theme.Space.m) {
                    Image(systemName: item.symbol)
                        .font(.system(size: 14))
                        .foregroundStyle(item.isPermission ? Theme.attention : Theme.onSurfaceVariant)
                        .frame(width: 20, height: 20)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            MentionText(item.title)
                                .font(Theme.Fonts.text.weight(item.unread ? .semibold : .medium))
                                .foregroundStyle(Theme.onSurface)
                                .lineLimit(1)
                            if item.unread {
                                Circle()
                                    .fill(Theme.primary)
                                    .frame(width: 7, height: 7)
                                    .accessibilityLabel(L("a11y.unread"))
                            }
                        }
                        MentionText(item.detail)
                            .font(item.isPermission ? Theme.Fonts.code : Theme.Fonts.row)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .lineLimit(2)
                            .multilineTextAlignment(.leading)
                    }
                    Spacer(minLength: Theme.Space.m)
                    HStack(spacing: 6) {
                        if let kind = item.kindLabel {
                            Text(verbatim: kind)
                        }
                        if showsCommittee, let committee = item.committee {
                            Text(verbatim: committee)
                        }
                        Ago(date: item.since)
                    }
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .environment(\.mentionCommittee, item.committee)
            // One element, named as it reads: mentions as names, not as written.
            .accessibilityElement(children: .ignore)
            .accessibilityAddTraits(.isButton)
            .accessibilityLabel(Mentions.shared.plain(item.title, committee: item.committee))
            .accessibilityValue(spoken)

            if case let .thread(t) = item.kind {
                let busy = store.isBusy(t.key)
                if t.awaitingAcceptance {
                    Button(L("commissions.accept_close")) {
                        Task { await store.accept(t) }
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(busy || !store.state.online)
                } else if t.unread && (t.state == "active" || hovered) {
                    Button {
                        Task { await store.markRead(committee: t.committee, root: t.root, seen: t.updated) }
                    } label: {
                        Image(systemName: "checkmark.circle")
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(L("inbox.done_help"))
                    .accessibilityLabel(L("inbox.done"))
                    .disabled(busy || !store.state.online)
                }
                if hovered || busy {
                    Button {
                        Task { await store.close(t) }
                    } label: {
                        Image(systemName: "archivebox")
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(L("inbox.archive_help"))
                    .accessibilityLabel(L("inbox.archive"))
                    .disabled(busy || !store.state.online)
                }
            }
        }
        .padding(.horizontal, Theme.Space.m)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            hovered ? Theme.container : .clear,
            in: RoundedRectangle(cornerRadius: Theme.Radius.card)
        )
        .contentShape(RoundedRectangle(cornerRadius: Theme.Radius.card))
        .onHover { hovered = $0 }
    }
}

/// Read everything again (⌘R in the View menu).
struct RefreshButton: View {
    let store: CoreStore

    var body: some View {
        Button {
            if store.state.online { store.refresh() } else { store.reconnect() }
        } label: {
            Label(L("toolbar.refresh"), systemImage: "arrow.clockwise")
        }
        .help(L("toolbar.refresh"))
    }
}
