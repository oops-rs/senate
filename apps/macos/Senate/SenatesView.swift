import SwiftUI
import SenateCore

/// Your profile: who you are (your picture and name here, your Senate
/// handle, where you are connected, your seat), your activity on this Mac,
/// then for each Senate the daemon serves: what it is, your agents and the
/// committees you chair or sit on as rows that open them, and the Senates
/// registered below it, when there are any.
///
/// The core replaces `store.state` on every event; each part of the page
/// takes the values it shows and is `Equatable`, so a tick that changes
/// none of them re-lays-out none of them.
struct SenatesView: View {
    @Bindable var store: CoreStore
    @State private var editing = false

    var body: some View {
        let state = store.state
        if state.senates.isEmpty {
            EmptyState(text: L("senates.empty"))
        } else {
            let handle = state.person ?? "Senate"
            let name = store.profile.name(handle)
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Space.xxl) {
                    ProfileHero(identity: ProfileHero.Identity(state: state, name: name, handle: handle),
                                picture: store.profile.picture)
                        .equatable()
                    // The person's activity on this Mac; it reads no state.
                    ProfileStats(store: store)
                    ForEach(state.senates) { senate in
                        SenateSections(
                            store: store,
                            senate: senate,
                            agents: state.agents.filter { $0.senate == senate.key && (store.showInactive || $0.active) },
                            showInactive: store.showInactive,
                            titled: state.senates.count > 1
                        )
                        .equatable()
                    }
                }
                .padding(.horizontal, PageLayout.margin)
                .padding(.top, Theme.Space.l)
                .padding(.bottom, Theme.Space.xxl)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .navigationTitle(name)
            .toolbar {
                ToolbarItem(placement: .navigation) {
                    TitleBlock(title: L("tab.profile"))
                }
                .sharedBackgroundVisibility(.hidden)
                ToolbarSpacer(.flexible)
                // The page's one action: its words and icon.
                ToolbarItem(placement: .primaryAction) {
                    Button { editing = true } label: {
                        Label(L("profile.edit"), systemImage: "pencil")
                    }
                    .help(L("profile.edit_title"))
                    .accessibilityIdentifier("profile-edit")
                }
            }
            .sheet(isPresented: $editing) {
                ProfileEditor(profile: store.profile, handle: state.person ?? "") { editing = false }
            }
        }
    }
}

// MARK: - Hero

/// Who you are: your picture with an online ring, your name, your handle,
/// where you are connected and the seat you hold.
private struct ProfileHero: View, Equatable {
    struct Identity: Equatable {
        let name: String
        let handle: String
        let online: Bool
        let offlineReason: String?
        /// `alice-desk` (the host the Senate is served from).
        let place: String
        /// `acme/north-desk`.
        let senate: String?
        let speaker: Bool
        let presiding: Bool

        init(state: AppState, name: String, handle: String) {
            self.name = name
            self.handle = handle
            online = state.online
            offlineReason = state.offlineReason
            place = Profile.place(state)
            senate = state.senates.first?.senate
            speaker = state.senates.contains(where: \.speakerIsYou)
            presiding = state.agents.contains(where: \.presiding)
        }
    }

    let identity: Identity
    let picture: NSImage?

    static func == (a: Self, b: Self) -> Bool {
        a.identity == b.identity && a.picture === b.picture
    }

    var body: some View {
        let id = identity
        HStack(alignment: .center, spacing: Theme.Space.l + 4) {
            Avatar(name: id.name, online: nil, size: 76, picture: picture)
                .padding(4)
                .overlay {
                    Circle().strokeBorder(id.online ? Theme.success : Theme.outline, lineWidth: 2.5)
                }
                .shadow(color: .black.opacity(0.12), radius: 6, y: 2)
                .accessibilityLabel(id.online ? L("a11y.online") : L("a11y.offline"))
            VStack(alignment: .leading, spacing: 6) {
                Text(verbatim: id.name)
                    .font(.system(size: 28, weight: .bold, design: .rounded))
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(1)
                    .help("senator::\(id.handle)")
                    .accessibilityAddTraits(.isHeader)
                // The handle as names are shown everywhere: the name, the
                // full id in the tooltip and the context menu. Under a name
                // set here; otherwise the name above is the handle.
                if id.name != id.handle {
                    Text(verbatim: "@\(id.handle)")
                        .font(Theme.Fonts.row)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .help("senator::\(id.handle)")
                }
                // The badges side by side, or one under another when narrow.
                ViewThatFits(in: .horizontal) {
                    HStack(spacing: 6) { badges }
                    VStack(alignment: .leading, spacing: 6) { badges }
                }
                .padding(.top, 2)
            }
            Spacer(minLength: 0)
        }
        .padding(Theme.Space.xl)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background {
            RoundedRectangle(cornerRadius: 18, style: .continuous)
                .fill(LinearGradient(
                    colors: [Theme.primaryContainer.opacity(0.7), Theme.container],
                    startPoint: .topLeading, endPoint: .bottomTrailing
                ))
                .overlay {
                    RoundedRectangle(cornerRadius: 18, style: .continuous)
                        .strokeBorder(Theme.outline.opacity(0.6), lineWidth: 0.5)
                }
        }
        .contextMenu {
            Button(L("mention.copy", "[senator::\(id.handle)]")) { Mentions.copy("senator::\(id.handle)") }
        }
    }

