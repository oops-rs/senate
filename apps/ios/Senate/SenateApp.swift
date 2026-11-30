import SwiftUI

/// Senate on iPhone and iPad: the Senate app for a Mac paired over the
/// local network (`senate setup remote pair --ios --qr` on the Mac).
@main
struct SenateApp: App {
    @State private var machines = MachineStore()
    @State private var store = CoreStore()
    @State private var browser = LANBrowser()
    @State private var router = Router()
    @Environment(\.scenePhase) private var phase

    var body: some Scene {
        WindowGroup {
            RootView()
                .environment(machines)
                .environment(store)
                .environment(browser)
                .environment(router)
                .onOpenURL { router.open($0) }
                .task {
                    #if DEBUG
                    // A live check's pairing: the code a test machine offers,
                    // straight into the pairing sheet (and paired at once).
                    if let code = ProcessInfo.processInfo.environment["SENATE_PAIR_CODE"] {
                        router.pairingCode = code
                        router.autoPair = ProcessInfo.processInfo.environment["SENATE_PAIR_AUTO"] == "1"
                        router.pairing = true
                    }
                    if let link = ProcessInfo.processInfo.environment["SENATE_OPEN"], let url = URL(string: link) {
                        router.open(url)
                    }
                    #endif
                    store.notifier?.requestAuthorization()
                    store.notifier?.opened = { router.open($0) }
                    if let machine = machines.selected { store.connect(machine) }
                }
                .onChange(of: machines.selectedId) {
                    if let machine = machines.selected { store.connect(machine) } else { store.disconnect() }
                }
                .onChange(of: phase) { _, phase in
                    switch phase {
                    case .active:
                        browser.start()
                        store.foreground()
                    case .background:
                        browser.stop()
                    default:
                        break
                    }
                }
                .task(id: Rediscovery.Key(found: browser.found, online: store.online, machine: machines.selectedId)) {
                    await Rediscovery.follow(machines: machines, store: store, browser: browser)
                }
        }
    }
}

/// Following a paired Mac to a new address: while the selected Mac is
/// offline and Bonjour lists a listener with its pin, resolve that and
/// reconnect there. The pinned key still decides whether it is the one.
enum Rediscovery {
    struct Key: Hashable {
        let found: [FoundMac]
        let online: Bool
        let machine: String?
    }

    static func follow(machines: MachineStore, store: CoreStore, browser: LANBrowser) async {
        guard !store.online, let machine = machines.selected,
              let mac = browser.found.first(where: { $0.pinPrefix == machine.pinPrefix }) else { return }
        // Give a reconnect at the old address its moment first.
        try? await Task.sleep(for: .seconds(1))
        guard !Task.isCancelled, !store.online,
              let at = await LANBrowser.resolve(mac.endpoint), at != machine.at else { return }
        if store.moved(to: at) {
            machines.moved(machine.id, to: at)
        }
    }
}
