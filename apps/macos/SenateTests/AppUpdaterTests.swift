import CryptoKit
import Foundation
import Testing
@testable import Senate

/// Senate.app's own updater: versions, the release it reads, the checksum
/// it insists on, and when it looks.
@MainActor
struct AppUpdaterTests {
    @Test func versionsCompareAsSemverWithAnOptionalV() {
        #expect(AppUpdater.isNewer("0.26.0", than: "0.25.0"))
        #expect(AppUpdater.isNewer("v0.26.0", than: "0.25.0"))
        #expect(AppUpdater.isNewer("0.25.10", than: "0.25.9"))
        #expect(AppUpdater.isNewer("1.0.0", than: "0.99.99"))
        #expect(AppUpdater.isNewer("0.26", than: "0.25.9"))
        #expect(!AppUpdater.isNewer("0.25.0", than: "v0.25.0"))
        #expect(!AppUpdater.isNewer("0.24.9", than: "0.25.0"))
        // A pre-release comes before its release.
        #expect(AppUpdater.isNewer("0.26.0", than: "0.26.0-rc.1"))
        #expect(!AppUpdater.isNewer("0.26.0-rc.1", than: "0.26.0"))
        #expect(AppUpdater.isNewer("0.26.0-rc.2", than: "0.26.0-rc.1"))
        #expect(AppUpdater.isNewer("0.26.0-rc.10", than: "0.26.0-rc.9"))
        #expect(AppUpdater.compare("0.26.0+build.5", "0.26.0") == .orderedSame)
    }

    @Test func checksumsAreReadAsSha256sumWritesThem() {
        let a = String(repeating: "a", count: 64)
        let b = String(repeating: "B", count: 64)
        let sums = """
            \(a)  senate-v0.26.0-aarch64-apple-darwin.tar.gz
            \(b) *Senate-0.26.0.dmg
            short  other.txt
            """
        #expect(AppUpdater.expectedSum(sums, name: "Senate-0.26.0.dmg") == b.lowercased())
        #expect(AppUpdater.expectedSum(sums, name: "senate-v0.26.0-aarch64-apple-darwin.tar.gz") == a)
        #expect(AppUpdater.expectedSum(sums, name: "Senate-0.25.0.dmg") == nil)
        #expect(AppUpdater.expectedSum(sums, name: "other.txt") == nil)
    }