    @ViewBuilder private var badges: some View {
        let id = identity
        HeroBadge {
            StatusDot(online: id.online, size: 7)
            Text(verbatim: connection)
        }
        .help(id.online ? L("a11y.online") : (id.offlineReason ?? L("a11y.offline")))
        if id.speaker {
            HeroBadge(tint: Theme.speaker) {
                Image(systemName: "building.columns.fill")
                Text(verbatim: L("senates.speaker"))
            }
        }
        if id.presiding && !id.speaker {
            HeroBadge(tint: Theme.speaker) {
                Image(systemName: "crown.fill")
                Text(verbatim: L("senates.presiding"))
            }
        }
    }

    /// `alice-desk · /acme`, or why you are offline.
    private var connection: String {
        guard identity.online else { return identity.offlineReason ?? L("a11y.offline") }
        guard let senate = identity.senate, !senate.isEmpty else { return identity.place }
        return "\(identity.place) · \(senate.hasPrefix("/") ? senate : "/" + senate)"
    }
}

/// A small fact in the hero: a capsule of quiet material.
private struct HeroBadge<Content: View>: View {
    var tint: Color = Theme.onSurfaceVariant
    @ViewBuilder let content: Content

    var body: some View {
        HStack(spacing: 5) { content }
            .font(Theme.Fonts.meta.weight(.medium))
            .foregroundStyle(tint)
            .lineLimit(1)
            .padding(.horizontal, 9)
            .padding(.vertical, 4)
            .background(.regularMaterial, in: Capsule())
            .overlay { Capsule().strokeBorder(Theme.outline.opacity(0.5), lineWidth: 0.5) }
    }
}

// MARK: - One Senate

/// One Senate: what it is, your agents, your committees, the Senates below.
private struct SenateSections: View, Equatable {
    let store: CoreStore
    let senate: SenateInfo
    /// Your agents in it, as *Show inactive* filters them.
    let agents: [AgentInfo]
    let showInactive: Bool
    /// More than one Senate: each section heads with its name.
    let titled: Bool

