import SwiftUI
import SenateCore

/// The window's inspector, at its right as Xcode's is: two tabs. *Context*
/// follows what the centre shows (a session, a committee, a thread, the
/// secretary): the committee's threads, its members and their roles, where
/// the session works. *Needs You* is everything waiting on the person,
/// wherever they are: permission prompts and approvals answered right here,
/// then escalations and threads put to them, each opening where it is
/// answered.
struct InspectorPanel: View {
    @Bindable var store: CoreStore
    @AppStorage("inspectorTab") private var tab: InspectorTab = .context

    var body: some View {
        VStack(spacing: 0) {
            InspectorTabBar(tab: $tab, waiting: store.state.online ? store.waitingCount : 0)
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Space.l) {
                    switch tab {
                    case .context: InspectorContext(store: store)
                    case .needsYou: InspectorNeedsYou(store: store)
                    }
                }
                .padding(Theme.Space.m)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .background(Theme.sidebar)
        .accessibilityElement(children: .contain)
        .accessibilityLabel(L("inspector.title"))
    }
}

enum InspectorTab: String, CaseIterable, Identifiable {
    case context, needsYou

    var id: String { rawValue }

    var title: String {
        switch self {
        case .context: L("inspector.tab_context")
        case .needsYou: L("inspector.tab_needs")
        }
    }

    var symbol: String {
        switch self {
        case .context: "info.circle"
        case .needsYou: "hand.raised"
        }
    }
}

/// The inspector's tabs as Xcode draws them: a row of icons, the chosen one
/// in the accent; Needs You carries a small count while anything waits.
private struct InspectorTabBar: View {
    @Binding var tab: InspectorTab
    let waiting: Int

    var body: some View {
        HStack(spacing: Theme.Space.l) {
            ForEach(InspectorTab.allCases) { t in
                Button {
                    tab = t
                } label: {
                    Image(systemName: tab == t ? "\(t.symbol).fill" : t.symbol)
                        .font(.system(size: 14))
                        .foregroundStyle(tab == t ? Theme.primary : Theme.onSurfaceVariant)
                        .frame(width: 28, height: 24)
                        .contentShape(Rectangle())
                        .overlay(alignment: .topTrailing) {
                            if t == .needsYou && waiting > 0 {
                                Text(verbatim: waiting > 99 ? "99+" : String(waiting))
                                    .font(.system(size: 9, weight: .semibold))
                                    .monospacedDigit()
                                    .foregroundStyle(Theme.attention)
                                    .padding(.horizontal, 4)
                                    .frame(minWidth: 14, minHeight: 14)
                                    .background(Theme.attentionContainer, in: Capsule())
                                    .offset(x: 8, y: -5)
                            }
                        }
                }
                .buttonStyle(.plain)
                .help(t.title)
                .accessibilityLabel(t.title)
                .accessibilityValue(t == .needsYou && waiting > 0 ? L("sidebar.waiting_count", Int64(waiting)) : "")
                .accessibilityAddTraits(tab == t ? .isSelected : [])
            }
        }
        .frame(maxWidth: .infinity)
        .frame(height: 36)
    }
}

// MARK: - Context

/// What the inspector is about: the centre's session, committee or thread.
enum InspectorSubject {
    case session(SessionLine)
    case committee(String)
    case thread(committee: String, root: UInt64)
    case none

    var committee: String? {
        switch self {
        case let .session(s): s.committee
        case let .committee(name): name
        case let .thread(committee, _): committee
        case .none: nil
        }
    }

    @MainActor static func of(_ store: CoreStore) -> InspectorSubject {
        switch store.place {
        case let .session(id):
            if let s = store.session(id) { return .session(s) }
        case .secretary:
            if let s = store.secretarySession { return .session(s) }
            return .committee(store.secretaryCommittee)
        case let .committee(name), let .threads(name):
            if !name.isEmpty { return .committee(name) }
        case let .thread(key):
            if let colon = key.lastIndex(of: ":"), let root = UInt64(key[key.index(after: colon)...]) {
                return .thread(committee: String(key[..<colon]), root: root)
            }
        default:
            break
        }
        return .none
    }
}