    @Test func aDmgIsAcceptedOnlyWithItsListedChecksum() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("senate-update-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let file = dir.appendingPathComponent("Senate-0.26.0.dmg")
        let bytes = Data((0..<3_000_000).map { UInt8($0 % 251) })
        try bytes.write(to: file)
        let digest = SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()

        #expect(try AppUpdater.verify(file: file, sums: "\(digest)  Senate-0.26.0.dmg\n", name: "Senate-0.26.0.dmg") == digest)
        let wrong = String(repeating: "0", count: 64)
        #expect(throws: AppUpdater.Failure(L("update.checksum_mismatch", "Senate-0.26.0.dmg"))) {
            try AppUpdater.verify(file: file, sums: "\(wrong)  Senate-0.26.0.dmg\n", name: "Senate-0.26.0.dmg")
        }
        #expect(throws: AppUpdater.Failure(L("update.no_checksum", "Senate-0.26.0.dmg"))) {
            try AppUpdater.verify(file: file, sums: "\(digest)  Senate-0.25.0.dmg\n", name: "Senate-0.26.0.dmg")
        }
    }

    @Test func theLatestReleaseNamesItsDmgAndChecksums() throws {
        let json = """
            {"tag_name": "v0.26.0", "body": "**Faster** start.", "html_url": "https://github.com/oops-rs/senate/releases/tag/v0.26.0",
             "assets": [
               {"name": "senate-v0.26.0-aarch64-apple-darwin.tar.gz", "browser_download_url": "https://example.com/a.tar.gz"},
               {"name": "Senate-0.26.0.dmg", "browser_download_url": "https://example.com/Senate-0.26.0.dmg"},
               {"name": "SHA256SUMS.txt", "browser_download_url": "https://example.com/SHA256SUMS.txt"}
             ]}
            """
        let release = try AppUpdater.parseRelease(Data(json.utf8))
        #expect(release.version == "0.26.0")
        #expect(release.notes == "**Faster** start.")
        #expect(release.dmg?.absoluteString == "https://example.com/Senate-0.26.0.dmg")
        #expect(release.sums?.absoluteString == "https://example.com/SHA256SUMS.txt")
        #expect(release.installable)

        let bare = try AppUpdater.parseRelease(Data("""
            {"tag_name": "v0.27.0", "body": null, "html_url": "https://github.com/oops-rs/senate/releases/tag/v0.27.0", "assets": []}
            """.utf8))
        #expect(!bare.installable)
        #expect(bare.notes.isEmpty)
        #expect(AppUpdater.shortNotes(String(repeating: "x", count: 900), limit: 10) == "xxxxxxxxxx…")
    }

    @Test func requestsIdentifyTheAppAndNothingElse() {
        let request = AppUpdater.request(AppUpdater.latestURL, current: "0.25.0")
        #expect(request.value(forHTTPHeaderField: "User-Agent") == "Senate-macOS/0.25.0")
        #expect(request.value(forHTTPHeaderField: "Accept") == "application/vnd.github+json")
        #expect(request.url?.absoluteString == "https://api.github.com/repos/oops-rs/senate/releases/latest")
    }

    @Test func launchChecksAreDailyAndRespectTheSetting() {
        let now = Date()
        #expect(AppUpdater.dueForCheck(auto: true, last: nil, now: now))
        #expect(!AppUpdater.dueForCheck(auto: true, last: now.addingTimeInterval(-3600), now: now))
        #expect(AppUpdater.dueForCheck(auto: true, last: now.addingTimeInterval(-25 * 3600), now: now))
        #expect(!AppUpdater.dueForCheck(auto: false, last: nil, now: now))

        let defaults = UserDefaults(suiteName: "senate.tests.updater.\(UUID().uuidString)")!
        let updater = AppUpdater(current: "0.25.0", defaults: defaults)
        #expect(updater.autoCheck)
        defaults.set(false, forKey: AppUpdater.autoCheckKey)
        #expect(!updater.autoCheck)
    }

    @Test func theMountPointIsReadFromHdiutilsPlist() {
        let output = """
            Checksumming…
            <?xml version="1.0" encoding="UTF-8"?>
            <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
            <plist version="1.0"><dict><key>system-entities</key><array>
              <dict><key>dev-entry</key><string>/dev/disk9</string></dict>
              <dict><key>dev-entry</key><string>/dev/disk9s1</string><key>mount-point</key><string>/Volumes/Senate 0.26.0</string></dict>
            </array></dict></plist>
            """
        #expect(AppUpdater.mountPoint(attachPlist: output) == "/Volumes/Senate 0.26.0")
        #expect(AppUpdater.mountPoint(attachPlist: "hdiutil: attach failed") == nil)
    }

    @Test func anAppOnTheDiskImageOrTranslocatedIsNotReplaced() {
        #expect(throws: AppUpdater.Failure.self) {
            try AppUpdater.checkReplaceable(URL(fileURLWithPath: "/Volumes/Senate 0.25.0/Senate.app"))
        }
        #expect(throws: AppUpdater.Failure.self) {
            try AppUpdater.checkReplaceable(URL(fileURLWithPath: "/private/var/folders/x/AppTranslocation/ABC/d/Senate.app"))
        }
        let dir = FileManager.default.temporaryDirectory
        #expect(throws: Never.self) {
            try AppUpdater.checkReplaceable(dir.appendingPathComponent("Senate.app"))
        }
    }

    /// The swap script, run for real: it waits for the pid, swaps the
    /// bundles and removes the old one.
    @Test func theSwapReplacesTheAppOnceThePidIsGone() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("senate-swap-\(UUID().uuidString)")
        let target = dir.appendingPathComponent("Senate.app")
        let staged = dir.appendingPathComponent(".Senate-new.app")
        let old = dir.appendingPathComponent(".Senate-old.app")
        try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: staged, withIntermediateDirectories: true)
        try Data("old".utf8).write(to: target.appendingPathComponent("v"))
        try Data("new".utf8).write(to: staged.appendingPathComponent("v"))
        // `open -n` on a fake bundle fails harmlessly; replace it so the test opens nothing.
        let script = AppUpdater.swapScript.replacingOccurrences(of: "/usr/bin/open -n", with: "true")
        let result = try ManagedDaemon.run(
            URL(fileURLWithPath: "/bin/sh"), ["-c", script, "sh", "999999", staged.path, target.path, old.path],
            environment: [:], timeout: 10)
        #expect(result.status == 0)
        #expect(try String(contentsOf: target.appendingPathComponent("v"), encoding: .utf8) == "new")
        #expect(!FileManager.default.fileExists(atPath: staged.path))
        #expect(!FileManager.default.fileExists(atPath: old.path))
    }
}
