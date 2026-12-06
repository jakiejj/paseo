import ExpoModulesCore
import Foundation
import Security

/// SSH private keys and daemon tokens, stored as Keychain generic passwords on this device only.
enum EtSecrets {
  private static let service = "sh.paseo.et"

  private static func query(_ key: String) -> [String: Any] {
    [
      kSecClass as String: kSecClassGenericPassword,
      kSecAttrService as String: service,
      kSecAttrAccount as String: key,
    ]
  }

  static func get(_ key: String) throws -> String? {
    var request = query(key)
    request[kSecReturnData as String] = true
    request[kSecMatchLimit as String] = kSecMatchLimitOne
    var item: CFTypeRef?
    let status = SecItemCopyMatching(request as CFDictionary, &item)
    if status == errSecItemNotFound { return nil }
    guard status == errSecSuccess, let data = item as? Data else {
      throw failure("read", status)
    }
    guard let value = String(data: data, encoding: .utf8) else {
      throw etError("ERR_SECRET", "Stored secret is not UTF-8")
    }
    return value
  }

  static func set(_ key: String, _ value: String) throws {
    let data = Data(value.utf8)
    let update: [String: Any] = [
      kSecValueData as String: data,
      kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
    ]
    let status = SecItemUpdate(query(key) as CFDictionary, update as CFDictionary)
    if status == errSecSuccess { return }
    guard status == errSecItemNotFound else { throw failure("update", status) }
    var insert = query(key)
    insert.merge(update) { _, new in new }
    let added = SecItemAdd(insert as CFDictionary, nil)
    guard added == errSecSuccess else { throw failure("write", added) }
  }

  static func delete(_ key: String) throws {
    let status = SecItemDelete(query(key) as CFDictionary)
    guard status == errSecSuccess || status == errSecItemNotFound else {
      throw failure("delete", status)
    }
  }

  private static func failure(_ action: String, _ status: OSStatus) -> Exception {
    let detail = SecCopyErrorMessageString(status, nil) as String? ?? "OSStatus \(status)"
    return etError("ERR_SECRET", "Keychain \(action) failed: \(detail)")
  }
}
