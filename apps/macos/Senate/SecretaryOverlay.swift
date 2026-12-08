import SenateCore
import SwiftUI

enum OverlayTarget: Equatable {
    case secretaryWithContext
    case secretary
    case senator(String)
}

struct SecretaryContext {
    let committee: String
    let detail: String
}

/// Owned by CoreStore so closing the panel or navigating leaves its work running.
@Observable
final class SecretaryOverlayState {
    static let livePeekKey = "secretaryLivePeek"

    var expanded = false
    var draft = ""
    var senatorDrafts: [String: String] = [:]
    var senatorPosting: UUID?
    private(set) var target: OverlayTarget = .secretaryWithContext
    private(set) var posting = false
    private(set) var working = false
    private(set) var unread = false
    private(set) var activity: SecretaryActivity?
    private(set) var error: String?
    private(set) var lastActivity: ContinuousClock.Instant?
    private var receipt: SecretaryReceipt?
    @ObservationIgnored private var request: Task<Void, Never>?

    private var showingSecretary: Bool {
        if case .senator = target { return false }
        return true
    }

    var recentlyActive: Bool {
        working || lastActivity.map { $0.duration(to: .now) <= .seconds(15) } == true
    }

    func open() {
        expanded = true
        select(.secretaryWithContext)
    }

    func toggle() {
        if expanded { expanded = false } else { open() }
    }

    func select(_ target: OverlayTarget) {
        self.target = target
        if expanded && showingSecretary { unread = false }
    }

    func newThread() {
        request?.cancel()
        request = nil
        receipt = nil
        draft = ""
        posting = false
        working = false
        unread = false
        activity = nil
        error = nil
    }

    func reset() {
        newThread()
        expanded = false
        lastActivity = nil
        target = .secretaryWithContext
        senatorDrafts.removeAll()
        senatorPosting = nil
    }

    func send(_ body: String, context: String?, core: AppCore) {
        let prompt = body.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !working, !prompt.isEmpty else { return }
        let body = context.map { "\(prompt)\n\n[ctx: \($0)]" } ?? prompt
        let thread = receipt?.root
        draft = ""
        posting = true
        working = true
        unread = false
        activity = nil
        error = nil
        lastActivity = .now
        request = Task { [weak self] in
            do {
                let receipt = try await sendSecretaryPrompt(core: core, body: body, thread: thread)
                try Task.checkCancellation()
                self?.receipt = receipt
                self?.posting = false
                let deadline = ContinuousClock.now.advanced(by: .seconds(900))
                while ContinuousClock.now < deadline {
                    let next = try await secretaryActivity(core: core, receipt: receipt)
                    try Task.checkCancellation()
                    if self?.activity != next {
                        self?.activity = next
                        self?.lastActivity = .now
                    }
                    if next.reply != nil {
                        if let self { unread = !expanded || !showingSecretary }
                        break
                    }
                    try await Task.sleep(for: .seconds(1))
                }
                if self?.activity?.reply == nil { self?.error = L("secretary.overlay.timeout") }
            } catch {
                guard !Task.isCancelled else { return }
                if self?.posting == true, self?.draft.isEmpty == true { self?.draft = prompt }
                self?.error = describe(error)
            }
            self?.posting = false
            self?.working = false
            self?.lastActivity = .now
            self?.request = nil
        }
    }
}

extension CoreStore {
    var secretaryContext: String? { secretaryOverlayContext?.detail }

    var secretaryOverlayContext: SecretaryContext? {
        switch place {
        case let .session(id):
            guard let session = session(id), let committee = session.committee, !committee.isEmpty else { return nil }
            return SecretaryContext(committee: committee, detail: "\(committee) · \(session.shortDisplayName)")
        case let .thread(key):
            guard let colon = key.lastIndex(of: ":"), colon != key.startIndex,
                  let root = UInt64(key[key.index(after: colon)...]) else { return nil }
            let committee = String(key[..<colon])
            return SecretaryContext(committee: committee, detail: "\(committee) #\(root)")
        case let .committee(name), let .threads(name):
            return name.isEmpty ? nil : SecretaryContext(committee: name, detail: name)
        case let .desk(item):
            return SecretaryContext(committee: item.committee, detail: "\(item.committee) #\(item.seq)")
        default:
            return nil
        }
    }

    var overlaySenator: SessionLine? {
        guard case let .session(id) = place, let session = session(id),
              let committee = session.committee, !committee.isEmpty else { return nil }
        return session
    }

    var overlayTargets: [OverlayTarget] {
        var targets: [OverlayTarget] = []
        if let senator = overlaySenator { targets.append(.senator(senator.sessionId)) }
        if secretaryOverlayContext != nil { targets.append(.secretaryWithContext) }
        targets.append(.secretary)
        return targets
    }

