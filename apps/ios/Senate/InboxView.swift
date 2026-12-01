import SenateCore
import SwiftUI

/// Pure projection of `senate-app-core`'s canonical `InboxFeed` for iOS.
struct InboxSections {
    struct DocketItem: Identifiable {
        let senateTitle: String
        let entry: DocketEntry
        var id: String { "\(entry.committee):\(entry.seq)" }
    }

    let approvals: [ApprovalRequest]
    let prompts: [HostedSession]
    let deskThreads: [InboxThread]
    let docketItems: [DocketItem]
    let waitingThreads: [InboxThread]
    let commissions: [CommissionThread]

    let allCount: Int
    let approvalsCount: Int
    let threadsCount: Int
    let commissionsCount: Int

    var isApprovalsEmpty: Bool {
        approvals.isEmpty && prompts.isEmpty && deskThreads.isEmpty && docketItems.isEmpty
    }

    var isAllEmpty: Bool {
        isApprovalsEmpty && waitingThreads.isEmpty && commissions.isEmpty
    }

    static func build(state: AppState, filter: Router.InboxFilter) -> InboxSections {
        let feed = state.inboxFeed
        let coreFilter: InboxFilter = switch filter {
        case .all: .all
        case .approvals: .approvals
        case .threads: .threads
        case .commissions: .commissions
        }
        let items = filterInboxItems(feed: feed, filter: coreFilter)

        var approvals: [ApprovalRequest] = []
        var prompts: [HostedSession] = []
        var deskThreads: [InboxThread] = []
        var docketItems: [DocketItem] = []
        var waitingThreads: [InboxThread] = []
        var commissions: [CommissionThread] = []

        for item in items {
            switch item.payload {
            case let .prompt(session): prompts.append(session)
            case let .approval(approval): approvals.append(approval)
            case let .deskThread(thread): deskThreads.append(thread)
            case let .docket(senateTitle, entry):
                docketItems.append(DocketItem(senateTitle: senateTitle, entry: entry))
            case let .waitingThread(thread): waitingThreads.append(thread)
            case let .commission(commission): commissions.append(commission)
            }
        }

        return InboxSections(
            approvals: approvals,
            prompts: prompts,
            deskThreads: deskThreads,
            docketItems: docketItems,
            waitingThreads: waitingThreads,
            commissions: commissions,
            allCount: Int(feed.counts.all),
            approvalsCount: Int(feed.counts.approvals),
            threadsCount: Int(feed.counts.threads),
            commissionsCount: Int(feed.counts.commissions)
        )
    }
}

/// Merged Inbox: Approvals & Prompts (including Speaker Desk/Docket),
/// Waiting Threads, and My Commissions with in-page filter pills and deduplication.
struct InboxView: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    var showsProfileButton = true

    var body: some View {
        @Bindable var router = router
        Group {
            if let state = store.state, state.online {
                let sections = InboxSections.build(state: state, filter: router.inboxFilter)
                List {
                    Section {
                        InboxFilterBar(
                            selection: $router.inboxFilter,
                            sections: sections
                        )
                        .listRowInsets(EdgeInsets(top: 6, leading: 16, bottom: 6, trailing: 16))
                        .listRowBackground(Color.clear)
                        .listRowSeparator(.hidden)
                    }

                    if !sections.isApprovalsEmpty {
                        Section(String(localized: "Approvals & Prompts")) {
                            ForEach(sections.prompts, id: \.sessionId) { PromptRow(session: $0) }
                            ForEach(sections.approvals, id: \.id) { ApprovalRow(approval: $0) }
                            ForEach(sections.deskThreads, id: \.inboxKey) { thread in
                                NavigationLink(value: Router.ThreadRef(committee: thread.committee, root: thread.root)) {
                                    InboxRow(thread: thread)
                                }
                                .inboxThreadActions(thread: thread, store: store)
                            }
                            ForEach(sections.docketItems) { item in
                                NavigationLink(value: Router.DeskRef(committee: item.entry.committee, seq: item.entry.seq)) {
                                    DocketRow(item: item.entry, senateTitle: item.senateTitle)
                                }
                            }
                        }
                    }

                    if !sections.waitingThreads.isEmpty {
                        Section(String(localized: "Waiting Threads")) {
                            ForEach(sections.waitingThreads, id: \.inboxKey) { thread in
                                NavigationLink(value: Router.ThreadRef(committee: thread.committee, root: thread.root)) {
                                    InboxRow(thread: thread)
                                }
                                .inboxThreadActions(thread: thread, store: store)
                            }
                        }
                    }

                    if !sections.commissions.isEmpty {
                        Section(String(localized: "My Commissions")) {
                            ForEach(sections.commissions, id: \.commissionKey) { commission in
                                NavigationLink(value: Router.ThreadRef(committee: commission.committee, root: commission.root)) {
                                    CommissionRow(commission: commission)
                                }
                                .commissionActions(commission: commission, store: store)
                            }
                        }
                    }

                    if sections.isAllEmpty {
                        Section {
                            ContentUnavailableView(
                                emptyTitle(for: router.inboxFilter),
                                systemImage: emptySymbol(for: router.inboxFilter)
                            )
                            .listRowBackground(Color.clear)
                        }
                    }
                }
                .refreshable { store.refresh() }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "Inbox"))
        .toolbar {
            if showsProfileButton {
                ToolbarItem(placement: .topBarLeading) { ProfileAvatarButton() }
            }
        }
    }

    private func emptyTitle(for filter: Router.InboxFilter) -> String {
        switch filter {
        case .all: String(localized: "Nothing waits for you.")
        case .approvals: String(localized: "No approval waits.")
        case .threads: String(localized: "No threads waiting.")
        case .commissions: String(localized: "No commissioned work.")
        }
    }

    private func emptySymbol(for filter: Router.InboxFilter) -> String {
        switch filter {
        case .all: "tray"
        case .approvals: "checkmark.shield"
        case .threads: "bubble.left.and.bubble.right"
        case .commissions: "briefcase"
        }
    }
}

