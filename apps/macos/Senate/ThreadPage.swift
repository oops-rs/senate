import AppKit
import SwiftUI
import UniformTypeIdentifiers
import SenateCore

/// One thread waiting on you, opened from the sidebar, the home view, the
/// menu bar or a notification: read it, reply as yourself, take it over, or
/// close it. It is read like a conversation: a centred column, what others
/// said as plain text, what you said in a bubble on your side, and the
/// reply box floating at the foot.
struct ThreadPage: View {
    @Bindable var store: CoreStore
    let row: InboxThread

    var body: some View {
        ThreadPageContent(store: store, row: row)
            .id(row.key)
    }
}

private struct ThreadPageContent: View {
    @Bindable var store: CoreStore
    let row: InboxThread
    @State private var confirmClose = false
    @State private var showSummary = false

    var body: some View {
        // The reply box sits under the conversation rather than over it (two
        // things at one point confuse hit-testing for assistive tools); the
        // conversation fades out above it, so it reads as floating.
        ZStack(alignment: .topTrailing) {
            VStack(spacing: 0) {
                Conversation(store: store, row: row)
                    .overlay(alignment: .bottom) {
                        LinearGradient(
                            colors: [Theme.surface.opacity(0), Theme.surface],
                            startPoint: .top,
                            endPoint: .bottom
                        )
                        .frame(height: Theme.Space.xl)
                        .allowsHitTesting(false)
                        .accessibilityHidden(true)
                    }
                Composer(store: store, row: row)
            }

            if showSummary {
                ThreadSummaryPanel(store: store, row: row, isPresented: $showSummary)
            }
        }
        .environment(\.mentionCommittee, row.committee)
        // Read again when something new is said in it.
        .task(id: "\(row.key)@\(row.updated)") { await store.loadThread(row) }
        .toolbar { toolbar }
        .confirmationDialog(
            L("inbox.close_title", Mentions.shared.plain(row.title, committee: row.committee)),
            isPresented: $confirmClose
        ) {
            Button(L("inbox.close_confirm"), role: .destructive) { Task { await store.close(row) } }
        } message: {
            Text(verbatim: L("inbox.close_message", row.committee))
        }
    }

    /// At the content's top right: the thread's state, and what can be done
    /// with the thread as a whole.
    @ToolbarContentBuilder private var toolbar: some ToolbarContent {
        let busy = store.isBusy(row.key)
        let awaiting = row.awaitingAcceptance || (store.threadView(for: row)?.awaitingAcceptance == true)
        ToolbarItem(placement: .navigation) {
            ThreadTitle(store: store, row: row, awaiting: awaiting, busy: busy)
        }
        // A title, on the window's ground: no glass behind it.
        .sharedBackgroundVisibility(.hidden)
        ToolbarSpacer(.flexible)
        ToolbarItemGroup(placement: .primaryAction) {
            if awaiting {
                Button { Task { await store.accept(row) } } label: {
                    Label(L("commissions.accept_close"), systemImage: "checkmark.seal")
                }
                .buttonStyle(.borderedProminent)
                .disabled(busy || !store.state.online)
            }
            Button { Task { await store.take(row) } } label: {
                Label(L("inbox.take"), systemImage: "hand.raised")
            }
                // The page's one decisive action when not awaiting acceptance: tinted.
                .buttonStyle(.borderedProminent)
                .help(L("inbox.take_help"))
                .disabled(row.takeover != nil || busy || !store.state.online)
            Menu {
                Button(role: .destructive) { confirmClose = true } label: {
                    Label(L("inbox.close"), systemImage: "xmark.circle")
                }
                    .disabled(busy || !store.state.online)
                Divider()
                Button { store.refresh() } label: { Label(L("toolbar.refresh"), systemImage: "arrow.clockwise") }
                Button(L("mention.copy", "#\(row.root)")) { Mentions.copyText("#\(row.root)") }
            } label: {
                Label(L("thread.more"), systemImage: "ellipsis")
            }
            .menuIndicator(.hidden)

            SummaryToggleButton(
                isPresented: $showSummary,
                hasAttention: awaiting || row.linkedDownstream != nil
            )
        }
    }
}

/// Floating top-trailing summary card for lower-frequency thread metadata and
/// delivery evidence (moved out of the conversation header).
private struct ThreadSummaryPanel: View {
    let store: CoreStore
    let row: InboxThread
    @Binding var isPresented: Bool

