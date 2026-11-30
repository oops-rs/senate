import SenateCore
import SwiftUI

/// Compact width: the sections beyond the four tabs.
struct MoreView: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        List {
            Section {
                NavigationLink { ApprovalsView() } label: {
                    Label(Router.Section.approvals.title, systemImage: Router.Section.approvals.symbol)
                        .badge(Int(store.state?.counts.approvals ?? 0))
                }
                NavigationLink { CommissionsView() } label: {
                    Label(Router.Section.commissions.title, systemImage: Router.Section.commissions.symbol)
                }
                NavigationLink { CommitteesView() } label: {
                    Label(Router.Section.committees.title, systemImage: Router.Section.committees.symbol)
                }
                NavigationLink { ConferencesView() } label: {
                    Label(Router.Section.conferences.title, systemImage: Router.Section.conferences.symbol)
                }
            }
            Section { MachineSwitcher() }
            Section {
                NavigationLink { MachinesView() } label: {
                    Label(Router.Section.machines.title, systemImage: Router.Section.machines.symbol)
                }
            }
        }
        .navigationTitle(String(localized: "More"))
    }
}

/// The work the person commissioned, by how it stands.
struct CommissionsView: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        Group {
            if let state = store.state, state.online {
                let buckets = Dictionary(grouping: state.commissions, by: \.bucketLabel)
                List {
                    if state.commissions.isEmpty { Text("No commissioned work.").foregroundStyle(.secondary) }
                    ForEach(buckets.keys.sorted(), id: \.self) { bucket in
                        Section(bucket) {
                            ForEach(buckets[bucket] ?? [], id: \.root) { c in
                                NavigationLink(value: Router.ThreadRef(committee: c.committee, root: c.root)) {
                                    VStack(alignment: .leading, spacing: 3) {
                                        Text(c.title).font(.headline).lineLimit(2)
                                        if let line = c.summaryLine { Text(line).font(.subheadline).foregroundStyle(.secondary) }
                                        HStack {
                                            Text(c.committee).font(.caption2.monospaced())
                                            Tag(c.stateLabel, tint: .gray)
                                            if c.awaitingAcceptance { Tag(String(localized: "to accept"), tint: .orange) }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "Commissions"))
        .navigationDestination(for: Router.ThreadRef.self) { ThreadDetailView(ref: $0) }
    }
}

/// The committees this Mac's agents sit on, with their streams.
struct CommitteesView: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        Group {
            if let state = store.state, state.online {
                List {
                    ForEach(state.senates, id: \.key) { senate in
                        Section(senate.title) {
                            ForEach(senate.committees, id: \.self) { line in
                                CommitteeRow(line: line)
                            }
                        }
                    }
                }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "Committees"))
    }
}

struct CommitteeRow: View {
    let line: CommitteeLine

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack {
                Circle().fill(line.live ? .green : .gray).frame(width: 8, height: 8)
                Text(line.committee).font(.headline)
                Spacer()
                Text(line.agent).font(.caption.monospaced()).foregroundStyle(.secondary)
            }
            if let duty = line.duty { Text(duty).font(.subheadline).foregroundStyle(.secondary) }
            Text(line.stream).font(.caption2).foregroundStyle(.secondary)
        }
    }
}

/// Conferences: convened, running and adjourned; one opens to its
/// messages and a box to post in it.
struct ConferencesView: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        Group {
            if let state = store.state, state.online {
                List {
                    if state.conferences.isEmpty { Text("No conferences.").foregroundStyle(.secondary) }
                    ForEach(state.conferences, id: \.id) { c in
                        NavigationLink(value: c.id) {
                            VStack(alignment: .leading, spacing: 3) {
                                Text(c.topic).font(.headline)
                                HStack {
                                    Tag(c.stateLabel, tint: .gray)
                                    Text(String(localized: "\(c.seats.count) seats")).font(.caption)
                                    Spacer()
                                    Text(c.createdAt, style: .relative).font(.caption2).foregroundStyle(.secondary)
                                }
                            }
                        }
                    }
                }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "Conferences"))
        .navigationDestination(for: String.self) { ConferenceDetail(id: $0) }
    }
}

