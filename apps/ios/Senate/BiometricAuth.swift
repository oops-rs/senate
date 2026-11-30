import Foundation
import LocalAuthentication

/// Face ID or Touch ID (or the device passcode where neither is set up)
/// before a Speaker-level act. The Mac serves such an act from this device
/// only when the device says the person verified themselves for it, and
/// only to a device paired with the Speaker grant.
nonisolated enum BiometricAuth {
    enum Failure: LocalizedError {
        case unavailable(String)
        case cancelled

        var errorDescription: String? {
            switch self {
            case let .unavailable(why):
                String(localized: "This device cannot verify you: \(why)")
            case .cancelled:
                String(localized: "Not confirmed.")
            }
        }
    }

    /// What the device verifies with, for a button's label.
    static var kind: LABiometryType {
        let context = LAContext()
        _ = context.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: nil)
        return context.biometryType
    }

    /// Ask the person to verify themselves; `reason` says what for.
    static func verify(reason: String) async throws {
        let context = LAContext()
        context.localizedCancelTitle = String(localized: "Cancel")
        var error: NSError?
        guard context.canEvaluatePolicy(.deviceOwnerAuthentication, error: &error) else {
            throw Failure.unavailable(error?.localizedDescription ?? String(localized: "no passcode is set"))
        }
        do {
            guard try await context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) else {
                throw Failure.cancelled
            }
        } catch let error as LAError where [.userCancel, .appCancel, .systemCancel, .userFallback].contains(error.code) {
            throw Failure.cancelled
        }
    }
}
