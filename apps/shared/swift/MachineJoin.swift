import Network
import SenateCore
import SwiftUI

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
    var deviceName: String
    private(set) var busy = false
    private(set) var problem: String?

    init(deviceName: String) { self.deviceName = deviceName }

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
    let found: [FoundMac]

    // Keep a selection visible even if its advertisement disappears.
    private var choices: [FoundMac] {
        guard let selected = draft.selected else { return found }
        return [selected] + found.filter { $0.id != selected.id }
    }

    var body: some View {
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
            TextField(L("join.device"), text: $draft.deviceName)
                .labelsHidden()
                #if os(iOS)
                .textInputAutocapitalization(.never)
                #endif
                .autocorrectionDisabled()
        }
    }
}
