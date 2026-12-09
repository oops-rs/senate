import Foundation
import Testing
@testable import Senate

/// The Live Log window's tail of `senated.log`, and the working verbs the
/// session header shares with the TUI.
@MainActor
@Suite struct LiveLogTests {
    @Test func linesArriveWholeAndAPartialLineWaitsForTheRest() {
        let tail = LogTail()
        tail.append(Data("one\ntw".utf8))
        #expect(tail.lines.map(\.text) == ["one"])
        tail.append(Data("o\r\nthree\n".utf8))
        #expect(tail.lines.map(\.text) == ["one", "two", "three"])
        #expect(tail.text == "one\ntwo\nthree")
        tail.clear()
        #expect(tail.lines.isEmpty)
    }

    @Test func startingMidFileDropsTheCutFirstLine() {
        let tail = LogTail()
        tail.append(Data("ut line\nwhole\n".utf8), dropFirstPartial: true)
        #expect(tail.lines.map(\.text) == ["whole"])
    }

    @Test func readsWhatIsAddedAndStartsOverWhenTheFileShrinks() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let path = LogTail.path(home: dir.path)
        #expect(path.hasSuffix("/senated.log"))
        #expect(LogTail.read(path: path, from: 0, initial: true) == nil)

        try Data("a\nb\n".utf8).write(to: URL(fileURLWithPath: path))
        let first = try #require(LogTail.read(path: path, from: 0, initial: true))
        #expect(first.data == Data("a\nb\n".utf8))
        #expect(first.offset == 4)
        #expect(LogTail.read(path: path, from: 4, initial: false)?.data.isEmpty == true)

        // Rotated: shorter than what was read.
        try Data("c\n".utf8).write(to: URL(fileURLWithPath: path))
        let rotated = try #require(LogTail.read(path: path, from: 4, initial: false))
        #expect(rotated.restarted)
        #expect(rotated.data == Data("c\n".utf8))
    }

    @Test func theWorkingVerbMovesOnEveryFifteenSeconds() {
        let start = WorkingVerb.periodStart(at: Date(timeIntervalSinceReferenceDate: 1_000_007))
        #expect(start == Date(timeIntervalSinceReferenceDate: 1_000_005))
        let now = WorkingVerb.text(seed: "s-auditor", at: start)
        #expect(now.hasSuffix("…"))
        #expect(WorkingVerb.text(seed: "s-auditor", at: start.addingTimeInterval(14)) == now)
        #expect(WorkingVerb.text(seed: "s-auditor", at: start.addingTimeInterval(15)) != now)
    }
}
