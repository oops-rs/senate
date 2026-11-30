import SenateCore
import SwiftUI

/// The app's shell. Pairing first, when there is no Mac yet. Then, folded
/// (an iPhone, or an iPhone Duo closed: compact width) a tab bar of Inbox,
/// Sessions, Docket and More; unfolded (a Duo open, an iPad: regular
/// width) a sidebar of every section beside its content.
struct RootView: View {
    @Environment(MachineStore.self) private var machines
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    @Environment(\.horizontalSizeClass) private var width

    var body: some View {
        @Bindable var router = router
        Group {
            if machines.machines.isEmpty {
                NavigationStack { PairingView(initialCode: router.pairingCode) }
            } else if width == .regular {
                SplitShell()
            } else {
                TabShell()
            }
        }
        // With no Mac yet, pairing is the whole screen, not a sheet over it.
        .sheet(isPresented: machines.machines.isEmpty ? .constant(false) : $router.pairing) {
            NavigationStack { PairingView(initialCode: router.pairingCode) }
        }
        .overlay(alignment: .top) { Banner() }
    }
}

/// Compact width: four tabs, the rest under More.
struct TabShell: View {
    @Environment(Router.self) private var router
    @Environment(CoreStore.self) private var store

    var body: some View {
        @Bindable var router = router
        TabView(selection: tabSelection) {
            Tab(String(localized: "Inbox"), systemImage: "tray", value: Router.Section.inbox) {
                NavigationStack { InboxView() }
            }
            .badge(Int(store.state?.counts.threads ?? 0))
            Tab(String(localized: "Sessions"), systemImage: "terminal", value: Router.Section.sessions) {
                NavigationStack { SessionsView() }
            }
            .badge(Int(store.state?.counts.prompts ?? 0))
            Tab(String(localized: "Docket"), systemImage: "list.bullet.rectangle", value: Router.Section.docket) {
                NavigationStack { DocketView() }
            }
            .badge(Int(store.state?.counts.docket ?? 0))
            Tab(String(localized: "More"), systemImage: "ellipsis.circle", value: Router.Section.machines) {
                NavigationStack { MoreView() }
            }
            .badge(Int(store.state?.counts.approvals ?? 0))
        }
    }

    /// Sections beyond the four tabs open under More.
    private var tabSelection: Binding<Router.Section> {
        Binding {
            switch router.section {
            case .inbox, .sessions, .docket: router.section
            default: .machines
            }
        } set: { router.section = $0 }
    }
}

/// Regular width: every section in a sidebar, its list, and what is open.
struct SplitShell: View {
    @Environment(Router.self) private var router
    @Environment(CoreStore.self) private var store

    var body: some View {
        @Bindable var router = router
        NavigationSplitView {
            List(selection: Binding($router.section)) {
                Section {
                    ForEach(Router.Section.allCases) { section in
                        Label(section.title, systemImage: section.symbol)
                            .badge(badge(section))
                            .tag(section)
                    }
                }
                Section { MachineSwitcher() }
            }
            .navigationTitle(store.machine?.name ?? "Senate")
        } detail: {
            NavigationStack {
                switch router.section {
                case .inbox: InboxView()
                case .sessions: SessionsView()
                case .docket: DocketView()
                case .approvals: ApprovalsView()
                case .commissions: CommissionsView()
                case .committees: CommitteesView()
                case .conferences: ConferencesView()
                case .machines: MachinesView()
                }
            }
        }
    }

    private func badge(_ section: Router.Section) -> Int {
        guard let counts = store.state?.counts else { return 0 }
        return switch section {
        case .inbox: Int(counts.threads)
        case .sessions: Int(counts.prompts)
        case .docket: Int(counts.docket)
        case .approvals: Int(counts.approvals)
        default: 0
        }
    }
}

extension Router.Section {
    var title: String {
        switch self {
        case .inbox: String(localized: "Inbox")
        case .sessions: String(localized: "Sessions")
        case .docket: String(localized: "Docket")
        case .approvals: String(localized: "Approvals")
        case .commissions: String(localized: "Commissions")
        case .committees: String(localized: "Committees")
        case .conferences: String(localized: "Conferences")
        case .machines: String(localized: "Macs")
        }
    }

    var symbol: String {
        switch self {
        case .inbox: "tray"
        case .sessions: "terminal"
        case .docket: "list.bullet.rectangle"
        case .approvals: "checkmark.shield"
        case .commissions: "briefcase"
        case .committees: "person.3"
        case .conferences: "bubble.left.and.bubble.right"
        case .machines: "desktopcomputer"
        }
    }
}

/// The last failure, at the top for a few seconds.
struct Banner: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        if let text = store.banner {
            Text(text)
                .font(.callout)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .background(.thinMaterial, in: .capsule)
                .padding(.top, 8)
                .padding(.horizontal)
                .onTapGesture { store.banner = nil }
                .task(id: text) {
                    try? await Task.sleep(for: .seconds(5))
                    if store.banner == text { store.banner = nil }
                }
                .transition(.move(edge: .top).combined(with: .opacity))
                .accessibilityAddTraits(.isStaticText)
        }
    }
}

/// Offline: why, and a way to try now.
struct OfflineNotice: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        if let state = store.state, !state.online {
            ContentUnavailableView {
                Label(String(localized: "Not connected"), systemImage: "wifi.exclamationmark")
            } description: {
                Text(state.offlineReason ?? String(localized: "The Mac is not reachable on this network."))
            } actions: {
                Button(String(localized: "Try again")) { store.foreground() }
            }
        } else if store.machine == nil {
            ContentUnavailableView(String(localized: "No Mac selected"), systemImage: "desktopcomputer")
        } else if store.state == nil {
            ProgressView(String(localized: "Connecting…"))
        }
    }
}
