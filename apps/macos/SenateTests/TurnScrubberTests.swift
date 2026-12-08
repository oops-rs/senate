import Foundation
import SenateCore
import Testing
@testable import Senate

@MainActor
struct TurnScrubberTests {
    @Test func extractsTurnsAndStopsPairingAtTheNextPrompt() {
        let date = Date(timeIntervalSince1970: 1_700_000_000)
        let command = ToolCall(callId: "c4", name: "Bash", kind: "shell", status: "completed",
                               statusLabel: "completed", title: "ls", cwd: nil, output: "tool output",
                               exitCode: 0, diff: nil, mcp: nil)
        let items: [TimelineEntry] = [
            entry(1, "An earlier reply"),
            .init(seq: 2, at: date, truncated: false, body: .user(text: " \n  First prompt\nExtra context")),
            .init(seq: 3, at: nil, truncated: false, body: .reasoning(text: "Reasoning")),
            .init(seq: 4, at: nil, truncated: false, body: .tool(call: command)),
            .init(seq: 5, at: nil, truncated: false, body: .notice(level: "info", text: "System notice")),
            entry(6, "**First reply**\nSecond line\nThird line"),
            entry(7, "Later commentary"),
            entry(8, "Unanswered", user: true),
            entry(9, "Next prompt", user: true),
            entry(10, "Next reply"),
        ]

        let markers = TurnMarker.timeline(items, nameMentions: { $0 })

        #expect(markers == [
            .init(id: 2, prompt: "First prompt", replyPreview: "**First reply**\nSecond line", timestamp: date),
            .init(id: 8, prompt: "Unanswered", timestamp: nil),
            .init(id: 9, prompt: "Next prompt", replyPreview: "Next reply", timestamp: nil),
        ])
        #expect(TurnMarker.plainMarkdown(markers[0].replyPreview ?? "") == "First reply\nSecond line")
        #expect(ConversationRows.rows(items).filter {
            if case .user = $0.kind { return true }
            return false
        }.map(\.id) == markers.map(\.id))
    }

    @Test func threadPromptsUseOnlyThePersonsMessagesAndAnswerEvents() {
        func event(_ seq: UInt64, _ kind: String, mine: Bool, body: String) -> ThreadEvent {
            .init(seq: seq, kind: kind, kindLabel: kind, by: "", via: nil, to: [], body: body,
                  at: Date(timeIntervalSince1970: 0), mine: mine, status: nil,
                  executionAuthBadge: nil, executionAuthMode: nil)
        }
        let markers = TurnMarker.thread([
            event(1, "request", mine: true, body: "Original prompt"),
            event(2, "note", mine: true, body: "Personal note"),
            event(3, "status", mine: false, body: "Still working"),
            event(4, "answer", mine: false, body: "Done"),
            event(5, "answer", mine: true, body: "Follow-up"),
        ], nameMentions: { $0 })
        #expect(markers.map(\.id) == [1, 5])
        #expect(markers.map(\.replyPreview) == ["Done", nil])
    }

    @Test func ticksRestAtTenByTwoAndTheActiveTurnIsFourteenByThree() {
        typealias L = TurnScrubberLayout
        #expect(L.tickSize(distance: nil, active: false) == CGSize(width: 10, height: 2))
        #expect(L.tickSize(distance: nil, active: true) == CGSize(width: 14, height: 3))
    }

    @Test func wavePeaksAndReturnsToRest() {
        typealias L = TurnScrubberLayout
        let sizes = (0...6).map { L.tickSize(distance: $0, active: false) }
        #expect(sizes.map(\.width) == [28, 22, 16, 12, 10, 10, 10])
        #expect(sizes.map(\.height) == [3, 2, 2, 2, 2, 2, 2])
        // The turn being read keeps its weight and at least 14 pt inside the wave.
        #expect(L.tickSize(distance: 0, active: true) == CGSize(width: 28, height: 3))
        #expect(L.tickSize(distance: 3, active: true) == CGSize(width: 14, height: 3))
        #expect(L.tickSize(distance: 5, active: true) == CGSize(width: 14, height: 3))
    }

    @Test func mappingClampsOutsideTheTrack() {
        func index(_ y: CGFloat) -> Int? {
            TurnScrubberLayout.index(at: y, height: 100, count: 5)
        }
        #expect(index(-20) == 0)
        #expect(index(0) == 0)
        #expect(index(50) == 2)
        #expect(index(99) == 4)
        #expect(index(100) == 4)
        #expect(index(120) == 4)
        #expect(TurnScrubberLayout.index(at: 0, height: 0, count: 5) == nil)
        #expect(TurnScrubberLayout.index(at: 0, height: 100, count: 0) == nil)
    }

    @Test func slotsSpacingAndDenseSampling() {
        typealias L = TurnScrubberLayout
        // 250 turns in a 200 pt net rail: floor(200 / 8) = 25 ticks, 8 pt apart.
        let sampled = L.sampledIndices(count: 250, height: 200)
        #expect(sampled.count == 25)
        #expect(sampled.first == 0)
        #expect(sampled.last == 249)
        #expect(zip(sampled, sampled.dropFirst()).allSatisfy { $0 < $1 })
        #expect(L.spacing(slots: 25, height: 200) == 8)
        // Few turns sit 12 pt apart; many cap at 60 ticks.
        #expect(L.slotCount(count: 5, height: 600) == 5)
        #expect(L.spacing(slots: 5, height: 600) == 12)
        #expect(L.sampledIndices(count: 250, height: 1000).count == 60)
        // Under two ticks hides the rail.
        #expect(L.slotCount(count: 1, height: 600) == 0)
        #expect(L.slotCount(count: 40, height: 15) == 0)
        #expect(L.sampledIndices(count: 40, height: 15).isEmpty)
        #expect(L.slotCount(count: 40, height: 16) == 2)
        // Any turn maps to its nearest tick, the ends to the ends.
        #expect(L.slot(of: 0, count: 250, slots: 25) == 0)
        #expect(L.slot(of: 249, count: 250, slots: 25) == 24)
        #expect(L.slot(of: sampled[10], count: 250, slots: 25) == 10)
    }

    @Test func hitZoneLeavesTheDividerFreeAndThePreviewClearsTheWave() {
        typealias L = TurnScrubberLayout
        // The 440 pt viewport from the design notes.
        #expect(L.hitZone(width: 440) == 392...436)
        #expect(L.peakLeft(width: 440) == 396)
        #expect(L.previewTrailing(width: 440) == 384)
        #expect(L.previewWidth(viewport: CGSize(width: 440, height: 400), cardHeight: 64) == 304)
        #expect(L.previewWidth(viewport: CGSize(width: 300, height: 400), cardHeight: 64) == 228)
        #expect(L.previewWidth(viewport: CGSize(width: 200, height: 400), cardHeight: 64) == 128)
        // Too narrow or too short for the card: ticks only.
        #expect(L.previewWidth(viewport: CGSize(width: 199, height: 400), cardHeight: 64) == nil)
        #expect(L.previewWidth(viewport: CGSize(width: 440, height: 87), cardHeight: 64) == nil)
        #expect(L.previewWidth(viewport: CGSize(width: 440, height: 88), cardHeight: 64) == 304)
        #expect(L.previewCenter(at: 0, cardHeight: 72, height: 200) == 48)
        #expect(L.previewCenter(at: 200, cardHeight: 72, height: 200) == 152)
        #expect(L.previewCenter(at: 100, cardHeight: 72, height: 200) == 100)
    }

    @Test func releasingOutsideTheHitZoneCancels() {
        typealias L = TurnScrubberLayout
        let zone = CGSize(width: 44, height: 120)
        #expect(L.release(at: CGPoint(x: 22, y: 0), zone: zone, slots: 10) == 0)
        #expect(L.release(at: CGPoint(x: 0, y: 60), zone: zone, slots: 10) == 5)
        #expect(L.release(at: CGPoint(x: 44, y: 120), zone: zone, slots: 10) == 9)
        #expect(L.release(at: CGPoint(x: -1, y: 60), zone: zone, slots: 10) == nil)
        #expect(L.release(at: CGPoint(x: 45, y: 60), zone: zone, slots: 10) == nil)
        #expect(L.release(at: CGPoint(x: 22, y: -1), zone: zone, slots: 10) == nil)
        #expect(L.release(at: CGPoint(x: 22, y: 121), zone: zone, slots: 10) == nil)
    }

    /// The design notes' sweep: 7 widths × 6 heights × 6 turn counts.
    @Test func geometryHoldsAcrossViewports() {
        typealias L = TurnScrubberLayout
        for width: CGFloat in [160, 200, 240, 320, 440, 800, 1200] {
            for height: CGFloat in [20, 60, 120, 200, 480, 900] {
                for count in [1, 2, 5, 40, 60, 250] {
                    let net = height - 2 * L.edge
                    let sampled = L.sampledIndices(count: count, height: net)
                    #expect(sampled.isEmpty || sampled.count >= 2)
                    guard !sampled.isEmpty else { continue }
                    #expect(sampled.first == 0 && sampled.last == count - 1)
                    let rail = L.spacing(slots: sampled.count, height: net) * CGFloat(sampled.count)
                    #expect(rail <= net)
                    #expect(L.spacing(slots: sampled.count, height: net) >= L.densePitch)
                    let zone = L.hitZone(width: width)
                    #expect(zone.upperBound - zone.lowerBound == 44)
                    #expect(zone.upperBound == width - 4)
                    #expect(L.peakLeft(width: width) >= zone.lowerBound)
                    if let card = L.previewWidth(viewport: CGSize(width: width, height: height), cardHeight: 64) {
                        #expect(L.previewTrailing(width: width) - card >= 16)
                        #expect(L.previewTrailing(width: width) <= L.peakLeft(width: width) - 12)
                        let top = (height - rail) / 2
                        for y in [top, top + rail] {
                            let center = L.previewCenter(at: y, cardHeight: 64, height: height)
                            #expect(center - 32 >= L.edge && center + 32 <= height - L.edge)
                        }
                    }
                }
            }
        }
    }
}
