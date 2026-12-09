import SwiftUI
import SenateCore

/// One committee: its name and chair in the window's title bar, its brief
/// first (where things stand, what was decided, what is still open), what waits
/// on you there (including terminal prompts & Codex approvals), its sessions
/// on this machine, its threads (with quick Archive/Close actions), and its
/// members, as full-width groups of hairline-divided rows. The toolbar starts
/// a session here. The page of no committee lists the sessions on none.
struct CommitteePage: View {
    @Bindable var store: CoreStore
    let name: String
    @State private var spawn: SpawnTarget?

    var body: some View {
        let roster = store.roster.first { $0.committee == name }
        let group = store.state.groups.first { ($0.committee ?? "") == name }
        let sessions = (group?.sessions ?? []).filter { store.showInactive || $0.active }
        let committeeName = name.isEmpty ? nil : name
        let prompts = committeeName.map { c in store.prompts.filter { $0.committee == c } } ?? []
        let approvals = committeeName.map { c in
            store.permissionsWaiting.compactMap { item -> ApprovalRequest? in
                guard item.committee == c, case let .approval(a) = item.kind else { return nil }
                return a
            }
        } ?? []
        let waiting = store.waitingByCommittee.first { $0.committee == name }?.items ?? []
        let committeeThreads = committeeName.map { store.threads.threads($0) } ?? []
        let working = store.agentThreads.filter { $0.committee == name }
        let title = name.isEmpty ? L("sidebar.no_committee") : name
        let subtitle = roster.map(Self.subtitle)

        let rowInsets = EdgeInsets(top: 4, leading: PageLayout.margin, bottom: 4, trailing: PageLayout.margin)
        let headerInsets = EdgeInsets(top: 14, leading: PageLayout.margin, bottom: 4, trailing: PageLayout.margin)

        // Native NSTableView-backed List: virtualizes hundreds of approvals,
        // waiting items, threads and members instead of laying them all out eagerly.
        List {
            // Brief first: coming back after a day or two, where things
            // stand without reading the threads.
            if let committeeName {
                Section {
                    CommitteeBriefCard(
                        brief: CommitteeBriefs.shared.brief(committeeName),
                        failed: CommitteeBriefs.shared.failed.contains(committeeName),
                        committee: committeeName
                    )
                    .listRowInsets(EdgeInsets(top: 12, leading: PageLayout.margin, bottom: 4, trailing: PageLayout.margin))
                    .listRowSeparator(.hidden)
                    .listRowBackground(Color.clear)
                }
            }

            if !prompts.isEmpty || !approvals.isEmpty || !waiting.isEmpty {
                Section {
                    ForEach(prompts, id: \.sessionId) { session in
                        TerminalPromptCard(store: store, session: session)
                            .listRowInsets(rowInsets)
                            .listRowBackground(Color.clear)
                    }
                    ForEach(approvals) { approval in
                        ApprovalCard(store: store, approval: approval)
                            .listRowInsets(rowInsets)
                            .listRowBackground(Color.clear)
                    }
                    ForEach(waiting) { item in
                        WaitingRow(store: store, item: item)
                            .contextMenu {
                                if case let .thread(t) = item.kind {
                                    InboxThreadContextMenu(store: store, thread: t)
                                }
                            }
                            .listRowInsets(rowInsets)
                            .listRowBackground(Color.clear)
                    }
                } header: {
                    PageSectionHeader(
                        L("sidebar.waiting"),
                        count: prompts.count + approvals.count + waiting.count,
                        tint: Theme.attention
                    )
                    .listRowInsets(headerInsets)
                }
            }

            if !sessions.isEmpty {
                Section {
                    ForEach(sessions, id: \.sessionId) { session in
                        SessionLink(store: store, session: session, committee: committeeName)
                            .listRowInsets(rowInsets)
                            .listRowBackground(Color.clear)
                    }
                } header: {
                    PageSectionHeader(L("committees.sessions"), count: sessions.count) {
                        InactiveNote(store: store, hidden: (group?.sessions.count ?? 0) - sessions.count)
                    }
                    .listRowInsets(headerInsets)
                }
            }

            if let committeeName, !committeeThreads.isEmpty {
                Section {
                    ForEach(Array(committeeThreads.prefix(ThreadsModel.shown)), id: \.root) { thread in
                        CommitteeThreadRow(store: store, thread: thread)
                            .listRowInsets(rowInsets)
                            .listRowBackground(Color.clear)
                    }
                } header: {
                    PageSectionHeader(L("threads.title"), count: committeeThreads.count) {
                        if committeeThreads.count > ThreadsModel.shown || store.threads.more.contains(committeeName) {
                            Button(L("sidebar.threads_all")) {
                                store.place = .threads(committeeName)
                            }
                            .buttonStyle(.plain)
                            .font(Theme.Fonts.row)
                            .foregroundStyle(Theme.primary)
                        }
                    }
                    .listRowInsets(headerInsets)
                }
            } else if !working.isEmpty {
                Section {
                    ForEach(working, id: \.id) { thread in
                        WaitingRow(store: store, item: Waiting(kind: .thread(thread)))
                            .contextMenu {
                                InboxThreadContextMenu(store: store, thread: thread)
                            }
                            .listRowInsets(rowInsets)
                            .listRowBackground(Color.clear)
                    }
                } header: {
                    PageSectionHeader(L("committees.threads"), count: working.count)
                        .listRowInsets(headerInsets)
                }
            }

            if let roster {
                let members = roster.members
                    .filter { store.showInactive || $0.active }
                    .sorted { a, b in
                        // The chair first, then by name.
                        let chairA = a.senatorId == roster.chairId, chairB = b.senatorId == roster.chairId
                        return chairA != chairB ? chairA : a.displayName < b.displayName
                    }
                Section {
                    ForEach(members, id: \.senatorId) { member in
                        MemberRow(
                            member: member,
                            session: member.sessionId.flatMap { store.session($0) },
                            chair: member.senatorId == roster.chairId,
                            secretarySessionID: store.secretarySession?.sessionId
                        ) { id in
                            store.place = .session(id)
                        }
                        .padding(.vertical, 3)
                        .listRowInsets(rowInsets)
                        .listRowBackground(Color.clear)
                    }
                    if members.isEmpty {
                        QuietLine(L("committees.no_members"))
                            .listRowInsets(rowInsets)
                            .listRowSeparator(.hidden)
                            .listRowBackground(Color.clear)
                    }
                } header: {
                    PageSectionHeader(L("committees.members"), count: members.count) {
                        InactiveNote(store: store, hidden: roster.members.count - members.count)
                    }
                    .listRowInsets(headerInsets)
                }
            }

            if roster == nil && sessions.isEmpty && waiting.isEmpty && committeeThreads.isEmpty
                && working.isEmpty && prompts.isEmpty && approvals.isEmpty {
                QuietLine(L("sidebar.no_sessions"))
                    .listRowInsets(rowInsets)
                    .listRowSeparator(.hidden)
                    .listRowBackground(Color.clear)
            }
        }
        .listStyle(.plain)
        .scrollContentBackground(.hidden)
        .scrollIndicators(.automatic)
        .transaction {
            $0.animation = nil
            $0.disablesAnimations = true
        }
        .environment(\.mentionCommittee, committeeName)
        .navigationTitle(title)
        .navigationSubtitle(subtitle ?? "")
        .toolbar {
            ToolbarItem(placement: .navigation) {
                TitleBlock(title: title, subtitle: subtitle)
            }
            .sharedBackgroundVisibility(.hidden)
            ToolbarSpacer(.flexible)
            if let committeeName {
                ToolbarItem(placement: .primaryAction) {
                    Button { spawn = SpawnTarget(committee: committeeName) } label: {
                        Label(L("sidebar.new_session_menu"), systemImage: "plus")
                    }
                    .help(L("sidebar.new_session", committeeName))
                    .disabled(!store.state.online)
                    .accessibilityIdentifier("committee-spawn")
                }
                ToolbarItem(placement: .primaryAction) {
                    Menu {
                        Button { spawn = SpawnTarget(committee: committeeName) } label: {
                            Label(L("sidebar.new_session_menu"), systemImage: "plus.circle")
                        }
                        .disabled(!store.state.online)
                        Button { store.place = .threads(committeeName) } label: {
                            Label(L("sidebar.threads_all"), systemImage: "text.bubble")
                        }
                        Divider()
                        Toggle(isOn: $store.showInactive) {
                            Label(L("roster.show_inactive"), systemImage: "eye")
                        }
                        if let chair = roster?.chairId {
                            Divider()
                            Button { Mentions.copyText("[senator::\(chair)]") } label: {
                                Label(L("mention.copy", "[senator::\(chair)]"), systemImage: "doc.on.doc")
                            }
                        }
                    } label: {
                        Label(L("committees.menu"), systemImage: "ellipsis")
                    }
                    .menuIndicator(.hidden)
                    .help(L("committees.menu"))
                    .accessibilityIdentifier("committee-menu")
                }
            }
        }
        .sheet(item: $spawn) { target in
            SpawnSessionSheet(store: store, target: target)
        }
        .task(id: name) {
            if let committeeName, store.state.online {
                await CommitteeBriefs.shared.load([committeeName], core: store.core, force: true)
                await store.threads.loadIfNeeded(committeeName)
            }
        }
    }