    static func == (a: Self, b: Self) -> Bool {
        a.senate == b.senate && a.agents == b.agents && a.showInactive == b.showInactive && a.titled == b.titled
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.xl) {
            PageGroup(titled ? senate.title : L("profile.this_senate")) {
                Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: Theme.Space.xl, verticalSpacing: 10) {
                    fact(L("profile.senate_name")) {
                        HStack(spacing: 6) {
                            Text(verbatim: senate.senate ?? senate.title)
                            if senate.primary {
                                Text(verbatim: L("senates.primary")).foregroundStyle(Theme.onSurfaceVariant)
                            }
                        }
                    }
                    fact(L("senates.address")) { Text(verbatim: senate.serverUrl).textSelection(.enabled) }
                    fact(L("senates.you")) { MentionText(senate.me) }
                    fact(L("senates.speaker")) {
                        if let speaker = senate.speaker {
                            HStack(spacing: 6) {
                                MentionText(speaker)
                                if senate.speakerIsYou {
                                    Text(verbatim: L("profile.you")).foregroundStyle(Theme.onSurfaceVariant)
                                }
                            }
                        } else {
                            Text(verbatim: L("senates.no_speaker")).foregroundStyle(Theme.onSurfaceVariant)
                        }
                    }
                    if let uplink = senate.uplink {
                        fact(L("profile.registration")) { Text(verbatim: uplink) }
                    }
                }
                .padding(.horizontal, Theme.Space.s)
                .padding(.vertical, Theme.Space.xs)
            }
            if !agents.isEmpty {
                PageGroup(L("profile.agents"), count: agents.count) {
                    Hairlines(agents, id: \.path, inset: 40) { agent in
                        AgentRow(agent: agent, committees: committees(of: agent)) { open(agent) }
                    }
                }
            }
            let mine = committees
            if !mine.isEmpty {
                PageGroup(L("profile.committees"), count: mine.count) {
                    Hairlines(mine, id: \.committee, inset: 40) { row in
                        CommitteeRow(row: row) { store.place = .committee(row.committee) }
                    }
                }
            }
            if !senate.children.isEmpty {
                PageGroup(L("senates.children"), count: senate.children.count) {
                    Hairlines(senate.children, id: \.name) { ChildBlock(child: $0) }
                }
            }
        }
        .font(Theme.Fonts.text)
        .foregroundStyle(Theme.onSurface)
    }

    private func fact<V: View>(_ label: String, @ViewBuilder _ value: () -> V) -> some View {
        GridRow {
            Text(verbatim: label)
                .foregroundStyle(Theme.onSurfaceVariant)
                .gridColumnAlignment(.trailing)
            value()
        }
    }

    private func committees(of agent: AgentInfo) -> [String] {
        Array(Set(senate.committees.filter { $0.agent == agent.path }.map(\.committee))).sorted()
    }

    /// An agent's live session on this Mac, else its last one; with none,
    /// the Inbox filtered to it.
    private func open(_ agent: AgentInfo) {
        let sessions = store.state.groups.flatMap(\.sessions)
            .filter { $0.mention == agent.mention || Mentions.id($0.mention) == agent.path }
        if let session = sessions.first(where: \.active) ?? sessions.max(by: { $0.lastActivity < $1.lastActivity }) {
            store.place = .session(session.sessionId)
        } else {
            store.agentFilter = agent.path
            store.place = .section(.inbox)
        }
    }

    // MARK: Your committees

    struct Membership: Identifiable, Equatable {
        let committee: String
        let chair: String?
        let agents: [String]
        let live: Bool
        var id: String { committee }
    }

    /// The committees where you, or an agent of yours, sit or chair.
    private var committees: [Membership] {
        let lines = senate.committees.filter { showInactive || $0.live }
        // An agent by the name it goes by, not its path.
        let names = Dictionary(
            agents.map { ($0.path, $0.displayName) },
            uniquingKeysWith: { first, _ in first }
        )
        return Dictionary(grouping: lines, by: \.committee).map { committee, lines in
            Membership(
                committee: committee,
                chair: senate.chairs.first { $0.committee == committee }?.chair,
                agents: Array(Set(lines.map { names[$0.agent] ?? $0.agent })).sorted(),
                live: lines.contains { $0.live }
            )
        }
        .sorted { $0.committee < $1.committee }
    }
}

/// One of your agents: its runtime, name, committees; its sessions and
/// what waits on you from it on the right. Opens its session.
private struct AgentRow: View {
    let agent: AgentInfo
    let committees: [String]
    let open: () -> Void
    @State private var hovered = false

    var body: some View {
        Button(action: open) {
            HStack(spacing: Theme.Space.m) {
                RuntimeMark(runtime: agent.runtime ?? "", tint: agent.active ? Theme.agent : Theme.onSurfaceVariant,
                            side: 16)
                    .frame(width: 28, height: 28)
                    .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                VStack(alignment: .leading, spacing: 1) {
                    HStack(spacing: 6) {
                        Text(verbatim: agent.displayName)
                            .font(Theme.Fonts.text.weight(.medium))
                            .foregroundStyle(Theme.onSurface)
                            .lineLimit(1)
                        if agent.presiding {
                            Image(systemName: "crown.fill")
                                .font(.system(size: 10))
                                .foregroundStyle(Theme.speaker)
                                .help(L("senates.presiding"))
                                .accessibilityLabel(L("senates.presiding"))
                        }
                    }
                    Text(verbatim: subtitle)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                }
                Spacer(minLength: Theme.Space.m)
                if agent.pending > 0 {
                    Metric(symbol: "hand.raised.fill", value: agent.pending, tint: Theme.attention)
                        .help(L("profile.col.waiting"))
                        .accessibilityLabel("\(L("profile.col.waiting")) \(agent.pending)")
                }
                Metric(symbol: "rectangle.stack", value: agent.sessions, tint: Theme.onSurfaceVariant)
                    .help(L("profile.col.sessions"))
                    .accessibilityLabel("\(L("profile.col.sessions")) \(agent.sessions)")
                Image(systemName: "chevron.right")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.tertiary)
                    .opacity(hovered ? 1 : 0.5)
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, 7)
            .background(hovered ? Theme.containerHigh : .clear, in: RoundedRectangle(cornerRadius: 8))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
        .opacity(agent.active ? 1 : 0.55)
        .help(agent.mention)
        .contextMenu {
            Button(L("mention.copy", agent.mention)) { Mentions.copyText(agent.mention) }
        }
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
    }

