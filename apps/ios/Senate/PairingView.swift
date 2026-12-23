import CryptoKit
import SenateCore
import SwiftUI

struct PairingView: View {
    @Environment(MachineStore.self) private var machines
    @Environment(CoreStore.self) private var store
    @Environment(LANBrowser.self) private var browser
    @Environment(Router.self) private var router
    @State private var draft = MachineJoin(deviceName: defaultDeviceName(
        UIDevice.current.name, vendor: UIDevice.current.identifierForVendor
    ))

    var body: some View {
        Form {
            if router.legacyPairLink { Text(verbatim: L("join.legacy")) }
            Section {
                JoinFields(draft: draft, browser: browser, saved: machines.machines.map {
                    JoinIdentity(pinPrefix: $0.pinPrefix, addresses: $0.candidates, name: $0.deviceName)
                })
                    .disabled(draft.busy)
            } header: {
                Text(verbatim: L("join.destination"))
            } footer: {
                Text(verbatim: L("join.help"))
            }
            Section {
                if let problem = draft.problem {
                    Label(problem, systemImage: "exclamationmark.triangle")
                        .foregroundStyle(Theme.danger)
                }
                Button {
                    Task { await submit() }
                } label: {
                    if draft.busy {
                        ProgressView().accessibilityLabel(L("join.busy"))
                    } else {
                        Text(verbatim: L("join.start")).frame(maxWidth: .infinity)
                    }
                }
                .disabled(!draft.ready)
            }
        }
        .navigationTitle(L("join.title"))
        .interactiveDismissDisabled(draft.busy)
        .toolbar {
            if !machines.machines.isEmpty {
                ToolbarItem(placement: .cancellationAction) {
                    Button(String(localized: "Cancel")) { router.pairing = false }
                        .disabled(draft.busy)
                }
            }
        }
        .onDisappear {
            draft.clearPassword()
            router.legacyPairLink = false
        }
    }

    private func submit() async {
        let replaced = await draft.submit { address, password, name in
            let device = try await SenateCore.join(address: address, password: password, deviceName: deviceSlug(name))
            try machines.add(Machine(enrolled: device, name: draft.selected?.name ?? address))
            return device.replaced
        }
        guard let replaced else { return }
        router.pairing = false
        if replaced > 0 { store.banner = L("join.replaced", replaced) }
    }
}

/// Generic iOS names collide when two phones join the same Mac. Keep the
/// vendor identifier local and use only a short suffix from its digest.
func defaultDeviceName(_ systemName: String, vendor: UUID?) -> String {
    let name = deviceSlug(systemName)
    guard name == "iphone" || name == "ipad" else { return name }
    let digest = SHA256.hash(data: Data((vendor ?? UUID()).uuidString.utf8))
    return name + "-" + digest.prefix(2).map { String(format: "%02x", $0) }.joined()
}
