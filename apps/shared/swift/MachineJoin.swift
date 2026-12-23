import Network
import SenateCore
import SwiftUI

/// Only the metadata needed to suggest this app's existing device name.
struct JoinIdentity: Equatable {
    let pinPrefix: String
    let addresses: [String]
    let name: String

    func matches(_ host: String) -> Bool {
        guard !host.isEmpty else { return false }
        let endpoint = host.contains(":") ? host : host + ":7443"
        return addresses.contains { $0.caseInsensitiveCompare(endpoint) == .orderedSame }
    }
}

/// Only the join screen owns this draft. Resolve a selection at submission
/// so typing a different destination never races a Bonjour callback.
@MainActor @Observable
final class MachineJoin {
    private(set) var selected: FoundMac?
    var address = "" {
        didSet { selected = nil }
    }
    var password = ""
    var revealed = false
    var saved: [JoinIdentity] = []
    private let fallback: String
    private var editedName: String?

    var deviceName: String {
        get {
            if let editedName { return editedName }
            let match = saved.first { identity in
                if let selected { return selected.pinPrefix == identity.pinPrefix }
                return identity.matches(host)
            }
            return match?.name ?? saved.first?.name ?? fallback
        }
        set { editedName = newValue }
    }
    private(set) var busy = false
    private(set) var problem: String?

    init(deviceName: String) { fallback = deviceName }

    func discovered(_ macs: [FoundMac]) {
        guard macs.count == 1, selected == nil, address.isEmpty, password.isEmpty,
              editedName == nil, !busy else { return }
        pick(macs[0])
    }

    func pick(_ mac: FoundMac) {
        address = ""
        selected = mac
        problem = nil
    }

    private var host: String { address.trimmingCharacters(in: .whitespacesAndNewlines) }

    var ready: Bool {
        !busy && (selected != nil || !host.isEmpty)
            && !password.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !deviceName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    func clearPassword() {
        password = ""
        revealed = false
    }

    func submit(
        resolve: (NWEndpoint) async -> String? = { await LANBrowser.resolve($0) },
        action: (String, String, String) async throws -> UInt64
    ) async -> UInt64? {
        guard ready else { return nil }
        busy = true
        problem = nil
        defer { busy = false }
        var destination = host
        if let selected {
            guard let resolved = await resolve(selected.endpoint) else {
                problem = L("join.unreachable")
                return nil
            }
            destination = resolved
        }
        guard !password.isEmpty, !Task.isCancelled else { return nil }
        let secret = password
        do {
            let replaced = try await action(destination, secret, deviceName)
            clearPassword()
            return replaced
        } catch let error as JoinError {
            switch error {
            case .InvalidPassword: problem = L("join.invalidPassword")
            case .Refused: problem = L("join.refused")
            case .HostTooOld: problem = L("join.hostTooOld")
            case let .Unreachable(address):
                problem = L("join.cannotReach", address.replacingOccurrences(of: secret, with: "••••"))
            case .InvalidDeviceName: problem = L("join.invalidName")
            case .Failed: problem = L("join.failed")
            }
            return nil
        } catch {
            let detail: String
            switch error {
            case let CoreError.Invalid(message), let CoreError.Failed(message), let CoreError.Setup(message):
                detail = message
            default:
                detail = error.localizedDescription
            }
            problem = detail.replacingOccurrences(of: secret, with: "••••")
            return nil
        }
    }
}

struct JoinFields: View {
    @Bindable var draft: MachineJoin
    let browser: LANBrowser
    let saved: [JoinIdentity]
    private var found: [FoundMac] { browser.found }

    // Keep a selection visible even if its advertisement disappears.
    private var choices: [FoundMac] {
        guard let selected = draft.selected else { return found }
        return [selected] + found.filter { $0.id != selected.id }
    }

    var body: some View {
        if let problem = browser.problem {
            Text(verbatim: problem).foregroundStyle(.secondary)
        } else if found.isEmpty {
            Text(verbatim: L("join.looking")).foregroundStyle(.secondary)
        }
        ForEach(choices) { mac in
            Button {
                draft.pick(mac)
            } label: {
                HStack {
                    Label(mac.name, systemImage: "desktopcomputer")
                    Spacer()
                    if draft.selected == mac { Image(systemName: "checkmark") }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityAddTraits(draft.selected == mac ? .isSelected : [])
        }
        .onChange(of: saved, initial: true) { draft.saved = saved }
        .onChange(of: found, initial: true) { draft.discovered(found) }
        TextField(L("join.address"), text: $draft.address)
            #if os(iOS)
            .textInputAutocapitalization(.never)
            .keyboardType(.URL)
            #endif
            .autocorrectionDisabled()
        HStack {
            Group {
                if draft.revealed {
                    TextField(L("join.password"), text: $draft.password)
                        .privacySensitive()
                } else {
                    SecureField(L("join.password"), text: $draft.password)
                }
            }
            .textContentType(.password)
            #if os(iOS)
            .textInputAutocapitalization(.never)
            #endif
            .autocorrectionDisabled()
            Button {
                draft.revealed.toggle()
            } label: {
                Label(draft.revealed ? L("join.hide") : L("join.show"),
                      systemImage: draft.revealed ? "eye.slash" : "eye")
                    .labelStyle(.iconOnly)
            }
            .buttonStyle(.borderless)
        }
        LabeledContent(L("join.device")) {
            TextField(L("join.device"), text: $draft.deviceName, axis: .vertical)
                .labelsHidden()
                #if os(iOS)
                .textInputAutocapitalization(.never)
                #endif
                .autocorrectionDisabled()
        }
    }
}