    /// `Chair: ledger · 2 active`, under the committee's name in the title bar.
    static func subtitle(_ roster: RosterCommittee) -> String {
        let chair = roster.chairId.map { id in
            L("committees.subtitle_chair", roster.chairDisplayName ?? Mentions.shared.plain(
                "[senator::\(id)]", committee: roster.committee))
        } ?? L("senates.no_chair")
        return "\(chair) · \(L("committees.active", Int64(roster.activeMembers)))"
    }
}

/// The page's name and what it is, where the title bar puts a window's
/// title: the window's own title item is removed for the app's pages.
struct TitleBlock: View {
    let title: String
    var subtitle: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(verbatim: title)
                .font(.headline)
                .lineLimit(1)
            if let subtitle, !subtitle.isEmpty {
                Text(verbatim: subtitle)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
        }
        .padding(.horizontal, Theme.Space.xs)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }
}

/// A full-width page's side margin.
enum PageLayout {
    static let margin: CGFloat = 20
}

/// Section header matching `PageGroup`'s heading for native `List` sections.
private struct PageSectionHeader<Accessory: View>: View {
    let title: String
    var count: Int?
    var tint: Color = Theme.onSurfaceVariant
    @ViewBuilder let accessory: Accessory

    init(_ title: String, count: Int? = nil, tint: Color = Theme.onSurfaceVariant,
         @ViewBuilder accessory: () -> Accessory) {
        self.title = title
        self.count = count
        self.tint = tint
        self.accessory = accessory()
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(verbatim: title)
                .font(Theme.Fonts.label)
                .foregroundStyle(tint)
                .accessibilityAddTraits(.isHeader)
            if let count, count > 0 {
                Text(verbatim: "\(count)")
                    .font(Theme.Fonts.meta)
                    .monospacedDigit()
                    .foregroundStyle(Theme.onSurfaceVariant.opacity(0.8))
            }
            Spacer(minLength: Theme.Space.m)
            accessory
        }
        .padding(.horizontal, Theme.Space.s)
        .padding(.bottom, 2)
    }
}

