import Foundation
import Testing
@testable import Senate
import SenateCore

/// The Inbox in its sections: what needs the person's authorization,
/// hosted sessions at a prompt, delivered work awaiting their acceptance,
/// unread updates, then the rest; each section is the core's call
/// (`InboxItem.section`), each header names its action.
@MainActor
@Suite struct InboxSectionTests {
    /// An escalation that asks for a decision (#7), delivered work (#12),
    /// a note unread (#9), the person's own thread with nothing new (#14),
    /// a permission prompt and a desk item (#40).
    func feed() -> InboxFeed {
        var delivered = thread(12, "ship the report", escalated: false)
        delivered.awaitingAcceptance = true
        var state = online([
            thread(7, "which env?", escalated: true, toDecide: true),
            thread(9, "a note for you", committee: "payments", news: "CI is green"),
            delivered,
            thread(14, "agents at work", forPerson: false),
        ])
        state.sessions = [prompting("tester")]
        state.docket = docket([docketEntry(40, "who signs off?", committee: "payments")])
        return projectInboxFeed(state: state, agentFilter: nil, query: nil)
    }

    private func id(_ item: InboxItem) -> String {
        switch item.payload {
        case .gate: "gate"
        case let .proposal(proposal): "proposal:\(proposal.rootSeq)"
        case let .thread(thread): thread.docket.map { "docket:\($0.seq)" } ?? "thread:\(thread.rootSeq ?? 0)"
        }
    }

    @Test func groupsFollowTheCoresSectionsInOrder() {
        let groups = InboxSectionGroup.groups(feed().items)
        #expect(groups.map(\.section) == [.authorization, .hostedPrompt, .acceptance, .unread, nil])
        #expect(groups.map { $0.items.map(id) } == [
            ["thread:7", "docket:40"],
            ["gate"],
            ["thread:12"],
            ["thread:9"],
            ["thread:14"],
        ])
    }

    @Test func countsMatchTheGroups() {
        let feed = feed()
        let groups = Dictionary(uniqueKeysWithValues: InboxSectionGroup.groups(feed.items).map { ($0.section, $0.items.count) })
        #expect(Int(feed.counts.authorization) == groups[.authorization])
        #expect(Int(feed.counts.hostedPrompts) == groups[.hostedPrompt])
        #expect(Int(feed.counts.acceptance) == groups[.acceptance])
        #expect(Int(feed.counts.unread) == groups[.unread])
    }

    /// Old work and old decisions are one folded group at the end. They
    /// count nowhere as needing the person, and each can be closed.
    @Test func whatWentQuietIsLastAndUncounted() {
        var feed = feed()
        for i in feed.items.indices where id(feed.items[i]) == "thread:14" { feed.items[i].quiet = true }
        let groups = InboxSectionGroup.groups(feed.items)
        #expect(groups.last?.quiet == true && groups.last?.id == "quiet")
        #expect(groups.last?.items.map(id) == ["thread:14"])
        #expect(!groups.dropLast().contains { $0.quiet || $0.items.contains(where: \.quiet) })
        #expect(groups.last?.items.first?.matches(.needsMe) == false)
        #expect(groups.last?.items.first?.matches(.all) == true)
        #expect(groups.last?.items.compactMap(\.closeTarget).map(\.root) == [14])
        let unread = groups.first { $0.section == .unread }?.items.compactMap(\.readTarget)
        #expect(unread?.map(\.root) == [9])
    }

    @Test func emptySectionsAreLeftOutAndNothingIsRegrouped() {
        #expect(InboxSectionGroup.groups([]).isEmpty)
        let gatesOnly = feed().items.filter { $0.section == .hostedPrompt }
        let groups = InboxSectionGroup.groups(gatesOnly)
        #expect(groups.count == 1 && groups[0].section == .hostedPrompt && groups[0].items == gatesOnly)
    }

    @Test func everyHeaderHasItsTitleAndAction() {
        let groups = InboxSectionGroup.order.map { InboxSectionGroup(section: $0, items: []) }
            + [InboxSectionGroup(section: nil, quiet: true, items: [])]
        for group in groups {
            for key in [group.titleKey, group.actionKey] {
                #expect(L(key) != key, "\(key) has no entry")
            }
        }
        // The authorization header promises nothing is granted by listing.
        #expect(L("inbox.section.authorization.action").contains("nothing is granted until you act")
            || L("inbox.section.authorization.action").contains("不会授予任何权限"))
    }
}
