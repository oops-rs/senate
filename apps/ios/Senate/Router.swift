import Foundation
import Observation

/// Where the app is: the section shown, what is open in it, and pairing
/// links. Opened from a `senate://` link (a pairing QR code, a
/// notification) as well as by taps.
@Observable
final class Router {
    enum Section: String, CaseIterable, Identifiable, Hashable {
        case inbox, sessions, docket, approvals, commissions, committees, conferences, machines

        var id: String { rawValue }
    }

    /// A thread opened from anywhere.
    struct ThreadRef: Hashable {
        let committee: String
        let root: UInt64
    }

    var section: Section = .inbox
    var thread: ThreadRef?
    var session: String?
    /// The session's terminal to open with it (`?terminal=watch|attach`).
    var terminal: TerminalMode?
    /// A pairing code from a scanned link, waiting for the pairing sheet.
    var pairingCode: String?
    var pairing = false
    /// Pair with `pairingCode` without waiting for a tap (a live check).
    var autoPair = false

    /// `senate://pair?code=…`, `senate://thread/<committee>/<root>`,
    /// `senate://session/<id>`, `senate://<section>` (`approvals`, …).
    func open(_ url: URL) {
        guard url.scheme?.lowercased() == "senate" else { return }
        let parts = url.pathComponents.filter { $0 != "/" }
        switch url.host?.lowercased() {
        case "pair":
            pairingCode = url.absoluteString
            pairing = true
        case "thread":
            guard parts.count == 2, let root = UInt64(parts[1]) else { return }
            section = .inbox
            thread = ThreadRef(committee: parts[0], root: root)
        case "session":
            guard let id = parts.first else { return }
            section = .sessions
            session = id
            terminal = URLComponents(url: url, resolvingAgainstBaseURL: false)?
                .queryItems?.first { $0.name == "terminal" }?.value.flatMap(TerminalMode.init(rawValue:))
        case let host?:
            // `senate://<section>`: inbox, sessions, docket, approvals, …
            guard let target = Section(rawValue: host) else { return }
            section = target
        default:
            return
        }
    }
}