struct ConferenceDetail: View {
    @Environment(CoreStore.self) private var store
    let id: String
    @State private var detail: ConferenceDetailView?
    @State private var text = ""

    var body: some View {
        List {
            if let detail {
                Section { Text(detail.summary.topic).font(.headline) }
                ForEach(detail.events, id: \.seq) { EventRow(event: $0, committee: detail.summary.id) }
                if let report = detail.summary.report {
                    Section(String(localized: "Report")) { Text(report.summary) }
                }
            } else {
                ProgressView()
            }
        }
        .listStyle(.plain)
        .safeAreaInset(edge: .bottom) {
            Composer(text: $text, placeholder: String(localized: "Post"), canSend: store.canControl) {
                let body = text
                var posted: ConferenceDetailView?
                let ok = await store.control("conference") { core in
                    posted = try await core.postConferenceMessage(id: id, body: body)
                }
                if ok {
                    text = ""
                    detail = posted ?? detail
                }
            }
        }
        .navigationTitle(detail?.summary.topic ?? "")
        .navigationBarTitleDisplayMode(.inline)
        .task(id: id) { detail = try? await store.core?.conferenceDetail(id: id) }
    }
}

/// Which Mac the app shows.
struct MachineSwitcher: View {
    @Environment(MachineStore.self) private var machines
    @Environment(CoreStore.self) private var store

    var body: some View {
        if machines.machines.count > 1 {
            Picker(String(localized: "Mac"), selection: Binding(
                get: { machines.selectedId ?? "" },
                set: { machines.select($0) }
            )) {
                ForEach(machines.machines) { Text($0.name).tag($0.id) }
            }
        } else if let machine = machines.selected {
            LabeledContent(String(localized: "Mac"), value: machine.name)
        }
        HStack {
            Circle().fill(store.online ? .green : .red).frame(width: 8, height: 8)
            Text(store.online ? String(localized: "Connected") : String(localized: "Offline"))
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }
}

/// The paired Macs: rename, forget, pair another; and what Bonjour finds.
struct MachinesView: View {
    @Environment(MachineStore.self) private var machines
    @Environment(LANBrowser.self) private var browser
    @Environment(Router.self) private var router

    var body: some View {
        List {
            Section(String(localized: "Paired")) {
                ForEach(machines.machines) { machine in
                    Button {
                        machines.select(machine.id)
                    } label: {
                        VStack(alignment: .leading, spacing: 3) {
                            HStack {
                                Text(machine.name).font(.headline)
                                if machine.id == machines.selectedId { Image(systemName: "checkmark") }
                            }
                            Text(machine.at).font(.caption.monospaced())
                            Text(machine.scopes.summary).font(.caption)
                            Text(machine.expired()
                                ? String(localized: "Grant expired")
                                : String(localized: "Grant until \(machine.expiresAt.formatted(date: .abbreviated, time: .omitted))"))
                                .font(.caption2)
                                .foregroundStyle(machine.expired() ? .red : .secondary)
                        }
                    }
                    .foregroundStyle(.primary)
                }
                .onDelete { offsets in
                    for i in offsets { machines.remove(machines.machines[i].id) }
                }
                Button(String(localized: "Pair another Mac"), systemImage: "plus") {
                    router.pairingCode = nil
                    router.pairing = true
                }
            }
            Section {
                ForEach(browser.found) { mac in
                    HStack {
                        Text(mac.name)
                        Spacer()
                        if let pin = mac.pinPrefix, machines.matching(pinPrefix: pin) != nil {
                            Text("paired").font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
                if browser.found.isEmpty {
                    Text(browser.problem ?? String(localized: "No Mac with remote access on this network."))
                        .foregroundStyle(.secondary)
                }
            } header: {
                Text("On this network")
            } footer: {
                Text("A Mac lists here while its remote listener is on. Pair it with senate setup remote pair --ios --qr there.")
            }
        }
        .navigationTitle(String(localized: "Macs"))
    }
}