    private var subtitle: String {
        [agent.runtime, committees.isEmpty ? nil : committees.joined(separator: ", ")]
            .compactMap { $0 }
            .joined(separator: " · ")
            .ifEmpty("—")
    }
}

/// A count with its symbol, right-aligned in a row.
private struct Metric: View {
    let symbol: String
    let value: UInt32
    let tint: Color

    var body: some View {
        HStack(spacing: 4) {
            Image(systemName: symbol).font(.system(size: 10))
            Text(verbatim: "\(value)").monospacedDigit()
        }
        .font(Theme.Fonts.meta.weight(.medium))
        .foregroundStyle(tint)
        .frame(minWidth: 34, alignment: .trailing)
    }
}

/// A committee you or your agents sit on: live or not, its chair, your
/// agents there. Opens the committee.
private struct CommitteeRow: View {
    let row: SenateSections.Membership
    let open: () -> Void
    @State private var hovered = false

    var body: some View {
        Button(action: open) {
            HStack(spacing: Theme.Space.m) {
                Image(systemName: "person.3.fill")
                    .font(.system(size: 11))
                    .foregroundStyle(row.live ? Theme.committee : Theme.onSurfaceVariant)
                    .frame(width: 28, height: 28)
                    .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                    .overlay(alignment: .bottomTrailing) {
                        StatusDot(online: row.live, size: 7)
                            .overlay { Circle().stroke(Theme.surface, lineWidth: 1.5) }
                            .offset(x: 2, y: 2)
                    }
                VStack(alignment: .leading, spacing: 1) {
                    Text(verbatim: row.committee)
                        .font(Theme.Fonts.text.weight(.medium))
                        .foregroundStyle(Theme.committee)
                        .lineLimit(1)
                    Text(verbatim: chair)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                }
                Spacer(minLength: Theme.Space.m)
                Text(verbatim: row.agents.joined(separator: ", "))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Image(systemName: "chevron.right")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.tertiary)
                    .opacity(hovered ? 1 : 0.5)
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, 7)
            .background(hovered ? Theme.containerHigh : .clear, in: RoundedRectangle(cornerRadius: 8))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
        .help(L("committees.open", row.committee))
        .contextMenu {
            Button(L("committees.open", row.committee), action: open)
            if let chair = row.chair {
                Button(L("mention.copy", chair)) { Mentions.copyText(chair) }
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
    }

    private var chair: String {
        guard let chair = row.chair else { return L("senates.no_chair") }
        return L("committees.subtitle_chair", Mentions.shared.plain(chair, committee: row.committee))
    }
}

/// A Senate registered below: its Speaker, when it was last seen, and the
/// seats it declares.
private struct ChildBlock: View {
    let child: ChildLine

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.xs) {
            HStack(spacing: 6) {
                StatusDot(online: child.online, size: 6)
                Text(verbatim: child.name).fontWeight(.medium)
                Text(verbatim: L("senates.child_speaker")).foregroundStyle(Theme.onSurfaceVariant)
                MentionText(child.speaker)
                if let seen = child.lastSeen {
                    TimedMention(date: seen) { L("senates.seen", $0) }
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
            }
            ForEach(child.seats, id: \.senator) { seat in
                HStack(spacing: 6) {
                    Text(verbatim: seat.name)
                        .fontWeight(.medium)
                        .foregroundStyle(Theme.agent)
                        .help("[senator::\(seat.senator)]")
                    Text(verbatim: "\(seat.committee) · \(seat.presenceLabel)")
                        .foregroundStyle(Theme.onSurfaceVariant)
                    if let duty = seat.duty {
                        Text(verbatim: duty).foregroundStyle(Theme.onSurfaceVariant).lineLimit(1)
                    }
                }
                .padding(.leading, 14)
            }
        }
        .padding(.horizontal, Theme.Space.s)
        .padding(.vertical, Theme.Space.s)
    }
}

private extension String {
    func ifEmpty(_ other: String) -> String { isEmpty ? other : self }
}