private struct InspectorContext: View {
    @Bindable var store: CoreStore

    var body: some View {
        let subject = InspectorSubject.of(store)
        switch subject {
        case .none:
            InspectorEmpty(
                symbol: "sidebar.right",
                text: L("inspector.nothing_selected"),
                detail: L("inspector.nothing_selected_detail")
            )
        case let .session(s):
            SessionFacts(store: store, session: s)
            if let committee = s.committee {
                CommitteeContext(store: store, committee: committee, currentThread: nil)
            }
        case let .committee(name):
            CommitteeFacts(store: store, committee: name)
            CommitteeContext(store: store, committee: name, currentThread: nil)
        case let .thread(committee, root):
            ThreadFacts(store: store, committee: committee, root: root)
            CommitteeContext(store: store, committee: committee, currentThread: root)
        }
    }
}

/// A titled group of the inspector, as Xcode's: a quiet heading, then rows.
private struct InspectorGroup<Content: View>: View {
    let title: String
    var count: Int?
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.xs) {
            HStack(spacing: Theme.Space.xs) {
                Text(verbatim: title)
                    .font(Theme.Fonts.meta.weight(.semibold))
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .accessibilityAddTraits(.isHeader)
                if let count {
                    Text(verbatim: String(count))
                        .font(Theme.Fonts.meta)
                        .monospacedDigit()
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, Theme.Space.xs)
            VStack(alignment: .leading, spacing: 2) {
                content
            }
        }
    }
}

/// A fact of the inspector: a label above its value.
private struct Fact<Value: View>: View {
    let label: String
    @ViewBuilder let value: Value

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(verbatim: label)
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
            value
                .font(Theme.Fonts.row)
                .foregroundStyle(Theme.onSurface)
        }
        .padding(.horizontal, Theme.Space.xs)
        .padding(.vertical, 3)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine)
    }
}

/// A row of the inspector that opens something: hovered, it lights.
private struct InspectorRowButton<Label: View>: View {
    var selected = false
    let action: () -> Void
    @ViewBuilder let label: Label
    @State private var hovered = false

    var body: some View {
        Button(action: action) {
            label
                .padding(.horizontal, Theme.Space.xs)
                .padding(.vertical, 5)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    selected ? Theme.selection : hovered ? Theme.containerHigh : .clear,
                    in: RoundedRectangle(cornerRadius: 6)
                )
                .contentShape(RoundedRectangle(cornerRadius: 6))
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
    }
}

private struct InspectorEmpty: View {
    let symbol: String
    let text: String
    var detail: String?

