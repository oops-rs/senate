import Foundation
import Network
import Observation

/// A Senate listener on the local network, from its Bonjour record.
nonisolated struct FoundMac: Identifiable, Hashable, Sendable {
    let name: String
    /// The first 16 hex digits of its key pin.
    let pinPrefix: String?
    let version: String?
    let endpoint: NWEndpoint

    var id: String { name }

    init(name: String, endpoint: NWEndpoint, pinPrefix: String? = nil, version: String? = nil) {
        self.name = name
        self.endpoint = endpoint
        self.pinPrefix = pinPrefix
        self.version = version
    }

    init?(_ result: NWBrowser.Result) {
        guard case let .service(name, _, _, _) = result.endpoint else { return nil }
        self.name = name
        endpoint = result.endpoint
        if case let .bonjour(txt) = result.metadata {
            pinPrefix = txt["host_pin"]
            version = txt["v"]
        } else {
            pinPrefix = nil
            version = nil
        }
    }
}

/// Browses `_senate._tcp` while the app is in front, so a paired Mac is
/// found again when its address changed, and a new one can be picked.
@Observable
final class LANBrowser {
    static let service = "_senate._tcp"

    private(set) var found: [FoundMac] = []
    /// Why browsing stopped (local network access refused, no Wi-Fi).
    private(set) var problem: String?
    @ObservationIgnored private var browser: NWBrowser?

    nonisolated static func message(for error: NWError) -> String {
        switch error {
        case .dns(Int32(kDNSServiceErr_PolicyDenied)), .posix(.EACCES), .posix(.EPERM):
            L("join.denied")
        default:
            L("join.browseFailed")
        }
    }

    func start() {
        guard browser == nil else { return }
        let parameters = NWParameters()
        parameters.includePeerToPeer = false
        let browser = NWBrowser(for: .bonjourWithTXTRecord(type: Self.service, domain: nil), using: parameters)
        browser.browseResultsChangedHandler = { [weak self, weak browser] results, _ in
            let macs = results.compactMap(FoundMac.init).sorted { $0.name < $1.name }
            Task { @MainActor [weak browser] in
                guard let browser, self?.browser === browser else { return }
                self?.found = macs
            }
        }
        browser.stateUpdateHandler = { [weak self, weak browser] state in
            let problem: String? = switch state {
            case let .failed(error), let .waiting(error): Self.message(for: error)
            default: nil
            }
            Task { @MainActor [weak browser] in
                guard let browser, self?.browser === browser else { return }
                self?.problem = problem
            }
        }
        browser.start(queue: .main)
        self.browser = browser
    }

    func stop() {
        browser?.cancel()
        browser = nil
        found = []
        problem = nil
    }

    /// The address a service resolves to now, `address:port`: connects to
    /// it for a moment and reads where that went.
    nonisolated static func resolve(_ endpoint: NWEndpoint, timeout: Duration = .seconds(5)) async -> String? {
        let connection = NWConnection(to: endpoint, using: .tcp)
        let once = Once<String?>()
        return await withCheckedContinuation { continuation in
            once.set(continuation)
            connection.stateUpdateHandler = { state in
                switch state {
                case .ready:
                    once.finish(address(connection.currentPath?.remoteEndpoint))
                    connection.cancel()
                case .failed, .cancelled:
                    once.finish(nil)
                default:
                    break
                }
            }
            connection.start(queue: .global(qos: .userInitiated))
            Task {
                try? await Task.sleep(for: timeout)
                once.finish(nil)
                connection.cancel()
            }
        }
    }

    /// `address:port` for a resolved endpoint; brackets around IPv6.
    nonisolated static func address(_ endpoint: NWEndpoint?) -> String? {
        guard case let .hostPort(host, port) = endpoint else { return nil }
        switch host {
        case let .ipv4(ip):
            return "\(ip):\(port.rawValue)"
        case let .ipv6(ip):
            // A scoped link-local address cannot be pinned to an interface
            // by the core's socket address; leave it out.
            let text = "\(ip)"
            guard !text.contains("%") else { return nil }
            return "[\(text)]:\(port.rawValue)"
        case let .name(name, _):
            return "\(name):\(port.rawValue)"
        @unknown default:
            return nil
        }
    }
}

/// A continuation resumed once, from whichever callback comes first.
nonisolated final class Once<T: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var continuation: CheckedContinuation<T, Never>?
    private var pending: T?
    private var done = false

    func set(_ continuation: CheckedContinuation<T, Never>) {
        lock.lock()
        defer { lock.unlock() }
        if done, let pending {
            continuation.resume(returning: pending)
            self.pending = nil
        } else {
            self.continuation = continuation
        }
    }

    func finish(_ value: T) {
        lock.lock()
        defer { lock.unlock() }
        guard !done else { return }
        done = true
        if let continuation {
            continuation.resume(returning: value)
            self.continuation = nil
        } else {
            pending = value
        }
    }
}
