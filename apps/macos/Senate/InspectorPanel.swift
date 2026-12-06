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
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    switch tab {
                    case .context: InspectorContext(store: store)
                    case .needsYou: InspectorNeedsYou(store: store)
                    }
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 10)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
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

/// The inspector's tabs as Xcode draws them: a native full-width segmented
/// control (`NSSegmentedControl` with `.fillEqually`) in macOS 26/27's
/// full-width Liquid Glass capsule style.
private struct InspectorTabBar: View {
    @Binding var tab: InspectorTab
    let waiting: Int

    var body: some View {
        FullWidthSegmentedControl(
            selection: $tab,
            waiting: waiting
        )
        .frame(height: 28)
        .padding(.horizontal, 12)
        .padding(.top, 4)
        .padding(.bottom, 8)
    }
}

private struct FullWidthSegmentedControl: NSViewRepresentable {
    @Binding var selection: InspectorTab
    let waiting: Int

    func makeCoordinator() -> Coordinator { Coordinator(selection: $selection) }

    func makeNSView(context: Context) -> NSSegmentedControl {
        let control = NSSegmentedControl()
        control.segmentCount = InspectorTab.allCases.count
        control.segmentStyle = .automatic
        control.borderShape = .capsule
        control.segmentDistribution = .fillEqually
        control.trackingMode = .selectOne
        control.controlSize = .large
        control.target = context.coordinator
        control.action = #selector(Coordinator.changed(_:))
        configure(control)
        return control
    }

    func updateNSView(_ control: NSSegmentedControl, context: Context) {
        context.coordinator.selection = $selection
        configure(control)
    }

    private func configure(_ control: NSSegmentedControl) {
        let cases = InspectorTab.allCases
        for (i, t) in cases.enumerated() {
            let image = NSImage(systemSymbolName: t.symbol, accessibilityDescription: t.title)
            control.setImage(image, forSegment: i)
            control.setImageScaling(.scaleProportionallyDown, forSegment: i)
            if t == .needsYou && waiting > 0 {
                control.setLabel(waiting > 99 ? "99+" : String(waiting), forSegment: i)
            } else {
                control.setLabel("", forSegment: i)
            }
            control.setToolTip(t.title, forSegment: i)
        }
        if let idx = cases.firstIndex(of: selection), control.selectedSegment != idx {
            control.selectedSegment = idx
        }
    }

    final class Coordinator: NSObject {
        var selection: Binding<InspectorTab>
        init(selection: Binding<InspectorTab>) { self.selection = selection }

        @MainActor @objc func changed(_ sender: NSSegmentedControl) {
            let cases = InspectorTab.allCases
            let idx = sender.selectedSegment
            if cases.indices.contains(idx) {
                selection.wrappedValue = cases[idx]
            }
        }
    }
}

// MARK: - Context

/// What the inspector is about: the centre's session, committee, thread or conference.
enum InspectorSubject {
    case session(SessionLine)
    case committee(String)
    case thread(committee: String, root: UInt64)
    case conference(String)
    case none

    var committee: String? {
        switch self {
        case let .session(s): s.committee
        case let .committee(name): name
        case let .thread(committee, _): committee
        case .conference, .none: nil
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
        case let .conference(id):
            return .conference(id)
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
        case let .conference(id):
            ConferenceFacts(store: store, id: id)
        }
    }
}

/// A titled group of the inspector, matching Xcode's compact section header
/// with a hairline divider above it.
private struct InspectorGroup<Content: View>: View {
    let title: String
    var count: Int?
    var showsDivider = true
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if showsDivider {
                Divider()
                    .padding(.bottom, 2)
            }
            HStack(spacing: 4) {
                Text(verbatim: title)
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(.secondary)
                    .accessibilityAddTraits(.isHeader)
                if let count {
                    Text(verbatim: String(count))
                        .font(.system(size: 11))
                        .monospacedDigit()
                        .foregroundStyle(.tertiary)
                }
                Spacer(minLength: 0)
            }
            VStack(alignment: .leading, spacing: 3) {
                content
            }
        }
    }
}

/// An Xcode-style inspector row: right-aligned muted label beside its value.
private struct Fact<Value: View>: View {
    let label: String
    @ViewBuilder let value: Value

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Text(verbatim: label)
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
                .frame(width: 76, alignment: .trailing)
                .lineLimit(1)
            value
                .font(.system(size: 11.5))
                .foregroundStyle(.primary)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.vertical, 1.5)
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

/// The open session: its workspace and runtime properties in Xcode's
/// two-column right-aligned inspector grid.
private struct SessionFacts: View {
    let store: CoreStore
    let session: SessionLine

