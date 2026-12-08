import SenateCore
import SwiftUI

/// Owned by CoreStore so closing the panel or navigating leaves its work running.
@Observable
final class SecretaryOverlayState {
    static let livePeekKey = "secretaryLivePeek"

    var expanded = false
    var draft = ""
    var excludedContext: String?
    private(set) var posting = false
    private(set) var working = false
    private(set) var unread = false
    private(set) var activity: SecretaryActivity?
    private(set) var error: String?
    private(set) var lastActivity: ContinuousClock.Instant?
    private var receipt: SecretaryReceipt?
    @ObservationIgnored private var request: Task<Void, Never>?

    var recentlyActive: Bool {
        working || lastActivity.map { $0.duration(to: .now) <= .seconds(15) } == true
    }

    func open() {
        unread = false
        expanded = true
    }

    func toggle() {
        if expanded { expanded = false } else { open() }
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
        excludedContext = nil
    }

    func send(_ body: String, context: String?, core: AppCore) {
        let prompt = body.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !working, !prompt.isEmpty else { return }
        let body = context.map { "\(prompt)\n\n[ctx: \($0)]" } ?? prompt
        let thread = receipt?.root
        draft = ""
        excludedContext = nil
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
                        if let self { unread = !expanded }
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
    var secretaryContext: String? {
        switch place {
        case let .session(id):
            guard let session = session(id) else { return nil }
            return [session.committee, session.shortDisplayName].compactMap { $0 }.joined(separator: " · ")
        case let .thread(key):
            guard let separator = key.lastIndex(of: ":") else { return nil }
            return "\(key[..<separator]) #\(key[key.index(after: separator)...])"
        case let .committee(name), let .threads(name):
            return name.isEmpty ? nil : name
        case let .desk(item):
            return "\(item.committee) #\(item.seq)"
        default:
            return nil
        }
    }

    func sendSecretaryOverlay(_ body: String, forceContext: Bool = false) {
        guard state.online, let core = core as? AppCore else { return }
        let context = secretaryContext
        let includeContext = forceContext || secretaryOverlay.excludedContext != context
        secretaryOverlay.send(body, context: includeContext ? context : nil, core: core)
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
        return L("secretary.overlay.shortcut")
    }

    private var card: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            Divider()
            if panel.working || panel.activity != nil || panel.error != nil {
                ScrollView {
                    activity.padding(12)
                }
                .defaultScrollAnchor(.bottom, for: .sizeChanges)
                .frame(maxHeight: 196)
                .fixedSize(horizontal: false, vertical: true)
            }
            MessageComposer(
                text: $panel.draft,
                label: L("secretary.ask"),
                placeholder: L("secretary.placeholder"),
                autofocus: true,
                maximumEditorHeight: 64,
                onCancel: { panel.expanded = false },
                onNew: { if !panel.posting { panel.newThread() } },
                busy: panel.working,
                online: store.state.online
            ) {
                store.sendSecretaryOverlay(panel.draft)
            }
        }
        .frame(width: 400)
        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .overlay {
            RoundedRectangle(cornerRadius: Theme.Radius.card).strokeBorder(Theme.outline, lineWidth: 0.75)
                .allowsHitTesting(false)
        }
        .shadow(color: .black.opacity(0.22), radius: 18, y: 5)
        .onExitCommand { panel.expanded = false }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(L("sidebar.secretary"))
    }

    private var header: some View {
        HStack(spacing: 8) {
            Label(L("sidebar.secretary"), systemImage: "sparkle")
                .font(.headline)
            if let context = store.secretaryContext {
                let included = panel.excludedContext != context
                Button {
                    panel.excludedContext = included ? context : nil
                } label: {
                    Text(verbatim: L(included ? "secretary.overlay.context" : "secretary.overlay.context_off", context))
                        .lineLimit(1)
                        .font(.caption)
                }
                .buttonStyle(.bordered)
                .tint(included ? Theme.primary : .secondary)
                .help(L("secretary.overlay.toggle_context", context))
            }
            Spacer(minLength: 0)
            icon("plus", L("secretary.overlay.new")) { panel.newThread() }.disabled(panel.posting)
            icon("arrow.up.right.square", L("secretary.overlay.open")) { store.select(.secretary) }
            icon("xmark", L("secretary.overlay.close")) { panel.expanded = false }
        }
        .padding(12)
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

    private func icon(_ symbol: String, _ title: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol).frame(width: 20, height: 20)
        }
        .buttonStyle(.plain)
        .help(title)
        .accessibilityLabel(title)
    }
}
