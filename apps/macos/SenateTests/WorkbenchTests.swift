import Foundation
import SwiftUI
import Testing
@testable import Senate

@Suite struct QuickJumpTests {
    @Test func aFuzzyMatchTakesItsLettersInOrder() {
        #expect(QuickJump.score("rfd", "refund-v2") != nil)
        #expect(QuickJump.score("dfr", "refund-v2") == nil, "out of order")
        #expect(QuickJump.score("REF", "refund-v2") != nil, "any case")
        #expect(QuickJump.score("cafe", "Café") != nil, "any accent")
        #expect(QuickJump.score("", "anything") == 0)
        #expect(QuickJump.score("longer than it", "short") == nil)
    }

    @Test func aRunAWordStartAndTheStartCountMore() throws {
        let run = try #require(QuickJump.score("led", "ledger"))
        let scattered = try #require(QuickJump.score("led", "lead editor"))
        #expect(run > scattered)
        let wordStart = try #require(QuickJump.score("m", "senate::main"))
        let inside = try #require(QuickJump.score("m", "senate::ama"))
        #expect(wordStart > inside)
    }

    @Test func theBestMatchComesFirstAndTiesKeepTheirOrder() {
        let items = ["scribe", "ledger", "lead", "codex"].map { name in
            QuickJumpItem(id: name, kind: .session, title: name, subtitle: "refund-v2", symbol: "x",
                          place: .session(name))
        }
        #expect(QuickJump.filter(items, query: "le").map(\.id) == ["lead", "ledger"])
        #expect(QuickJump.filter(items, query: "").map(\.id) == ["scribe", "ledger", "lead", "codex"])
        // The subtitle matches too, below any title.
        #expect(QuickJump.filter(items, query: "refund").count == 4)
        #expect(QuickJump.filter(items, query: "zzz").isEmpty)
    }

    @Test func qualifiedCommitteeAndSessionQueriesMatchTogether() {
        let items = [
            QuickJumpItem(id: "s-senate", kind: .session, title: "main", subtitle: "senate › agy › idle",
                          symbol: "x", place: .session("s-senate"), committee: "senate"),
            QuickJumpItem(id: "s-webway", kind: .session, title: "main", subtitle: "webway › claude › idle",
                          symbol: "x", place: .session("s-webway"), committee: "webway"),
            QuickJumpItem(id: "s-fable", kind: .session, title: "fable-architect", subtitle: "webway › claude › idle",
                          symbol: "x", place: .session("s-fable"), committee: "webway"),
        ]
        #expect(QuickJump.filter(items, query: "senatemain").first?.id == "s-senate")
        #expect(QuickJump.filter(items, query: "senate::main").first?.id == "s-senate")
        #expect(QuickJump.filter(items, query: "senate main").first?.id == "s-senate")
        #expect(QuickJump.filter(items, query: "webwaymain").first?.id == "s-webway")
        #expect(QuickJump.filter(items, query: "webwayfable").first?.id == "s-fable")
    }
}

@Suite struct SessionPaneLayoutTests {
    private let size = CGSize(width: 1000, height: 600)

    @Test func oneModeFillsThePage() {
        for mode in [SessionViewMode.chat, .terminal] {
            let layout = SessionPaneLayout(mode: mode, size: size, fraction: 0.5)
            #expect(layout.chat == CGRect(origin: .zero, size: size))
            #expect(layout.terminal == CGRect(origin: .zero, size: size))
        }
    }

    @Test func splitSharesTheWidthInsetAndApart() {
        let gap = SessionPaneLayout.gap
        let layout = SessionPaneLayout(mode: .split, size: size, fraction: 0.5)
        #expect(layout.chat.minX == gap)
        #expect(layout.terminal.minX == layout.chat.maxX + gap)
        #expect(layout.terminal.maxX == size.width - gap)
        #expect(layout.chat.height == size.height - 2 * gap)
        #expect(abs(layout.chat.width - layout.terminal.width) <= 1)
    }

    @Test func splitKeepsBothPanesUsable() {
        let narrow = SessionPaneLayout(mode: .split, size: size, fraction: 0.01)
        let wide = SessionPaneLayout(mode: .split, size: size, fraction: 0.99)
        let shared = size.width - 3 * SessionPaneLayout.gap
        #expect(abs(narrow.chat.width - shared * SessionPaneLayout.minFraction) <= 1)
        #expect(abs(wide.chat.width - shared * SessionPaneLayout.maxFraction) <= 1)
    }

    @Test func theModeIsRememberedByName() {
        #expect(SessionViewMode(rawValue: "split") == .split)
        #expect(SessionViewMode.allCases.map(\.rawValue) == ["chat", "split", "terminal"])
        #expect(!SessionViewMode.chat.showsTerminal)
        #expect(SessionViewMode.split.showsTerminal && SessionViewMode.terminal.showsTerminal)
    }

    @Test func theSessionKeysAreDistinct() {
        let keys = SessionViewMode.allCases.map(\.shortcut)
            + [SessionShortcut.stop, SessionShortcut.resume, SessionShortcut.copyAlias]
        let names = keys.map { "\($0.modifiers.rawValue)-\($0.key.character)" }
        #expect(Set(names).count == names.count)
        #expect(SessionViewMode.allCases.allSatisfy { $0.shortcut.modifiers == [.control, .command] })
    }
}
