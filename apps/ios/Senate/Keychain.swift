import Foundation
import Security

/// Where paired Macs are kept.
nonisolated protocol MachineKeychain: Sendable {
    func all() -> [Machine]
    func save(_ machine: Machine) throws
    func delete(_ id: String)
}

/// The keychain: one generic password per paired Mac (its key pin the
/// account), holding its address, certificates and this device's private
/// key. Readable after the first unlock, on this device only: never in a
/// backup or on another device.
nonisolated struct Keychain: MachineKeychain {
    struct Failure: LocalizedError {
        let status: OSStatus
        var errorDescription: String? {
            (SecCopyErrorMessageString(status, nil) as String?) ?? "keychain error \(status)"
        }
    }

    var service = "dev.senate.ios.machines"

    private func query(_ id: String? = nil) -> [String: Any] {
        var q: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
        ]
        if let id { q[kSecAttrAccount as String] = id }
        return q
    }

    func all() -> [Machine] {
        var q = query()
        q[kSecMatchLimit as String] = kSecMatchLimitAll
        q[kSecReturnData as String] = true
        var result: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &result) == errSecSuccess,
              let items = result as? [Data] else { return [] }
        let decoder = JSONDecoder()
        return items.compactMap { try? decoder.decode(Machine.self, from: $0) }
    }

    func save(_ machine: Machine) throws {
        let data = try JSONEncoder().encode(machine)
        let attributes: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
        ]
        var status = SecItemUpdate(query(machine.id) as CFDictionary, attributes as CFDictionary)
        if status == errSecItemNotFound {
            status = SecItemAdd(query(machine.id).merging(attributes) { $1 } as CFDictionary, nil)
        }
        guard status == errSecSuccess else { throw Failure(status: status) }
    }

    func delete(_ id: String) {
        SecItemDelete(query(id) as CFDictionary)
    }
}
