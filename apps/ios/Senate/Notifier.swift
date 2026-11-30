import Foundation
import SenateCore
import UserNotifications

/// Local notifications for what comes back to the person while the app
/// runs: an answer or escalation addressed to them, an approval request,
/// a permission prompt in a hosted terminal. The Mac keeps its own; this
/// is the phone's.
final class Notifier: NSObject, UNUserNotificationCenterDelegate {
    private let center = UNUserNotificationCenter.current()
    /// A tapped notification's link (`senate://…`), for the app to open.
    var opened: ((URL) -> Void)?

    override init() {
        super.init()
        center.delegate = self
    }

    func requestAuthorization() {
        center.requestAuthorization(options: [.alert, .sound, .badge]) { _, _ in }
    }

    func person(_ note: PersonNote) {
        post(id: "thread-\(note.committee)-\(note.thread)", title: note.title, body: note.body,
             link: "senate://thread/\(note.committee)/\(note.thread)")
    }

    func approval(_ approval: ApprovalRequest) {
        post(id: "approval-\(approval.id)", title: String(localized: "Approval requested"),
             body: approval.summary, link: "senate://approvals")
    }

    func prompt(_ session: HostedSession) {
        let tool = session.promptTool.map { " (\($0))" } ?? ""
        post(id: "prompt-\(session.sessionId)", title: String(localized: "\(session.displayName) is waiting"),
             body: String(localized: "A permission prompt\(tool) waits in its terminal."),
             link: "senate://session/\(session.sessionId)")
    }

    func setBadge(_ count: Int) {
        center.setBadgeCount(count) { _ in }
    }

    private func post(id: String, title: String, body: String, link: String) {
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = String(body.prefix(400))
        content.sound = .default
        content.userInfo = ["link": link]
        center.add(UNNotificationRequest(identifier: id, content: content, trigger: nil)) { _ in }
    }

    nonisolated func userNotificationCenter(
        _: UNUserNotificationCenter, willPresent _: UNNotification
    ) async -> UNNotificationPresentationOptions {
        [.banner, .list, .sound]
    }

    nonisolated func userNotificationCenter(_: UNUserNotificationCenter, didReceive response: UNNotificationResponse) async {
        guard let link = response.notification.request.content.userInfo["link"] as? String,
              let url = URL(string: link) else { return }
        await MainActor.run { self.opened?(url) }
    }
}