    var body: some View {
        let view = store.threadView(for: row)
        let phase = row.phase ?? view?.phase
        let artifacts = !row.artifacts.isEmpty ? row.artifacts : (view?.artifacts ?? [])
        let nextOwner = row.nextOwner ?? view?.nextOwner
        let awaiting = row.awaitingAcceptance || (view?.awaitingAcceptance == true)

        FloatingSummaryPanel(
            title: LFallback("summary.thread_title", "Thread"),
            isPresented: $isPresented
        ) {
            SummaryRow(label: LFallback("summary.thread_title", "Thread")) {
                MentionText(row.title)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
            }

            HStack(spacing: Theme.Space.xs) {
                if awaiting {
                    Chip(text: L("thread.pending_acceptance"), tone: .attention)
                }
                if let phase {
                    Chip(text: phase)
                }
                Chip(text: row.kindLabel)
            }

            SummaryCopyRow(
                label: "ID",
                value: "#\(row.root)",
                monospaced: true
            )

            SummaryRow(label: LFallback("summary.committee", "Committee")) {
                Button {
                    store.place = .committee(row.committee)
                } label: {
                    Chip(text: row.committee)
                }
                .buttonStyle(.plain)
                .help(L("committees.open", row.committee))
            }

            SummaryRow(label: LFallback("summary.from", "From")) {
                MentionText(row.onBehalfOf.map { L("inbox.from_for", row.from, $0) } ?? row.from)
            }

            if !row.to.isEmpty {
                SummaryRow(label: LFallback("summary.to", "To")) {
                    MentionText(row.to.joined(separator: ", "))
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            if let owner = row.owner {
                SummaryRow(label: LFallback("summary.owner", "Owner")) {
                    MentionText(owner)
                }
            }

            if let takeover = row.takeover {
                SummaryRow(label: LFallback("summary.takeover", "Taken over")) {
                    MentionText(takeover)
                }
            }

            if let nextOwner {
                SummaryRow(label: L("thread.next_owner")) {
                    MentionText(nextOwner)
                }
            }

            if let escalated = row.escalatedTo {
                SummaryRow(label: LFallback("summary.escalated_to", "Escalated")) {
                    MentionText(escalated)
                }
            }

            if let reason = row.reason {
                SummaryRow(label: LFallback("summary.reason", "Reason")) {
                    Text(verbatim: reason)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
            }

            if !artifacts.isEmpty {
                SummaryRow(label: LFallback("summary.artifacts", "Artifacts")) {
                    VStack(alignment: .leading, spacing: Theme.Space.xs) {
                        ForEach(artifacts, id: \.self) { artifact in
                            Text(verbatim: "\(artifact.label): \(artifact.value)")
                                .font(Theme.Fonts.code)
                                .foregroundStyle(Theme.onSurfaceVariant)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 3)
                                .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 6))
                                .textSelection(.enabled)
                        }
                    }
                }
            }

            if let downstream = row.linkedDownstream {
                let dPhase = downstream.phase.map { " · \($0)" } ?? ""
                let dSteps = downstream.stepsTotal > 0 ? " · \(downstream.stepsDone)/\(downstream.stepsTotal)" : ""
                SummaryRow(label: L("thread.downstream")) {
                    Button {
                        isPresented = false
                        store.openThread(committee: downstream.committee, root: downstream.root)
                    } label: {
                        Text(verbatim: "\(downstream.committee) #\(downstream.root) · \(downstream.stateLabel)\(dPhase)\(dSteps)")
                            .font(Theme.Fonts.row)
                            .foregroundStyle(Theme.primary)
                            .multilineTextAlignment(.leading)
                    }
                    .buttonStyle(.plain)
                }
            }

            SummaryRow(label: LFallback("summary.last_activity", "Last activity")) {
                Ago(date: row.since)
            }
        }
        .environment(\.mentionCommittee, row.committee)
    }
}

/// A thread's right-click menu in the sidebar: what the thread's own buttons do.
struct ThreadMenu: View {
    let store: CoreStore
    let thread: InboxThread

    var body: some View {
        Button(L("inbox.take")) { Task { await store.take(thread) } }
            .disabled(thread.takeover != nil || store.isBusy(thread.key))
        Button(L("inbox.close"), role: .destructive) { Task { await store.close(thread) } }
            .disabled(store.isBusy(thread.key))
    }
}

