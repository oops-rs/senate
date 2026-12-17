import SenateCore
import SwiftUI

// MARK: - Deciding

/// One id per decision (a request, and whether it is refused), kept until
/// the decision settles: a retry after a failure or a lost connection is
/// the same decision, so the server applies it at most once. A different
/// decision on the same request gets its own id.
@MainActor
final class ExecutionDecisions {
    private var ids: [String: String] = [:]

    /// Authorize (`refuse` false) or refuse execution of `committee#root`
    /// through `core`. Settled (decided, or stale: decided or closed
    /// elsewhere), the id is dropped; any other failure keeps it for the
    /// retry.
    func decide(
        _ core: any AppCoreProtocol, committee: String, root: UInt64, refuse: Bool, userVerified: Bool
    ) async throws -> ExecutionOutcome {
        let key = "\(committee):\(root):\(refuse)"
        let id = ids[key] ?? core.newDeskActionId()
        ids[key] = id
        do {
            let outcome = try await core.decideExecution(
                committee: committee, root: root, id: id, refuse: refuse, userVerified: userVerified)
            ids[key] = nil
            return outcome
        } catch CoreError.Stale(let message) {
            ids[key] = nil
            throw CoreError.Stale(message: message)
        }
    }
}

extension ExecutionState {
    var label: String {
        switch self {
        case .pending: L("execution.state.pending")
        case .authorized: L("execution.state.authorized")
        case .refused: L("execution.state.refused")
        case .revoked: L("execution.state.revoked")
        case .closed: L("execution.state.closed")
        }
    }

    var symbol: String {
        switch self {
        case .pending: "hand.raised"
        case .authorized: "checkmark.shield"
        case .refused: "xmark.shield"
        case .revoked: "arrow.uturn.backward.circle"
        case .closed: "archivebox"
        }
    }

    var tint: Color {
        switch self {
        case .pending: Theme.attention
        case .authorized: Theme.success
        case .refused, .revoked: Theme.danger
        case .closed: Theme.onSurfaceVariant
        }
    }
}

// MARK: - The card

/// A request's execution decision, on its thread: what it asks, who asks
/// whom, the parent it was delegated under, and, while it waits, the
/// person's Authorize and Refuse. Its own card, apart from the thread's
/// Take, Close and the desk's Forward: deciding whether the request may be
/// carried out is not taking the thread over or closing it.
struct ExecutionRequestCard: View {
    let request: ExecutionRequest
    let root: UInt64
    /// A decision is on its way: both choices wait.
    let busy: Bool
    /// The person can decide here now (online, and the grant to).
    let enabled: Bool
    let decide: (_ refuse: Bool) -> Void
    /// Open another thread on the committee: the parent, or a child.
    var open: ((UInt64) -> Void)?
    @State private var confirmRefuse = false

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            HStack(spacing: Theme.Space.s) {
                Label(L("execution.title"), systemImage: "checkmark.shield")
                    .font(Theme.Fonts.label)
                    .foregroundStyle(Theme.onSurfaceVariant)
                Spacer(minLength: 0)
                Label(request.state.label, systemImage: request.state.symbol)
                    .font(Theme.Fonts.label)
                    .foregroundStyle(request.state.tint)
                    .accessibilityIdentifier("execution.state")
            }
            Text(verbatim: request.scope)
                .font(Theme.Fonts.heading)
                .foregroundStyle(Theme.onSurface)
                .textSelection(.enabled)
            Text(verbatim: L("execution.route", request.requester, request.destination))
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
            if let parent = request.parent {
                parentLine(parent)
                if parent.slot == nil, request.state == .pending {
                    note(L("execution.over_budget"), tint: Theme.attention)
                }
            }
            if let budget = request.budget {
                budgetLines(budget)
            }
            if let decided = request.decided {
                Text(verbatim: decided)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
            if request.state == .pending {
                if request.delegates {
                    note(L("execution.delegates_hint"), tint: Theme.onSurfaceVariant)
                }
                choices
            }
        }
        .padding(Theme.Space.m)
        .background(Theme.container, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .overlay {
            RoundedRectangle(cornerRadius: Theme.Radius.card)
                .strokeBorder(request.state.tint.opacity(request.state == .pending ? 0.6 : 0.25))
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("execution.card")
        .confirmationDialog(
            L("execution.refuse_confirm", Int64(root)), isPresented: $confirmRefuse, titleVisibility: .visible
        ) {
            Button(L("execution.refuse"), role: .destructive) { decide(true) }
        }
    }

    private func parentLine(_ parent: ExecutionParent) -> some View {
        let until = parent.expiresAt.formatted(date: .abbreviated, time: .shortened)
        var text = L("execution.parent", Int64(parent.seq), parent.scope, until)
        if let slot = parent.slot { text += " · " + L("execution.slot", Int64(slot) + 1) }
        return link(text, seq: parent.seq, symbol: "arrow.turn.left.up")
            .accessibilityIdentifier("execution.parent")
    }

    /// What the authorization let the chair delegate, in the past tense:
    /// expiry, revocation or a new chair may have ended it since.
    @ViewBuilder private func budgetLines(_ budget: ExecutionBudget) -> some View {
        let until = budget.expiresAt.formatted(date: .abbreviated, time: .shortened)
        note(L("execution.budget", Int64(budget.limit), until, Int64(budget.used), Int64(budget.remaining)),
             tint: Theme.onSurfaceVariant)
            .accessibilityIdentifier("execution.budget")
        if budget.revoked {
            note(L("execution.budget_revoked"), tint: Theme.danger)
        }
        ForEach(budget.children, id: \.seq) { child in
            let place = child.slot.map { L("execution.slot", Int64($0) + 1) } ?? L("execution.child_over_budget")
            link("#\(child.seq) → \(child.worker) · \(place)", seq: child.seq, symbol: "arrow.turn.down.right")
        }
    }

    private func note(_ text: String, tint: Color) -> some View {
        Text(verbatim: text)
            .font(Theme.Fonts.meta)
            .foregroundStyle(tint)
            .fixedSize(horizontal: false, vertical: true)
    }

    /// A line naming another thread: a link when it can be opened here.
    @ViewBuilder private func link(_ text: String, seq: UInt64, symbol: String) -> some View {
        if let open {
            Button { open(seq) } label: { Label(text, systemImage: symbol) }
                .buttonStyle(.plain)
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.primary)
        } else {
            Label(text, systemImage: symbol)
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
        }
    }

    private var choices: some View {
        HStack(spacing: Theme.Space.s) {
            Button { decide(false) } label: {
                Label(L("execution.authorize"), systemImage: "checkmark.shield")
            }
            .buttonStyle(.borderedProminent)
            .tint(Theme.successFill)
            .accessibilityIdentifier("execution.authorize")
            Button(role: .destructive) { confirmRefuse = true } label: {
                Label(L("execution.refuse"), systemImage: "xmark.shield")
            }
            .buttonStyle(.bordered)
            .accessibilityIdentifier("execution.refuse")
            if busy {
                ProgressView().controlSize(.small)
            }
            Spacer(minLength: 0)
        }
        .disabled(busy || !enabled)
        .padding(.top, Theme.Space.xs)
    }
}
