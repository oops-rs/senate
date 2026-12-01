import SwiftUI
import SenateCore

/// Unified Inbox: merges Approvals & Prompts (terminal prompts, Codex
/// approvals, Speaker desk/docket), Threads waiting on you, and My
/// Commissions into one view with in-page filter pills, prioritized sections
/// in All mode, deduplication between Waiting and Commissions, and quick
/// Done/Archive actions.
struct InboxView: View {
    enum Filter: String, CaseIterable, Hashable {
        case all, approvals, threads, commissions

        var title: String {
            switch self {
            case .all: L("inbox.filter.all")
            case .approvals: L("inbox.filter.approvals")
            case .threads: L("inbox.filter.threads")
            case .commissions: L("inbox.filter.commissions")
            }
        }
    }

    let store: CoreStore
    var initialFilter: Filter = .all
    @State private var filter: Filter
    @State private var agentsOpen = false

    init(store: CoreStore, initialFilter: Filter = .all) {
        self.store = store
        self.initialFilter = initialFilter
        _filter = State(initialValue: initialFilter)
    }

    var body: some View {
        content
            .onChange(of: initialFilter) { _, next in filter = next }
            .toolbar {
                ToolbarSpacer(.flexible)
                if store.inboxAgents.count > 1 {
                    ToolbarItem(placement: .primaryAction) { AgentFilter(store: store) }
                }
                ToolbarItem(placement: .primaryAction) { RefreshButton(store: store) }
            }
    }

    @ViewBuilder private var content: some View {
        let model = InboxModel.build(store: store, filter: filter)
        let name = store.state.person ?? ""
        if filter == .all && model.isAllEmpty {
            EmptyState(
                text: store.query.isEmpty ? L("home.clear", name) : L("sidebar.no_matches"),
                detail: store.query.isEmpty ? L("home.clear_detail") : nil
            )
        } else {
            ReadingColumn(spacing: Theme.Space.xs) {
                header(model: model, name: name)
                filterBar(model: model)
                    .padding(.top, Theme.Space.s)
                    .padding(.bottom, Theme.Space.s)
                    .padding(.leading, Theme.Space.xs)

                if model.isSelectedEmpty(for: filter) {
                    filteredEmptyState(name: name)
                        .padding(.top, Theme.Space.xxl)
                } else {
                    if filter == .all || filter == .approvals {
                        approvalsSection(model: model)
                    }
                    if filter == .all || filter == .threads {
                        threadsSection(model: model)
                    }
                    if filter == .all || filter == .commissions {
                        commissionsSection(model: model)
                    }
                }
            }
        }
    }

    private func header(model: InboxModel, name: String) -> some View {
        let count = model.headingCount(for: filter)
        let title: String = switch filter {
        case .all:
            count == 0 ? L("home.clear", name) : L("inbox.items_waiting", name, Int64(count))
        case .approvals:
            L("inbox.section.approvals")
        case .threads:
            count == 0 ? L("home.clear", name) : L("inbox.waiting", name, Int64(count))
        case .commissions:
            L("inbox.section.commissions")
        }
        return HStack(alignment: .firstTextBaseline) {
            Text(verbatim: title)
                .font(Theme.Fonts.display)
                .foregroundStyle(Theme.onSurface)
                .accessibilityAddTraits(.isHeader)
            Spacer(minLength: Theme.Space.m)
        }
        .padding(.top, Theme.Space.xxxl)
        .padding(.leading, Theme.Space.xs)
    }

