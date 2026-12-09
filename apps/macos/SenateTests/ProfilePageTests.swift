import Foundation
import Testing
@testable import Senate
import SenateCore

/// The committee page's title-bar subtitle and the profile's heatmap cells,
/// as the Canvas draws and the hover tells them.
@MainActor
struct ProfilePageTests {
    private func day(_ date: String, secs: UInt64, sessions: UInt64) -> StatsDay {
        StatsDay(date: date, sessions: sessions, sessionsStarted: sessions, activeSecs: secs, prompts: 1,
                 agentTurns: 1, toolCalls: 1, commands: 0, edits: 0, mcpCalls: 0, messages: 0, threadsOpened: 0,
                 threadsClosed: 0, threadsTaken: 0, threadsAnswered: 0, approvalsDecided: 0)
    }

    @Test func heatmapCellsCarrySessionsAndDates() {
        let today = DateComponents(calendar: Calendar(identifier: .gregorian), year: 2026, month: 11, day: 24).date!
        let cells = Heatmap.cells(
            [day("2026-11-24", secs: 3600, sessions: 2), day("2026-11-24", secs: 60, sessions: 1),
             day("2026-11-02", secs: 600, sessions: 1)],
            through: today)
        #expect(cells.count == 365)
        // Two reports of one day add up.
        #expect(cells.last?.secs == 3660 && cells.last?.sessions == 3)
        #expect(cells.last?.month == 11 && cells.last?.dayOfMonth == 24)
        // 2 November 2026 is a Monday: the top row, a month's first week.
        let monday = cells.first { $0.id == "2026-11-02" }
        #expect(monday?.weekday == 0 && monday?.dayOfMonth == 2 && monday?.sessions == 1)
        // Days follow one another, a week a column: the hover's arithmetic.
        let first = cells[0]
        for (i, cell) in cells.enumerated() {
            #expect(cell.week * 7 + cell.weekday - (first.week * 7 + first.weekday) == i)
        }
    }

    @Test func heatmapTipTellsTheDay() {
        let busy = Heatmap.Cell(id: "2026-11-24", week: 0, weekday: 1, secs: 3720, sessions: 3)
        let tip = Heatmap.tip(busy)
        #expect(tip.contains("1h 2m") && tip.contains("3"))
        let idle = Heatmap.Cell(id: "2026-11-23", week: 0, weekday: 0, secs: 0)
        #expect(!Heatmap.tip(idle).contains("0m"))
    }

    @Test func committeeSubtitleNamesTheChairAndActiveCount() {
        let roster = RosterCommittee(
            committee: "payments", chairId: "ledger", chairDisplayName: "ledger", chairLive: true,
            activeMembers: 2, pending: 0, members: [])
        let subtitle = CommitteePage.subtitle(roster)
        #expect(subtitle.contains("ledger") && subtitle.contains("2"))
        let chairless = RosterCommittee(
            committee: "payments", chairId: nil, chairDisplayName: nil, chairLive: false,
            activeMembers: 0, pending: 0, members: [])
        #expect(!CommitteePage.subtitle(chairless).contains("ledger"))
    }
}
