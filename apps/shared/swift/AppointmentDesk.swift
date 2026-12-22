import SwiftUI
import SenateCore

extension AppointmentStatus {
    var title: String {
        switch self {
        case .open: L("ap.open")
        case .approved: L("ap.approved")
        case .applied: L("ap.applied")
        case .refused: L("ap.refused")
        case .expired: L("ap.expired")
        case .sessionEnded: L("ap.ended")
        case .superseded: L("ap.changed")
        case .grantRefused: L("ap.failed")
        }
    }
}

extension AppointmentBy {
    var attribution: String {
        switch self {
        case let .person(speaker, machine, checked):
            [speaker, machine, L(checked ? "ap.checked" : "ap.unchecked")].compactMap { $0 }.joined(separator: " · ")
        case let .session(speaker, session, machine, _):
            [speaker, L("ap.session", session), machine].joined(separator: " · ")
        }
    }
}

struct AppointmentDetail: View {
    @Environment(\.locale) private var locale
    @Environment(\.dynamicTypeSize) private var typeSize
    let card: AppointmentView
    let decide: (AppointmentChoice) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label(card.state.title, systemImage: card.state == .open ? "clock" : "doc.text")
                .font(.subheadline.weight(.semibold)).foregroundStyle(.secondary)
            Text(verbatim: card.question).font(.title2.weight(.semibold))
            if !card.removal {
                Text(verbatim: "\(card.senator) · \(card.machine)\n\(card.sessionId)").font(.callout)
                if card.quotedAlias != nil || card.quotedNote != nil {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(L("ap.words")).font(.caption.bold()).foregroundStyle(.secondary)
                        if let alias = card.quotedAlias { Text(verbatim: alias) }
                        if let note = card.quotedNote { Text(verbatim: note) }
                    }
                    .padding(12).frame(maxWidth: .infinity, alignment: .leading)
                    .background(.quaternary, in: RoundedRectangle(cornerRadius: 12))
                    .accessibilityElement(children: .combine)
                }
                if card.recentRefusal { Label(L("ap.recent"), systemImage: "exclamationmark.triangle") }
            }
            if let chair = card.chairNow { Text(verbatim: chair) }
            if let by = card.decidedBy {
                Divider()
                Text(L("ap.by", by.attribution)).font(.callout.weight(.medium))
                if let date = card.decidedAt { Text(date, format: .dateTime.year().month().day().hour().minute()).font(.caption) }
            }
            if !card.completed.isEmpty { Text(L("ap.done", card.completed.joined(separator: ", "))) }
            if !card.pending.isEmpty { Text(L("ap.pending", card.pending.joined(separator: ", "))) }
            if let reason = card.reason { Text(verbatim: reason) }
            if card.state == .open {
                Text(L("ap.until", card.expiresAt.formatted(.dateTime.year().month().day().hour().minute().locale(locale)))).foregroundStyle(.secondary)
                let layout = typeSize.isAccessibilitySize ? AnyLayout(VStackLayout(spacing: 12)) : AnyLayout(HStackLayout())
                layout {
                    Button(L("ap.no"), role: .destructive) { decide(.refuse(id: card.id)) }
                        .buttonStyle(.bordered)
                    if !typeSize.isAccessibilitySize { Spacer() }
                    Button(L("ap.yes")) { decide(.approve(id: card.id)) }
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut(.return, modifiers: .command)
                }
            } else if card.state == .approved {
                Button(L("ap.continue")) { decide(.approve(id: card.id)) }.buttonStyle(.borderedProminent)
            } else if card.state == .refused && !card.removal {
                if let by = card.retryAllowedBy {
                    Text(L("ap.allowed", by.attribution))
                } else {
                    Button(L("ap.allow")) { decide(.allowRetry(id: card.id)) }
                }
            }
        }.fixedSize(horizontal: false, vertical: true)
    }
}