/// What the thread is, then every event in it, the latest at the
/// foot: the window's one web page (ConversationPage), shown for this
/// thread. It shows the latest events, a page more at a time.
private struct Conversation: View {
    let store: CoreStore
    let row: InboxThread

    var body: some View {
        VStack(spacing: 0) {
            if store.threadView(for: row) != nil {
                ConversationPane(store: store, source: .thread(committee: row.committee, root: row.root))
            } else if let error = store.threadError {
                VStack(alignment: .leading, spacing: Theme.Space.xs) {
                    Text(verbatim: L("inbox.thread_failed"))
                        .font(Theme.Fonts.heading)
                        .foregroundStyle(Theme.onSurface)
                    Text(verbatim: error)
                        .font(Theme.Fonts.text)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .textSelection(.enabled)
                }
                .frame(maxWidth: Theme.readingWidth, alignment: .leading)
                .padding(Theme.Space.xl)
                Spacer()
            } else {
                ProgressView()
                    .controlSize(.small)
                    .frame(maxWidth: .infinity)
                    .padding(.top, Theme.Space.xl)
                Spacer()
            }
        }
    }
}

/// Compact thread toolbar title: title + inline committee pill, state/age pill,
/// and awaiting acceptance chip when relevant.
private struct ThreadTitle: View {
    let store: CoreStore
    let row: InboxThread
    let awaiting: Bool
    let busy: Bool

