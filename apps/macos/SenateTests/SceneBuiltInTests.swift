import Foundation
import Testing
@testable import Senate

/// Bundled scenes are offered without unpacking. Installed ones update
/// automatically only when the new version asks for nothing more.
@MainActor
@Suite struct SceneBuiltInTests {
    let scenes = SceneFixture.scratch("library").appendingPathComponent("Scenes", isDirectory: true)
    let bundled = SceneFixture.scratch("bundled")

    /// Put `<key>.senatescene` among the app's built-in scenes.
    func ship(_ key: String = "fixture", manifest: String = SceneFixture.manifest()) throws {
        var zip = ZipBuilder()
        zip.add("index.html", "<!doctype html><p>hi</p>")
        zip.add("manifest.json", manifest)
        try zip.build().write(to: bundled.appendingPathComponent("\(key).senatescene"))
    }

    /// The app launching: a library over the same folders, then the built-in pass.
    func launch() -> SceneLibrary {
        let library = SceneLibrary(root: scenes, development: nil, builtIn: bundled)
        library.loadBuiltIn()
        return library
    }

    @discardableResult
    func addFirstOffer(from library: SceneLibrary) throws -> InstalledScene {
        let offer = try #require(library.offered.first)
        return try library.install(library.inspect(offer.archive, builtIn: offer.key))
    }

    @Test func firstLaunchOffersWithoutUnpacking() throws {
        try ship()
        let library = launch()
        #expect(library.scenes.isEmpty)
        #expect(library.offered.map(\.key) == ["fixture"])
        #expect(!FileManager.default.fileExists(atPath: scenes.path))
    }

    @Test func optingInInstallsOnceWithNoAccess() throws {
        try ship()
        let library = launch()
        let scene = try addFirstOffer(from: library)
        #expect(library.scenes.count == 1)
        #expect(scene.builtIn == "fixture" && !scene.development && InstalledScene.validID(scene.id))
        #expect(scene.manifest.name == "Fixture")
        #expect(SceneAccess.load("local", scene: scene.id) == nil)
        #expect(library.offered.isEmpty)

        let again = launch()
        #expect(again.scenes.map(\.id) == [scene.id])
        #expect(again.scenes.first?.digest == scene.digest)
    }

    @Test func aRemovedBuiltInStaysRemovedAndIsOffered() throws {
        try ship()
        let library = launch()
        let scene = try addFirstOffer(from: library)
        try library.remove(scene.id)
        #expect(library.scenes.isEmpty)
        #expect(library.offered.map(\.key) == ["fixture"])

        let relaunched = launch()
        #expect(relaunched.scenes.isEmpty)

        // Add: the same path as any scene, under a new identity, and no longer offered.
        let added = try addFirstOffer(from: relaunched)
        #expect(added.id != scene.id && added.builtIn == "fixture")
        #expect(relaunched.offered.isEmpty)
        #expect(launch().scenes.map(\.id) == [added.id])
    }

    @Test func aNewerVersionAskingNoMoreUpdatesInPlace() throws {
        try ship()
        let old = try addFirstOffer(from: launch())
        try ship(manifest: SceneFixture.manifest(["version": "1.1.0"]))
        let library = launch()
        let updated = try #require(library.scenes.first)
        #expect(library.scenes.count == 1)
        #expect(updated.id == old.id && updated.builtIn == "fixture")
        #expect(updated.manifest.version == "1.1.0" && updated.digest != old.digest)
        #expect(library.waitingUpdates.isEmpty)
    }

    @Test func aNewerVersionAskingMoreWaitsForTheSheet() throws {
        try ship()
        let old = try addFirstOffer(from: launch())
        let more: [String: Any?] = [
            "version": "2.0.0",
            "observe": ["major": 1, "required": ["state_patch"], "optional": ["app_links", "topology"]],
        ]
        try ship(manifest: SceneFixture.manifest(more))
        let library = launch()
        let kept = try #require(library.scenes.first)
        #expect(kept.manifest.version == "1.0.0" && kept.digest == old.digest)
        #expect(library.waitingUpdates[old.id] == bundled.appendingPathComponent("fixture.senatescene"))

        // The person's Update: the same update path, identity and built-in mark kept.
        let candidate = try library.inspect(try #require(library.waitingUpdates[old.id]), builtIn: kept.builtIn)
        try library.update(old.id, with: candidate)
        #expect(library.scene(old.id)?.manifest.version == "2.0.0")
        #expect(library.scene(old.id)?.builtIn == "fixture")
        #expect(library.waitingUpdates.isEmpty)
    }

    @Test func anOlderOrSameVersionChangesNothing() throws {
        try ship(manifest: SceneFixture.manifest(["version": "1.2.0"]))
        let installed = try addFirstOffer(from: launch())
        try ship(manifest: SceneFixture.manifest(["version": "1.1.9", "name": "Older"]))
        let library = launch()
        #expect(library.scenes.first?.digest == installed.digest)
        #expect(library.waitingUpdates.isEmpty)
    }

    @Test func invalidOffersAreRefusedWhenInspected() throws {
        try Data("not a zip".utf8).write(to: bundled.appendingPathComponent("broken.senatescene"))
        try ship("bad-manifest", manifest: SceneFixture.manifest(["entry": nil]))
        let library = launch()
        #expect(library.offered.map(\.key) == ["bad-manifest", "broken"])
        for offer in library.offered {
            #expect(throws: (any Error).self) {
                try library.inspect(offer.archive, builtIn: offer.key)
            }
        }
        #expect(library.scenes.isEmpty && library.damaged.isEmpty)
        #expect(try FileManager.default.contentsOfDirectory(atPath: scenes.path).isEmpty)
    }

    @Test func aDamagedInstallationIsListedOnlyAsDamaged() throws {
        try ship()
        let scene = try addFirstOffer(from: launch())
        try FileManager.default.removeItem(at: scene.root)
        let library = launch()
        #expect(library.scenes.isEmpty && library.offered.isEmpty)
        #expect(library.damaged == [scene.id])
    }

    @Test func noBuiltInScenesChangesNothing() {
        let library = SceneLibrary(root: scenes, development: nil, builtIn: nil)
        library.loadBuiltIn()
        #expect(library.scenes.isEmpty && library.offered.isEmpty)
        let missing = SceneLibrary(root: scenes, development: nil, builtIn: bundled.appendingPathComponent("none"))
        missing.loadBuiltIn()
        #expect(missing.scenes.isEmpty)
    }

    @Test func versionsCompareBySemver() {
        #expect(SceneVersion.newer("1.10.0", than: "1.9.0"))
        #expect(SceneVersion.newer("1.0.0", than: "1.0.0-beta.2"))
        #expect(SceneVersion.newer("1.0.0-beta.10", than: "1.0.0-beta.2"))
        #expect(!SceneVersion.newer("1.0.0", than: "1.0.0"))
        #expect(!SceneVersion.newer("0.9.9", than: "1.0.0"))
    }

    @Test func lowercaseSceneNamesCapitalizeForDisplayWithoutMutatingManifest() throws {
        try ship("town", manifest: SceneFixture.manifest(["name": "town"]))
        let scene = try addFirstOffer(from: launch())
        #expect(scene.manifest.name == "town")
        #expect(scene.displayName == "Town")
        #expect(InstalledScene.displayName(for: "town") == "Town")
        #expect(InstalledScene.displayName(for: "Town") == "Town")
        #expect(InstalledScene.displayName(for: "myScene") == "MyScene")
    }
}