private extension PageSectionHeader where Accessory == EmptyView {
    init(_ title: String, count: Int? = nil, tint: Color = Theme.onSurfaceVariant) {
        self.init(title, count: count, tint: tint) { EmptyView() }
    }
}

/// A titled group of a full-width page: a quiet heading with its count and
/// an accessory on the right, then its rows.
struct PageGroup<Content: View, Accessory: View>: View {
    let title: String
    var count: Int?
    var tint: Color = Theme.onSurfaceVariant
    @ViewBuilder let content: Content
    @ViewBuilder let accessory: Accessory

    init(_ title: String, count: Int? = nil, tint: Color = Theme.onSurfaceVariant,
         @ViewBuilder content: () -> Content, @ViewBuilder accessory: () -> Accessory) {
        self.title = title
        self.count = count
        self.tint = tint
        self.content = content()
        self.accessory = accessory()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(verbatim: title)
                    .font(Theme.Fonts.label)
                    .foregroundStyle(tint)
                    .accessibilityAddTraits(.isHeader)
                if let count, count > 0 {
                    Text(verbatim: "\(count)")
                        .font(Theme.Fonts.meta)
                        .monospacedDigit()
                        .foregroundStyle(Theme.onSurfaceVariant.opacity(0.8))
                }
                Spacer(minLength: Theme.Space.m)
                accessory
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.bottom, 2)
            .overlay(alignment: .bottom) { Hairline() }
            content
        }
    }
}