    var overlayTarget: OverlayTarget {
        let targets = overlayTargets
        if targets.contains(secretaryOverlay.target) { return secretaryOverlay.target }
        return secretaryOverlayContext == nil ? .secretary : .secretaryWithContext
    }

    func cycleOverlayTarget() {
        let targets = overlayTargets
        guard let current = targets.firstIndex(of: overlayTarget) else { return }
        secretaryOverlay.select(targets[(current + 1) % targets.count])
    }

    func toggleSecretaryOverlay() {
        quickJumpShown = false
        secretaryOverlay.toggle()
    }

    func sendSecretaryOverlay(_ body: String) {
        guard state.online, let core = core as? AppCore else { return }
        let context = overlayTarget == .secretaryWithContext ? secretaryContext : nil
        secretaryOverlay.send(body, context: context, core: core)
    }

    func sendSenatorOverlay(to senator: SessionLine) async {
        let panel = secretaryOverlay
        let id = senator.sessionId
        let body = panel.senatorDrafts[id] ?? ""
        let target = OverlayTarget.senator(id)
        guard state.online, panel.senatorPosting == nil, overlayTarget == target,
              overlaySenator?.committee == senator.committee,
              !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        let posting = UUID()
        panel.senatorPosting = posting
        let sent = await sendSessionNote(to: senator, text: body, files: [])
        guard panel.senatorPosting == posting else { return }
        panel.senatorPosting = nil
        if sent, panel.senatorDrafts[id] == body {
            panel.senatorDrafts[id] = nil
        }
    }
}