    private func filterBar(model: InboxModel) -> some View {
        HStack(spacing: Theme.Space.s) {
            ForEach(Filter.allCases, id: \.self) { item in
                let selected = filter == item
                let count = model.pillCount(for: item)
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
        }
    }

    @ViewBuilder private func filteredEmptyState(name: String) -> some View {
        let text: String = switch filter {
        case .all, .threads:
            store.query.isEmpty ? L("home.clear", name) : L("sidebar.no_matches")
        case .approvals:
            store.query.isEmpty ? L("approvals.empty") : L("sidebar.no_matches")
        case .commissions:
            store.query.isEmpty ? L("commissions.empty") : L("sidebar.no_matches")
        }
        let detail: String? = switch filter {
        case .all, .threads:
            store.query.isEmpty ? L("home.clear_detail") : nil
        case .approvals:
            nil
        case .commissions:
            store.query.isEmpty ? L("commissions.empty_detail") : nil
        }
        VStack(spacing: Theme.Space.xs) {
            Text(verbatim: text)
                .font(Theme.Fonts.heading)
                .foregroundStyle(Theme.onSurface)
            if let detail {
                Text(verbatim: detail)
                    .font(Theme.Fonts.text)
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
        }
        .multilineTextAlignment(.center)
        .frame(maxWidth: .infinity)
    }

    @ViewBuilder private func approvalsSection(model: InboxModel) -> some View {
        if model.hasApprovals {
            if filter == .all {
                SectionHeader(L("inbox.section.approvals"))
            }
            if !model.prompts.isEmpty {
                if filter == .approvals { SectionHeader(L("approvals.terminals")) }
                ForEach(model.prompts, id: \.sessionId) { session in
                    TerminalPromptCard(store: store, session: session)
                }
                Text(verbatim: L("approvals.terminals_note"))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, Theme.Space.xs)
            }
            if !model.approvals.isEmpty {
                if filter == .approvals { SectionHeader(L("approvals.codex")) }
                ForEach(model.approvals) { approval in
                    ApprovalCard(store: store, approval: approval)
                }
            }
            if !model.desk.isEmpty || !model.docket.isEmpty {
                if filter == .approvals { SectionHeader(L("approvals.desk")) }
                ForEach(model.desk) { thread in
                    DeskCard(store: store, thread: thread)
                }
                ForEach(model.docket) { item in
                    EntryCard(store: store, item: item)
                        .environment(\.mentionCommittee, item.committee)
                }
            }
        }
    }

    @ViewBuilder private func threadsSection(model: InboxModel) -> some View {
        let groups = model.threadGroups
        if !groups.isEmpty || !model.working.isEmpty {
            if filter == .all && !groups.isEmpty {
                SectionHeader(L("inbox.section.threads"))
            }
            ForEach(groups) { group in
                CommitteeHeader(store: store, committee: group.committee, count: group.items.count)
                LazyVStack(alignment: .leading, spacing: Theme.Space.xs) {
                    ForEach(group.items) { item in
                        WaitingRow(store: store, item: item)
                            .contextMenu {
                                if case let .thread(t) = item.kind {
                                    InboxThreadContextMenu(store: store, thread: t)
                                }
                            }
                    }
                }
                .accessibilityElement(children: .contain)
                .accessibilityLabel(group.committee)
            }
            if !model.working.isEmpty {
                DisclosureGroup(isExpanded: $agentsOpen) {
                    LazyVStack(alignment: .leading, spacing: Theme.Space.xs) {
                        ForEach(model.working) { thread in
                            WaitingRow(store: store, item: Waiting(kind: .thread(thread)), showsCommittee: true)
                                .contextMenu {
                                    InboxThreadContextMenu(store: store, thread: thread)
                                }
                        }
                    }
                    .padding(.top, Theme.Space.xs)
                } label: {
                    Text(verbatim: L("home.agents_working", Int64(model.working.count)))
                        .font(Theme.Fonts.row)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .accessibilityAddTraits(.isHeader)
                }
                .padding(.top, Theme.Space.l)
                .padding(.leading, Theme.Space.xs)
            }
        }
    }

    @ViewBuilder private func commissionsSection(model: InboxModel) -> some View {
        if !model.commissions.isEmpty {
            if filter == .all {
                SectionHeader(L("inbox.section.commissions"))
            }
            LazyVStack(alignment: .leading, spacing: Theme.Space.xs) {
                ForEach(model.commissions, id: \.commissionKey) { item in
                    CommissionRow(store: store, item: item)
                }
            }
        }
    }
}

/// Pure projection of `CoreStore` state for the merged `InboxView`:
/// builds prioritized sections (`Approvals & Prompts` -> `Threads waiting on you`
/// -> `My Commissions`), applies search & agent filters, and deduplicates
/// threads appearing in both Waiting and Commissions in `All` mode.
struct InboxModel {
    let prompts: [HostedSession]
    let approvals: [ApprovalRequest]
    let desk: [InboxThread]
    let docket: [DocketEntry]
    let threads: [InboxThread]
    let working: [InboxThread]
    let allCommissions: [CommissionThread]
    let deduplicatedCommissions: [CommissionThread]
    let commissions: [CommissionThread]