    var body: some View {
        VStack(spacing: Theme.Space.s) {
            Image(systemName: symbol)
                .font(.system(size: 22, weight: .light))
                .foregroundStyle(Theme.onSurfaceVariant)
                .accessibilityHidden(true)
            Text(verbatim: text)
                .font(Theme.Fonts.label)
                .foregroundStyle(Theme.onSurface)
            if let detail {
                Text(verbatim: detail)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .multilineTextAlignment(.center)
        .frame(maxWidth: .infinity)
        .padding(.vertical, Theme.Space.xxl)
    }
}

/// The open session: who, its state, its runtime, where it works.
private struct SessionFacts: View {
    let store: CoreStore
    let session: SessionLine

    var body: some View {
        let s = session
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            HStack(spacing: Theme.Space.s) {
                SessionMark(runtime: s.runtime, status: s.status)
                VStack(alignment: .leading, spacing: 0) {
                    Text(verbatim: s.shortDisplayName)
                        .font(Theme.Fonts.heading)
                        .foregroundStyle(Theme.onSurface)
                        .lineLimit(1)
                    Text(verbatim: s.statusLabel)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(s.status == .needsYou ? Theme.attention : Theme.onSurfaceVariant)
                }
                Spacer(minLength: 0)
            }
            HStack(spacing: Theme.Space.xs) {
                if s.chair { Chip(text: L("committees.chair"), tone: .accent) }
                if s.sessionId == store.secretarySession?.sessionId {
                    Chip(text: L("inspector.role_secretary"), tone: .accent)
                }
                if s.hosted?.attached == true { Chip(text: L("sessions.attached"), tone: .accent) }
                if s.hosted == nil { Chip(text: L("session.yours")) }
            }
        }
        .padding(.horizontal, Theme.Space.xs)
        InspectorGroup(title: L("inspector.workspace")) {
            Fact(label: L("inspector.runtime")) {
                Text(verbatim: [s.runtime, s.model].compactMap { $0 }.joined(separator: " · "))
                    .textSelection(.enabled)
            }
            Fact(label: L("inspector.directory")) {
                Text(verbatim: s.dir)
                    .font(Theme.Fonts.code)
                    .lineLimit(2)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
                    .help(s.dir)
            }
            if let branch = s.branch {
                Fact(label: L("inspector.branch")) {
                    Label(branch, systemImage: "arrow.triangle.branch")
                        .font(Theme.Fonts.code)
                        .textSelection(.enabled)
                }
            }
            Fact(label: L("inspector.last_activity")) {
                TimedMention(date: s.lastActivity) { L("session.active_ago", $0) }
            }
            if let warning = s.hosted?.hostWarning {
                Fact(label: L("inspector.warning")) {
                    Text(verbatim: warning)
                        .foregroundStyle(Theme.attention)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
    }
}

/// The open committee: its chair and how many are active.
private struct CommitteeFacts: View {
    let store: CoreStore
    let committee: String

    var body: some View {
        let roster = store.roster.first { $0.committee == committee }
        VStack(alignment: .leading, spacing: Theme.Space.xs) {
            Text(verbatim: committee)
                .font(Theme.Fonts.heading)
                .foregroundStyle(Theme.committee)
                .lineLimit(1)
            if let roster {
                Text(verbatim: L("committees.active", Int64(roster.activeMembers)))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
        }
        .padding(.horizontal, Theme.Space.xs)
        let dirs = Array(Set((store.state.groups.first { $0.committee == committee }?.sessions ?? []).map(\.dir))).sorted()
        if !dirs.isEmpty {
            InspectorGroup(title: L("inspector.workspace")) {
                ForEach(dirs, id: \.self) { dir in
                    Text(verbatim: dir)
                        .font(Theme.Fonts.code)
                        .foregroundStyle(Theme.onSurface)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                        .help(dir)
                        .padding(.horizontal, Theme.Space.xs)
                        .padding(.vertical, 2)
                }
            }
        }
    }
}

/// The open thread: its title and state, who opened it and for whom.
private struct ThreadFacts: View {
    let store: CoreStore
    let committee: String
    let root: UInt64

    var body: some View {
        let row = store.row("\(committee):\(root)")
        let listed = store.threads.threads(committee).first { $0.root == root }
        VStack(alignment: .leading, spacing: Theme.Space.xs) {
            Text(verbatim: Mentions.shared.plain(row?.title ?? listed?.title ?? "#\(root)", committee: committee))
                .font(Theme.Fonts.heading)
                .foregroundStyle(Theme.onSurface)
                .lineLimit(3)
                .fixedSize(horizontal: false, vertical: true)
            HStack(spacing: Theme.Space.xs) {
                Chip(text: committee)
                Text(verbatim: "#\(root)")
                    .font(Theme.Fonts.meta)
                    .monospacedDigit()
                    .foregroundStyle(Theme.onSurfaceVariant)
                if let state = row?.stateLabel, !state.isEmpty {
                    Chip(text: state, tone: row?.forPerson == true ? .attention : .neutral)
                }
            }
            if let listed {
                Text(verbatim: ThreadParties.line(listed))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(2)
            }
        }
        .padding(.horizontal, Theme.Space.xs)
    }
}

/// A committee's threads (opening one shows it in the centre) and its
/// members with their roles; a member with a session here opens it.
private struct CommitteeContext: View {
    @Bindable var store: CoreStore
    let committee: String
    let currentThread: UInt64?

    var body: some View {
        let threads = store.threads.threads(committee)
            .filter { store.showInactive || $0.state != "archived" }
            .prefix(8)
        InspectorGroup(title: L("inspector.threads"), count: threads.isEmpty ? nil : threads.count) {
            if threads.isEmpty {
                Text(verbatim: L("inspector.no_threads"))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .padding(.horizontal, Theme.Space.xs)
            }
            ForEach(Array(threads), id: \.root) { t in
                InspectorRowButton(selected: t.root == currentThread) {
                    store.openThread(committee: t.committee, root: t.root)
                } label: {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        ThreadStateMark(state: t.state, waiting: t.waitsOn != nil && t.state != "archived")
                        VStack(alignment: .leading, spacing: 1) {
                            Text(verbatim: Mentions.shared.plain(t.title, committee: t.committee))
                                .font(Theme.Fonts.row.weight(store.threads.unread(t) ? .semibold : .regular))
                                .foregroundStyle(Theme.onSurface)
                                .lineLimit(2)
                            Text(verbatim: ThreadParties.line(t))
                                .font(Theme.Fonts.meta)
                                .foregroundStyle(Theme.onSurfaceVariant)
                                .lineLimit(1)
                        }
                        Spacer(minLength: 0)
                        if let at = t.lastAt {
                            Ago(date: at)
                                .font(Theme.Fonts.meta)
                                .foregroundStyle(Theme.onSurfaceVariant)
                        }
                    }
                }
                .help(ThreadStateMark.label(t.state, waiting: t.waitsOn != nil))
            }
            if !store.threads.threads(committee).isEmpty {
                Button(L("inspector.show_all")) { store.place = .threads(committee) }
                    .buttonStyle(.plain)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.primary)
                    .padding(.horizontal, Theme.Space.xs)
                    .padding(.top, 2)
            }
        }
        .task(id: committee) { await store.threads.loadIfNeeded(committee) }

        let roster = store.roster.first { $0.committee == committee }
        let members = (roster?.members ?? [])
            .filter { store.showInactive || $0.active }
            .sorted { a, b in
                let ca = a.senatorId == roster?.chairId, cb = b.senatorId == roster?.chairId
                if ca != cb { return ca }
                if a.active != b.active { return a.active }
                return a.displayName.localizedStandardCompare(b.displayName) == .orderedAscending
            }
        InspectorGroup(title: L("inspector.members"), count: members.isEmpty ? nil : members.count) {
            if members.isEmpty {
                Text(verbatim: L("inspector.no_members"))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .padding(.horizontal, Theme.Space.xs)
            }
            ForEach(members) { m in
                let here = m.sessionId.flatMap { store.session($0) }
                let current = if case let .session(id) = store.place { id == m.sessionId } else { false }
                InspectorRowButton(selected: current) {
                    if let here { store.place = .session(here.sessionId) }
                } label: {
                    MemberRow(
                        member: m,
                        chair: m.senatorId == roster?.chairId,
                        secretary: here != nil && here?.sessionId == store.secretarySession?.sessionId,
                        session: here
                    )
                }
                .disabled(here == nil)
                .help("[senator::\(m.senatorId)]")
            }
        }
    }
}

/// A member: their mark (their session's, here), name, roles and state.
private struct MemberRow: View {
    let member: RosterMember
    let chair: Bool
    let secretary: Bool
    let session: SessionLine?

    var body: some View {
        HStack(spacing: 6) {
            if let session {
                SessionMark(runtime: session.runtime, status: session.status)
            } else {
                StatusDot(online: member.active, size: 7)
                    .frame(width: 20, height: 20)
            }
            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: Theme.Space.xs) {
                    Text(verbatim: member.displayName)
                        .font(Theme.Fonts.row.weight(.medium))
                        .foregroundStyle(member.active ? Theme.agent : Theme.onSurfaceVariant)
                        .lineLimit(1)
                    if chair { Chip(text: L("committees.chair"), tone: .accent) }
                    if secretary { Chip(text: L("inspector.role_secretary"), tone: .accent) }
                }
                let detail = [member.runtime, session?.statusLabel ?? member.statusTitle ?? member.sessionState]
                    .compactMap { $0 }.joined(separator: " · ")
                if !detail.isEmpty {
                    Text(verbatim: detail)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: 0)
        }
        .accessibilityElement(children: .combine)
    }
}

// MARK: - Needs You

/// Everything waiting on the person: what holds an agent at a permission
/// first (answered here), then what is put to them (opened where it is
/// answered).
private struct InspectorNeedsYou: View {
    @Bindable var store: CoreStore

    var body: some View {
        let permissions = store.permissionsWaiting
        let others = store.waitingByCommittee.flatMap(\.items)
        if !store.state.online {
            InspectorEmpty(symbol: "wifi.slash", text: L("a11y.offline"))
        } else if permissions.isEmpty && others.isEmpty {
            InspectorEmpty(
                symbol: "checkmark.circle",
                text: L("inspector.all_clear"),
                detail: L("inspector.all_clear_detail")
            )
        } else {
            if !permissions.isEmpty {
                InspectorGroup(title: L("inspector.permissions"), count: permissions.count) {
                    VStack(spacing: Theme.Space.s) {
                        ForEach(permissions) { item in
                            switch item.kind {
                            case let .prompt(session): InspectorPromptCard(store: store, session: session)
                            case let .approval(approval): InspectorApprovalCard(store: store, approval: approval, item: item)
                            case .thread, .docket: EmptyView()
                            }
                        }
                    }
                }
            }
            if !others.isEmpty {
                InspectorGroup(title: L("inspector.escalations"), count: others.count) {
                    ForEach(others) { item in
                        InspectorRowButton {
                            store.open(item)
                        } label: {
                            WaitingLine(item: item)
                        }
                    }
                }
            }
            Button(L("inspector.open_inbox")) { store.select(.section(.inbox)) }
                .buttonStyle(.plain)
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.primary)
                .padding(.horizontal, Theme.Space.xs)
        }
    }
}

/// One waiting item in a line: its mark, what it is, who and how long.
struct WaitingLine: View {
    let item: Waiting

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: item.symbol)
                .font(.system(size: 12))
                .foregroundStyle(Theme.attention)
                .frame(width: 16)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 1) {
                Text(verbatim: Mentions.shared.plain(item.title, committee: item.committee))
                    .font(Theme.Fonts.row.weight(item.unread ? .semibold : .regular))
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(2)
                Text(verbatim: [item.kindLabel, item.committee].compactMap { $0 }.joined(separator: " · "))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
            Ago(date: item.since)
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
        }
        .accessibilityElement(children: .combine)
    }
}

