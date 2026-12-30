import AppKit
import LocalAuthentication
import SenateCore

/// Once the person authenticated for something they did in the app, the app
/// does not ask again for what else they do in it in the next 30 seconds, or
/// until the screen locks. For a command from a terminal and an agent's request
/// it asks each time.
@MainActor
struct ApprovalGrace {
    static let window: TimeInterval = 30
    private var verifiedAt: Date?

    /// Whether the person approves a prompt. `ask` shows it and has them
    /// authenticate. It gets how long ago they may have unlocked the Mac with
    /// Touch ID for macOS to count that and ask nothing.
    mutating func approves(
        fromApp: Bool, lockedAt: Date?, now: () -> Date = { Date() },
        ask: (_ reuse: TimeInterval) async -> Bool
    ) async -> Bool {
        if let lockedAt, let verifiedAt, lockedAt >= verifiedAt { self.verifiedAt = nil }
        guard fromApp else { return await ask(0) }
        if let verifiedAt, (0..<Self.window).contains(now().timeIntervalSince(verifiedAt)) { return true }
        guard await ask(Self.window) else { return false }
        verifiedAt = now()
        return true
    }
}

@MainActor
enum PersonApprovalPresenter {
    static func watch(app: AppModel) async {
        var shown = Set<String>()
        var lastNotice: String?
        var grace = ApprovalGrace()

        let lockObserver = DistributedNotificationCenter.default().addObserver(
            forName: Notification.Name("com.apple.screenIsLocked"),
            object: nil,
            queue: .main
        ) { _ in
            Task { @MainActor in
                // Signal handled via flag checked below.
                ScreenLockState.lockedAt = Date()
            }
        }
        defer { DistributedNotificationCenter.default().removeObserver(lockObserver) }

        while !Task.isCancelled {
            if let home = app.senateHome, NSApp.modalWindow == nil {
                let policy = await Task.detached(priority: .utility) {
                    personSecurityStatus(home: home)
                }.value
                if let notice = policy.notice, notice != lastNotice {
                    lastNotice = notice
                    let alert = NSAlert()
                    alert.alertStyle = .warning
                    alert.messageText = notice
                    alert.informativeText = L("security.policy_change_detail")
                    alert.runModal()
                } else if policy.notice == nil {
                    lastNotice = nil
                }
                let prompts = await Task.detached(priority: .utility) {
                    personApprovalPrompts(home: home).map {
                        (id: $0.id, reason: $0.reason, fromApp: $0.fromApp)
                    }
                }.value
                shown.formIntersection(prompts.map(\.id))
                if !Task.isCancelled, let prompt = prompts.first(where: { !shown.contains($0.id) }) {
                    shown.insert(prompt.id)
                    let allowed = await grace.approves(
                        fromApp: prompt.fromApp, lockedAt: ScreenLockState.lockedAt
                    ) { reuse in
                        let context = LAContext()
                        context.touchIDAuthenticationAllowableReuseDuration = reuse
                        return (try? await context.evaluatePolicy(
                            .deviceOwnerAuthentication, localizedReason: prompt.reason
                        )) == true
                    }
                    let approved = allowed && !Task.isCancelled
                    _ = await Task.detached(priority: .utility) {
                        resolvePersonApproval(home: home, id: prompt.id, approved: approved)
                    }.value
                }
            }
            try? await Task.sleep(for: .seconds(1))
        }
    }
}

@MainActor
private enum ScreenLockState {
    static var lockedAt: Date?
}
