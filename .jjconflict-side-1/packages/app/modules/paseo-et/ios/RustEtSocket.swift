import Foundation

#if canImport(PaseoEtNative)
import PaseoEtNative

// The Expo bridge serializes writes. Close can interrupt a dial or read on another queue.
final class RustEtSocket {
    private let socket: OpaquePointer

    init() throws {
        guard let socket = paseo_et_new() else { throw PaseoEtSocketError.closed }
        self.socket = socket
    }

    deinit {
        paseo_et_free(socket)
    }

    static func validateIdentity(_ privateKey: Data) throws {
        let result = privateKey.withUnsafeBytes { bytes in
            paseo_et_validate_key(bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count)
        }
        guard result == 0 else { throw PaseoEtSocketError.invalidIdentity }
    }

    func connect(
        target: PaseoEtSocketTarget,
        privateKey: Data,
        password: String,
        options: PaseoEtSocketOptions
    ) throws {
        var settings = try JSONEncoder().encode(Settings(
            host: target.host,
            sshPort: target.sshPort,
            etPort: target.etPort,
            daemonPort: target.daemonPort,
            username: target.username,
            privateKey: privateKey,
            hostKey: String(decoding: target.hostKey, as: UTF8.self),
            password: password,
            headers: options.headers.map { [$0.key, $0.value] },
            protocols: options.protocols
        ))
        defer { settings.resetBytes(in: settings.startIndex..<settings.endIndex) }
        try check(settings.withUnsafeBytes { bytes in
            paseo_et_connect(socket, bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count)
        })
    }

    func read() throws -> PaseoEtSocketMessage? {
        var frame: OpaquePointer?
        let result = paseo_et_read(socket, &frame)
        if result == 1 { return nil }
        try check(result)
        guard let frame else { throw PaseoEtSocketError.closed }
        defer { paseo_et_frame_free(frame) }
        var count = 0
        var isBinary = false
        guard let bytes = paseo_et_frame_data(frame, &count, &isBinary) else {
            throw PaseoEtSocketError.closed
        }
        return PaseoEtSocketMessage(data: Data(bytes: bytes, count: count), isBinary: isBinary)
    }

    func send(_ data: Data, isBinary: Bool) throws {
        try check(data.withUnsafeBytes { bytes in
            paseo_et_send(socket, bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count, isBinary)
        })
    }

    func resume() throws {
        paseo_et_path_changed(socket)
    }

    func close() {
        paseo_et_close(socket)
    }

    private func check(_ result: Int32) throws {
        guard result != 0 else { return }
        throw RustEtError(code: result)
    }

    private struct Settings: Encodable {
        let host: String
        let sshPort: Int
        let etPort: Int
        let daemonPort: Int
        let username: String
        let privateKey: Data
        let hostKey: String
        let password: String
        let headers: [[String]]
        let protocols: [String]
    }
}

private struct RustEtError: LocalizedError {
    let code: Int32

    var errorDescription: String? {
        switch code {
        case 2: return "The Eternal Terminal settings or message are invalid."
        case 3: return "Could not authenticate the SSH connection. Check your SSH key and the verified host key."
        case 4: return "Could not open the Eternal Terminal tunnel."
        case 5: return "Paseo WebSocket upgrade failed."
        case 6: return "The Eternal Terminal connection stopped transferring data."
        default: return "The Eternal Terminal connection is closed."
        }
    }
}
#endif