struct AppointmentReviewDetail: View {
    let review: AppointmentReview
    let overview: AppointmentOverview
    let confirm: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(L("ap.review")).font(.title2.bold())
            Text(L("ap.rights"))
            ForEach(review.committees, id: \.committee) { row in
                Divider()
                Text(verbatim: row.committee).font(.headline)
                Text(verbatim: row.chair)
                Text(verbatim: row.authority).font(.callout).foregroundStyle(.secondary)
                ForEach(row.secretaries, id: \.self) { Text(L("ap.secretary", $0)) }
            }
            if !review.joints.isEmpty {
                Divider()
                Text("Joint").font(.headline)
                Text(L("ap.joint")).font(.callout)
                ForEach(review.joints, id: \.self) { Text(verbatim: $0) }
            }
            Divider()
            if review.enabled && !review.pending {
                Label(L("ap.enabled"), systemImage: "checkmark.circle")
            } else if overview.canEnable {
                Button(L(review.pending ? "ap.resume" : "ap.enable"), action: confirm)
                    .buttonStyle(.borderedProminent)
                    .keyboardShortcut(.return, modifiers: .command)
            } else {
                Label(L("ap.local", overview.machine), systemImage: "desktopcomputer")
            }
        }
        .fixedSize(horizontal: false, vertical: true)
    }
}

struct AppointmentDesk: View {
    let core: any AppCoreProtocol
    let verify: @MainActor (String) async throws -> Bool
    @Binding var hasWork: Bool
    @Environment(\.scenePhase) private var phase
    @State private var panel = AppointmentPanel()
    @State private var showing = false
    @State private var notice = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let overview = panel.overview {
                if notice && phase == .active {
                    Text(L("ap.notice")).font(.callout)
                        #if os(iOS)
                        .onScrollVisibilityChange(threshold: 0.5) { visible in
                            if visible { UserDefaults.standard.set(true, forKey: noticeKey(overview)) }
                        }
                        #else
                        .onAppear { UserDefaults.standard.set(true, forKey: noticeKey(overview)) }
                        #endif
                        .onDisappear {
                            if UserDefaults.standard.bool(forKey: noticeKey(overview)) { notice = false }
                        }
                }
                Button {
                    showing = true
                    if !overview.enabled || overview.pending { loadReview() }
                } label: {
                    HStack {
                        Label(L(overview.enabled ? "ap.title" : "ap.review"), systemImage: "person.badge.key")
                        Spacer()
                        if !panel.cards.isEmpty { Text(L("ap.count", String(panel.cards.count))).bold() }
                        Image(systemName: "chevron.right").accessibilityHidden(true)
                    }.contentShape(Rectangle())
                }.buttonStyle(.plain)
            } else if panel.stale {
                Text(L("ap.offline")).font(.callout).foregroundStyle(.secondary)
            }
        }
        .onChange(of: panel.hasWork) { _, value in hasWork = value }
        .onDisappear {
            showing = false
            panel.clear()
            hasWork = false
        }
        .task(id: phase) {
            guard phase == .active else { return }
            while !Task.isCancelled {
                await refresh()
                try? await Task.sleep(for: .seconds(5))
            }
        }
        .sheet(isPresented: $showing, onDismiss: reset) {
            VStack(spacing: 0) {
                HStack {
                    if panel.selected != nil || panel.review != nil {
                        Button(L("ap.back"), action: reset).disabled(panel.busy)
                    }
                    Spacer()
                    if panel.busy { ProgressView().controlSize(.small) }
                    Button(L("ap.close")) { showing = false }.keyboardShortcut(.cancelAction).disabled(panel.busy)
                }.padding()
                Divider()
                ScrollView {
                    VStack(alignment: .leading, spacing: 16) {
                        if let message = panel.status { Label(message, systemImage: "info.circle").foregroundStyle(.secondary) }
                        if let selected = panel.selected {
                            AppointmentDetail(card: selected) { choice in
                                launch {
                                    await panel.decide(choice, on: selected, verify: verify) {
                                        try await core.appointmentDesk(choice: $0, userVerified: $1)
                                    }
                                }
                            }
                        } else if let review = panel.review, let overview = panel.overview {
                            AppointmentReviewDetail(review: review, overview: overview) {
                                launch {
                                    await panel.enable(review, write: { try await core.enableAppointments(snapshot: $0) },
                                                       reload: { try await core.appointmentReview() })
                                }
                            }
                        } else if let overview = panel.overview {
                            menu(overview)
                        }
                    }.frame(maxWidth: .infinity, alignment: .leading).padding(20).disabled(panel.actionsDisabled)
                }
            }
            .interactiveDismissDisabled(panel.busy)
            #if os(macOS)
            .frame(width: 530, height: 540)
            #endif
        }
    }

    @ViewBuilder private func menu(_ o: AppointmentOverview) -> some View {
        Text(L("ap.title")).font(.title2.bold())
        ForEach(panel.cards, id: \.id) { card in
            Button {
                panel.select(card)
                launch()
            } label: {
                VStack(alignment: .leading, spacing: 5) {
                    Text(card.state.title).font(.caption.weight(.medium)).foregroundStyle(.secondary)
                    Text(verbatim: card.question).multilineTextAlignment(.leading)
                }.frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
            }.buttonStyle(.plain)
            Divider()
        }
        if !o.enabled { Text(L("ap.notice")) }
        Button(L("ap.review")) { loadReview() }
        ForEach(o.scopes, id: \.senator) { scope in
            Divider()
            Text(L("ap.secretary", scope.senator)).font(.headline)
            if !scope.pending.isEmpty { Text(L("ap.pending", scope.pending.joined(separator: ", "))) }
            ForEach(scope.committees, id: \.self) { committee in
                Button(L("ap.remove", committee)) { remove(scope, committee) }
            }
            Button(L("ap.all"), role: .destructive) { remove(scope, nil) }
                .accessibilityLabel(L("ap.all") + " · " + scope.senator)
        }
    }

    private func reset() {
        panel.reset()
        notice = false
    }

    nonisolated private func noticeKey(_ o: AppointmentOverview) -> String { "appointment.review." + o.key }

    private func loadReview() {
        launch { await panel.loadReview { try await core.appointmentReview() } }
    }

    private func launch(_ action: @escaping @MainActor () async -> Void = {}) {
        let start = panel.revision
        let key = panel.overview?.key
        Task {
            guard panel.current(start), showing else { return }
            await action()
            guard showing, panel.overview?.key == key else { return }
            await refresh()
        }
    }

    private func refresh() async {
        let oldKey = panel.overview?.key
        await panel.refresh(overview: { try await core.appointmentOverview() },
                            desk: { try await core.appointmentDesk(choice: $0, userVerified: false) })
        guard let overview = panel.overview, !Task.isCancelled else { return }
        if overview.key != oldKey {
            notice = !UserDefaults.standard.bool(forKey: noticeKey(overview))
        }
        if overview.enabled || overview.pending { notice = false }
    }

    private func remove(_ scope: SecretaryCoverage, _ committee: String?) {
        launch {
            await panel.remove {
                let choice = AppointmentChoice.reviewRemoval(senator: scope.senator, committee: committee)
                return try await core.appointmentDesk(choice: choice, userVerified: false).first
            }
        }
    }
}

