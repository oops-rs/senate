import AppKit
import Foundation
import Testing
@testable import Senate
import SenateCore

/// The committee page's title-bar subtitle, the profile's year of activity
/// (its count and heatmap cells, as the Canvas draws and the hover tells
/// them) and the picture the profile editor takes.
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

    @Test func yearCountsPromptsAndMessages() {
        let a = StatsDay(date: "2026-11-24", sessions: 2, sessionsStarted: 2, activeSecs: 3600, prompts: 1,
                         agentTurns: 1, toolCalls: 9, commands: 0, edits: 0, mcpCalls: 0, messages: 4,
                         threadsOpened: 0, threadsClosed: 0, threadsTaken: 0, threadsAnswered: 0,
                         approvalsDecided: 0)
        let b = day("2026-11-02", secs: 0, sessions: 0)
        // One prompt each, plus four messages; sessions and tool calls are not counted.
        #expect(ProfileStats.activities([a, b]) == 6)
        #expect(ProfileStats.activities([]) == 0)
    }

    @Test func pictureFromPhotoDataIsStoredRoundAndRemoved() throws {
        let folder = FileManager.default.temporaryDirectory
            .appendingPathComponent("profile-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        let defaults = UserDefaults(suiteName: "profile-tests-\(UUID().uuidString)")!
        let profile = LocalProfile(defaults: defaults, folder: folder)
        #expect(profile.picture == nil)

        // A wide photo, as the picker hands it over: PNG data.
        let photo = NSImage(size: NSSize(width: 40, height: 20))
        photo.lockFocus()
        NSColor.systemTeal.setFill()
        NSRect(x: 0, y: 0, width: 40, height: 20).fill()
        photo.unlockFocus()
        let rep = NSBitmapImageRep(data: photo.tiffRepresentation!)!
        let data = rep.representation(using: .png, properties: [:])!

        try profile.setPicture(data: data)
        #expect(profile.picture?.size == NSSize(width: LocalProfile.side, height: LocalProfile.side))
        let stored = folder.appendingPathComponent("avatar.png")
        #expect(FileManager.default.fileExists(atPath: stored.path))
        // Kept across launches.
        #expect(LocalProfile(defaults: defaults, folder: folder).picture != nil)

        profile.removePicture()
        #expect(profile.picture == nil)
        #expect(!FileManager.default.fileExists(atPath: stored.path))
    }

    @Test func pictureFromDataThatIsNoImageIsRefused() {
        let folder = FileManager.default.temporaryDirectory
            .appendingPathComponent("profile-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: folder) }
        let profile = LocalProfile(defaults: UserDefaults(suiteName: "profile-tests-\(UUID().uuidString)")!,
                                   folder: folder)
        #expect(throws: (any Error).self) { try profile.setPicture(data: Data("not an image".utf8)) }
        #expect(profile.picture == nil)
    }
}