extension PageGroup where Accessory == EmptyView {
    init(_ title: String, count: Int? = nil, tint: Color = Theme.onSurfaceVariant,
         @ViewBuilder content: () -> Content) {
        self.init(title, count: count, tint: tint, content: content) { EmptyView() }
    }
}

/// Rows one under another, a hairline between each, inset to where the
/// rows' text starts.
struct Hairlines<Data: RandomAccessCollection, ID: Hashable, Row: View>: View {
    let data: Data
    let id: KeyPath<Data.Element, ID>
    var inset: CGFloat
    @ViewBuilder let row: (Data.Element) -> Row

    init(_ data: Data, id: KeyPath<Data.Element, ID>, inset: CGFloat = Theme.Space.s,
         @ViewBuilder row: @escaping (Data.Element) -> Row) {
        self.data = data
        self.id = id
        self.inset = inset
        self.row = row
    }

    var body: some View {
        let first = data.first?[keyPath: id]
        VStack(alignment: .leading, spacing: 0) {
            ForEach(data, id: id) { element in
                row(element)
                    .overlay(alignment: .top) {
                        if element[keyPath: id] != first {
                            Hairline().padding(.leading, inset)
                        }
                    }
            }
        }
    }
}

/// The thinnest line the screen draws, in the separator colour.
struct Hairline: View {
    @Environment(\.displayScale) private var scale

    var body: some View {
        Rectangle()
            .fill(Theme.outline)
            .frame(height: 1 / max(scale, 1))
            .accessibilityHidden(true)
    }
}

/// One quiet line where a group has nothing.
private struct QuietLine: View {
    let text: String
    init(_ text: String) { self.text = text }

    var body: some View {
        Text(verbatim: text)
            .font(Theme.Fonts.meta)
            .foregroundStyle(Theme.onSurfaceVariant)
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, Theme.Space.xs)
    }
}

/// A session on the committee's page: its status, short name, title and age;
/// it opens the session. Right-click: its view modes' actions, Stop/Resume,
/// copy its name.
private struct SessionLink: View {
    let store: CoreStore
    let session: SessionLine
    let committee: String?
    @State private var hovered = false

    private var shownName: String {
        session.shortDisplayName(in: committee)
    }

    var body: some View {
        Button {
            store.place = .session(session.sessionId)
        } label: {
            HStack(spacing: Theme.Space.s) {
                SessionMark(runtime: session.runtime, status: session.status)
                Text(verbatim: shownName)
                    .font(Theme.Fonts.text.weight(.medium))
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(1)
                if let title = session.title {
                    Text(verbatim: title)
                        .font(Theme.Fonts.row)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                        .layoutPriority(-1)
                }
                Spacer(minLength: Theme.Space.s)
                if let branch = session.branch, !branch.isEmpty {
                    Label(branch, systemImage: "arrow.triangle.branch")
                        .labelStyle(.titleAndIcon)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                        .layoutPriority(-2)
                }
                Text(verbatim: session.statusLabel)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(session.status == .needsYou ? Theme.attention : Theme.onSurfaceVariant)
                    .lineLimit(1)
                Ago(date: session.lastActivity)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .frame(minWidth: 28, alignment: .trailing)
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, 8)
            .background(hovered ? Theme.containerHigh : .clear, in: RoundedRectangle(cornerRadius: 6))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
        .help(session.dir)
        .contextMenu {
            Button(L("approvals.open_session")) { store.place = .session(session.sessionId) }
            if let h = session.hosted {
                Divider()
                SessionActions(store: store, hosted: h, style: .menu)
            }
            Divider()
            CopySenator(label: session.hosted?.label, mention: session.mention)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityAddTraits(.isButton)
        .accessibilityLabel(shownName)
        .accessibilityValue("\(session.statusLabel), \(session.title ?? "")")
    }
}

/// The committee's brief as a card at the top of its page: the Speaker's
/// top things, each agent's latest checkpoint (marked when a question came
/// after it unanswered), the decisions in force (or, before any, what agents
/// noted as decided), and the questions still open; newest first.
private struct CommitteeBriefCard: View {
    let brief: CommitteeBrief?
    let failed: Bool
    let committee: String

    private static let most = 3

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            HStack(alignment: .firstTextBaseline) {
                Label(L("brief.title"), systemImage: "doc.text")
                    .font(Theme.Fonts.label)
                    .foregroundStyle(Theme.onSurfaceVariant)
                Spacer(minLength: Theme.Space.s)
                if let brief {
                    Text(verbatim: "seq \(brief.head)")
                        .font(Theme.Fonts.meta)
                        .monospacedDigit()
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
            }
            if let brief {
                content(brief)
            } else if failed {
                quiet(L("brief.unavailable"))
            } else {
                ProgressView().controlSize(.small)
            }
        }
        .padding(Theme.Space.m)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.container, in: RoundedRectangle(cornerRadius: Theme.Radius.pane))
        .environment(\.mentionCommittee, committee)
    }

