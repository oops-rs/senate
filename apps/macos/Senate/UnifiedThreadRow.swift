import SwiftUI
import SenateCore

struct UnifiedThreadRow: View {
    let store: CoreStore
    let item: UnifiedThread
    @State private var hovered = false

    private var badgeColor: Color {
        switch item.state {
        case .needsAction: Theme.attention
        case .done: Theme.primary
        case .inProgress: Theme.onSurfaceVariant
        }
    }

    private var symbol: String {
        switch item.state {
        case .needsAction: item.needsAuthorization ? "hand.raised" : "exclamationmark.circle"
        case .done: "checkmark.circle"
        case .inProgress: "arrow.triangle.2.circlepath"
        }
    }

    private var spokenDetail: String {
        let detail = item.summary ?? item.originLabel
        return [
            item.statusLabel,
            detail.map { Mentions.shared.plain($0, committee: item.committee) },
            item.committee,
            item.since.formatted(.relative(presentation: .named)),
            item.unread ? L("a11y.unread") : nil,
        ].compactMap { $0 }.joined(separator: ", ")
    }

    private func open() {
        if let entry = item.docket {
            store.place = .desk(entry)
        } else if let root = item.rootSeq {
            store.openThread(committee: item.committee, root: root)
        }
    }

    var body: some View {
        let root = item.rootSeq
        let busy = root.map { store.isBusy("\(item.committee):\($0)") } ?? false
        HStack(alignment: .top, spacing: Theme.Space.m) {
            Button {
                open()
            } label: {
                HStack(alignment: .top, spacing: Theme.Space.m) {
                    Image(systemName: symbol)
                        .font(.system(size: 14))
                        .foregroundStyle(badgeColor)
                        .frame(width: 20, height: 20)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 4) {
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            if let label = item.statusLabel {
                                Text(verbatim: label)
                                    .font(Theme.Fonts.meta.weight(.medium))
                                    .foregroundStyle(badgeColor)
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 1)
                                    .background(badgeColor.opacity(0.12), in: Capsule())
                            }
                            if let phase = item.phase {
                                Text(verbatim: phase)
                                    .font(Theme.Fonts.meta)
                                    .foregroundStyle(Theme.onSurfaceVariant)
                                    .padding(.horizontal, 6)
                                    .padding(.vertical, 1)
                                    .background(Theme.containerHigh, in: Capsule())
                            }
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
                        if let summary = item.summary ?? item.originLabel {
                            MentionText(summary)
                                .font(Theme.Fonts.row)
                                .foregroundStyle(Theme.onSurfaceVariant)
                                .lineLimit(2)
                                .multilineTextAlignment(.leading)
                        }
                        if !item.artifacts.isEmpty || item.nextOwner != nil {
                            HStack(spacing: 6) {
                                if let nextOwner = item.nextOwner {
                                    Text(verbatim: L("thread.next_owner") + ": " + Mentions.shared.plain(nextOwner, committee: item.committee))
                                        .font(Theme.Fonts.meta)
                                        .foregroundStyle(Theme.onSurfaceVariant)
                                }
                                ForEach(item.artifacts, id: \.self) { artifact in
                                    Text(verbatim: "\(artifact.label): \(artifact.value)")
                                        .font(Theme.Fonts.code)
                                        .foregroundStyle(Theme.onSurfaceVariant)
                                        .padding(.horizontal, 5)
                                        .padding(.vertical, 1)
                                        .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 4))
                                }
                            }
                            .lineLimit(1)
                        }
                        if let downstream = item.linkedDownstream {
                            let phase = downstream.phase.map { " · \($0)" } ?? ""
                            let steps = downstream.stepsTotal > 0 ? " · \(downstream.stepsDone)/\(downstream.stepsTotal)" : ""
                            Button {
                                store.openThread(committee: downstream.committee, root: downstream.root)
                            } label: {
                                Text(verbatim: L("thread.downstream") + ": \(downstream.committee) #\(downstream.root) · \(downstream.stateLabel)\(phase)\(steps)")
                                    .font(Theme.Fonts.meta)
                                    .foregroundStyle(Theme.primary)
                            }
                            .buttonStyle(.plain)
                        }
                        if let origin = item.originLabel, item.summary != nil {
                            Text(verbatim: origin)
                                .font(Theme.Fonts.meta)
                                .foregroundStyle(Theme.onSurfaceVariant)
                        }
                    }
                    Spacer(minLength: Theme.Space.m)
                    HStack(spacing: 6) {
                        Text(verbatim: item.committee)
                        if let seq = root ?? item.docket?.seq {
                            Text(verbatim: "#\(seq)")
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
            .accessibilityElement(children: .ignore)
            .accessibilityAddTraits(.isButton)
            .accessibilityLabel(Mentions.shared.plain(item.title, committee: item.committee))
            .accessibilityValue(spokenDetail)
            .accessibilityIdentifier(item.docket.map { "desk-open-\($0.id)" } ?? item.id)

            if let root, let seen = item.updated {
                quickActions(root: root, seen: seen, busy: busy)
            }
        }
        .padding(.horizontal, Theme.Space.m)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            hovered ? Theme.container : .clear,
            in: RoundedRectangle(cornerRadius: Theme.Radius.card)
        )
        .onHover { hovered = $0 }
        .contextMenu {
            if let root {
                if item.docket != nil {
                    Button(L("approvals.open_thread")) { store.openThread(committee: item.committee, root: root) }
                }
                if let seen = item.updated {
                    if item.awaitingAcceptance {
                        Button(L("commissions.accept_close")) { accept(root) }
                            .disabled(busy || !store.state.online)
                    }
                    if item.unread {
                        Button(L("inbox.done")) { markRead(root, seen: seen) }
                            .disabled(busy || !store.state.online)
                    }
                    if item.canTake {
                        Button(L("inbox.take")) { Task { await store.take(committee: item.committee, root: root) } }
                            .disabled(busy || !store.state.online)
                    }
                    Button(L("inbox.archive"), role: .destructive) { close(root) }
                        .disabled(busy || !store.state.online)
                }
            }
        }
    }

    private func quickActions(root: UInt64, seen: UInt64, busy: Bool) -> some View {
        HStack(spacing: Theme.Space.xs) {
            if item.awaitingAcceptance && item.needsMe {
                Button(L("commissions.accept_close")) { accept(root) }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
            } else if item.unread {
                Button { markRead(root, seen: seen) } label: {
                    Label(L("inbox.done"), systemImage: "checkmark.circle")
                }
                .buttonStyle(.pill)
                .controlSize(.small)
                .help(L("inbox.done_help"))
            }
            if hovered || busy {
                Button { close(root) } label: {
                    Image(systemName: "archivebox")
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(L("inbox.archive_help"))
                .accessibilityLabel(L("inbox.archive"))
            }
        }
        .disabled(busy || !store.state.online)
    }

    private func accept(_ root: UInt64) {
        Task { await store.accept(committee: item.committee, root: root) }
    }

    private func markRead(_ root: UInt64, seen: UInt64) {
        Task { await store.markRead(committee: item.committee, root: root, seen: seen) }
    }

    private func close(_ root: UInt64) {
        Task { await store.close(committee: item.committee, root: root) }
    }
}
