import SenateCore
import SwiftUI

/// Every thread of a committee (opened from CommitteePage's "Show all
/// threads"), newest first: each opens its thread page, with quick
/// Archive/Close actions on non-archived threads.
struct CommitteeThreadsPage: View {
    let store: CoreStore
    let committee: String
    @State private var threads: [CommitteeThread]?

    var body: some View {
        Group {
            if let threads {
                if threads.isEmpty {
                    EmptyState(text: L("threads.empty"))
                } else {
                    ReadingColumn(spacing: Theme.Space.xs) {
                        ForEach(threads, id: \.root) { t in
                            CommitteeThreadRow(store: store, thread: t) {
                                self.threads = await store.threads.all(committee)
                            }
                        }
                    }
                }
            } else {
                ProgressView().controlSize(.small)
            }
        }
        .task(id: committee) { threads = await store.threads.all(committee) }
        .toolbar {
            ToolbarItem(placement: .navigation) {
                VStack(alignment: .leading, spacing: 0) {
                    Text(verbatim: L("threads.title")).font(.headline)
                    Text(verbatim: committee).font(.caption).foregroundStyle(Theme.onSurfaceVariant)
                }
                .padding(.horizontal, Theme.Space.xs)
                .accessibilityElement(children: .combine)
                .accessibilityAddTraits(.isHeader)
            }
            .sharedBackgroundVisibility(.hidden)
            ToolbarSpacer(.flexible)
            ToolbarItem(placement: .primaryAction) {
                Button {
                    Task { threads = await store.threads.all(committee) }
                } label: {
                    Label(L("toolbar.refresh"), systemImage: "arrow.clockwise")
                }
                .help(L("toolbar.refresh"))
            }
        }
    }
}

/// One thread in a committee's list: its mark, title, who to whom, when,
/// and quick Archive/Close action on non-archived threads.
struct CommitteeThreadRow: View {
    let store: CoreStore
    let thread: CommitteeThread
    var onArchived: (() async -> Void)? = nil
    @State private var hovered = false

    var body: some View {
        let t = thread
        let unread = store.threads.unread(t)
        let key = "\(t.committee):\(t.root)"
        let busy = store.isBusy(key)
        HStack(spacing: Theme.Space.s) {
            Button { store.openThread(committee: t.committee, root: t.root) } label: {
                HStack(spacing: Theme.Space.s) {
                    ThreadStateMark(state: t.state, waiting: t.waitsOn != nil || t.escalatedTo != nil)
                        .frame(width: 20)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: Mentions.shared.plain(t.title, committee: t.committee))
                            .font(Theme.Fonts.text.weight(unread ? .semibold : .regular))
                            .foregroundStyle(t.state == "archived" ? Theme.onSurfaceVariant : Theme.onSurface)
                            .lineLimit(1)
                        Text(verbatim: "#\(t.root) · " + ThreadParties.line(t))
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .lineLimit(1)
                    }
                    Spacer(minLength: Theme.Space.s)
                    if let at = t.lastAt { Ago(date: at).font(Theme.Fonts.meta).foregroundStyle(Theme.onSurfaceVariant) }
                    if unread { Circle().fill(Theme.primary).frame(width: 7, height: 7).accessibilityHidden(true) }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if t.state != "archived" && (hovered || busy) {
                Button {
                    Task {
                        if await store.close(committee: t.committee, root: t.root) {
                            await onArchived?()
                        }
                    }
                } label: {
                    Image(systemName: "archivebox")
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(L("inbox.archive_help"))
                .accessibilityLabel(L("inbox.archive"))
                .disabled(busy || !store.state.online)
            }
        }
        .padding(.vertical, 8)
        .padding(.horizontal, Theme.Space.s)
        .background(hovered ? Theme.containerHigh : .clear, in: RoundedRectangle(cornerRadius: 8))
        .contentShape(RoundedRectangle(cornerRadius: 8))
        .onHover { hovered = $0 }
        .contextMenu {
            if t.state != "archived" {
                Button(L("inbox.archive"), role: .destructive) {
                    Task {
                        if await store.close(committee: t.committee, root: t.root) {
                            await onArchived?()
                        }
                    }
                }
                .disabled(busy || !store.state.online)
            }
            Button(L("mention.copy", "#\(t.root)")) { Mentions.copyText("#\(t.root)") }
        }
    }
}
