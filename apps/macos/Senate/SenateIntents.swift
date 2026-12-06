import AppIntents
import Foundation

/// Native macOS App Intents so Spotlight and Shortcuts can jump directly into
/// Senate's Inbox, Secretary, Quick Jump, or a named session.
struct OpenSenateInboxIntent: AppIntent {
    static let title: LocalizedStringResource = "Open Senate Inbox"
    static let description = IntentDescription("Open Senate to your Inbox and pending approvals.")
    static let openAppWhenRun = true

    @MainActor
    func perform() async throws -> some IntentResult {
        if let store = AppDelegate.shared?.store {
            store.select(.section(.inbox))
            store.showWindow()
        }
        return .result()
    }
}

struct OpenSenateSecretaryIntent: AppIntent {
    static let title: LocalizedStringResource = "Open Senate Secretary"
    static let description = IntentDescription("Open Senate to your Secretary.")
    static let openAppWhenRun = true

    @MainActor
    func perform() async throws -> some IntentResult {
        if let store = AppDelegate.shared?.store {
            store.select(.secretary)
            store.showWindow()
        }
        return .result()
    }
}

struct OpenSenateQuickJumpIntent: AppIntent {
    static let title: LocalizedStringResource = "Quick Jump in Senate"
    static let description = IntentDescription("Open Senate's Quick Jump palette to switch sessions or committees.")
    static let openAppWhenRun = true

    @MainActor
    func perform() async throws -> some IntentResult {
        if let store = AppDelegate.shared?.store {
            store.showWindow()
            store.quickJumpShown = true
        }
        return .result()
    }
}

struct OpenSenateSessionIntent: AppIntent {
    static let title: LocalizedStringResource = "Open Senate Session"
    static let description = IntentDescription("Jump straight to a running or recent Senate session by name.")
    static let openAppWhenRun = true

    @Parameter(title: "Session Name")
    var name: String

    @MainActor
    func perform() async throws -> some IntentResult {
        if let store = AppDelegate.shared?.store {
            let query = name.trimmingCharacters(in: .whitespacesAndNewlines)
            if !query.isEmpty,
               let match = store.state.groups
                   .flatMap(\.sessions)
                   .first(where: {
                       $0.displayName.localizedCaseInsensitiveContains(query)
                           || $0.shortDisplayName.localizedCaseInsensitiveContains(query)
                           || ($0.committee?.localizedCaseInsensitiveContains(query) ?? false)
                   })
            {
                store.select(.session(match.sessionId))
            }
            store.showWindow()
        }
        return .result()
    }
}

struct SenateShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: OpenSenateInboxIntent(),
            phrases: [
                "Open \(.applicationName) Inbox",
                "Check \(.applicationName) approvals",
            ],
            shortTitle: "Inbox",
            systemImageName: "tray"
        )
        AppShortcut(
            intent: OpenSenateSecretaryIntent(),
            phrases: [
                "Open \(.applicationName) Secretary",
            ],
            shortTitle: "Secretary",
            systemImageName: "person.crop.circle"
        )
        AppShortcut(
            intent: OpenSenateQuickJumpIntent(),
            phrases: [
                "Quick Jump in \(.applicationName)",
            ],
            shortTitle: "Quick Jump",
            systemImageName: "magnifyingglass"
        )
    }
}
