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

    @Test func wavePeaksAndReturnsToRest() {
        let widths = (0...5).map(TurnScrubberLayout.tickWidth(distance:))
        #expect(widths == [18, 13, 10, 8, 6, 6])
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

    @Test func denseTracksKeepTheirEndpointsAndPreviewsStayInBounds() {
        let sampled = TurnScrubberLayout.sampledIndices(count: 250, height: 200)
        #expect(sampled.count == 40)
        #expect(sampled.first == 0)
        #expect(sampled.last == 249)
        #expect(zip(sampled, sampled.dropFirst()).allSatisfy { $0 < $1 })
        #expect(TurnScrubberLayout.sampledIndices(count: 250, height: 1000).count == 60)
        #expect(TurnScrubberLayout.previewCenter(at: 0, cardHeight: 72, height: 200) == 44)
        #expect(TurnScrubberLayout.previewCenter(at: 200, cardHeight: 72, height: 200) == 156)
    }
}
