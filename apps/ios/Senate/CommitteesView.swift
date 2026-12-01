import SenateCore
import SwiftUI

/// Committees tab: groups active sessions under each committee with short names
/// (`main`, not `commons::main`), hides the Secretary's `office` committee,
/// and lists active Conferences alongside Committees.
struct CommitteesView: View {
    @Environment(CoreStore.self) private var store
    @State private var spawning = false
    var showsProfileButton = true

    var body: some View {
        Group {
            if let state = store.state, state.online {
                let groups = state.visibleGroups(excluding: store.secretaryCommittee, showInactive: store.showInactive)
                let conferences = store.showInactive ? state.conferences : state.activeConferences
                List {
                    if groups.isEmpty && conferences.isEmpty {
                        ContentUnavailableView(
                            String(localized: "No active committees"),
                            systemImage: "person.3",
                            description: Text(String(localized: "Start a session or enable inactive items in Settings."))
                        )
                        .listRowBackground(Color.clear)
                    }

                    ForEach(groups, id: \.title) { group in
                        Section {
                            if let committee = group.committee {
                                NavigationLink(value: Router.CommitteeRef(name: committee)) {
                                    CommitteeHeaderRow(
                                        committee: committee,
                                        waiting: group.waiting,
                                        roster: state.senates.first?.roster.first { $0.committee == committee }
                                    )
                                }
                            }
                            ForEach(group.sessions, id: \.sessionId) { line in
                                NavigationLink(value: line.sessionId) {
                                    SessionRow(line: line, shortName: group.committee != nil)
                                }
                            }
                        } header: {
                            if group.committee == nil {
                                Text(group.title)
                            }
                        }
                    }

                    if !conferences.isEmpty {
                        Section(String(localized: "Conferences")) {
                            ForEach(conferences, id: \.id) { conf in
                                NavigationLink(value: Router.ConferenceRef(id: conf.id)) {
                                    ConferenceRow(conference: conf)
                                }
                            }
                        }
                    }
                }
                .refreshable { store.refresh() }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "Committees"))
        .toolbar {
            if showsProfileButton {
                ToolbarItem(placement: .topBarLeading) { ProfileAvatarButton() }
            }
            ToolbarItem(placement: .primaryAction) {
                Button(String(localized: "New session"), systemImage: "plus") { spawning = true }
                    .disabled(!store.canControl || !store.online)
            }
        }
        .sheet(isPresented: $spawning) { NavigationStack { SpawnView() } }
    }
}

private struct CommitteeHeaderRow: View {
    let committee: String
    let waiting: UInt32
    let roster: RosterCommittee?

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: "person.3")
                .foregroundStyle(Color.accentColor)
                .frame(width: 20)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(committee).font(.headline)
                    if waiting > 0 { Tag(String(localized: "\(waiting) waiting"), tint: .orange) }
                }
                if let roster {
                    HStack(spacing: 6) {
                        if let chairName = roster.chairDisplayName {
                            Circle().fill(roster.chairLive ? .green : .gray).frame(width: 6, height: 6)
                            Text(String(localized: "Chair: \(chairName)"))
                        }
                        if roster.activeMembers > 0 {
                            Text("·")
                            Text(String(localized: "\(roster.activeMembers) active"))
                        }
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                }
            }
        }
    }
}

private struct ConferenceRow: View {
    let conference: ConferenceSummaryView

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: "bubble.left.and.bubble.right")
                .foregroundStyle(conference.state == "adjourned" ? Color.secondary : Color.accentColor)
                .frame(width: 20)
            VStack(alignment: .leading, spacing: 3) {
                Text(conference.topic).font(.headline).lineLimit(2)
                HStack(spacing: 6) {
                    Tag(conference.stateLabel, tint: conference.state == "adjourned" ? .gray : .blue)
                    Text(String(localized: "\(conference.seats.count) seats")).font(.caption).foregroundStyle(.secondary)
                    Spacer()
                    Text(conference.createdAt, style: .relative).font(.caption2).foregroundStyle(.secondary)
                }
            }
        }
    }
}

/// Committee detail: sessions on this committee, committee threads with quick
/// Archive/Close on stale threads, and members.
struct CommitteeDetailView: View {
    @Environment(CoreStore.self) private var store
    let committee: String

    @State private var threads: [CommitteeThread]?
    @State private var includeArchived = false
    @State private var loadingError: String?
    @State private var spawning = false
    @State private var showInfo = false

    private var group: SessionGroup? {
        store.state?.groups.first { $0.committee == committee }
    }

    private var roster: RosterCommittee? {
        store.state?.senates.first?.roster.first { $0.committee == committee }
    }

