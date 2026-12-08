import SenateCore
import SwiftUI

enum OverlayTarget: Hashable {
    case secretary(committee: String?)
    case senator(committee: String, alias: String, senator: String)

    var title: String {
        switch self {
        case let .secretary(committee):
            committee.map { L("secretary.overlay.context", $0) } ?? L("sidebar.secretary")
        case let .senator(committee, alias, _):
            "\(alias) · \(committee)"
        }
    }
}

struct SecretaryContext {
    let committee: String
    let detail: String
}

struct OverlayTask: Identifiable {
    enum Status: Equatable {
        case idle, sending, waiting, replied, error(String)

        var working: Bool { self == .sending || self == .waiting }
    }

    let id = UUID()
    let target: OverlayTarget
    /// Snapshot used for Secretary prompts even after the person changes page.
    let context: String?
    var draft = ""
    var receipt: SecretaryReceipt?
    var threadRoot: UInt64? { receipt?.root }
    var committee: String? { receipt?.committee }
    var prompt: String?
    var activity: SecretaryActivity?
    var status: Status = .idle
    var unread = false
}

/// Owned by CoreStore so collapsing the panel or navigating leaves each task running.
@Observable
final class SecretaryOverlayState {
    static let livePeekKey = "secretaryLivePeek"

    private(set) var tasks: [OverlayTask] = []
    private(set) var activeTaskID: UUID?
    private(set) var expanded = false
    private var lastSecretaryActivity: ContinuousClock.Instant?
    @ObservationIgnored private var requests: [UUID: Task<Void, Never>] = [:]

    var activeTask: OverlayTask? { tasks.first { $0.id == activeTaskID } }

    func draft(for id: UUID) -> String { tasks.first { $0.id == id }?.draft ?? "" }
    var workingCount: Int { tasks.count { $0.status.working } }
    var unreadCount: Int { tasks.count { $0.unread } }
    var hasAttention: Bool { workingCount > 0 || unreadCount > 0 }
    var showsCollapsedPill: Bool { !expanded && hasAttention }

    var recentlyActive: Bool {
        tasks.contains {
            if case .secretary = $0.target { return $0.status.working }
            return false
        } || lastSecretaryActivity.map { $0.duration(to: .now) <= .seconds(15) } == true
    }

    func expand() {
        expanded = true
        // A reply advertised by the collapsed pill should be reachable immediately.
        if let id = tasks.first(where: \.unread)?.id ?? activeTaskID {
            select(id)
        }
    }

    func collapse() { expanded = false }

    @discardableResult
    func addTask(_ target: OverlayTarget, context: String? = nil) -> UUID {
        let task = OverlayTask(target: target, context: context)
        tasks.append(task)
        expanded = true
        select(task.id)
        return task.id
    }

    func select(_ id: UUID) {
        guard let index = tasks.firstIndex(where: { $0.id == id }) else { return }
        activeTaskID = id
        if expanded { tasks[index].unread = false }
    }

    func close(_ id: UUID) {
        guard let index = tasks.firstIndex(where: { $0.id == id }),
              !tasks[index].status.working else { return }
        tasks.remove(at: index)
        if activeTaskID == id {
            activeTaskID = nil
            if !tasks.isEmpty { select(tasks[min(index, tasks.count - 1)].id) }
        }
    }

    func setDraft(_ text: String, for id: UUID) {
        updateTask(id) { $0.draft = text }
    }

    func reset() {
        for request in requests.values { request.cancel() }
        requests.removeAll()
        tasks.removeAll()
        activeTaskID = nil
        collapse()
        lastSecretaryActivity = nil
    }

