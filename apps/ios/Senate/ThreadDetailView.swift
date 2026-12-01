import SenateCore
import SwiftUI

/// One thread, root first, read as the person (which marks it seen), with
/// a compact header + info popover and a reply box.
struct ThreadDetailView: View {
    @Environment(CoreStore.self) private var store
    let ref: Router.ThreadRef

    @State private var view: ThreadView?
    @State private var problem: String?
    @State private var reply = ""
    @State private var showInfo = false

    var body: some View {
        ScrollViewReader { proxy in
            List {
                if let view {
                    ForEach(view.events, id: \.seq) { event in
                        EventRow(event: event, committee: view.committee).id(event.seq)
                    }
                } else if let problem {
                    Text(problem).foregroundStyle(.red)
                } else {
                    ProgressView()
                }
            }
            .listStyle(.plain)
            .onChange(of: view?.events.last?.seq) { _, last in
                if let last { proxy.scrollTo(last, anchor: .bottom) }
            }
        }
        .safeAreaInset(edge: .bottom) {
            Composer(text: $reply, placeholder: String(localized: "Reply"), canSend: store.canControl) {
                let body = reply
                let ok = await store.control("reply") { core in
                    try await core.reply(committee: ref.committee, thread: ref.root, body: body)
                }
                if ok {
                    reply = ""
                    await load()
                }
            }
        }
        .navigationTitle(view?.title ?? "")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                VStack(spacing: 1) {
                    Text(view.map { MentionText.plain($0.title, committee: $0.committee) } ?? "#\(ref.root)")
                        .font(.headline)
                        .lineLimit(1)
                    HStack(spacing: 4) {
                        Text(ref.committee).font(.caption2.monospaced()).foregroundStyle(.secondary)
                        if let state = view?.stateLabel {
                            Tag(state, tint: .gray)
                        }
                        if let phase = view?.phase {
                            Tag(phase, tint: .blue)
                        }
                        if view?.awaitingAcceptance == true {
                            Tag(String(localized: "to accept"), tint: .orange)
                        }
                    }
                }
            }
            ToolbarItemGroup(placement: .primaryAction) {
                if let view {
                    Button(String(localized: "Info"), systemImage: "info.circle") { showInfo = true }
                        .popover(isPresented: $showInfo) {
                            ThreadInfoPopover(view: view)
                                .presentationCompactAdaptation(.popover)
                        }
                }
                Menu {
                    Button(String(localized: "Take"), systemImage: "hand.raised") {
                        Task {
                            await store.control("take") { try await $0.take(committee: ref.committee, thread: ref.root) }
                            await load()
                        }
                    }
                    Button(String(localized: "Accept"), systemImage: "checkmark.seal") {
                        Task {
                            await store.control("accept") { try await $0.accept(committee: ref.committee, thread: ref.root) }
                            await load()
                        }
                    }
                    Button(String(localized: "Close"), systemImage: "xmark.circle") {
                        Task {
                            await store.control("close") { try await $0.close(committee: ref.committee, thread: ref.root) }
                            await load()
                        }
                    }
                } label: {
                    Image(systemName: "ellipsis.circle")
                }
                .disabled(!store.canControl)
            }
        }
        .task(id: ref) { await load() }
        .refreshable { await load() }
    }

    private func load() async {
        guard let core = store.core else { return }
        do {
            view = try await core.thread(committee: ref.committee, thread: ref.root)
            problem = nil
        } catch {
            problem = store.describe(error)
        }
    }
}

private struct ThreadInfoPopover: View {
    let view: ThreadView

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(MentionText.plain(view.title, committee: view.committee)).font(.headline)
            Divider()
            LabeledContent(String(localized: "Thread"), value: "#\(view.root)")
                .font(.caption.monospaced())
            LabeledContent(String(localized: "Committee"), value: view.committee)
                .font(.caption.monospaced())
            LabeledContent(String(localized: "Kind"), value: view.kindLabel)
                .font(.caption)
            if let state = view.stateLabel {
                LabeledContent(String(localized: "State"), value: state)
                    .font(.caption)
            }
            if let phase = view.phase {
                LabeledContent(String(localized: "Phase"), value: phase)
                    .font(.caption)
            }
            if let next = view.nextOwner {
                LabeledContent(String(localized: "Next"), value: MentionText.plain(next, committee: view.committee))
                    .font(.caption)
            }
            if !view.artifacts.isEmpty {
                Divider()
                ForEach(view.artifacts, id: \.self) { artifact in
                    LabeledContent(artifact.label, value: artifact.value)
                        .font(.caption.monospaced())
                }
            }
            Divider()
            Button(String(localized: "Copy thread ref"), systemImage: "doc.on.doc") {
                UIPasteboard.general.string = "\(view.committee)#\(view.root)"
            }
            .font(.subheadline)
        }
        .padding()
        .frame(minWidth: 250, maxWidth: 340)
    }
}