    var body: some View {
        let s = session
        InspectorGroup(title: L("inspector.workspace"), showsDivider: false) {
            Fact(label: L("inspector.runtime")) {
                Text(verbatim: [s.runtime, s.model].compactMap { $0 }.joined(separator: " · "))
                    .textSelection(.enabled)
            }
            Fact(label: L("inspector.directory")) {
                Text(verbatim: s.dir)
                    .font(.system(size: 11, design: .monospaced))
                    .lineLimit(3)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
                    .help(s.dir)
            }
            if let branch = s.branch {
                Fact(label: L("inspector.branch")) {
                    Label(branch, systemImage: "arrow.triangle.branch")
                        .font(.system(size: 11, design: .monospaced))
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

/// The open thread: its title, state, parties, artifacts and linked downstream
/// in Xcode's two-column right-aligned inspector grid.
private struct ThreadFacts: View {
    let store: CoreStore
    let committee: String
    let root: UInt64

    var body: some View {
        let row = store.row("\(committee):\(root)")
        let view = row.flatMap { store.threadView(for: $0) }
        let listed = store.threads.threads(committee).first { $0.root == root }
        let phase = row?.phase ?? view?.phase
        let artifacts = (row?.artifacts.isEmpty == false ? row?.artifacts : nil) ?? view?.artifacts ?? []
        let nextOwner = row?.nextOwner ?? view?.nextOwner
        let awaiting = (row?.awaitingAcceptance == true) || (view?.awaitingAcceptance == true)

        VStack(alignment: .leading, spacing: Theme.Space.s) {
            VStack(alignment: .leading, spacing: Theme.Space.xs) {
                Text(verbatim: Mentions.shared.plain(row?.title ?? listed?.title ?? "#\(root)", committee: committee))
                    .font(Theme.Fonts.heading)
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(3)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
                HStack(spacing: Theme.Space.xs) {
                    if awaiting {
                        Chip(text: L("thread.pending_acceptance"), tone: .attention)
                    }
                    if let phase {
                        Chip(text: phase)
                    }
                    if let state = row?.stateLabel, !state.isEmpty {
                        Chip(text: state, tone: row?.forPerson == true ? .attention : .neutral)
                    }
                    if let kind = row?.kindLabel, !kind.isEmpty {
                        Chip(text: kind)
                    }
                }
            }
            .padding(.horizontal, Theme.Space.xs)

            InspectorGroup(title: LFallback("summary.thread_title", "Thread"), showsDivider: false) {
                Fact(label: "ID") {
                    Text(verbatim: "#\(root)")
                        .font(.system(size: 11, design: .monospaced))
                        .textSelection(.enabled)
                }
                Fact(label: LFallback("summary.committee", "Committee")) {
                    Button {
                        store.place = .committee(committee)
                    } label: {
                        Text(verbatim: committee)
                            .foregroundStyle(Theme.primary)
                    }
                    .buttonStyle(.plain)
                    .help(L("committees.open", committee))
                }
                if let row {
                    Fact(label: LFallback("summary.from", "From")) {
                        MentionText(row.onBehalfOf.map { L("inbox.from_for", row.from, $0) } ?? row.from)
                    }
                    if !row.to.isEmpty {
                        Fact(label: LFallback("summary.to", "To")) {
                            MentionText(row.to.joined(separator: ", "))
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    if let owner = row.owner {
                        Fact(label: LFallback("summary.owner", "Owner")) {
                            MentionText(owner)
                        }
                    }
                    if let takeover = row.takeover {
                        Fact(label: LFallback("summary.takeover", "Taken over")) {
                            MentionText(takeover)
                        }
                    }
                    if let nextOwner {
                        Fact(label: L("thread.next_owner")) {
                            MentionText(nextOwner)
                        }
                    }
                    if let escalated = row.escalatedTo {
                        Fact(label: LFallback("summary.escalated_to", "Escalated")) {
                            MentionText(escalated)
                        }
                    }
                    if let reason = row.reason {
                        Fact(label: LFallback("summary.reason", "Reason")) {
                            Text(verbatim: reason)
                                .fixedSize(horizontal: false, vertical: true)
                                .textSelection(.enabled)
                        }
                    }
                    if let downstream = row.linkedDownstream {
                        let dPhase = downstream.phase.map { " · \($0)" } ?? ""
                        let dSteps = downstream.stepsTotal > 0 ? " · \(downstream.stepsDone)/\(downstream.stepsTotal)" : ""
                        Fact(label: L("thread.downstream")) {
                            Button {
                                store.openThread(committee: downstream.committee, root: downstream.root)
                            } label: {
                                Text(verbatim: "\(downstream.committee) #\(downstream.root) · \(downstream.stateLabel)\(dPhase)\(dSteps)")
                                    .foregroundStyle(Theme.primary)
                                    .multilineTextAlignment(.leading)
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    Fact(label: LFallback("summary.last_activity", "Last activity")) {
                        Ago(date: row.since)
                    }
                } else if let listed {
                    Fact(label: LFallback("summary.from", "From")) {
                        Text(verbatim: ThreadParties.line(listed))
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }

            if !artifacts.isEmpty {
                InspectorGroup(title: LFallback("summary.artifacts", "Artifacts"), count: artifacts.count) {
                    VStack(alignment: .leading, spacing: Theme.Space.xs) {
                        ForEach(artifacts, id: \.self) { artifact in
                            Text(verbatim: "\(artifact.label): \(artifact.value)")
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(Theme.onSurfaceVariant)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 3)
                                .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 6))
                                .textSelection(.enabled)
                        }
                    }
                }
            }
        }
        .environment(\.mentionCommittee, committee)
    }
}

/// The open conference: its metadata and seat statuses in Xcode's
/// two-column right-aligned inspector grid.
private struct ConferenceFacts: View {
    let store: CoreStore
    let id: String

    private var summary: ConferenceSummaryView? {
        if let detail = store.conference, detail.summary.id == id {
            return detail.summary
        }
        return store.state.conferences.first { $0.id == id }
    }

    private func badgeColor(_ status: String) -> Color {
        switch status {
        case "seated", "delegate": Theme.primary
        case "absent": Theme.onSurfaceVariant
        default: Theme.attention
        }
    }

    var body: some View {
        if let summary {
            InspectorGroup(title: LFallback("summary.conference_title", "Conference"), showsDivider: false) {
                Fact(label: LFallback("summary.conference_title", "Conference")) {
                    Text(verbatim: summary.topic)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
                Fact(label: "ID") {
                    Text(verbatim: summary.id)
                        .font(.system(size: 11, design: .monospaced))
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                        .help(summary.id)
                }
                Fact(label: LFallback("summary.convener", "Convener")) {
                    MentionText(summary.convener)
                }
                if summary.round > 0 {
                    Fact(label: LFallback("summary.round", "Round")) {
                        Text(verbatim: "\(summary.round)")
                    }
                }
                Fact(label: LFallback("summary.last_activity", "Last activity")) {
                    Ago(date: summary.adjournedAt ?? summary.createdAt)
                }
            }

            if !summary.seats.isEmpty {
                InspectorGroup(title: LFallback("summary.seats", "Seats"), count: summary.seats.count) {
                    VStack(alignment: .leading, spacing: Theme.Space.xs) {
                        ForEach(summary.seats, id: \.target) { seat in
                            let color = badgeColor(seat.status)
                            HStack(spacing: 6) {
                                Text(verbatim: seat.target)
                                    .font(Theme.Fonts.meta.weight(.medium))
                                    .foregroundStyle(Theme.onSurface)
                                Text(verbatim: "·")
                                    .foregroundStyle(Theme.onSurfaceVariant)
                                Text(verbatim: seat.statusLabel)
                                    .font(Theme.Fonts.meta)
                                    .foregroundStyle(color)
                                if let participant = seat.participant {
                                    Text(verbatim: Mentions.shared.plain(participant, committee: seat.committee))
                                        .font(Theme.Fonts.meta)
                                        .foregroundStyle(Theme.onSurfaceVariant)
                                        .lineLimit(1)
                                }
                                Spacer(minLength: 0)
                            }
                            .padding(.horizontal, 8)
                            .padding(.vertical, 4)
                            .background(color.opacity(0.10), in: RoundedRectangle(cornerRadius: 6))
                        }
                    }
                }
            }
        } else {
            InspectorEmpty(symbol: "person.3", text: L("tab.conferences"))
        }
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
                InspectorGroup(title: L("inspector.permissions"), count: permissions.count, showsDivider: false) {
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
                InspectorGroup(title: L("inspector.escalations"), count: others.count, showsDivider: !permissions.isEmpty) {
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
                        .buttonStyle(.borderedProminent)
                    Button(L("prompt.always")) { decide(.allowForSession) }
                        .buttonStyle(.bordered)
                        .help(L("prompt.always_help"))
                    Button(L("prompt.deny"), role: .destructive) { decide(.deny) }
                        .buttonStyle(.bordered)
                } else {
                    Button(L("prompt.attach")) { store.attach(session) }
                        .buttonStyle(.borderedProminent)
                        .help(L("prompt.attach_help"))
                }
                if busy { ProgressView().controlSize(.mini) }
            }
            .controlSize(.small)
            .disabled(busy || !store.state.online)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(Color.primary.opacity(0.05))
                .strokeBorder(Color.primary.opacity(0.08), lineWidth: 0.5)
        )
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
                    .buttonStyle(.borderedProminent)
                Button(L("prompt.always")) { decide(.allowForSession) }
                    .buttonStyle(.bordered)
                    .help(L("approvals.allow_session"))
                Button(L("approvals.deny"), role: .destructive) { decide(.deny) }
                    .buttonStyle(.bordered)
                if busy { ProgressView().controlSize(.mini) }
            }
            .controlSize(.small)
            .disabled(busy || !store.state.online)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 8)
                .fill(Color.primary.opacity(0.05))
                .strokeBorder(Color.primary.opacity(0.08), lineWidth: 0.5)
        )
    }

    private func decide(_ decision: ApprovalDecision) {
        Task { await store.decide(approval, decision) }
    }
}
