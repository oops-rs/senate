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
    @State private var overview: AppointmentOverview?
    @State private var cards: [AppointmentView] = []
    @State private var selected: AppointmentView?
    @State private var review: AppointmentReview?
    @State private var showing = false
    @State private var busy = false
    @State private var message: String?
    @State private var notice = false
    @State private var revision = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let overview {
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
                    if !overview.enabled || overview.pending { Task { await loadReview() } }
                } label: {
                    HStack {
                        Label(L(overview.enabled ? "ap.title" : "ap.review"), systemImage: "person.badge.key")
                        Spacer()
                        if !cards.isEmpty { Text(L("ap.count", String(cards.count))).bold() }
                        Image(systemName: "chevron.right").accessibilityHidden(true)
                    }.contentShape(Rectangle())
                }.buttonStyle(.plain)
            } else if message != nil {
                Text(L("ap.offline")).font(.callout).foregroundStyle(.secondary)
            }
        }
        .onDisappear { hasWork = false }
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
                    if selected != nil || review != nil {
                        Button(L("ap.back"), action: reset).disabled(busy)
                    }
                    Spacer()
                    if busy { ProgressView().controlSize(.small) }
                    Button(L("ap.close")) { showing = false }.keyboardShortcut(.cancelAction).disabled(busy)
                }.padding()
                Divider()
                ScrollView {
                    VStack(alignment: .leading, spacing: 16) {
                        if let message { Label(message, systemImage: "info.circle").foregroundStyle(.secondary) }
                        if let selected {
                            AppointmentDetail(card: selected) { choice in
                                Task { await decide(choice, on: selected) }
                            }
                        } else if let review, let overview {
                            AppointmentReviewDetail(review: review, overview: overview) {
                                Task { await enable(review) }
                            }
                        } else if let overview {
                            menu(overview)
                        }
                    }.frame(maxWidth: .infinity, alignment: .leading).padding(20).disabled(busy)
                }
            }
            .interactiveDismissDisabled(busy)
            #if os(macOS)
            .frame(width: 530, height: 540)
            #endif
        }
    }

    @ViewBuilder private func menu(_ o: AppointmentOverview) -> some View {
        Text(L("ap.title")).font(.title2.bold())
        ForEach(cards, id: \.id) { card in
            Button {
                revision += 1
                selected = card
                Task { await refresh() }
            } label: {
                VStack(alignment: .leading, spacing: 5) {
                    Text(card.state.title).font(.caption.weight(.medium)).foregroundStyle(.secondary)
                    Text(verbatim: card.question).multilineTextAlignment(.leading)
                }.frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
            }.buttonStyle(.plain)
            Divider()
        }
        if !o.enabled { Text(L("ap.notice")) }
        Button(L("ap.review")) { Task { await loadReview() } }
        ForEach(o.scopes, id: \.senator) { scope in
            Divider()
            Text(L("ap.secretary", scope.senator)).font(.headline)
            if !scope.pending.isEmpty { Text(L("ap.pending", scope.pending.joined(separator: ", "))) }
            ForEach(scope.committees, id: \.self) { committee in
                Button(L("ap.remove", committee)) { Task { await remove(scope, committee) } }
            }
            Button(L("ap.all"), role: .destructive) { Task { await remove(scope, nil) } }
                .accessibilityLabel(L("ap.all") + " · " + scope.senator)
        }
    }

    private func describe(_ error: Error) -> String {
        if let e = error as? CoreError {
            switch e {
            case let .Invalid(message), let .Failed(message), let .Setup(message), let .Stale(message): return message
            default: break
            }
        }
        return error.localizedDescription
    }

    private func reset() {
        revision += 1
        selected = nil
        review = nil
        message = nil
        notice = false
    }

    nonisolated private func noticeKey(_ o: AppointmentOverview) -> String { "appointment.review." + o.key }

    private func refresh() async {
        let start = revision
        do {
            let o = try await core.appointmentOverview()
            let rows = o.enabled ? try await core.appointmentDesk(choice: .list, userVerified: false) : []
            guard start == revision, !Task.isCancelled else { return }
            if overview?.key != o.key {
                notice = !UserDefaults.standard.bool(forKey: noticeKey(o))
                selected = nil
                review = nil
            }
            if o.enabled || o.pending { notice = false }
            if message == L("ap.offline") { message = nil }
            overview = o
            cards = rows
            hasWork = !rows.isEmpty || !o.enabled || o.pending
            if let card = selected, card.state == .open || card.state == .approved {
                let result = try await core.appointmentDesk(choice: .show(id: card.id), userVerified: false)
                if start == revision && !Task.isCancelled { selected = result.first }
            }
        } catch {
            if !Task.isCancelled && start == revision && message == nil { message = L("ap.offline") }
        }
    }

    private func loadReview() async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        do { review = try await core.appointmentReview() }
        catch { message = describe(error) }
    }

    private func enable(_ current: AppointmentReview) async {
        guard !busy, overview?.canEnable == true else { return }
        busy = true
        defer { busy = false }
        do {
            let skipped = try await core.enableAppointments(snapshot: current.snapshot)
            message = skipped.isEmpty ? L("ap.enabled") : L("ap.skipped", skipped.joined(separator: ", "))
        } catch { message = describe(error) }
        review = try? await core.appointmentReview()
        await refresh()
    }

    private func remove(_ scope: SecretaryCoverage, _ committee: String?) async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        do {
            let choice = AppointmentChoice.reviewRemoval(senator: scope.senator, committee: committee)
            selected = try await core.appointmentDesk(choice: choice, userVerified: false).first
        } catch { message = describe(error) }
    }

    private func decide(_ choice: AppointmentChoice, on card: AppointmentView) async {
        guard !busy, let overview else { return }
        busy = true
        defer { busy = false }
        message = nil
        do {
            let result = try await AppointmentSubmission.perform(
                choice: choice, card: card, presence: overview.presenceRequired, verify: verify,
                stillCurrent: { selected?.id == card.id && selected?.state == card.state },
                uncertain: { message = L("ap.unknown") },
                call: { try await core.appointmentDesk(choice: $0, userVerified: $1) })
            if let result, selected?.id == result.id {
                revision += 1
                selected = result
            }
        } catch { message = describe(error) }
        await refresh()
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
            return try await call(choice, checked).first
        } catch {
            uncertain()
            return try? await call(.show(id: card.id), false).first
        }
    }
}
