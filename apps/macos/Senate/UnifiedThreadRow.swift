import SwiftUI
import SenateCore

struct UnifiedThreadRow: View {
    let store: CoreStore
    let item: UnifiedThread
    let isBusy: Bool
    let isOnline: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// Counts what is newly said on an open thread: its arrows turn once each.
    @State private var turns = 0

    private var statusColor: Color {
        switch item.state {
        case .needsAction: Theme.attention
        case .done: Theme.primary
        case .inProgress, .quiet: Theme.onSurfaceVariant
        }
    }

    private var symbol: String {
        switch item.state {
        case .needsAction: item.needsAuthorization ? "hand.raised" : "exclamationmark.circle"
        case .done: "checkmark.circle"
        case .inProgress: "arrow.triangle.2.circlepath"
        case .quiet: "moon.zzz"
        }
    }

    private var detail: String {
        let owner = item.nextOwner.map { "\(L("thread.next_owner")) \($0)" }
        return [
            item.summary ?? item.originLabel,
            item.phase,
            owner,
            Self.artifactsLine(item.artifacts),
            item.linkedDownstream.map { "↳ \($0.committee) #\($0.root) \($0.phase ?? $0.stateLabel)" },
        ].compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · ")
    }

    /// The first artifact and how many more: `commit 1a2b3c4 +2`.
    static func artifactsLine(_ artifacts: [ArtifactItem]) -> String? {
        guard let first = artifacts.first else { return nil }
        let more = artifacts.count > 1 ? " +\(artifacts.count - 1)" : ""
        return "\(first.label) \(first.value)\(more)"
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

    /// In three lines, as Mail's rows are: what it is; where, its number
    /// and state; what was last said, with how long ago at its end. Calm
    /// until hovered: then Accept & Close, when it waits on that, as an
    /// icon at the row's trailing edge. Mark Done, Take and Archive are in
    /// the context menu.
    var body: some View {
        let root = item.rootSeq
        let title = Mentions.shared.plain(item.title, committee: item.committee)
        let summary = Mentions.shared.plain(detail, committee: item.committee)
        let status = item.state == .quiet ? L("inbox.section.quiet.title") : item.statusLabel ?? item.phase
        let meta = Self.meta(committee: item.committee, seq: root ?? item.docket?.seq, status: status)
        let acceptable = root != nil && item.awaitingAcceptance && item.needsMe
        HoverActionsRow {
            VStack(alignment: .leading, spacing: 3) {
                Button(action: open) {
                    VStack(alignment: .leading, spacing: 3) {
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            // Morphs as the state changes; an open thread's
                            // arrows turn once when something new is said.
                            Image(systemName: symbol)
                                .font(.system(size: 13))
                                .foregroundStyle(statusColor)
                                .contentTransition(.symbolEffect(.replace))
                                .symbolEffect(.rotate.byLayer, value: turns)
                                .symbolEffectsRemoved(reduceMotion)
                                .animation(reduceMotion ? nil : .default, value: symbol)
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
                            Spacer(minLength: 0)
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
                // What the hover icon and the context menu do, for
                // VoiceOver: no action needs the pointer.
                .accessibilityActions {
                    if let root, isOnline, !isBusy {
                        if acceptable || (item.awaitingAcceptance && item.updated != nil) {
                            Button(L("commissions.accept_close")) { accept(root) }
                        }
                        if let seen = item.updated {
                            if item.unread {
                                Button(L("inbox.done")) { markRead(root, seen: seen) }
                            }
                            if item.canTake {
                                Button(L("inbox.take")) { Task { await store.take(committee: item.committee, root: root) } }
                            }
                            Button(L("inbox.archive")) { close(root) }
                        }
                    }
                }

                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text(verbatim: summary)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(.tertiary)
                        .lineLimit(1)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .contentShape(Rectangle())
                        .onTapGesture(perform: open)
                        .accessibilityHidden(true)
                    if isBusy { ProgressView().controlSize(.mini) }
                    Ago(date: item.since)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(.secondary)
                        .fixedSize()
                        .accessibilityHidden(true)
                }
                .padding(.leading, 22)
            }
        } actions: {
            if let root, acceptable {
                RowIconButton(
                    symbol: "checkmark.circle",
                    label: L("commissions.accept_close"),
                    tint: Theme.primary
                ) { accept(root) }
                .disabled(isBusy || !isOnline)
            }
        }
        .onChange(of: item.updated) { old, new in
            if item.state == .inProgress, old != nil, new != old { turns += 1 }
        }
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

/// A row whose quick actions show only while the pointer is over it: icon
/// buttons at its trailing edge, centred over the row's full height, on the
/// row's hover fill so they cover what lies under them without reflowing
/// it. Away from the pointer the row is text alone. The actions stay in the
/// row's context menu and, for VoiceOver, in its accessibility actions.
///
/// Where the row is too narrow for icons over its text (the inspector),
/// `.rowHoverActions(false)` leaves the hover a plain, subtle highlight:
/// the actions are then the row's swipe actions and context menu alone.
struct HoverActionsRow<Content: View, Actions: View>: View {
    @ViewBuilder let content: Content
    @ViewBuilder let actions: Actions
    @Environment(\.rowHoverActions) private var showsActions
    @State private var hovered = false

    static var radius: CGFloat { 6 }

    /// The calm highlight a hovered row takes where it shows no icons.
    static var plainHoverFill: Color { Color.primary.opacity(0.05) }

    var body: some View {
        content
            .padding(.horizontal, showsActions ? 6 : 8)
            .padding(.vertical, 6)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                hovered ? (showsActions ? Theme.container : Self.plainHoverFill) : .clear,
                in: RoundedRectangle(cornerRadius: showsActions ? Self.radius : 8, style: .continuous)
            )
            .overlay(alignment: .trailing) {
                if hovered && showsActions {
                    HStack(spacing: 2) { actions }
                        .padding(.leading, 18)
                        .padding(.trailing, 4)
                        .frame(maxHeight: .infinity)
                        .background {
                            // The row's hover fill made opaque, fading in from
                            // the left so text under it reads as covered, not cut.
                            ZStack {
                                Rectangle().fill(.background)
                                Theme.container
                            }
                            .mask {
                                HStack(spacing: 0) {
                                    LinearGradient(colors: [.clear, .black], startPoint: .leading, endPoint: .trailing)
                                        .frame(width: 18)
                                    Color.black
                                }
                            }
                        }
                        .clipShape(UnevenRoundedRectangle(
                            bottomTrailingRadius: Self.radius, topTrailingRadius: Self.radius, style: .continuous
                        ))
                }
            }
            .contentShape(Rectangle())
            .onHover { hovered = $0 }
    }
}

extension EnvironmentValues {
    /// Whether a `HoverActionsRow` shows its action icons on hover. On by
    /// default (the wide Inbox and Approvals lists); off in the inspector.
    @Entry var rowHoverActions: Bool = true
}

extension View {
    /// Shows or leaves out the hover action icons of the rows within.
    func rowHoverActions(_ shown: Bool) -> some View {
        environment(\.rowHoverActions, shown)
    }
}

/// A calm icon button for a row's hover actions, named for VoiceOver and
/// in its tooltip.
struct RowIconButton: View {
    let symbol: String
    let label: String
    var tint: Color = Theme.onSurfaceVariant
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: 17, weight: .regular))
                .symbolRenderingMode(.hierarchical)
                .foregroundStyle(tint)
                .frame(width: 28, height: 28)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .help(label)
        .accessibilityLabel(label)
    }
}
