import Foundation
import Observation
import SenateCore

/// What the core says, in order, on the main actor.
nonisolated enum CoreEvent: Sendable {
    case state(AppState)
    case approval(ApprovalRequest)
    case person(PersonNote)
    case prompt(HostedSession)
}

/// The core's listener: its calls arrive on the core's threads and go on
/// as a stream.
nonisolated final class CoreEvents: CoreListener {
    private let continuation: AsyncStream<CoreEvent>.Continuation

    init(_ continuation: AsyncStream<CoreEvent>.Continuation) {
        self.continuation = continuation
    }

    func onState(state: AppState) { continuation.yield(.state(state)) }
    func onApprovalRequested(approval: ApprovalRequest) { continuation.yield(.approval(approval)) }
    func onForPerson(note: PersonNote) { continuation.yield(.person(note)) }
    func onPromptWaiting(session: HostedSession) { continuation.yield(.prompt(session)) }
}

/// The paired Mac the app shows: its core, the latest state, and the
/// actions, each worded for the person when it fails. A Speaker-level act
/// asks for Face ID or Touch ID first and goes to the Mac marked verified.
@Observable
final class CoreStore {
    typealias MakeCore = (Machine) throws -> any AppCoreProtocol
    typealias VerifyUser = (String) async throws -> Void

    private(set) var state: AppState?
    private(set) var machine: Machine?
    /// The last action's failure, until shown.
    var banner: String?
    /// An action running, by what it is about (a button shows progress).
    private(set) var busy: Set<String> = []

    @ObservationIgnored private(set) var core: (any AppCoreProtocol)?
    @ObservationIgnored private var events: Task<Void, Never>?
    @ObservationIgnored private let makeCore: MakeCore
    @ObservationIgnored private let verifyUser: VerifyUser
    @ObservationIgnored let notifier: Notifier?

    init(
        makeCore: @escaping MakeCore = CoreStore.remoteCore,
        verifyUser: @escaping VerifyUser = { try await BiometricAuth.verify(reason: $0) },
        notifier: Notifier? = Notifier()
    ) {
        self.makeCore = makeCore
        self.verifyUser = verifyUser
        self.notifier = notifier
    }

    nonisolated static func remoteCore(_ machine: Machine) throws -> any AppCoreProtocol {
        try AppCore.newRemote(config: machine.config, language: Locale.preferredLanguages.first)
    }

    var online: Bool { state?.online ?? false }
    /// The grant: what the device may do on this Mac.
    var canRead: Bool { machine?.scopes.appRead ?? false }
    var canControl: Bool { machine?.scopes.appControl ?? false }
    var canSpeak: Bool { machine?.scopes.appSpeaker ?? false }
    var canWatch: Bool { machine?.scopes.watch ?? false }
    var canAttach: Bool { machine?.scopes.attach ?? false }

    // MARK: Connection

    /// Show `machine`: a core of its own, connecting at once.
    func connect(_ machine: Machine) {
        guard machine.id != self.machine?.id || core == nil else { return }
        disconnect()
        self.machine = machine
        do {
            let core = try makeCore(machine)
            let (stream, continuation) = AsyncStream<CoreEvent>.makeStream()
            try core.start(listener: CoreEvents(continuation))
            self.core = core
            // The first state follows within a moment.
            state = nil
            events = Task { [weak self] in
                for await event in stream {
                    self?.receive(event)
                }
            }
        } catch {
            banner = describe(error)
        }
    }

    /// Let go of the Mac: the core's connections end with it.
    func disconnect() {
        events?.cancel()
        events = nil
        core = nil
        state = nil
        machine = nil
        busy = []
    }

    /// Back in front: the connection may have died without a word while
    /// the app was suspended; make it again and read everything afresh.
    func foreground() {
        core?.restartConnection()
    }

    /// The Mac was found at another address on the network.
    @discardableResult
    func moved(to at: String) -> Bool {
        guard let core, (try? core.updateEndpoint(at: at)) == true else { return false }
        machine?.at = at
        return true
    }

    private func receive(_ event: CoreEvent) {
        switch event {
        case let .state(s):
            state = s
            notifier?.setBadge(Int(s.counts.pending))
        case let .approval(a): notifier?.approval(a)
        case let .person(note): notifier?.person(note)
        case let .prompt(session): notifier?.prompt(session)
        }
    }

    // MARK: Actions

    /// Run `op` on the core; a failure goes to the banner. `key` marks it
    /// busy meanwhile.
    @discardableResult
    func perform(_ key: String = "", _ op: (any AppCoreProtocol) async throws -> Void) async -> Bool {
        guard let core else {
            banner = String(localized: "Not connected to a Mac.")
            return false
        }
        busy.insert(key)
        defer { busy.remove(key) }
        do {
            try await op(core)
            return true
        } catch {
            banner = describe(error)
            return false
        }
    }

    /// A write as the person, which the device's grant must cover.
    @discardableResult
    func control(_ key: String = "", _ op: (any AppCoreProtocol) async throws -> Void) async -> Bool {
        guard canControl else {
            banner = String(localized: "This device may only read on this Mac. Pair it again with --ios to write.")
            return false
        }
        return await perform(key, op)
    }

    /// A Speaker-level act: the Speaker grant, then Face ID or Touch ID
    /// for `reason`, then `op` with the person verified.
    @discardableResult
    func speaker(_ key: String = "", reason: String, _ op: (any AppCoreProtocol) async throws -> Void) async -> Bool {
        guard canSpeak else {
            banner = String(localized: "This device has no Speaker grant on this Mac. Pair it again with --app-speaker.")
            return false
        }
        do {
            try await verifyUser(reason)
        } catch {
            banner = describe(error)
            return false
        }
        return await perform(key, op)
    }

    /// What to read again now (pull to refresh).
    func refresh() {
        try? core?.refresh()
    }

    func describe(_ error: any Error) -> String {
        if let error = error as? CoreError {
            switch error {
            case let .Invalid(message), let .Failed(message), let .Setup(message): return message
            case .NotStarted, .AlreadyStarted: return String(localized: "The connection is starting.")
            }
        }
        return error.localizedDescription
    }
}