private struct InboxFilterBar: View {
    @Binding var selection: Router.InboxFilter
    let sections: InboxSections

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                pill(.all, title: String(localized: "All"), count: sections.allCount > 0 ? sections.allCount : nil)
                pill(.approvals, title: String(localized: "Approvals"), count: sections.approvalsCount)
                pill(.threads, title: String(localized: "Threads"), count: sections.threadsCount)
                pill(.commissions, title: String(localized: "Commissions"), count: sections.commissionsCount)
            }
        }
    }

    private func pill(_ filter: Router.InboxFilter, title: String, count: Int?) -> some View {
        let active = selection == filter
        return Button {
            selection = filter
        } label: {
            HStack(spacing: 5) {
                Text(title)
                if let count, count > 0 {
                    Text("\(count)")
                        .font(.caption2.weight(.semibold))
                        .padding(.horizontal, 5)
                        .padding(.vertical, 1)
                        .background(active ? Color.white.opacity(0.24) : Color.secondary.opacity(0.2), in: .capsule)
                }
            }
            .font(.subheadline.weight(active ? .semibold : .regular))
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .background(active ? Color.accentColor : Color.secondary.opacity(0.14), in: .capsule)
            .foregroundStyle(active ? .white : .primary)
        }
        .buttonStyle(.plain)
    }
}

private extension InboxThread {
    var inboxKey: String { "\(committee):\(root)" }
}

private extension CommissionThread {
    var commissionKey: String { "\(committee):\(root)" }
}

private extension View {
    func inboxThreadActions(thread: InboxThread, store: CoreStore) -> some View {
        let key = "\(thread.committee):\(thread.root)"
        return self
            .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) {
                    Task {
                        await store.control("close:\(key)") {
                            try await $0.close(committee: thread.committee, thread: thread.root)
                        }
                    }
                }
                .disabled(!store.canControl)

