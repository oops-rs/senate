import AppKit
import Foundation
import Testing
@testable import Senate
import SenateCore

@MainActor
struct DetailRedesignTests {
    @Test func composerReturnActionRespectsShiftAndIME() {
        #expect(MessageComposer.returnAction(modifiers: [], hasMarkedText: false) == .send)
        #expect(MessageComposer.returnAction(modifiers: [.command], hasMarkedText: false) == .send)
        #expect(MessageComposer.returnAction(modifiers: [.shift], hasMarkedText: false) == .insertNewline)
        #expect(MessageComposer.returnAction(modifiers: [.option], hasMarkedText: false) == .insertNewline)
        #expect(MessageComposer.returnAction(modifiers: [.control], hasMarkedText: false) == .insertNewline)
        #expect(MessageComposer.returnAction(modifiers: [], hasMarkedText: true) == .ignoreForIME)
        #expect(MessageComposer.returnAction(modifiers: [.shift], hasMarkedText: true) == .ignoreForIME)
    }

    @Test func sessionShortDisplayNameStripsCommitteeQualifier() {
        let now = Date()
        let qualified = SessionLine(
            sessionId: "s1",
            displayName: "commons::main",
            mention: "[senator::claude-1]",
            committee: "commons",
            chair: true,
            runtime: "claude",
            model: "opus",
            dir: "/tmp/repo",
            branch: "main",
            title: nil,
            status: .idle,
            statusLabel: "idle",
            working: false,
            unread: 0,
            lastActivity: now,
            active: true,
            hosted: nil,
            readable: true
        )
        #expect(SessionPage.shortName(for: qualified) == "main")

        let alreadyShort = SessionLine(
            sessionId: "s2",
            displayName: "main",
            mention: "[senator::claude-2]",
            committee: "commons",
            chair: false,
            runtime: "codex",
            model: nil,
            dir: "/tmp/repo",
            branch: nil,
            title: nil,
            status: .idle,
            statusLabel: "idle",
            working: false,
            unread: 0,
            lastActivity: now,
            active: true,
            hosted: nil,
            readable: true
        )
        #expect(SessionPage.shortName(for: alreadyShort) == "main")

        let ungroupedAlias = SessionLine(
            sessionId: "s3",
            displayName: "other::helper",
            mention: "[senator::claude-3]",
            committee: nil,
            chair: false,
            runtime: "claude",
            model: nil,
            dir: "/tmp/repo",
            branch: nil,
            title: nil,
            status: .idle,
            statusLabel: "idle",
            working: false,
            unread: 0,
            lastActivity: now,
            active: true,
            hosted: nil,
            readable: true
        )
        #expect(SessionPage.shortName(for: ungroupedAlias) == "other::helper")
    }

    @Test func embeddedTerminalCommandResolvesAbsoluteAndFallbackPaths() {
        let absCmd = TerminalCommand(
            argv: ["/Users/test/.senate/bin/senate", "attach", "commons::main"],
            cwd: "/tmp/work",
            shellLine: "SENATE_HOME='/Users/test/senate home' /Users/test/.senate/bin/senate attach commons::main",
            appleScript: ""
        )
        let resolvedAbs = EmbeddedTerminalCommand.resolve(
            absCmd,
            baseEnvironment: ["PATH": "/usr/bin"],
            isExecutable: { $0 == "/Users/test/.senate/bin/senate" }
        )
        #expect(resolvedAbs?.executable == "/Users/test/.senate/bin/senate")
        #expect(resolvedAbs?.args == ["attach", "commons::main"])
        #expect(resolvedAbs?.currentDirectory == "/tmp/work")
        #expect(resolvedAbs?.environment.contains("SENATE_HOME=/Users/test/senate home") == true)
        #expect(resolvedAbs?.environment.contains("TERM=xterm-256color") == true)

        let shellCmd = TerminalCommand(
            argv: ["senate", "attach", "commons::main"],
            cwd: nil,
            shellLine: "SENATE_HOME=/tmp/s senate attach commons::main",
            appleScript: ""
        )
        let resolvedShell = EmbeddedTerminalCommand.resolve(
            shellCmd,
            baseEnvironment: [:],
            isExecutable: { _ in false }
        )
        #expect(resolvedShell?.executable == "/bin/zsh")
        #expect(resolvedShell?.args == ["-l", "-c", "exec SENATE_HOME=/tmp/s senate attach commons::main"])
        #expect(resolvedShell?.environment.contains("SENATE_HOME=/tmp/s") == true)

        #expect(
            EmbeddedTerminalCommand.parseSenateHome(from: "SENATE_HOME='/tmp/a'\\''b' senate attach")
                == "/tmp/a'b"
        )
    }

    @Test func embeddedTerminalControllerManagesAttachLifecycle() {
        let core = FakeCore()
        let controller = EmbeddedTerminalController()
        #expect(controller.state == .idle)

        controller.ensureStarted(core: nil, label: "commons::main")
        if case .failed = controller.state {
            // expected
        } else {
            Issue.record("Expected failed state when core is nil")
        }

        core.failNext = .Failed(message: "Session stopped")
        controller.ensureStarted(core: core, label: "commons::main")
        #expect(controller.state == .failed("Session stopped"))

        // Using a harmless command via /usr/bin/env echo or FakeCore attach:
        // verify ensureStarted does not duplicate attach calls while running,
        // and terminate resets cleanly to idle.
        controller.ensureStarted(core: core, label: "commons::main")
        #expect(controller.state == .running)
        let attachCallsAfterStart = core.calls.filter { $0 == "attach commons::main" }.count
        #expect(attachCallsAfterStart == 2) // 1 failed + 1 succeeded

        // Calling ensureStarted again for the same active label stays alive without re-attaching.
        controller.ensureStarted(core: core, label: "commons::main")
        #expect(core.calls.filter { $0 == "attach commons::main" }.count == attachCallsAfterStart)

        let genBeforeReconnect = controller.viewGeneration
        let oldTerminalView = controller.makeOrReuseTerminalView()
        controller.reconnect(core: core, label: "commons::main")
        #expect(controller.state == .running)
        #expect(controller.viewGeneration == genBeforeReconnect + 1)
        #expect(oldTerminalView.processDelegate == nil)
        #expect(controller.makeOrReuseTerminalView() !== oldTerminalView)

        controller.terminate()
        #expect(controller.state == .idle)
    }
}