    var approvalsCount: Int {
        prompts.count + approvals.count + desk.count + docket.count
    }

    var hasApprovals: Bool { approvalsCount > 0 }

    var threadGroups: [CommitteeWaiting] {
        Dictionary(grouping: threads, by: \.committee)
            .map { CommitteeWaiting(committee: $0.key, items: $0.value.sorted { $0.since < $1.since }.map { Waiting(kind: .thread($0)) }) }
            .sorted { ($0.items.first?.since ?? .now, $0.committee) < ($1.items.first?.since ?? .now, $1.committee) }
    }

    var totalAllCount: Int {
        approvalsCount + threads.count + deduplicatedCommissions.count
    }

    var isAllEmpty: Bool {
        !hasApprovals && threads.isEmpty && working.isEmpty && commissions.isEmpty
    }

    func isSelectedEmpty(for filter: InboxView.Filter) -> Bool {
        switch filter {
        case .all: isAllEmpty
        case .approvals: !hasApprovals
        case .threads: threads.isEmpty && working.isEmpty
        case .commissions: commissions.isEmpty
        }
    }

    func headingCount(for filter: InboxView.Filter) -> Int {
        switch filter {
        case .all: totalAllCount
        case .approvals: approvalsCount
        case .threads: threads.count
        case .commissions: allCommissions.count
        }
    }

    func pillCount(for filter: InboxView.Filter) -> Int {
        switch filter {
        case .all: totalAllCount
        case .approvals: approvalsCount
        case .threads: threads.count
        case .commissions: allCommissions.count
        }
    }

    @MainActor
    static func build(store: CoreStore, filter: InboxView.Filter) -> InboxModel {
        let q = store.query
        let shownKeys = Set(store.inbox.map(\.key))

        let prompts = store.prompts.filter { s in
            q.isEmpty || [s.displayName, s.mention, s.committee ?? "", s.promptTool ?? "", s.runtime]
                .contains { $0.localizedStandardContains(q) }
        }
        let approvals = store.state.approvals.filter { a in
            q.isEmpty || [a.summary, a.command ?? "", a.cwd ?? "", a.reason ?? "", a.thread]
                .contains { $0.localizedStandardContains(q) }
        }
        let desk = store.deskThreads.filter { shownKeys.contains($0.key) }
        let docket = store.docketEntries.filter { d in
            q.isEmpty || [d.body, d.why, d.committee, d.by, String(d.seq)]
                .contains { $0.localizedStandardContains(q) }
        }

        let threads = store.inboxThreads.filter { shownKeys.contains($0.key) }
        let working = store.agentThreads.filter { shownKeys.contains($0.key) }

        let allCommissions = store.state.commissions.filter { $0.matchesQuery(q) }
        let waitingKeys = Set(desk.map(\.key) + threads.map(\.key))
        let deduplicatedCommissions = allCommissions.filter { !waitingKeys.contains($0.commissionKey) }
        let commissions = filter == .all ? deduplicatedCommissions : allCommissions

        return InboxModel(
            prompts: prompts,
            approvals: approvals,
            desk: desk,
            docket: docket,
            threads: threads,
            working: working,
            allCommissions: allCommissions,
            deduplicatedCommissions: deduplicatedCommissions,
            commissions: commissions
        )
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