                if thread.awaitingAcceptance {
                    Button(String(localized: "Accept"), systemImage: "checkmark.seal") {
                        Task {
                            await store.control("accept:\(key)") {
                                try await $0.accept(committee: thread.committee, thread: thread.root)
                            }
                        }
                    }
                    .tint(.green)
                    .disabled(!store.canControl)
                } else if thread.takeover == nil {
                    Button(String(localized: "Take"), systemImage: "hand.raised") {
                        Task {
                            await store.control("take:\(key)") {
                                try await $0.take(committee: thread.committee, thread: thread.root)
                            }
                        }
                    }
                    .tint(.blue)
                    .disabled(!store.canControl)
                }
            }
            .contextMenu {
                if thread.awaitingAcceptance {
                    Button(String(localized: "Accept"), systemImage: "checkmark.seal") {
                        Task {
                            await store.control("accept:\(key)") {
                                try await $0.accept(committee: thread.committee, thread: thread.root)
                            }
                        }
                    }
                    .disabled(!store.canControl)
                }
                if thread.takeover == nil {
                    Button(String(localized: "Take"), systemImage: "hand.raised") {
                        Task {
                            await store.control("take:\(key)") {
                                try await $0.take(committee: thread.committee, thread: thread.root)
                            }
                        }
                    }
                    .disabled(!store.canControl)
                }
                Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) {
                    Task {
                        await store.control("close:\(key)") {
                            try await $0.close(committee: thread.committee, thread: thread.root)
                        }
                    }
                }
                .disabled(!store.canControl)
            }
    }

    func commissionActions(commission: CommissionThread, store: CoreStore) -> some View {
        let key = "\(commission.committee):\(commission.root)"
        return self
            .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) {
                    Task {
                        await store.control("close:\(key)") {
                            try await $0.close(committee: commission.committee, thread: commission.root)
                        }
                    }
                }
                .disabled(!store.canControl)

                if commission.awaitingAcceptance {
                    Button(String(localized: "Accept"), systemImage: "checkmark.seal") {
                        Task {
                            await store.control("accept:\(key)") {
                                try await $0.accept(committee: commission.committee, thread: commission.root)
                            }
                        }
                    }
                    .tint(.green)
                    .disabled(!store.canControl)
                }
            }
            .contextMenu {
                if commission.awaitingAcceptance {
                    Button(String(localized: "Accept"), systemImage: "checkmark.seal") {
                        Task {
                            await store.control("accept:\(key)") {
                                try await $0.accept(committee: commission.committee, thread: commission.root)
                            }
                        }
                    }
                    .disabled(!store.canControl)
                }
                Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) {
                    Task {
                        await store.control("close:\(key)") {
                            try await $0.close(committee: commission.committee, thread: commission.root)
                        }
                    }
                }
                .disabled(!store.canControl)
            }
    }
}

struct InboxRow: View {
    let thread: InboxThread

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                if thread.unread {
                    Circle().fill(.tint).frame(width: 8, height: 8).accessibilityLabel(String(localized: "Unread"))
                }
                Text(MentionText.plain(thread.title, committee: thread.committee))
                    .font(.headline)
                    .lineLimit(2)
            }
            HStack(spacing: 6) {
                Text(thread.kindLabel)
                Text("·")
                Text(MentionText.plain(thread.from, committee: thread.committee)).lineLimit(1)
                Spacer()
                Text(thread.since, style: .relative)
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            if let line = thread.newsLine ?? thread.reason {
                Text(MentionText.plain(line, committee: thread.committee))
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
            HStack(spacing: 6) {
                Text(thread.committee).font(.caption2.monospaced())
                if thread.escalated { Tag(String(localized: "escalated"), tint: .orange) }
                if thread.toDecide { Tag(String(localized: "to decide"), tint: .purple) }
                if thread.awaitingAcceptance { Tag(String(localized: "to accept"), tint: .orange) }
                Tag(thread.stateLabel, tint: .gray)
            }
        }
        .padding(.vertical, 2)
    }
}

struct CommissionRow: View {
    let commission: CommissionThread

    private var bucketTint: Color {
        switch commission.bucket {
        case "blocked", "pending_acceptance": .orange
        case "completed_unread": .blue
        default: .gray
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                if commission.unread {
                    Circle().fill(.tint).frame(width: 8, height: 8).accessibilityLabel(String(localized: "Unread"))
                }
                Text(MentionText.plain(commission.title, committee: commission.committee))
                    .font(.headline)
                    .lineLimit(2)
            }
            if let line = commission.summaryLine ?? commission.originLabel {
                Text(MentionText.plain(line, committee: commission.committee))
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
            }
            HStack(spacing: 6) {
                Text(commission.committee).font(.caption2.monospaced())
                Tag(commission.bucketLabel, tint: bucketTint)
                if let phase = commission.phase { Tag(phase, tint: .blue) }
                if commission.awaitingAcceptance { Tag(String(localized: "to accept"), tint: .orange) }
                Spacer()
                Text(commission.since, style: .relative).font(.caption2).foregroundStyle(.secondary)
            }
        }
        .padding(.vertical, 2)
    }
}

struct Tag: View {
    let text: String
    let tint: Color

    init(_ text: String, tint: Color) {
        self.text = text
        self.tint = tint
    }