/// The inspector's buttons: the app's pills, a size smaller.
private struct CompactPill: ButtonStyle {
    var kind: PillButtonStyle.Kind = .tonal
    @Environment(\.isEnabled) private var enabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(Theme.Fonts.meta.weight(.medium))
            .lineLimit(1)
            .padding(.horizontal, 10)
            .frame(minHeight: 24)
            .foregroundStyle(kind == .filled ? Theme.onPrimary : kind == .danger ? Theme.danger : Theme.onSurface)
            .background(kind == .filled ? Theme.primary : Theme.containerHigh, in: Capsule())
            .contentShape(Capsule())
            .opacity(enabled ? (configuration.isPressed ? 0.7 : 1) : 0.45)
    }
}

/// A permission prompt in a hosted terminal, decided from the inspector.
private struct InspectorPromptCard: View {
    let store: CoreStore
    let session: HostedSession

    var body: some View {
        let busy = store.isBusy("session:\(session.label)")
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            Button {
                store.place = .session(session.sessionId)
            } label: {
                HStack(spacing: 4) {
                    Image(systemName: "hand.raised.fill")
                        .foregroundStyle(Theme.attention)
                        .accessibilityHidden(true)
                    Text(verbatim: Mentions.shared.plain(session.mention, committee: session.committee))
                        .font(Theme.Fonts.label)
                        .foregroundStyle(Theme.agent)
                        .lineLimit(1)
                    Image(systemName: "chevron.right")
                        .font(.system(size: 9, weight: .semibold))
                        .foregroundStyle(Theme.onSurfaceVariant)
                    Spacer(minLength: 0)
                    if let since = session.promptSince {
                        Ago(date: since)
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                    }
                }
            }
            .buttonStyle(.plain)
            .help(L("approvals.open_session"))
            if let tool = session.promptTool {
                CodeBlock(text: tool, lines: 3)
            }
            HStack(spacing: 6) {
                if session.promptAnswerable {
                    Button(L("prompt.allow")) { decide(.allow) }
                        .buttonStyle(CompactPill(kind: .filled))
                    Button(L("prompt.always")) { decide(.allowForSession) }
                        .buttonStyle(CompactPill())
                        .help(L("prompt.always_help"))
                    Button(L("prompt.deny")) { decide(.deny) }
                        .buttonStyle(CompactPill(kind: .danger))
                } else {
                    Button(L("prompt.attach")) { store.attach(session) }
                        .buttonStyle(CompactPill(kind: .filled))
                        .help(L("prompt.attach_help"))
                }
                if busy { ProgressView().controlSize(.mini) }
            }
            .disabled(busy || !store.state.online)
        }
        .padding(Theme.Space.s)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.attentionContainer, in: RoundedRectangle(cornerRadius: Theme.Radius.code))
    }

    private func decide(_ decision: ApprovalDecision) {
        Task { await store.decide(session, decision) }
    }
}