// A response belongs to the Senate, Speaker and item that started it.
// Invalidate outstanding reads before exposing a new identity or selection.
@MainActor @Observable
final class AppointmentPanel {
    var overview: AppointmentOverview?
    var cards: [AppointmentView] = []
    var selected: AppointmentView?
    var review: AppointmentReview?
    var message: String?
    var checking = false
    var busy = false
    private(set) var revision = 0
    private(set) var stale = false

    var actionsDisabled: Bool { busy || stale || checking }

    var status: String? {
        if checking { return L("ap.unknown") }
        return stale ? L("ap.offline") : message
    }

    var hasWork: Bool {
        guard let overview else { return false }
        return !cards.isEmpty || !overview.enabled || overview.pending
    }

    func reset() {
        revision += 1
        selected = nil
        review = nil
        message = nil
        checking = false
        busy = false
    }

    func clear() {
        reset()
        overview = nil
        cards = []
        stale = false
    }

    func select(_ card: AppointmentView?) {
        reset()
        selected = card
    }

    func current(_ start: Int) -> Bool { revision == start && !Task.isCancelled }

    func refresh(overview read: () async throws -> AppointmentOverview,
                 desk: (AppointmentChoice) async throws -> [AppointmentView]) async {
        var start = revision
        do {
            let o = try await read()
            guard current(start) else { return }
            if overview?.key != o.key {
                clear()
                start = revision
            }
            overview = o
            let rows = o.enabled ? try await desk(.list) : []
            guard current(start) else { return }
            cards = rows
            if let card = selected, stale || checking || card.state == .open || card.state == .approved {
                let result = try await desk(.show(id: card.id)).first
                guard current(start) else { return }
                guard let result, result.id == card.id else { return markStale() }
                if result != card || checking { select(result) }
            }
            stale = false
        } catch {
            if current(start) { markStale() }
        }
    }