struct SecretaryOverlay: View {
    let store: CoreStore
    @Bindable var panel: SecretaryOverlayState
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Group {
            if panel.expanded && !store.quickJumpShown {
                card.transition(.opacity.combined(with: .offset(y: 12)))
            } else {
                badge
            }
        }
        .animation(reduceMotion ? nil : .easeOut(duration: 0.18), value: panel.expanded)
    }

    private var badge: some View {
        Button { panel.open() } label: {
            Label(badgeTitle, systemImage: "sparkle")
                .font(.callout.weight(.medium))
                .lineLimit(1)
                .frame(maxWidth: 245)
                .fixedSize(horizontal: true, vertical: false)
                .padding(.horizontal, 12)
                .padding(.vertical, 7)
                .background(.regularMaterial, in: Capsule())
                .overlay { Capsule().strokeBorder(Theme.outline, lineWidth: 0.5) }
        }
        .buttonStyle(.plain)
        .help(L("secretary.overlay.shortcut"))
        .accessibilityIdentifier("secretary-overlay-toggle")
    }

    private var badgeTitle: String {
        if panel.activity?.reason != nil && panel.working { return L("secretary.overlay.check") }
        if panel.working {
            return panel.activity?.progress?.split(whereSeparator: \.isNewline).first.map(String.init)
                ?? L("status.working")
        }
        if panel.unread { return L("secretary.overlay.reply_ready") }
        if panel.error != nil { return L("secretary.overlay.check") }
        if panel.senatorPosting != nil { return L("secretary.overlay.sending") }
        return L("secretary.overlay.shortcut")
    }

    private var card: some View {
        let target = store.overlayTarget
        let senator: SessionLine? = if case .senator = target { store.overlaySenator } else { nil }
        let context = target == .secretaryWithContext ? store.secretaryOverlayContext?.committee : nil
        let canCycle = store.overlayTargets.count > 1
        let showsActivity = senator == nil && (panel.working || panel.activity != nil || panel.error != nil)
        return VStack(alignment: .leading, spacing: 0) {
            OverlayHeader(
                senator: senator, committee: context, canCycle: canCycle, unread: panel.unread,
                posting: panel.posting, onCycle: store.cycleOverlayTarget, onNew: panel.newThread,
                onOpen: { store.select(.secretary) }, onClose: { panel.expanded = false }
            )
            if showsActivity {
                Divider()
                ScrollView {
                    activity.padding(12)
                }
                .defaultScrollAnchor(.bottom, for: .sizeChanges)
                .frame(maxHeight: 196)
                .fixedSize(horizontal: false, vertical: true)
            }
            OverlayComposer(store: store, panel: panel, senator: senator, canCycle: canCycle)
        }
        .frame(width: 400)
        .background { RoundedRectangle(cornerRadius: Theme.Radius.card).fill(.regularMaterial) }
        .overlay {
            RoundedRectangle(cornerRadius: Theme.Radius.card).strokeBorder(Theme.outline, lineWidth: 0.75)
                .allowsHitTesting(false)
        }
        .shadow(color: .black.opacity(0.22), radius: 18, y: 5)
        .animation(reduceMotion ? nil : .easeOut(duration: 0.18), value: showsActivity)
        .animation(reduceMotion ? nil : .easeOut(duration: 0.18), value: panel.activity)
        .onExitCommand { panel.expanded = false }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(L("secretary.overlay.title"))
    }

    private var activity: some View {
        VStack(alignment: .leading, spacing: 7) {
            if let reply = panel.activity?.reply {
                Text(verbatim: reply).textSelection(.enabled)
            } else {
                if panel.working {
                    Text(verbatim: panel.activity?.progress
                         ?? L(panel.posting ? "secretary.overlay.sending" : "secretary.overlay.sent"))
                        .foregroundStyle(.secondary)
                }
                if let steps = panel.activity?.steps {
                    ForEach(Array(steps.enumerated()), id: \.offset) { _, step in
                        Label(step.label, systemImage: step.done ? "checkmark.circle" : "circle")
                            .font(.callout)
                    }
                }
                if let reason = panel.activity?.reason {
                    Text(verbatim: reason.isEmpty ? L("secretary.overlay.needs_input") : reason)
                        .textSelection(.enabled)
                }
            }
            if let error = panel.error {
                Text(verbatim: error).foregroundStyle(Theme.danger).textSelection(.enabled)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct OverlayComposer: View {
    let store: CoreStore
    @Bindable var panel: SecretaryOverlayState
    let senator: SessionLine?
    let canCycle: Bool

    private var text: Binding<String> {
        guard let id = senator?.sessionId else { return $panel.draft }
        return Binding(
            get: { panel.senatorDrafts[id] ?? "" },
            set: { panel.senatorDrafts[id] = $0.isEmpty ? nil : $0 }
        )
    }

    private var busy: Bool {
        guard let senator else { return panel.working }
        return panel.senatorPosting != nil || store.isBusy("say:\(senator.sessionId)")
    }

    private var newThread: (() -> Void)? {
        guard senator == nil else { return nil }
        return { if !panel.posting { panel.newThread() } }
    }

    var body: some View {
        let placeholder = senator.map { L("session.say_placeholder", $0.shortDisplayName) }
            ?? L("secretary.placeholder")
        let cycle: (() -> Void)? = canCycle ? { store.cycleOverlayTarget() } : nil
        MessageComposer(
            text: text,
            label: L(senator == nil ? "secretary.ask" : "session.say"),
            placeholder: placeholder,
            autofocus: true,
            maximumEditorHeight: 64,
            onCancel: { panel.expanded = false },
            onNew: newThread,
            onEmptyTab: cycle,
            busy: busy,
            online: store.state.online,
            send: send
        )
        // Give each recipient's draft its own AppKit editor state.
        .id(senator?.sessionId)
    }

    private func send() {
        if let senator {
            Task { await store.sendSenatorOverlay(to: senator) }
        } else {
            store.sendSecretaryOverlay(panel.draft)
        }
    }
}

private struct OverlayHeader: View {
    let senator: SessionLine?
    let committee: String?
    let canCycle: Bool
    let unread: Bool
    let posting: Bool
    let onCycle: () -> Void
    let onNew: () -> Void
    let onOpen: () -> Void
    let onClose: () -> Void

    var body: some View {
        HStack(spacing: 8) {
            if canCycle {
                Button(action: onCycle) { targetLabel }
                    .buttonStyle(.plain)
                    .help(L("secretary.overlay.cycle_target"))
                    .accessibilityHint(L("secretary.overlay.cycle_target"))
            } else {
                targetLabel
            }
            Spacer(minLength: 0)
            if senator == nil {
                icon("plus", L("secretary.overlay.new"), action: onNew).disabled(posting)
                icon("arrow.up.right.square", L("secretary.overlay.open"), action: onOpen)
            } else if unread {
                Image(systemName: "sparkle")
                    .foregroundStyle(Theme.primary)
                    .accessibilityLabel(L("secretary.overlay.reply_ready"))
            }
            icon("xmark", L("secretary.overlay.close"), action: onClose)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }

    private var targetLabel: some View {
        HStack(spacing: 6) {
            if let senator {
                if senator.chair {
                    Image(systemName: "crown.fill")
                        .foregroundStyle(Theme.attention)
                        .accessibilityLabel(L("committees.chair"))
                } else {
                    Circle()
                        .fill(senator.status.tint)
                        .frame(width: 7, height: 7)
                        .accessibilityLabel(senator.status.label)
                }
                Text(verbatim: senator.shortDisplayName)
            } else {
                Image(systemName: "sparkle").accessibilityHidden(true)
                Text(verbatim: committee.map { L("secretary.overlay.context", $0) } ?? L("sidebar.secretary"))
            }
        }
        .font(.callout.weight(.medium))
        .lineLimit(1)
        .padding(.horizontal, 9)
        .padding(.vertical, 5)
        .background(Theme.containerHigh, in: Capsule())
        .contentShape(Capsule())
        .accessibilityElement(children: .combine)
    }

    private func icon(_ symbol: String, _ title: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol).frame(width: 20, height: 20)
        }
        .buttonStyle(.plain)
        .help(title)
        .accessibilityLabel(title)
    }
}
