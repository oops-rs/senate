import SenateCore
import SwiftUI

/// What waits for the person: threads in their inbox, newest first, with
/// the approvals and permission prompts above them.
struct InboxView: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router

    var body: some View {
        @Bindable var router = router
        Group {
            if let state = store.state, state.online {
                List {
                    if !state.approvals.isEmpty {
                        Section(String(localized: "Approvals")) {
                            ForEach(state.approvals, id: \.id) { ApprovalRow(approval: $0) }
                        }
                    }
                    let prompts = state.sessions.filter { $0.promptAnswerable }
                    if !prompts.isEmpty {
                        Section(String(localized: "Waiting at a prompt")) {
                            ForEach(prompts, id: \.sessionId) { PromptRow(session: $0) }
                        }
                    }
                    Section {
                        if state.inbox.isEmpty {
                            Text("Nothing waits for you.").foregroundStyle(.secondary)
                        }
                        ForEach(state.inbox, id: \.root) { thread in
                            NavigationLink(value: Router.ThreadRef(committee: thread.committee, root: thread.root)) {
                                InboxRow(thread: thread)
                            }
                        }
                    }
                }
                .refreshable { store.refresh() }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "Inbox"))
        .navigationDestination(for: Router.ThreadRef.self) { ThreadDetailView(ref: $0) }
        .navigationDestination(item: $router.thread) { ThreadDetailView(ref: $0) }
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
                Text(thread.title).font(.headline).lineLimit(2)
            }
            HStack(spacing: 6) {
                Text(thread.kindLabel)
                Text("·")
                Text(thread.from).lineLimit(1)
                Spacer()
                Text(thread.since, style: .relative)
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            if let line = thread.newsLine ?? thread.reason {
                Text(line).font(.subheadline).foregroundStyle(.secondary).lineLimit(2)
            }
            HStack(spacing: 6) {
                Text(thread.committee).font(.caption2.monospaced())
                if thread.escalated { Tag(String(localized: "escalated"), tint: .orange) }
                if thread.toDecide { Tag(String(localized: "to decide"), tint: .purple) }
                Tag(thread.stateLabel, tint: .gray)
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

/// Every approval waiting, on its own (the sidebar's section).
struct ApprovalsView: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        Group {
            if let state = store.state, state.online {
                List {
                    if state.approvals.isEmpty && !state.sessions.contains(where: \.promptAnswerable) {
                        Text("No approval waits.").foregroundStyle(.secondary)
                    }
                    ForEach(state.approvals, id: \.id) { ApprovalRow(approval: $0) }
                    ForEach(state.sessions.filter(\.promptAnswerable), id: \.sessionId) { PromptRow(session: $0) }
                    Section {
                        UnsafeModeToggle()
                    }
                }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "Approvals"))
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
