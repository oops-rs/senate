import SwiftUI
import SenateCore

struct UnifiedThreadRow: View {
    let store: CoreStore
    let item: UnifiedThread
    let isBusy: Bool
    let isOnline: Bool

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

    /// Where and what, in plain secondary text: `refund-v2 · #57 · request`.
    static func meta(committee: String, seq: UInt64?, status: String?) -> String {
        [committee, seq.map { "#\($0)" }, status]
            .compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · ")
    }

    /// In three lines, as Mail's rows are: what it is and when; where, its
    /// number and state; what was last said, with Accept & Close when it
    /// waits on that. Mark Done, Take and Archive are in the context menu.
    var body: some View {
        let root = item.rootSeq
        let title = Mentions.shared.plain(item.title, committee: item.committee)
        let summary = Mentions.shared.plain(detail, committee: item.committee)
        let status = item.statusLabel ?? item.phase
        let meta = Self.meta(committee: item.committee, seq: root ?? item.docket?.seq, status: status)
        VStack(alignment: .leading, spacing: 3) {
            Button(action: open) {
                VStack(alignment: .leading, spacing: 3) {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Image(systemName: symbol)
                            .font(.system(size: 13))
                            .foregroundStyle(statusColor)
                            .frame(width: 16)
                        Text(verbatim: title)
                            .font(Theme.Fonts.text.weight(item.unread ? .semibold : .medium))
                            .foregroundStyle(Theme.onSurface)
                            .lineLimit(1)
                        if item.unread {
                            Circle()
                                .fill(Theme.primary)
                                .frame(width: 7, height: 7)
                                .alignmentGuide(.firstTextBaseline) { $0[.bottom] - 1 }
                        }
                        Spacer(minLength: Theme.Space.s)
                        Ago(date: item.since)
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(.secondary)
                            .fixedSize()
                    }
                    Text(verbatim: meta)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .padding(.leading, 22)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityElement(children: .ignore)
            .accessibilityAddTraits(.isButton)
            .accessibilityLabel(title)
            .accessibilityValue([
                status,
                summary.isEmpty ? nil : summary,
                item.committee,
                item.since.formatted(.relative(presentation: .named)),
                item.unread ? L("a11y.unread") : nil,
            ].compactMap { $0 }.joined(separator: ", "))
            .accessibilityIdentifier(item.docket.map { "desk-open-\($0.id)" } ?? item.id)

            HStack(alignment: .center, spacing: 6) {
                Text(verbatim: summary)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.tertiary)
                    .lineLimit(1)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .contentShape(Rectangle())
                    .onTapGesture(perform: open)
                    .accessibilityHidden(true)
                if let root, item.awaitingAcceptance && item.needsMe {
                    Button(L("commissions.accept_close")) { accept(root) }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                        .fixedSize()
                        .disabled(isBusy || !isOnline)
                }
                if isBusy { ProgressView().controlSize(.mini) }
            }
            .padding(.leading, 22)
        }
        .contentShape(Rectangle())
        .contextMenu {
            if let root, let seen = item.updated {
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
            }
            if item.docket != nil, let root {
                Button(L("approvals.open_thread")) { store.openThread(committee: item.committee, root: root) }
            }
            if let downstream = item.linkedDownstream {
                Button("\(L("thread.downstream")) · \(downstream.committee) #\(downstream.root)") {
                    store.openThread(committee: downstream.committee, root: downstream.root)
                }
            }
            if let root, item.updated != nil {
                Divider()
                Button(L("inbox.archive"), role: .destructive) { close(root) }
                    .disabled(isBusy || !isOnline)
            }
        }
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