    @ViewBuilder private func content(_ brief: CommitteeBrief) -> some View {
        let decisions = brief.decisions.isEmpty ? brief.decisionNotes : brief.decisions
        if brief.top == nil && brief.checkpoints.isEmpty && decisions.isEmpty && brief.openQuestions.isEmpty {
            quiet(L("brief.empty"))
        }
        if let top = brief.top, !top.isEmpty {
            part(L("brief.top")) {
                Text(verbatim: plain(top))
                    .font(Theme.Fonts.row)
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(4)
                    .textSelection(.enabled)
            }
        }
        if !brief.checkpoints.isEmpty {
            part(L("brief.checkpoints")) {
                ForEach(brief.checkpoints.prefix(4), id: \.seq) { line in
                    row(by: line.agent, text: line.summary, at: line.at, stale: line.stale)
                }
            }
        }
        if !decisions.isEmpty {
            part(brief.decisions.isEmpty ? L("brief.noted") : L("brief.decisions")) {
                ForEach(decisions.prefix(Self.most), id: \.seq) { line in
                    row(by: line.by, text: line.text, at: line.at)
                }
            }
        }
        if !brief.openQuestions.isEmpty {
            part(L("brief.open_questions"), count: brief.openQuestions.count, tint: Theme.attention) {
                ForEach(brief.openQuestions.prefix(Self.most), id: \.seq) { line in
                    row(by: line.by, text: line.text, at: line.at)
                }
            }
        }
    }

    private func part<Content: View>(_ title: String, count: Int? = nil, tint: Color = Theme.onSurfaceVariant,
                                     @ViewBuilder rows: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 4) {
                Text(verbatim: title)
                if let count, count > Self.most {
                    Text(verbatim: "\(count)").monospacedDigit()
                }
            }
            .font(Theme.Fonts.meta.weight(.semibold))
            .foregroundStyle(tint)
            .accessibilityAddTraits(.isHeader)
            rows()
        }
    }

    private func row(by: String, text: String, at: Date, stale: Bool = false) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(verbatim: plain(by))
                .font(Theme.Fonts.meta.weight(.medium))
                .foregroundStyle(Theme.onSurfaceVariant)
                .lineLimit(1)
                .frame(maxWidth: 140, alignment: .leading)
                .fixedSize(horizontal: true, vertical: false)
            Text(verbatim: plain(text))
                .font(Theme.Fonts.row)
                .foregroundStyle(Theme.onSurface)
                .lineLimit(2)
                .textSelection(.enabled)
            Spacer(minLength: Theme.Space.s)
            if stale {
                Label(L("brief.stale"), systemImage: "clock.arrow.circlepath")
                    .labelStyle(.titleAndIcon)
                    .font(Theme.Fonts.chip)
                    .foregroundStyle(Theme.attention)
                    .help(L("brief.stale_help"))
            }
            Ago(date: at)
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
        }
        .accessibilityElement(children: .combine)
    }

    private func quiet(_ text: String) -> some View {
        Text(verbatim: text)
            .font(Theme.Fonts.meta)
            .foregroundStyle(Theme.onSurfaceVariant)
    }

    private func plain(_ text: String) -> String {
        Mentions.shared.plain(text, committee: committee)
    }
}