/// An event in a thread: who, what kind, when, its Markdown body.
struct EventRow: View {
    let event: ThreadEvent
    let committee: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Text(MentionText.plain(event.by, committee: committee)).font(.subheadline.weight(.semibold))
                Text(event.kindLabel).font(.caption).foregroundStyle(.secondary)
                Spacer()
                Text(event.at, style: .relative).font(.caption2).foregroundStyle(.secondary)
            }
            if let via = event.via {
                Text(MentionText.plain(via, committee: committee)).font(.caption).foregroundStyle(.secondary)
            }
            if let badge = event.executionAuthBadge { Tag(badge, tint: .purple) }
            if let status = event.status {
                StatusBlock(status: status, committee: committee)
            } else {
                Text(MentionText.markdown(event.body, committee: committee))
                    .font(.body)
                    .textSelection(.enabled)
            }
        }
        .padding(.vertical, 4)
        .listRowBackground(event.mine ? Color.accentColor.opacity(0.06) : nil)
    }
}

struct StatusBlock: View {
    let status: StatusLine
    let committee: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(MentionText.plain(status.line, committee: committee)).font(.subheadline)
            ForEach(Array(status.steps.enumerated()), id: \.offset) { _, step in
                Label(step.label, systemImage: step.done ? "checkmark.circle.fill" : "circle")
                    .font(.caption)
                    .foregroundStyle(step.done ? .green : .secondary)
            }
            ForEach(Array(status.links.enumerated()), id: \.offset) { _, link in
                if let url = URL(string: link.url), ["http", "https"].contains(url.scheme ?? "") {
                    Link(link.label, destination: url).font(.caption)
                }
            }
            if let reason = status.reason {
                Text(MentionText.markdown(reason, committee: committee)).font(.callout)
            }
        }
    }
}

/// Names as the person reads them, and Markdown as attributed text. The
/// core resolves `[senator::x]` mentions to the names people use.
enum MentionText {
    static func plain(_ text: String, committee: String?) -> String {
        splitMentions(text: text, committee: committee).map { $0.display ?? $0.text }.joined()
    }

    static func markdown(_ text: String, committee: String?) -> AttributedString {
        let named = plain(text, committee: committee)
        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        guard var attributed = try? AttributedString(markdown: named, options: options) else {
            return AttributedString(named)
        }
        // Only web links open from here.
        for run in attributed.runs {
            if let url = run.link, !["http", "https", "mailto"].contains(url.scheme ?? "") {
                attributed[run.range].link = nil
            }
        }
        return attributed
    }
}

/// A text box and a clean send button without shortcut hints, kept above the keyboard.
struct Composer: View {
    @Binding var text: String
    let placeholder: String
    let canSend: Bool
    let send: () async -> Void
    @State private var sending = false
    @FocusState private var focused: Bool

    var body: some View {
        HStack(alignment: .bottom, spacing: 8) {
            TextField(placeholder, text: $text, axis: .vertical)
                .lineLimit(1...6)
                .focused($focused)
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(.background.secondary, in: .rect(cornerRadius: 18))
                .disabled(!canSend)
            Button {
                Task {
                    sending = true
                    await send()
                    sending = false
                }
            } label: {
                if sending {
                    ProgressView()
                } else {
                    Image(systemName: "arrow.up.circle.fill").font(.title2)
                }
            }
            .disabled(!canSend || sending || text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            .accessibilityLabel(String(localized: "Send"))
        }
        .padding(.horizontal)
        .padding(.vertical, 8)
        .background(.bar)
        .overlay(alignment: .top) {
            if !canSend {
                Text("This device may only read here.").font(.caption2).foregroundStyle(.secondary).offset(y: -16)
            }
        }
    }
}