    @discardableResult
    func send(
        _ id: UUID,
        post: @escaping (OverlayTask, String) async throws -> SecretaryReceipt,
        readActivity: @escaping (SecretaryReceipt) async throws -> SecretaryActivity
    ) -> Task<Void, Never>? {
        guard let task = tasks.first(where: { $0.id == id }), !task.status.working else { return nil }
        let prompt = task.draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !prompt.isEmpty else { return nil }
        updateTask(id) {
            $0.draft = ""
            $0.prompt = prompt
            $0.activity = nil
            $0.status = .sending
            $0.unread = false
        }
        recordActivity(task.target)
        let request = Task { [weak self] in
            defer { self?.requests[id] = nil }
            do {
                try Task.checkCancellation()
                let receipt = try await post(task, prompt)
                try Task.checkCancellation()
                self?.updateTask(id) {
                    $0.receipt = receipt
                    $0.status = .waiting
                }
                let deadline = ContinuousClock.now.advanced(by: .seconds(900))
                while !Task.isCancelled, self != nil, ContinuousClock.now < deadline {
                    let next = try await readActivity(receipt)
                    try Task.checkCancellation()
                    self?.receive(next, id: id)
                    if next.reply != nil { return }
                    try await Task.sleep(for: .seconds(1))
                }
                try Task.checkCancellation()
                self?.updateTask(id) { $0.status = .error(L("secretary.overlay.timeout")) }
                self?.recordActivity(task.target)
            } catch {
                guard !Task.isCancelled else { return }
                self?.updateTask(id) {
                    if $0.status == .sending, $0.draft.isEmpty { $0.draft = task.draft }
                    $0.status = .error(describe(error))
                }
                self?.recordActivity(task.target)
            }
        }
        requests[id] = request
        return request
    }

    private func receive(_ activity: SecretaryActivity, id: UUID) {
        guard let index = tasks.firstIndex(where: { $0.id == id }),
              tasks[index].activity != activity else { return }
        var task = tasks[index]
        task.activity = activity
        if activity.reply != nil {
            task.status = .replied
            let visible = expanded && activeTaskID == id
            task.unread = !visible
        }
        tasks[index] = task
        recordActivity(task.target)
    }

    private func updateTask(_ id: UUID, _ update: (inout OverlayTask) -> Void) {
        guard let index = tasks.firstIndex(where: { $0.id == id }) else { return }
        update(&tasks[index])
    }

    private func recordActivity(_ target: OverlayTarget) {
        if case .secretary = target { lastSecretaryActivity = .now }
    }
}

extension CoreStore {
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

    var overlaySenatorTarget: OverlayTarget? {
        guard case let .session(id) = place, let session = session(id),
              let committee = session.committee, !committee.isEmpty,
              session.mention.hasPrefix("[senator::"), session.mention.hasSuffix("]") else { return nil }
        return .senator(committee: committee, alias: session.shortDisplayName,
                        senator: String(session.mention.dropFirst().dropLast()))
    }

    var overlaySecretaryTarget: OverlayTarget {
        .secretary(committee: secretaryOverlayContext?.committee)
    }

    var overlayTargets: [OverlayTarget] {
        var targets = [overlaySecretaryTarget]
        if let senator = overlaySenatorTarget { targets.append(senator) }
        if secretaryOverlayContext != nil { targets.append(.secretary(committee: nil)) }
        return targets
    }

    func toggleSecretaryOverlay() {
        quickJumpShown = false
        if secretaryOverlay.expanded {
            secretaryOverlay.collapse()
        } else if secretaryOverlay.tasks.isEmpty {
            addOverlayTask(overlaySecretaryTarget)
        } else {
            secretaryOverlay.expand()
        }
    }

    @discardableResult
    func addOverlayTask(_ target: OverlayTarget) -> UUID {
        let context: String? = if case let .secretary(committee?) = target {
            secretaryOverlayContext.flatMap { $0.committee == committee ? $0.detail : nil } ?? committee
        } else {
            nil
        }
        return secretaryOverlay.addTask(target, context: context)
    }

    func askSecretaryFromQuickJump(_ text: String) {
        quickJumpShown = false
        let id = addOverlayTask(overlaySecretaryTarget)
        secretaryOverlay.setDraft(text, for: id)
        sendOverlayTask(id)
    }

    func sendOverlayTask(_ id: UUID) {
        guard state.online, let core = core as? AppCore else { return }
        secretaryOverlay.send(id) { task, prompt in
            switch task.target {
            case .secretary:
                let body = task.context.map { "\(prompt)\n\n[ctx: \($0)]" } ?? prompt
                return try await sendSecretaryPrompt(core: core, body: body, thread: task.threadRoot)
            case let .senator(committee, _, senator):
                return try await sendSenatorOverlayPrompt(core: core, committee: committee, senator: senator,
                                                          body: prompt, thread: task.threadRoot)
            }
        } readActivity: { receipt in
            try await secretaryActivity(core: core, receipt: receipt)
        }
    }
}

struct SecretaryToolbarItem: View {
    let store: CoreStore

