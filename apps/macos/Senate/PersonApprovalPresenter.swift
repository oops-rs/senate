import AppKit
import LocalAuthentication
import SenateCore

@MainActor
enum PersonApprovalPresenter {
    /// After the user verifies once in the app UI, subsequent UI confirmations
    /// within this window do not re-prompt Touch ID. Cleared immediately on
    /// screen lock.
    private static let verificationGraceWindow: TimeInterval = 30

    static func watch(app: AppModel) async {
        var shown = Set<String>()
        var lastNotice: String?
        var lastVerifiedAt: Date?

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
            if let lockedAt = ScreenLockState.lockedAt,
               let verified = lastVerifiedAt, lockedAt >= verified {
                lastVerifiedAt = nil
            }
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
                        (id: $0.id, reason: $0.reason)
                    }
                }.value
                shown.formIntersection(prompts.map(\.id))
                if !Task.isCancelled, let prompt = prompts.first(where: { !shown.contains($0.id) }) {
                    shown.insert(prompt.id)
                    let withinGrace = lastVerifiedAt.map {
                        Date().timeIntervalSince($0) < verificationGraceWindow
                    } ?? false
                    let allowed: Bool
                    if withinGrace {
                        allowed = true
                    } else {
                        let context = LAContext()
                        context.touchIDAuthenticationAllowableReuseDuration = verificationGraceWindow
                        let ok = (try? await context.evaluatePolicy(
                            .deviceOwnerAuthentication, localizedReason: prompt.reason
                        )) == true
                        if ok { lastVerifiedAt = Date() }
                        allowed = ok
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
