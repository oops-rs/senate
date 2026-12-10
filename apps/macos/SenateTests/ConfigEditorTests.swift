import Foundation
import Testing
@testable import Senate

/// `senate.toml` in Settings: a draft saved only on Save, checked by the
/// core, and the raw text kept apart from the fields.
@MainActor
struct ConfigEditorTests {
    private static let file = """
    # Mine.
    person = "alice"

    [local]
    """

    private func home() throws -> URL {
        let home = FileManager.default.temporaryDirectory
            .appendingPathComponent("senate.tests.config.\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        try Data(Self.file.utf8).write(to: home.appendingPathComponent("senate.toml"))
        return home
    }

    private func onDisk(_ home: URL) throws -> String {
        try String(contentsOf: home.appendingPathComponent("senate.toml"), encoding: .utf8)
    }

    @Test func aDraftIsWrittenOnlyOnSave() async throws {
        let home = try home()
        let editor = ConfigEditor()
        await editor.load(home: home.path)
        #expect(editor.draft?.person == "alice")
        #expect(!editor.isDirty)

        editor.draft?.hostedSessionLimit = 2
        #expect(editor.isDirty)
        #expect(try onDisk(home) == Self.file)

        await editor.save()
        #expect(editor.error == nil)
        #expect(!editor.isDirty)
        #expect(editor.restartNeeded)
        let saved = try onDisk(home)
        #expect(saved.hasPrefix("# Mine.\n"))
        #expect(saved.contains("hosted_session_limit = 2"))
    }

    @Test func anInvalidSaveShowsWhyAndKeepsTheFile() async throws {
        let home = try home()
        let editor = ConfigEditor()
        await editor.load(home: home.path)
        editor.draft?.localListen = "0.0.0.0:7979"
        await editor.save()
        #expect(editor.error?.contains("loopback") == true)
        #expect(editor.isDirty)
        #expect(try onDisk(home) == Self.file)
    }

    @Test func textAndFieldsAreNotSavedOverEachOther() async throws {
        let home = try home()
        let editor = ConfigEditor()
        await editor.load(home: home.path)
        editor.raw += "\n[ui]\noverlay_position = \"right\"\n"
        editor.draft?.pauseOnShutdown = true
        await editor.save()
        #expect(editor.error != nil)
        #expect(try onDisk(home) == Self.file)

        await editor.revert()
        editor.raw += "\n[ui]\noverlay_position = \"right\"\n"
        await editor.saveRaw()
        #expect(editor.error == nil)
        #expect(editor.draft?.overlayPosition == "right")
        #expect(!editor.restartNeeded, "[ui] is read when used")
    }
}