    var body: some View {
        let t = row
        HStack(alignment: .center, spacing: Theme.Space.s) {
            MentionText(t.title)
                .font(.headline)
                .lineLimit(1)
                .truncationMode(.tail)
                .layoutPriority(0)

            HStack(spacing: Theme.Space.xs) {
                Button {
                    store.place = .committee(t.committee)
                } label: {
                    Chip(text: t.committee)
                }
                .buttonStyle(.plain)
                .help(L("committees.open", t.committee))

                HStack(spacing: 4) {
                    if busy { ProgressView().controlSize(.mini) }
                    Text(verbatim: state(t))
                        .font(Theme.Fonts.chip)
                        .foregroundStyle(t.triage == "needs_human" || t.escalated ? Theme.attention : Theme.onSurface)
                    Text(verbatim: "·")
                        .font(Theme.Fonts.chip)
                        .foregroundStyle(Theme.onSurfaceVariant)
                    Ago(date: t.since)
                        .font(Theme.Fonts.chip)
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
                .padding(.horizontal, Theme.Space.s)
                .padding(.vertical, 3)
                .background(Theme.containerHigh, in: Capsule())
                .help(why(t) ?? "")

                if awaiting {
                    Chip(text: L("thread.pending_acceptance"), tone: .attention)
                }
            }
            .fixedSize()
            .layoutPriority(1)
        }
        .padding(.horizontal, Theme.Space.xs)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }

    private func state(_ t: InboxThread) -> String {
        t.triage == "needs_human" ? (t.triageLabel ?? t.stateLabel) : t.stateLabel
    }

    private func why(_ t: InboxThread) -> String? {
        var parts = [t.reason].compactMap { $0 }
        if let escalated = t.escalatedTo { parts.append(L("thread.escalated_to", escalated)) }
        if let owner = t.owner { parts.append(L("thread.owner", owner)) }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}

/// The reply box: answers in the thread as you, `[senator::<you>]`.
private struct Composer: View {
    @Bindable var store: CoreStore
    let row: InboxThread

    var body: some View {
        MessageComposer(
            text: Binding(
                get: { store.drafts[row.key] ?? "" },
                set: { store.drafts[row.key] = $0.isEmpty ? nil : $0 }
            ),
            label: L("inbox.reply"),
            placeholder: L("inbox.reply_placeholder"),
            hint: L("inbox.replying_as", store.state.person ?? "?", String(row.root)),
            busy: store.isBusy(row.key),
            online: store.state.online
        ) {
            Task { await store.sendReply(row) }
        }
    }
}

/// A box to write in at the foot of a conversation, a little wider than
/// the text above it, with Return to send (respecting IME composition) and
/// Shift+Return for a newline.
struct MessageComposer: View {
    enum ReturnAction: Equatable {
        case send
        case insertNewline
        case ignoreForIME
    }

    @Binding var text: String
    let label: String
    let placeholder: String
    /// Under the text, only when it says what the reader cannot otherwise
    /// see (the Secretary's first message starts it); else nil, and what
    /// it would have said is VoiceOver's hint.
    var footnote: String?
    var hint: String?
    /// Files and pictures to send with it (a session's composer only: the
    /// committee log carries no attachments); nil refuses drops.
    var attachments: Binding<[Attachment]>?
    /// A file that could not be taken (too large, unreadable).
    var refused: ((String) -> Void)?
    let busy: Bool
    let online: Bool
    let send: () -> Void

    @State private var editorHeight: CGFloat = 24
    @State private var isComposing = false

    /// Whether Return (or the button) sends now: something to send, not
    /// already sending, online, and no input method mid-composition.
    nonisolated static func canSend(
        _ text: String, busy: Bool, online: Bool, composing: Bool, attachments: Int = 0
    ) -> Bool {
        (!text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || attachments > 0)
            && !busy && online && !composing
    }

    /// Decides what Return/Enter should do in the composer:
    /// - When an IME is actively composing (`hasMarkedText`), do not intercept
    ///   so the IME commits text cleanly.
    /// - When Shift (or Option/Control) is held, insert a newline.
    /// - Otherwise send.
    nonisolated static func returnAction(
        modifiers: NSEvent.ModifierFlags,
        hasMarkedText: Bool
    ) -> ReturnAction {
        if hasMarkedText { return .ignoreForIME }
        let relevant = modifiers.intersection([.shift, .option, .control, .command])
        if relevant.contains(.shift) || relevant.contains(.option) || relevant.contains(.control) {
            return .insertNewline
        }
        return .send
    }

    /// An input method is composing in the focused text (zh/ja input): Return
    /// is its, not ours.
    private static var composing: Bool {
        (NSApp.keyWindow?.firstResponder as? NSTextView)?.hasMarkedText() ?? false
    }

    /// Files and pictures dropped or pasted: each as an attachment.
    private func take(_ providers: [NSItemProvider]) -> Bool {
        guard let attachments else { return false }
        var took = false
        for provider in providers {
            if provider.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier) {
                took = true
                _ = provider.loadObject(ofClass: URL.self) { url, _ in
                    guard let url else { return }
                    Task { @MainActor in
                        do { attachments.wrappedValue.append(try Attachment.file(url)) } catch { refused?(describe(error)) }
                    }
                }
            } else if provider.canLoadObject(ofClass: NSImage.self) {
                took = true
                _ = provider.loadObject(ofClass: NSImage.self) { image, _ in
                    guard let image = image as? NSImage else { return }
                    Task { @MainActor in
                        if let a = Attachment.picture(image) { attachments.wrappedValue.append(a) }
                    }
                }
            }
        }
        return took
    }

    private func takeFiles(_ urls: [URL]) {
        guard let attachments else { return }
        for url in urls {
            do {
                attachments.wrappedValue.append(try Attachment.file(url))
            } catch {
                refused?(describe(error))
            }
        }
    }

    private func takeImages(_ images: [NSImage]) {
        guard let attachments else { return }
        for image in images {
            if let a = Attachment.picture(image) {
                attachments.wrappedValue.append(a)
            }
        }
    }

    private func trySend() {
        guard Self.canSend(text, busy: busy, online: online, composing: Self.composing,
                           attachments: attachments?.wrappedValue.count ?? 0) else { return }
        send()
    }

    var body: some View {
        let ready = Self.canSend(text, busy: busy, online: online, composing: false,
                                 attachments: attachments?.wrappedValue.count ?? 0)
        VStack(alignment: .leading, spacing: Theme.Space.xs) {
            if let attachments, !attachments.wrappedValue.isEmpty {
                AttachmentChips(attachments: attachments)
            }
            ComposerTextView(
                text: $text,
                height: $editorHeight,
                isComposing: $isComposing,
                label: label,
                accessibilityHelp: hint ?? footnote ?? "",
                acceptsAttachments: attachments != nil,
                onSend: trySend,
                onPasteFiles: takeFiles,
                onPasteImages: takeImages
            )
            .frame(height: editorHeight)
            .overlay(alignment: .topLeading) {
                if text.isEmpty && !isComposing {
                    Text(verbatim: placeholder)
                        .font(Theme.Fonts.reading)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .padding(.leading, 5)
                        .padding(.top, 2)
                        .allowsHitTesting(false)
                        .accessibilityHidden(true)
                }
            }
            HStack(spacing: Theme.Space.s) {
                if let footnote {
                    Text(verbatim: footnote)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                        .padding(.leading, 5)
                }
                Spacer()
                if busy { ProgressView().controlSize(.small) }
                Button(action: trySend) {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(ready ? Theme.onPrimary : Theme.onSurfaceVariant)
                        .frame(width: 30, height: 30)
                        .background(ready ? Theme.primary : Theme.containerHigh, in: Circle())
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .disabled(!ready)
                .help(LFallback("inbox.send_return_help", "Send (Return; Shift+Return for newline)"))
                .accessibilityLabel(L("inbox.send"))
            }
        }
        .padding(.horizontal, Theme.Space.m)
        .padding(.top, 14)
        .padding(.bottom, 10)
        .background(Theme.bright, in: RoundedRectangle(cornerRadius: Theme.Radius.composer))
        .overlay {
            RoundedRectangle(cornerRadius: Theme.Radius.composer)
                .strokeBorder(Theme.outline, lineWidth: 0.5)
                .allowsHitTesting(false)
                .accessibilityHidden(true)
        }
        .shadow(color: .black.opacity(0.07), radius: 14, y: 3)
        .onDrop(of: attachments == nil ? [] : [.fileURL, .image], isTargeted: nil) { providers in
            take(providers)
        }
        .frame(maxWidth: Theme.composerWidth)
        .padding(.horizontal, Theme.Space.s)
        .padding(.top, Theme.Space.xs)
        .padding(.bottom, 10)
        .frame(maxWidth: .infinity)
    }
}

/// AppKit `NSTextView` backing `MessageComposer` so Return sends, Shift+Return
/// inserts a newline, and IME marked text (`hasMarkedText()`) commits cleanly.
private struct ComposerTextView: NSViewRepresentable {
    @Binding var text: String
    @Binding var height: CGFloat
    @Binding var isComposing: Bool
    let label: String
    let accessibilityHelp: String
    let acceptsAttachments: Bool
    let onSend: () -> Void
    let onPasteFiles: ([URL]) -> Void
    let onPasteImages: ([NSImage]) -> Void

    static let minHeight: CGFloat = 24
    static let maxHeight: CGFloat = 190

    func makeCoordinator() -> Coordinator { Coordinator(parent: self) }

    func makeNSView(context: Context) -> NSScrollView {
        let scrollView = NSScrollView()
        scrollView.drawsBackground = false
        scrollView.borderType = .noBorder
        scrollView.hasHorizontalScroller = false
        scrollView.hasVerticalScroller = false
        scrollView.autohidesScrollers = true

        let textView = ComposerNSTextView()
        textView.delegate = context.coordinator
        textView.drawsBackground = false
        textView.isRichText = false
        textView.importsGraphics = false
        textView.allowsUndo = true
        textView.font = NSFont.systemFont(ofSize: 16)
        textView.textColor = NSColor(Theme.onSurface)
        textView.insertionPointColor = NSColor(Theme.primary)
        textView.textContainerInset = NSSize(width: 0, height: 2)
        textView.textContainer?.lineFragmentPadding = 5
        textView.textContainer?.widthTracksTextView = true
        textView.isVerticallyResizable = true
        textView.isHorizontallyResizable = false
        textView.autoresizingMask = [.width]
        textView.minSize = NSSize(width: 0, height: Self.minHeight)
        textView.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        textView.setAccessibilityLabel(label)
        textView.setAccessibilityHelp(accessibilityHelp)
        textView.string = text
        textView.onPasteFiles = acceptsAttachments ? onPasteFiles : nil
        textView.onPasteImages = acceptsAttachments ? onPasteImages : nil

        scrollView.documentView = textView
        context.coordinator.recomputeHeight(for: textView)
        return scrollView
    }

    func updateNSView(_ scrollView: NSScrollView, context: Context) {
        context.coordinator.parent = self
        guard let textView = scrollView.documentView as? ComposerNSTextView else { return }
        textView.setAccessibilityLabel(label)
        textView.setAccessibilityHelp(accessibilityHelp)
        textView.onPasteFiles = acceptsAttachments ? onPasteFiles : nil
        textView.onPasteImages = acceptsAttachments ? onPasteImages : nil
        scrollView.hasVerticalScroller = height >= Self.maxHeight

        // Never overwrite while an IME is composing marked text.
        if !textView.hasMarkedText(), textView.string != text {
            context.coordinator.isUpdatingFromSwiftUI = true
            textView.string = text
            context.coordinator.isUpdatingFromSwiftUI = false
            context.coordinator.recomputeHeight(for: textView)
        }
    }

    final class Coordinator: NSObject, NSTextViewDelegate {
        var parent: ComposerTextView
        var isUpdatingFromSwiftUI = false

        init(parent: ComposerTextView) {
            self.parent = parent
        }

        func textDidChange(_ notification: Notification) {
            guard !isUpdatingFromSwiftUI, let textView = notification.object as? NSTextView else { return }
            let marked = textView.hasMarkedText()
            if parent.isComposing != marked {
                parent.isComposing = marked
            }
            if !marked, parent.text != textView.string {
                parent.text = textView.string
            }
            recomputeHeight(for: textView)
        }

        func textView(_ textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
            guard commandSelector == #selector(NSResponder.insertNewline(_:))
                    || commandSelector == #selector(NSResponder.insertNewlineIgnoringFieldEditor(_:))
            else {
                return false
            }
            let flags = NSApp.currentEvent?.modifierFlags ?? []
            let marked = textView.hasMarkedText()
                || ((textView as? ComposerNSTextView)?.hadMarkedTextAtKeyDown ?? false)
            switch MessageComposer.returnAction(modifiers: flags, hasMarkedText: marked) {
            case .ignoreForIME:
                return false
            case .insertNewline:
                textView.insertNewlineIgnoringFieldEditor(nil)
                recomputeHeight(for: textView)
                return true
            case .send:
                parent.onSend()
                return true
            }
        }

        func recomputeHeight(for textView: NSTextView) {
            guard let layoutManager = textView.layoutManager,
                  let textContainer = textView.textContainer else { return }
            layoutManager.ensureLayout(for: textContainer)
            let used = layoutManager.usedRect(for: textContainer).height
            let inset = textView.textContainerInset.height * 2
            let target = min(ComposerTextView.maxHeight, max(ComposerTextView.minHeight, ceil(used + inset)))
            if abs(parent.height - target) > 0.5 {
                DispatchQueue.main.async {
                    self.parent.height = target
                }
            }
        }
    }
}

private final class ComposerNSTextView: NSTextView {
    var hadMarkedTextAtKeyDown = false
    var onPasteFiles: (([URL]) -> Void)?
    var onPasteImages: (([NSImage]) -> Void)?

    override func keyDown(with event: NSEvent) {
        hadMarkedTextAtKeyDown = hasMarkedText()
        super.keyDown(with: event)
        hadMarkedTextAtKeyDown = false
    }

    override func paste(_ sender: Any?) {
        let pb = NSPasteboard.general
        if let onPasteFiles,
           let urls = pb.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL],
           !urls.isEmpty {
            onPasteFiles(urls)
            return
        }
        if let onPasteImages,
           pb.string(forType: .string) == nil,
           let images = pb.readObjects(forClasses: [NSImage.self], options: nil) as? [NSImage],
           !images.isEmpty {
            onPasteImages(images)
            return
        }
        super.paste(sender)
    }
}

/// The composer's attachments: a small picture (or the file's icon) and
/// its name, each removable.
private struct AttachmentChips: View {
    @Binding var attachments: [Attachment]

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: Theme.Space.xs) {
                ForEach(attachments) { a in
                    HStack(spacing: 6) {
                        Group {
                            if let t = a.thumbnail {
                                Image(nsImage: t).resizable().scaledToFill()
                            } else {
                                Image(systemName: "doc").foregroundStyle(Theme.onSurfaceVariant)
                            }
                        }
                        .frame(width: 28, height: 28)
                        .clipShape(RoundedRectangle(cornerRadius: 5))
                        Text(verbatim: a.name)
                            .font(Theme.Fonts.meta)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .frame(maxWidth: 160, alignment: .leading)
                        Button { attachments.removeAll { $0.id == a.id } } label: {
                            Image(systemName: "xmark.circle.fill").foregroundStyle(Theme.onSurfaceVariant)
                        }
                        .buttonStyle(.plain)
                        .help(L("composer.remove_attachment", a.name))
                        .accessibilityLabel(L("composer.remove_attachment", a.name))
                    }
                    .padding(.leading, 4)
                    .padding(.trailing, 6)
                    .padding(.vertical, 4)
                    .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 8))
                    .accessibilityElement(children: .contain)
                }
            }
        }
    }
}