    var body: some View {
        Text(text)
            .font(.caption2.weight(.medium))
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(tint.opacity(0.15), in: .capsule)
            .foregroundStyle(tint)
    }
}

/// A Codex approval: allow or deny, after Face ID.
struct ApprovalRow: View {
    @Environment(CoreStore.self) private var store
    let approval: ApprovalRequest

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(approval.summary).font(.headline)
            if let command = approval.command {
                Text(command).font(.footnote.monospaced()).lineLimit(4)
                    .padding(6).background(.quaternary, in: .rect(cornerRadius: 6))
            }
            if let cwd = approval.cwd { Text(cwd).font(.caption.monospaced()).foregroundStyle(.secondary) }
            if let reason = approval.reason { Text(reason).font(.subheadline) }
            HStack {
                SpeakerButton(String(localized: "Allow"), systemImage: "checkmark", key: approval.id,
                              reason: String(localized: "Allow \(approval.summary)")) { core in
                    try await core.approve(id: approval.id, decision: .allow, userVerified: true)
                }
                .buttonStyle(.borderedProminent)
                SpeakerButton(String(localized: "Deny"), systemImage: "xmark", key: approval.id,
                              reason: String(localized: "Deny \(approval.summary)")) { core in
                    try await core.approve(id: approval.id, decision: .deny, userVerified: true)
                }
                .buttonStyle(.bordered)
            }
        }
        .padding(.vertical, 4)
    }
}

/// A permission prompt in a hosted terminal, answered as the person would
/// at the terminal.
struct PromptRow: View {
    @Environment(CoreStore.self) private var store
    let session: HostedSession

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(session.displayName).font(.headline)
            Text(session.promptTool.map { String(localized: "Asks to run \($0)") } ?? String(localized: "Asks for permission"))
                .font(.subheadline)
            if let since = session.promptSince {
                Text(since, style: .relative).font(.caption).foregroundStyle(.secondary)
            }
            if session.promptAnswerable {
                HStack {
                    ForEach([(ApprovalDecision.allow, String(localized: "Allow once")),
                             (.allowForSession, String(localized: "Always")),
                             (.deny, String(localized: "Deny"))], id: \.1) { decision, title in
                        SpeakerButton(title, key: session.sessionId,
                                      reason: String(localized: "\(title) for \(session.displayName)")) { core in
                            try await core.approveSession(label: session.label, decision: decision, userVerified: true)
                        }
                        .buttonStyle(.bordered)
                    }
                }
            } else {
                Text("Attach on Mac to answer this prompt.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }
}

/// A Speaker-level act's button: shown disabled, with why, without the
/// Speaker grant; asks for Face ID or Touch ID when tapped.
struct SpeakerButton: View {
    @Environment(CoreStore.self) private var store
    let title: String
    let systemImage: String?
    let key: String
    let reason: String
    let action: (any AppCoreProtocol) async throws -> Void

    init(_ title: String, systemImage: String? = nil, key: String, reason: String,
         action: @escaping (any AppCoreProtocol) async throws -> Void) {
        self.title = title
        self.systemImage = systemImage
        self.key = key
        self.reason = reason
        self.action = action
    }

    var body: some View {
        Button {
            Task { await store.speaker(key, reason: reason, action) }
        } label: {
            HStack(spacing: 4) {
                if let systemImage { Image(systemName: systemImage) }
                Text(title)
                if !store.canSpeak { Image(systemName: "lock.fill").font(.caption2) }
            }
        }
        .disabled(store.busy.contains(key))
        .accessibilityHint(store.canSpeak
            ? String(localized: "Asks for Face ID or Touch ID")
            : String(localized: "This device has no Speaker grant"))
    }
}

/// `[desk].unsafe_ignore_execution_auth`: a Speaker-level switch.
struct UnsafeModeToggle: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        let on = store.state?.unsafeIgnoreExecutionAuth ?? false
        Toggle(isOn: Binding(get: { on }, set: { enabled in
            Task {
                await store.speaker("unsafe", reason: enabled
                    ? String(localized: "Let agents run without execution authorization")
                    : String(localized: "Require execution authorization again")) { core in
                    _ = try await core.setUnsafeIgnoreExecutionAuth(enabled: enabled, userVerified: true)
                }
            }
        })) {
            VStack(alignment: .leading) {
                Text("Ignore execution authorization")
                Text("Agents act without a granted authorization. Speaker only.")
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
        .disabled(!store.canSpeak)
    }
}
