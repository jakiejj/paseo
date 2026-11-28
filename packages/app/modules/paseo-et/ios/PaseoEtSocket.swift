import Foundation

#if canImport(PaseoEtNative)

struct PaseoEtSocketOptions: Encodable {
    let headers: [String: String]
    let protocols: [String]
}

struct PaseoEtSocketTarget {
    let host: String
    let sshPort: Int
    let etPort: Int
    let daemonPort: Int
    let username: String
    let hostKey: Data
}

struct PaseoEtSocketMessage {
    let data: Data
    let isBinary: Bool
}

enum PaseoEtSocketError: LocalizedError {
    case closed
    case invalidIdentity

    var errorDescription: String? {
        switch self {
        case .closed: return "The Eternal Terminal connection is closed."
        case .invalidIdentity: return "Could not read an OpenSSH private key."
        }
    }
}

#endif