    private func markStale() {
        // Invalidate older reads and any verification still in flight.
        revision += 1
        busy = false
        stale = true
    }

    func run(_ operation: (Int) async throws -> Void) async {
        guard !actionsDisabled, overview != nil else { return }
        revision += 1
        let start = revision
        busy = true
        message = nil
        checking = false
        defer {
            if start == revision {
                busy = false
                revision += 1
            }
        }
        do { try await operation(start) }
        catch {
            guard current(start) else { return }
            switch error {
            case let CoreError.Invalid(text), let CoreError.Failed(text),
                 let CoreError.Setup(text), let CoreError.Stale(text):
                message = text
            default: message = error.localizedDescription
            }
        }
    }

    func loadReview(_ read: () async throws -> AppointmentReview) async {
        await run { start in
            let result = try await read()
            guard current(start) else { return }
            review = result
        }
    }

    func remove(_ read: () async throws -> AppointmentView?) async {
        await run { start in
            let result = try await read()
            guard current(start) else { return }
            select(result)
        }
    }

    func enable(_ saved: AppointmentReview, write: (String) async throws -> [String],
                reload: () async throws -> AppointmentReview) async {
        guard overview?.canEnable == true, review?.snapshot == saved.snapshot else { return }
        await run { start in
            do {
                let skipped = try await write(saved.snapshot)
                guard current(start) else { return }
                message = skipped.isEmpty ? L("ap.enabled") : L("ap.skipped", skipped.joined(separator: ", "))
            } catch {
                guard current(start) else { return }
                if case let CoreError.Failed(text) = error { message = text }
                else { message = error.localizedDescription }
            }
            review = nil
            let fresh = try? await reload()
            guard current(start) else { return }
            review = fresh
        }
    }

    func decide(_ choice: AppointmentChoice, on card: AppointmentView,
                verify: @MainActor (String) async throws -> Bool,
                call: @MainActor (AppointmentChoice, Bool) async throws -> [AppointmentView]) async {
        guard let overview, selected == card else { return }
        await run { start in
            let result = try await AppointmentSubmission.perform(
                choice: choice, card: card, presence: overview.presenceRequired, verify: verify,
                stillCurrent: { self.current(start) },
                uncertain: { self.checking = true }, call: call)
            guard current(start) else { return }
            guard let result, result.id == card.id else { return markStale() }
            select(result)
        }
    }
}

// Exactly one write per button press. Even when the reply is lost the
// only automatic follow-up uses Show, which never resumes an approval.
@MainActor
enum AppointmentSubmission {
    static func perform(
        choice: AppointmentChoice, card: AppointmentView, presence: Bool,
        verify: @MainActor (String) async throws -> Bool,
        stillCurrent: () -> Bool,
        uncertain: () -> Void,
        call: @MainActor (AppointmentChoice, Bool) async throws -> [AppointmentView]
    ) async throws -> AppointmentView? {
        let verb: String
        switch choice {
        case .refuse: verb = L("ap.no")
        case .allowRetry: verb = L("ap.allow")
        default: verb = L("ap.yes")
        }
        let checked = presence ? try await verify(L("ap.verify", verb, card.question)) : false
        guard stillCurrent() else { return nil }
        do {
            let result = try await call(choice, checked).first
            return stillCurrent() ? result : nil
        } catch CoreError.AppointmentUnknown {
            guard stillCurrent() else { return nil }
            uncertain()
            let result = try? await call(.show(id: card.id), false).first
            return stillCurrent() ? result : nil
        }
    }
}