    private var shownSessions: [SessionLine] {
        let all = group?.sessions ?? []
        return store.showInactive ? all : all.filter(\.active)
    }

    var body: some View {
        List {
            if !shownSessions.isEmpty {
                Section(String(localized: "Sessions")) {
                    ForEach(shownSessions, id: \.sessionId) { line in
                        NavigationLink(value: line.sessionId) {
                            SessionRow(line: line, shortName: true)
                        }
                    }
                }
            }

            Section {
                if let threads {
                    if threads.isEmpty {
                        Text("No threads in this committee.").foregroundStyle(.secondary)
                    } else {
                        ForEach(threads, id: \.root) { thread in
                            NavigationLink(value: Router.ThreadRef(committee: committee, root: thread.root)) {
                                CommitteeThreadRow(thread: thread, committee: committee)
                            }
                            .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                                if thread.state != "archived" {
                                    Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) {
                                        Task { await closeThread(thread) }
                                    }
                                    .disabled(!store.canControl)
                                }
                            }
                            .contextMenu {
                                if thread.state != "archived" {
                                    Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) {
                                        Task { await closeThread(thread) }
                                    }
                                    .disabled(!store.canControl)
                                }
                            }
                        }
                    }
                } else if let loadingError {
                    Text(loadingError).foregroundStyle(.red)
                } else {
                    ProgressView()
                }
            } header: {
                HStack {
                    Text(String(localized: "Threads"))
                    Spacer()
                    Toggle(String(localized: "Archived"), isOn: $includeArchived)
                        .labelsHidden()
                        .controlSize(.mini)
                    Text(String(localized: "Archived"))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }

            if let roster, !roster.members.isEmpty {
                let members = store.showInactive ? roster.members : roster.members.filter(\.active)
                if !members.isEmpty {
                    Section(String(localized: "Members")) {
                        ForEach(members, id: \.senatorId) { member in
                            HStack(spacing: 8) {
                                Circle().fill(member.active ? .green : .gray).frame(width: 8, height: 8)
                                Text(member.displayName)
                                if member.senatorId == roster.chairId {
                                    Tag(String(localized: "Chair"), tint: .blue)
                                }
                                Spacer()
                                if let runtime = member.runtime {
                                    Text(runtime).font(.caption.monospaced()).foregroundStyle(.secondary)
                                }
                            }
                        }
                    }
                }
            }
        }
        .navigationTitle(committee)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                VStack(spacing: 1) {
                    Text(committee).font(.headline).lineLimit(1)
                    if let roster {
                        HStack(spacing: 4) {
                            if let chair = roster.chairDisplayName {
                                Text(chair).font(.caption2).foregroundStyle(.secondary)
                            }
                            if roster.activeMembers > 0 {
                                Text("·").font(.caption2).foregroundStyle(.secondary)
                                Text(String(localized: "\(roster.activeMembers) active")).font(.caption2).foregroundStyle(.secondary)
                            }
                        }
                    }
                }
            }
            ToolbarItemGroup(placement: .primaryAction) {
                if roster != nil {
                    Button(String(localized: "Info"), systemImage: "info.circle") { showInfo = true }
                        .popover(isPresented: $showInfo) {
                            CommitteeInfoPopover(committee: committee, roster: roster)
                                .presentationCompactAdaptation(.popover)
                        }
                }
                Button(String(localized: "New session"), systemImage: "plus") { spawning = true }
                    .disabled(!store.canControl || !store.online)
            }
        }
        .sheet(isPresented: $spawning) {
            NavigationStack { SpawnView(initialCommittee: committee) }
        }
        .task(id: "\(committee):\(includeArchived)") { await loadThreads() }
        .refreshable { await loadThreads() }
    }

    private func loadThreads() async {
        guard let core = store.core else { return }
        do {
            let page = try await core.committeeThreads(
                committee: committee,
                includeArchived: includeArchived,
                limit: 50,
                cursor: nil
            )
            threads = page.rows.sorted { $0.lastSeq > $1.lastSeq }
            loadingError = nil
        } catch {
            loadingError = store.describe(error)
        }
    }

    private func closeThread(_ thread: CommitteeThread) async {
        let ok = await store.control("close:\(committee):\(thread.root)") { core in
            try await core.close(committee: committee, thread: thread.root)
        }
        if ok { await loadThreads() }
    }
}

