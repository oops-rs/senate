import SenateCore
import SwiftUI

/// The Speaker's docket: what waits at the desk, by Senate and committee.
/// An item opens to its decision: forward, forward and authorize, refuse,
/// answer as the Speaker, or close; each a Speaker-level act behind Face ID.
struct DocketView: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        Group {
            if let state = store.state, state.online {
                List {
                    if state.docket.isEmpty {
                        Text("The desk is clear.").foregroundStyle(.secondary)
                    }
                    ForEach(state.docket, id: \.senate) { senate in
                        ForEach(senate.committees, id: \.committee) { committee in
                            Section("\(senate.title) · \(committee.committee)") {
                                ForEach(committee.items, id: \.seq) { item in
                                    NavigationLink(value: DeskRef(committee: item.committee, seq: item.seq)) {
                                        DocketRow(item: item)
                                    }
                                }
                            }
                        }
                    }
                }
                .refreshable { store.refresh() }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "Docket"))
        .navigationDestination(for: DeskRef.self) { DeskItemDetail(ref: $0) }
    }
}

struct DeskRef: Hashable {
    let committee: String
    let seq: UInt64
}

struct DocketRow: View {
    let item: DocketEntry

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text(item.kindLabel).font(.caption.weight(.semibold))
                Text(MentionText.plain(item.by, committee: item.committee)).font(.caption)
                Spacer()
                Text(item.since, style: .relative).font(.caption2).foregroundStyle(.secondary)
            }
            Text(MentionText.plain(item.body, committee: item.committee)).lineLimit(3)
            Text(item.why).font(.caption).foregroundStyle(.secondary).lineLimit(2)
        }
    }
}

struct DeskItemDetail: View {
    @Environment(CoreStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    let ref: DeskRef

    @State private var item: DeskItemView?
    @State private var problem: String?
    @State private var outcome: DeskOutcomeView?
    @State private var note = ""
    @State private var reason = ""
    @State private var answer = ""
    /// One id per decision, kept across retries of it.
    @State private var actionId: String?

    var body: some View {
        Form {
            if let item {
                Section {
                    EventRow(event: item.item, committee: item.thread.committee)
                    if let origin = item.origin { LabeledContent(String(localized: "From"), value: origin) }
                    if let label = item.destinationLabel ?? item.destination {
                        LabeledContent(String(localized: "To"), value: label)
                    }
                    if let blocked = item.blocked { Text(blocked).foregroundStyle(.orange) }
                    if let waits = item.waitsOn { Text(waits).font(.caption).foregroundStyle(.secondary) }
                }
                if let outcome {
                    Section(String(localized: "Done")) {
                        Text(outcome.destinationLabel)
                        if let reason = outcome.reason { Text(reason).foregroundStyle(.secondary) }
                    }
                } else {
                    decisions(item)
                }
                Section(String(localized: "Thread")) {
                    ForEach(item.thread.events, id: \.seq) { EventRow(event: $0, committee: item.thread.committee) }
                }
            } else if let problem {
                Text(problem).foregroundStyle(.red)
            } else {
                ProgressView()
            }
        }
        .navigationTitle(String(localized: "Desk item"))
        .navigationBarTitleDisplayMode(.inline)
        .task(id: ref) { await load() }
    }

    @ViewBuilder
    private func decisions(_ item: DeskItemView) -> some View {
        let actions = Set(item.actions)
        if !store.canSpeak {
            Section {
                Label(String(localized: "This device has no Speaker grant on this Mac."), systemImage: "lock")
                    .foregroundStyle(.secondary)
            }
        }
        if actions.contains(.forward) || actions.contains(.forwardAndAuthorize) {
            Section(String(localized: "Forward")) {
                if actions.contains(.forward) {
                    decide(String(localized: "Forward"), .forward)
                }
                if actions.contains(.forwardAndAuthorize) {
                    TextField(String(localized: "Authorization note (optional)"), text: $note)
                    decide(String(localized: "Forward and authorize"), .forwardAndAuthorize(note: note.isEmpty ? nil : note))
                }
            }
        }
        if actions.contains(.answer) {
            Section(String(localized: "Answer as the Speaker")) {
                TextField(String(localized: "Answer"), text: $answer, axis: .vertical).lineLimit(2...6)
                decide(String(localized: "Answer"), .answer(body: answer)).disabled(answer.isEmpty)
            }
        }
        if actions.contains(.refuse) {
            Section(String(localized: "Refuse")) {
                TextField(String(localized: "Reason"), text: $reason, axis: .vertical).lineLimit(1...4)
                decide(String(localized: "Refuse"), .refuse(reason: reason)).disabled(reason.isEmpty)
            }
        }
        if actions.contains(.close) {
            Section { decide(String(localized: "Close"), .close(reason: reason.isEmpty ? nil : reason)) }
        }
    }

    private func decide(_ title: String, _ choice: DeskChoice) -> some View {
        SpeakerButton(title, key: "desk", reason: String(localized: "\(title): desk item \(ref.seq) on \(ref.committee)")) { core in
            guard let item else { return }
            let id = actionId ?? core.newDeskActionId()
            actionId = id
            outcome = try await core.deskDecide(committee: ref.committee, seq: ref.seq, itemId: item.eventId, id: id,
                                                decision: choice, userVerified: true)
        }
    }

    private func load() async {
        guard let core = store.core else { return }
        do {
            item = try await core.deskItem(committee: ref.committee, seq: ref.seq)
        } catch {
            problem = store.describe(error)
        }
    }
}
