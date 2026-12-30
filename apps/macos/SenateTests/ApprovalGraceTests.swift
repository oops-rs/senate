import Foundation
import Testing
@testable import Senate

/// What one authentication of the person counts for.
@MainActor
struct ApprovalGraceTests {
    /// The app, with a person who answers whenever it asks.
    @MainActor
    private struct App {
        var grace = ApprovalGrace()
        var approves = true

        /// How the app asked for a prompt at `seconds`: the reuse it allowed,
        /// or nil if it approved without asking.
        mutating func asked(fromApp: Bool, at seconds: TimeInterval, lockedAt: TimeInterval? = nil) async -> TimeInterval? {
            let answer = approves
            var asked: TimeInterval?
            let approved = await grace.approves(
                fromApp: fromApp, lockedAt: lockedAt.map(Date.init(timeIntervalSinceReferenceDate:)),
                now: { Date(timeIntervalSinceReferenceDate: seconds) }
            ) { reuse in
                asked = reuse
                return answer
            }
            #expect(approved == (asked == nil || answer))
            return asked
        }
    }

    @Test func whatThePersonDoesInTheAppSharesOneAuthentication() async {
        var app = App()
        #expect(await app.asked(fromApp: true, at: 0) == 30)
        #expect(await app.asked(fromApp: true, at: 0) == nil)
        #expect(await app.asked(fromApp: true, at: 29) == nil)
        #expect(await app.asked(fromApp: true, at: 30) == 30)
        // The clock was set back.
        #expect(await app.asked(fromApp: true, at: 29) == 30)
    }

    @Test func aRefusalStartsNothing() async {
        var app = App(approves: false)
        #expect(await app.asked(fromApp: true, at: 0) == 30)
        #expect(await app.asked(fromApp: true, at: 1) == 30)
    }

    @Test func aTerminalAndAnAgentAskEachTime() async {
        var app = App()
        // Their authentication does not count for the app either.
        #expect(await app.asked(fromApp: false, at: 0) == 0)
        #expect(await app.asked(fromApp: true, at: 1) == 30)
        #expect(await app.asked(fromApp: false, at: 2) == 0)
        #expect(await app.asked(fromApp: false, at: 3) == 0)
        #expect(await app.asked(fromApp: true, at: 4) == nil)
    }

    @Test func aLockedScreenEndsIt() async {
        var app = App()
        #expect(await app.asked(fromApp: true, at: 10) == 30)
        // It was locked before.
        #expect(await app.asked(fromApp: true, at: 15, lockedAt: 5) == nil)
        #expect(await app.asked(fromApp: true, at: 16, lockedAt: 15) == 30)
    }
}