/// A Codex approval request, decided from the inspector.
private struct InspectorApprovalCard: View {
    let store: CoreStore
    let approval: ApprovalRequest
    let item: Waiting

    var body: some View {
        let a = approval
        let busy = store.isBusy("approval:\(a.id)")
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            HStack(alignment: .firstTextBaseline, spacing: 4) {
                Image(systemName: "checkmark.shield")
                    .foregroundStyle(Theme.attention)
                    .accessibilityHidden(true)
                Text(verbatim: a.summary)
                    .font(Theme.Fonts.label)
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(2)
                Spacer(minLength: 0)
                Ago(date: a.receivedAt)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
            if let asker = item.asker {
                Text(verbatim: Mentions.shared.plain(asker, committee: item.committee))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.agent)
            }
            if let command = a.command {
                CodeBlock(text: command, lines: 3)
            }
            HStack(spacing: 6) {
                Button(L("approvals.allow")) { decide(.allow) }
                    .buttonStyle(CompactPill(kind: .filled))
                Button(L("prompt.always")) { decide(.allowForSession) }
                    .buttonStyle(CompactPill())
                    .help(L("approvals.allow_session"))
                Button(L("approvals.deny")) { decide(.deny) }
                    .buttonStyle(CompactPill(kind: .danger))
                if busy { ProgressView().controlSize(.mini) }
            }
            .disabled(busy || !store.state.online)
        }
        .padding(Theme.Space.s)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.attentionContainer, in: RoundedRectangle(cornerRadius: Theme.Radius.code))
    }

    private func decide(_ decision: ApprovalDecision) {
        Task { await store.decide(approval, decision) }
    }
}
