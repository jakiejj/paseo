#if canImport(PaseoEtNative)
import Foundation
import Security
import UIKit
import UniformTypeIdentifiers

enum EtCredentialError: LocalizedError {
    case invalidReference
    case missingIdentity
    case invalidFile
    case invalidPassword
    case keychainUnavailable

    var errorDescription: String? {
        switch self {
        case .invalidReference: return "The SSH credential reference is invalid."
        case .missingIdentity: return "The SSH key is unavailable. Import it again."
        case .invalidFile: return "Could not read an SSH key from the selected file."
        case .invalidPassword: return "The Paseo password is too long."
        case .keychainUnavailable: return "The iOS Keychain is unavailable."
        }
    }
}

enum EtCredentials {
    private static let identityService = "sh.paseo.et.ssh-key"
    private static let passwordService = "sh.paseo.et.daemon-password"
    private static let maxKeyBytes = 64 * 1024

    static func importIdentity(from url: URL) throws -> String {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        guard url.isFileURL else { throw EtCredentialError.invalidFile }

        var key = try readIdentity(from: url)
        defer { key.resetBytes(in: key.startIndex..<key.endIndex) }
        try RustEtSocket.validateIdentity(key)

        let id = UUID().uuidString
        try store(key, service: identityService, id: id)
        return id
    }

    private static func readIdentity(from url: URL) throws -> Data {
        // Coordinate reads from Files providers. Open in place and keep the
        // private key in memory, even when the provider is remote.
        var coordinatorError: NSError?
        var result: Result<Data, Error>?
        NSFileCoordinator(filePresenter: nil).coordinate(readingItemAt: url, options: [], error: &coordinatorError) { coordinatedURL in
            result = Result {
                let handle = try FileHandle(forReadingFrom: coordinatedURL)
                defer { try? handle.close() }
                guard let data = try handle.read(upToCount: maxKeyBytes + 1),
                      !data.isEmpty, data.count <= maxKeyBytes else {
                    throw EtCredentialError.invalidFile
                }
                return data
            }
        }
        guard coordinatorError == nil, case .success(let key)? = result else {
            throw EtCredentialError.invalidFile
        }
        return key
    }

    static func identity(_ id: String) throws -> Data {
        try validate(id)
        guard let key = try read(service: identityService, id: id) else {
            throw EtCredentialError.missingIdentity
        }
        return key
    }

    static func password(_ id: String) throws -> String {
        try validate(id)
        guard let data = try read(service: passwordService, id: id) else { return "" }
        guard let password = String(data: data, encoding: .utf8) else {
            throw EtCredentialError.keychainUnavailable
        }
        return password
    }

    static func storePassword(_ password: String, id: String) throws {
        try validate(id)
        guard password.utf8.count <= 4096 else { throw EtCredentialError.invalidPassword }
        if password.isEmpty {
            try delete(service: passwordService, id: id)
        } else {
            var lookup = query(service: identityService, id: id)
            lookup[kSecReturnAttributes as String] = true
            var attributes: CFTypeRef?
            let status = SecItemCopyMatching(lookup as CFDictionary, &attributes)
            guard status != errSecItemNotFound else { throw EtCredentialError.missingIdentity }
            guard status == errSecSuccess else { throw EtCredentialError.keychainUnavailable }
            try store(Data(password.utf8), service: passwordService, id: id)
        }
    }

    static func deleteIdentity(_ id: String) throws {
        try validate(id)
        try delete(service: passwordService, id: id)
        try delete(service: identityService, id: id)
    }

    private static func validate(_ id: String) throws {
        guard UUID(uuidString: id) != nil else { throw EtCredentialError.invalidReference }
    }

    private static func query(service: String, id: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: id,
            kSecAttrSynchronizable as String: false,
        ]
    }

    private static func read(service: String, id: String) throws -> Data? {
        var query = self.query(service: service, id: id)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess, let data = result as? Data else {
            throw EtCredentialError.keychainUnavailable
        }
        return data
    }

    private static func store(_ data: Data, service: String, id: String) throws {
        let query = self.query(service: service, id: id)
        var attributes = query
        attributes[kSecValueData as String] = data
        attributes[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        let status = SecItemAdd(attributes as CFDictionary, nil)
        if status == errSecDuplicateItem {
            let update = [kSecValueData as String: data] as CFDictionary
            guard SecItemUpdate(query as CFDictionary, update) == errSecSuccess else {
                throw EtCredentialError.keychainUnavailable
            }
        } else if status != errSecSuccess {
            throw EtCredentialError.keychainUnavailable
        }
    }

    private static func delete(service: String, id: String) throws {
        let status = SecItemDelete(query(service: service, id: id) as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw EtCredentialError.keychainUnavailable
        }
    }
}

final class EtIdentityPicker: NSObject, UIDocumentPickerDelegate, UIAdaptivePresentationControllerDelegate {
    private var completion: ((URL?) -> Void)?

    init(completion: @escaping (URL?) -> Void) {
        self.completion = completion
        super.init()
    }

    func present(in controller: UIViewController) {
        let picker = UIDocumentPickerViewController(forOpeningContentTypes: [.item], asCopy: false)
        picker.allowsMultipleSelection = false
        picker.delegate = self
        picker.presentationController?.delegate = self
        controller.present(picker, animated: true)
    }

    func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
        finish(urls.first)
    }

    func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
        finish(nil)
    }

    func presentationControllerDidDismiss(_ presentationController: UIPresentationController) {
        finish(nil)
    }

    func finish(_ url: URL?) {
        let completion = self.completion
        self.completion = nil
        completion?(url)
    }
}
#endif
