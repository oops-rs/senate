import SwiftUI
import SenateCore

struct UnifiedThreadRow: View {
    let store: CoreStore
    let item: UnifiedThread
    let isBusy: Bool
    let isOnline: Bool
    @State private var hovered = false

    private var statusColor: Color {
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

    private var detail: String {
        let owner = item.nextOwner.map { "\(L("thread.next_owner")) \($0)" }
        return [
            item.summary ?? item.originLabel,
            item.phase,
            owner,
        ].compactMap { $0 }.joined(separator: " · ")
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
        let title = Mentions.shared.plain(item.title, committee: item.committee)
        let summary = Mentions.shared.plain(detail, committee: item.committee)
        VStack(alignment: .leading, spacing: 2) {
            Button(action: open) {
                HStack(spacing: 6) {
                    Image(systemName: symbol)
                        .font(.system(size: 14))
                        .foregroundStyle(statusColor)
                        .frame(width: 16)
                    if item.unread {
                        Circle()
                            .fill(Theme.primary)
                            .frame(width: 6, height: 6)
                    }
                    Text(verbatim: title)
                        .font(Theme.Fonts.text.weight(item.unread ? .semibold : .medium))
                        .lineLimit(1)
                    Chip(text: item.committee)
                        .help(item.committee)
                    if let status = item.statusLabel ?? item.phase, !status.isEmpty {
                        Chip(text: status)
                            .help(status)
                    }
                    Spacer(minLength: 0)
                    HStack(spacing: 4) {
                        if let seq = root ?? item.docket?.seq {
                            Text(verbatim: "#\(seq)").fixedSize()
                            Text(verbatim: "·").accessibilityHidden(true)
                        }
                        Ago(date: item.since).fixedSize()
                    }
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityElement(children: .ignore)
            .accessibilityAddTraits(.isButton)
            .accessibilityLabel(title)
            .accessibilityValue([
                item.statusLabel,
                summary.isEmpty ? nil : summary,
                item.committee,
                item.since.formatted(.relative(presentation: .named)),
                item.unread ? L("a11y.unread") : nil,
            ].compactMap { $0 }.joined(separator: ", "))
            .accessibilityIdentifier(item.docket.map { "desk-open-\($0.id)" } ?? item.id)

            HStack(spacing: 6) {
                Text(verbatim: summary)
                    .font(Theme.Fonts.row)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, minHeight: 22, alignment: .leading)
                    .contentShape(Rectangle())
                    .onTapGesture(perform: open)
                    .accessibilityHidden(true)
                if let root, let seen = item.updated {
                    quickActions(root: root, seen: seen)
                }
            }
            .padding(.leading, 22)
        }
        .onHover { hovered = $0 }
        .contextMenu {
            if let downstream = item.linkedDownstream {
                Button("\(L("thread.downstream")) · \(downstream.committee) #\(downstream.root)") {
                    store.openThread(committee: downstream.committee, root: downstream.root)
                }
            }
            if let root {
                if item.docket != nil {
                    Button(L("approvals.open_thread")) { store.openThread(committee: item.committee, root: root) }
                }
                if let seen = item.updated {
                    if item.awaitingAcceptance {
                        Button(L("commissions.accept_close")) { accept(root) }
                            .disabled(isBusy || !isOnline)
                    }
                    if item.unread {
                        Button(L("inbox.done")) { markRead(root, seen: seen) }
                            .disabled(isBusy || !isOnline)
                    }
                    if item.canTake {
                        Button(L("inbox.take")) { Task { await store.take(committee: item.committee, root: root) } }
                            .disabled(isBusy || !isOnline)
                    }
                    Button(L("inbox.archive"), role: .destructive) { close(root) }
                        .disabled(isBusy || !isOnline)
                }
            }
        }
    }

    private func quickActions(root: UInt64, seen: UInt64) -> some View {
        HStack(spacing: Theme.Space.xs) {
            if item.awaitingAcceptance && item.needsMe {
                Button(L("commissions.accept_close")) { accept(root) }
                    .buttonStyle(.borderedProminent)
                    .buttonBorderShape(.capsule)
                    .controlSize(.small)
            } else if item.unread && hovered {
                Button { markRead(root, seen: seen) } label: {
                    Image(systemName: "checkmark.circle")
                        .frame(width: 22, height: 22)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                .accessibilityLabel(L("inbox.done"))
                .help(L("inbox.done_help"))
            }
            if hovered || isBusy {
                Button { close(root) } label: {
                    Image(systemName: "archivebox")
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .frame(width: 22, height: 22)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(L("inbox.archive_help"))
                .accessibilityLabel(L("inbox.archive"))
            }
        }
        .disabled(isBusy || !isOnline)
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