    var body: some View {
        let panel = store.secretaryOverlay
        Button(action: store.toggleSecretaryOverlay) {
            Label(L("sidebar.secretary"), systemImage: "sparkle")
                .labelStyle(.iconOnly)
                .foregroundStyle(panel.hasAttention ? Theme.primary : .primary)
                .overlay(alignment: .topTrailing) {
                    if panel.hasAttention {
                        Circle().fill(Theme.primary).frame(width: 5, height: 5)
                            .offset(x: 3, y: -2)
                    }
                }
        }
        .help(L("secretary.overlay.toggle"))
        .accessibilityValue(panel.unreadCount > 0 ? L("secretary.overlay.reply_ready")
                            : panel.workingCount > 0 ? L("status.working") : "")
        .accessibilityIdentifier("secretary-overlay-toggle")
    }
}

struct SecretaryOverlay: View {
    let store: CoreStore

    private var panel: SecretaryOverlayState { store.secretaryOverlay }

    var body: some View {
        if panel.expanded {
            expandedPanel.padding(12)
        } else if panel.showsCollapsedPill {
            collapsedPill.padding(12)
        }
    }

    private var expandedPanel: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            if let task = panel.activeTask {
                Divider()
                Text(verbatim: task.target.title)
                    .font(.callout.weight(.medium))
                    .lineLimit(1)
                    .padding(.horizontal, 12)
                    .padding(.top, 8)
                if task.prompt != nil {
                    ScrollView {
                        activity(for: task).padding(12)
                    }
                    .defaultScrollAnchor(.bottom, for: .sizeChanges)
                    .frame(maxHeight: 196)
                    .fixedSize(horizontal: false, vertical: true)
                    .id(task.id)
                }
                composer(for: task)
            }
        }
        .frame(width: 400)
        .background(.regularMaterial, in: .rect(cornerRadius: 16))
        .clipShape(.rect(cornerRadius: 16))
        .overlay {
            RoundedRectangle(cornerRadius: 16)
                .strokeBorder(.primary.opacity(0.12), lineWidth: 0.5)
                .allowsHitTesting(false)
        }
        .shadow(color: .black.opacity(0.18), radius: 12, y: 4)
        .onExitCommand(perform: panel.collapse)
        .accessibilityElement(children: .contain)
        .accessibilityLabel(L("secretary.overlay.title"))
        .accessibilityIdentifier("secretary-overlay")
    }

    private var collapsedPill: some View {
        Button(action: store.toggleSecretaryOverlay) {
            HStack(spacing: 8) {
                Image(systemName: "sparkle").accessibilityHidden(true)
                if panel.workingCount > 0 {
                    Label("\(panel.workingCount)", systemImage: "circle.dotted")
                        .accessibilityLabel("\(L("status.working")) \(panel.workingCount)")
                }
                if panel.unreadCount > 0 {
                    Label("\(panel.unreadCount)", systemImage: "checkmark")
                        .foregroundStyle(Theme.primary)
                        .accessibilityLabel("\(L("secretary.overlay.reply_ready")) \(panel.unreadCount)")
                }
            }
            .font(.callout.weight(.medium))
            .padding(.horizontal, 12)
            .padding(.vertical, 7)
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .glassEffect(.regular.interactive(), in: .capsule)
        .help(L("secretary.overlay.toggle"))
        .accessibilityIdentifier("secretary-overlay-collapsed")
    }

    private var header: some View {
        HStack(spacing: 8) {
            ScrollViewReader { proxy in
                ScrollView(.horizontal) {
                    HStack(spacing: 5) {
                        ForEach(panel.tasks) { task in taskPill(task).id(task.id) }
                    }
                }
                .scrollIndicators(.hidden)
                .frame(height: 24)
                .onChange(of: panel.activeTaskID, initial: true) { _, id in
                    if let id { proxy.scrollTo(id) }
                }
            }
            Menu {
                ForEach(store.overlayTargets, id: \.self) { target in
                    Button(target.title) { store.addOverlayTask(target) }
                }
            } label: {
                Image(systemName: "plus")
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .help(L("secretary.overlay.new"))
            .accessibilityLabel(L("secretary.overlay.new"))
            if let task = panel.activeTask, case .secretary = task.target {
                Button { store.select(.secretary) } label: {
                    Image(systemName: "arrow.up.right.square")
                }
                .buttonStyle(.plain)
                .help(L("secretary.overlay.open"))
                .accessibilityLabel(L("secretary.overlay.open"))
            }
            Button(action: panel.collapse) {
                Image(systemName: "chevron.up").frame(width: 20, height: 20)
            }
            .buttonStyle(.plain)
            .help(L("secretary.overlay.close"))
            .accessibilityLabel(L("secretary.overlay.close"))
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
    }

    private func taskPill(_ task: OverlayTask) -> some View {
        HStack(spacing: 4) {
            Button { panel.select(task.id) } label: {
                HStack(spacing: 4) {
                    switch task.target {
                    case let .secretary(committee):
                        Label(committee ?? L("sidebar.secretary"), systemImage: "sparkle")
                            .lineLimit(1)
                            .frame(maxWidth: 100)
                    case let .senator(_, alias, _):
                        Text(verbatim: alias).lineLimit(1).frame(maxWidth: 100)
                    }
                    if task.status.working {
                        Image(systemName: "circle.dotted").accessibilityLabel(L("status.working"))
                    } else if task.status == .replied {
                        Image(systemName: "checkmark")
                            .accessibilityLabel(L("secretary.overlay.reply_ready"))
                    } else if case .error = task.status {
                        Image(systemName: "exclamationmark.circle").foregroundStyle(Theme.danger)
                    }
                    if task.unread {
                        Circle().fill(Theme.primary).frame(width: 5, height: 5)
                            .accessibilityLabel(L("status.unread"))
                    }
                }
                .contentShape(Rectangle())
            }
            .help(task.target.title)
            .accessibilityLabel(task.target.title)
            .accessibilityAddTraits(panel.activeTaskID == task.id ? .isSelected : [])
            if !task.status.working {
                Button { panel.close(task.id) } label: {
                    Image(systemName: "xmark").font(.system(size: 8, weight: .semibold))
                        .foregroundStyle(.secondary)
                        .frame(width: 16, height: 16)
                        .contentShape(Rectangle())
                }
                .help(L("a11y.dismiss"))
                .accessibilityLabel(L("a11y.dismiss"))
            }
        }
        .buttonStyle(.plain)
        .font(.caption.weight(.medium))
        .padding(.horizontal, 7)
        .frame(height: 24)
        .background(panel.activeTaskID == task.id ? Theme.containerHigh : .clear, in: Capsule())
        .overlay { Capsule().strokeBorder(.primary.opacity(0.12), lineWidth: 0.5).allowsHitTesting(false) }
    }

    private func activity(for task: OverlayTask) -> some View {
        VStack(alignment: .leading, spacing: 7) {
            if let prompt = task.prompt {
                Text(verbatim: prompt).foregroundStyle(.secondary).textSelection(.enabled)
            }
            if let reply = task.activity?.reply {
                Text(verbatim: reply).textSelection(.enabled)
            } else {
                if task.status.working {
                    Text(verbatim: task.activity?.progress
                         ?? L(task.status == .sending ? "secretary.overlay.sending" : "secretary.overlay.sent"))
                        .foregroundStyle(.secondary)
                }
                ForEach(Array((task.activity?.steps ?? []).enumerated()), id: \.offset) { _, step in
                    Label(step.label, systemImage: step.done ? "checkmark.circle" : "circle")
                        .font(.callout)
                }
                if let reason = task.activity?.reason {
                    Text(verbatim: reason.isEmpty ? L("secretary.overlay.needs_input") : reason)
                        .textSelection(.enabled)
                }
            }
            if case let .error(message) = task.status {
                Text(verbatim: message).foregroundStyle(Theme.danger).textSelection(.enabled)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func composer(for task: OverlayTask) -> some View {
        let placeholder: String
        switch task.target {
        case .secretary: placeholder = L("secretary.placeholder")
        case let .senator(_, alias, _): placeholder = L("session.say_placeholder", alias)
        }
        return MessageComposer(
            text: Binding(
                get: { panel.draft(for: task.id) },
                set: { panel.setDraft($0, for: task.id) }
            ),
            label: L("secretary.ask"),
            placeholder: placeholder,
            autofocus: true,
            maximumEditorHeight: 64,
            onCancel: panel.collapse,
            onNew: { store.addOverlayTask(store.overlaySecretaryTarget) },
            busy: task.status.working,
            online: store.state.online,
            send: { store.sendOverlayTask(task.id) }
        )
        .id(task.id)
    }
}