private struct CommitteeInfoPopover: View {
    let committee: String
    let roster: RosterCommittee?

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(committee).font(.headline)
            if let roster {
                if let chair = roster.chairDisplayName {
                    LabeledContent(String(localized: "Chair"), value: chair)
                }
                LabeledContent(String(localized: "Active members"), value: "\(roster.activeMembers)")
                LabeledContent(String(localized: "Pending"), value: "\(roster.pending)")
            }
        }
        .font(.subheadline)
        .padding()
        .frame(minWidth: 220)
    }
}

private struct CommitteeThreadRow: View {
    let thread: CommitteeThread
    let committee: String

    private var stateTint: Color {
        switch thread.state {
        case "archived": .gray
        case "suspended": .orange
        case "processing": .blue
        default: .green
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Text(MentionText.plain(thread.title, committee: committee))
                    .font(.headline)
                    .foregroundStyle(thread.state == "archived" ? .secondary : .primary)
                    .lineLimit(2)
            }
            HStack(spacing: 6) {
                Text("#\(thread.root)").font(.caption2.monospaced())
                Text("·")
                Text(MentionText.plain(thread.opener, committee: committee)).lineLimit(1)
                if let lastAt = thread.lastAt {
                    Spacer()
                    Text(lastAt, style: .relative)
                }
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            HStack(spacing: 6) {
                Tag(thread.state, tint: stateTint)
                if let escalated = thread.escalatedTo {
                    Tag(MentionText.plain(escalated, committee: committee), tint: .orange)
                } else if let waits = thread.waitsOn {
                    Tag(MentionText.plain(waits, committee: committee), tint: .purple)
                }
            }
        }
        .padding(.vertical, 2)
    }
}

/// Conference detail: compact header + info popover so the room messages fill
/// vertical height, plus bottom composer when in session.
struct ConferenceDetail: View {
    @Environment(CoreStore.self) private var store
    let id: String
    @State private var detail: ConferenceDetailView?
    @State private var text = ""
    @State private var showInfo = false

    var body: some View {
        List {
            if let detail {
                ForEach(detail.events, id: \.seq) { EventRow(event: $0, committee: detail.summary.id) }
                if let report = detail.summary.report {
                    Section(String(localized: "Report")) { Text(report.summary) }
                }
            } else {
                ProgressView()
            }
        }
        .listStyle(.plain)
        .safeAreaInset(edge: .bottom) {
            if detail?.summary.state == "adjourned" {
                Text(String(localized: "This conference is adjourned."))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 8)
                    .background(.bar)
            } else {
                Composer(text: $text, placeholder: String(localized: "Post"), canSend: store.canControl) {
                    let body = text
                    var posted: ConferenceDetailView?
                    let ok = await store.control("conference") { core in
                        posted = try await core.postConferenceMessage(id: id, body: body)
                    }
                    if ok {
                        text = ""
                        detail = posted ?? detail
                    }
                }
            }
        }
        .navigationTitle(detail?.summary.topic ?? "")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                VStack(spacing: 1) {
                    Text(detail?.summary.topic ?? id)
                        .font(.headline)
                        .lineLimit(1)
                    if let summary = detail?.summary {
                        HStack(spacing: 4) {
                            Tag(summary.stateLabel, tint: summary.state == "adjourned" ? .gray : .blue)
                            Text(String(localized: "\(summary.seats.count) seats"))
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
            }
            ToolbarItem(placement: .primaryAction) {
                Button(String(localized: "Info"), systemImage: "info.circle") { showInfo = true }
                    .disabled(detail == nil)
                    .popover(isPresented: $showInfo) {
                        if let summary = detail?.summary {
                            ConferenceInfoPopover(summary: summary)
                                .presentationCompactAdaptation(.popover)
                        }
                    }
            }
        }
        .task(id: id) { detail = try? await store.core?.conferenceDetail(id: id) }
        .refreshable { detail = try? await store.core?.conferenceDetail(id: id) }
    }
}

private struct ConferenceInfoPopover: View {
    let summary: ConferenceSummaryView

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(summary.topic).font(.headline)
            LabeledContent(String(localized: "ID"), value: summary.id)
                .font(.caption.monospaced())
            LabeledContent(String(localized: "Convener"), value: MentionText.plain(summary.convener, committee: nil))
            LabeledContent(String(localized: "Round"), value: "\(summary.round)")
            if !summary.seats.isEmpty {
                Divider()
                Text(String(localized: "Seats")).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                ForEach(summary.seats, id: \.target) { seat in
                    HStack {
                        Text(seat.target).font(.caption.weight(.medium))
                        Spacer()
                        Tag(seat.statusLabel, tint: seat.status == "seated" ? .green : .orange)
                    }
                }
            }
        }
        .font(.subheadline)
        .padding()
        .frame(minWidth: 260)
    }
}
