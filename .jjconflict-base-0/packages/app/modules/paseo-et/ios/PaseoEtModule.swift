import ExpoModulesCore
import Foundation

#if canImport(PaseoEtNative)
import Network
import UIKit

private let connectionEvent = "onConnectionEvent"
private let frameLimit = 16 * 1024 * 1024
private let encodedFrameLimit = ((frameLimit + 2) / 3) * 4
private let pendingWriteLimit = 2 * encodedFrameLimit

struct EtConnectionRequest: Record {
    @Field var host: String = ""
    @Field var username: String = ""
    @Field var sshPort: Int = 0
    @Field var etPort: Int = 0
    @Field var daemonPort: Int = 0
    @Field var sshKeyId: String = ""
    @Field var hostKey: String = ""
    @Field var headers: [String: String]? = nil
    @Field var protocols: [String]? = nil
}

private enum EtBridgeError: LocalizedError {
    case pickerBusy
    case pickerUnavailable
    case invalidSettings
    case duplicateConnection
    case invalidFrame
    case writeLimit

    var errorDescription: String? {
        switch self {
        case .pickerBusy: return "An SSH key import is already in progress."
        case .pickerUnavailable: return "The SSH key picker is unavailable."
        case .invalidSettings: return "The Eternal Terminal connection settings are invalid."
        case .duplicateConnection: return "An Eternal Terminal connection with this ID already exists."
        case .invalidFrame: return "The Eternal Terminal message is invalid or too large."
        case .writeLimit: return "The Eternal Terminal send queue is full."
        }
    }
}

private final class EtConnection {
    let socket: RustEtSocket
    let writer = DispatchQueue(label: "sh.paseo.et.socket-write", qos: .userInitiated)

    // Connection state is maintained on the main queue, I/O on worker queues.
    var isOpen = false
    var resumePending = false
    var pendingWriteBytes = 0

    init() throws {
        self.socket = try RustEtSocket()
    }
}
#endif

public final class PaseoEtModule: Module {
    #if canImport(PaseoEtNative)
    private var connections: [String: EtConnection] = [:]
    private var picker: EtIdentityPicker?
    private var picking = false
    private var destroyed = false
    private var pathMonitor: NWPathMonitor?
    private var foregroundObserver: NSObjectProtocol?
    private var previousPath: String?
    #endif

    public func definition() -> ModuleDefinition {
        Name("PaseoEt")

        #if canImport(PaseoEtNative)
        Events(connectionEvent)

        Function("isAvailable") { true }

        AsyncFunction("pickAndImportIdentity") { (promise: Promise) in
            try self.pickAndImportIdentity(promise)
        }.runOnQueue(.main)

        AsyncFunction("deleteIdentity") { (id: String) in
            try EtCredentials.deleteIdentity(id)
        }

        AsyncFunction("storeDaemonPassword") { (id: String, password: String) in
            try EtCredentials.storePassword(password, id: id)
        }

        AsyncFunction("connect") { (id: String, request: EtConnectionRequest) in
            try self.connect(id, request: request)
        }.runOnQueue(.main)

        AsyncFunction("send") { (id: String, data: String, isBinary: Bool, promise: Promise) in
            try self.send(id, data: data, isBinary: isBinary, promise: promise)
        }.runOnQueue(.main)

        AsyncFunction("close") { (id: String) in
            if let connection = self.connections[id] {
                self.finish(id: id, connection: connection)
            }
        }.runOnQueue(.main)

        OnCreate {
            DispatchQueue.main.async { self.startLifecycleObservers() }
        }

        OnDestroy {
            DispatchQueue.main.async { self.stopLifecycleObservers() }
        }
        #else
        Function("isAvailable") { false }
        #endif
    }

    #if canImport(PaseoEtNative)
    private func pickAndImportIdentity(_ promise: Promise) throws {
        guard !picking else { throw EtBridgeError.pickerBusy }
        guard !destroyed, let controller = appContext?.utilities?.currentViewController() else {
            throw EtBridgeError.pickerUnavailable
        }
        picking = true
        let picker = EtIdentityPicker { [weak self] fileURL in
            self?.picker = nil
            guard let fileURL else {
                self?.picking = false
                promise.resolve(nil)
                return
            }
            DispatchQueue.global(qos: .userInitiated).async { [weak self] in
                let result = Result { try EtCredentials.importIdentity(from: fileURL) }
                DispatchQueue.main.async {
                    self?.picking = false
                    guard let self, !self.destroyed else {
                        if case .success(let id) = result { try? EtCredentials.deleteIdentity(id) }
                        promise.resolve(nil)
                        return
                    }
                    switch result {
                    case .success(let id): promise.resolve(id)
                    case .failure(let error): promise.reject(error)
                    }
                }
            }
        }
        self.picker = picker
        picker.present(in: controller)
    }

    private func connect(_ id: String, request: EtConnectionRequest) throws {
        guard !destroyed else { throw PaseoEtSocketError.closed }
        guard connections[id] == nil else { throw EtBridgeError.duplicateConnection }
        guard !id.isEmpty, id.utf8.count <= 128 else { throw EtBridgeError.invalidSettings }

        let options = PaseoEtSocketOptions(headers: request.headers ?? [:], protocols: request.protocols ?? [])
        let connection = try EtConnection()
        connections[id] = connection

        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            let result = Result { try Self.dial(connection, request: request, options: options) }
            guard let self else {
                connection.socket.close()
                return
            }
            switch result {
            case .failure(let error):
                DispatchQueue.main.async {
                    self.finish(id: id, connection: connection, error: error)
                }
            case .success:
                DispatchQueue.main.async {
                    guard self.connections[id] === connection else { return }
                    connection.isOpen = true
                    self.emit(id: id, type: "open")
                }
                self.readMessages(id: id, connection: connection)
            }
        }
    }

    private static func dial(
        _ connection: EtConnection,
        request: EtConnectionRequest,
        options: PaseoEtSocketOptions
    ) throws {
        var key = try EtCredentials.identity(request.sshKeyId)
        defer { key.resetBytes(in: key.startIndex..<key.endIndex) }
        let password = try EtCredentials.password(request.sshKeyId)
        let target = PaseoEtSocketTarget(
            host: request.host, sshPort: request.sshPort, etPort: request.etPort,
            daemonPort: request.daemonPort, username: request.username, hostKey: Data(request.hostKey.utf8)
        )
        try connection.socket.connect(target: target, privateKey: key, password: password, options: options)
    }

    private func readMessages(id: String, connection: EtConnection) {
        let closeError: Error?
        do {
            while let message = try connection.socket.read() {
                let data: String
                if message.isBinary {
                    data = message.data.base64EncodedString()
                } else {
                    guard let text = String(data: message.data, encoding: .utf8) else {
                        throw EtBridgeError.invalidFrame
                    }
                    data = text
                }
                // Deliver each frame before reading the next to preserve ordering and bound the bridge's queue.
                let current = DispatchQueue.main.sync {
                    guard self.connections[id] === connection else { return false }
                    self.emit(id: id, type: "message", fields: ["isBinary": message.isBinary, "data": data])
                    return true
                }
                if !current { return }
            }
            closeError = nil
        } catch {
            closeError = error
        }
        DispatchQueue.main.async {
            self.finish(id: id, connection: connection, error: closeError)
        }
    }

    private func send(_ id: String, data: String, isBinary: Bool, promise: Promise) throws {
        guard let connection = connections[id], connection.isOpen else { throw PaseoEtSocketError.closed }
        let length = data.utf8.count
        guard length <= (isBinary ? encodedFrameLimit : frameLimit) else {
            throw EtBridgeError.invalidFrame
        }
        let queuedSize = length + 64 // Assign a nonzero cost to empty frames.
        guard connection.pendingWriteBytes + queuedSize <= pendingWriteLimit else {
            throw EtBridgeError.writeLimit
        }
        connection.pendingWriteBytes += queuedSize

        connection.writer.async { [weak self] in
            let error: Error?
            let bytes = isBinary ? Data(base64Encoded: data) : Data(data.utf8)
            if let bytes, bytes.count <= frameLimit {
                do {
                    try connection.socket.send(bytes, isBinary: isBinary)
                    error = nil
                } catch let sendError {
                    error = sendError
                }
            } else {
                error = EtBridgeError.invalidFrame
            }
            DispatchQueue.main.async {
                connection.pendingWriteBytes -= queuedSize
                if let error {
                    promise.reject(error)
                    self?.finish(id: id, connection: connection, error: error)
                } else {
                    promise.resolve()
                }
            }
        }
    }

    private func finish(id: String, connection: EtConnection, error: Error? = nil) {
        guard connections[id] === connection else { return }
        connections.removeValue(forKey: id)
        DispatchQueue.global(qos: .userInitiated).async {
            connection.socket.close()
        }
        if let error {
            emit(id: id, type: "error", fields: ["message": error.localizedDescription])
        }
        emit(id: id, type: "close")
    }

    private func emit(id: String, type: String, fields: [String: Any] = [:]) {
        sendEvent(connectionEvent, fields.merging(["id": id, "type": type]) { _, new in new })
    }

    private func startLifecycleObservers() {
        guard !destroyed else { return }
        foregroundObserver = NotificationCenter.default.addObserver(
            forName: UIApplication.didBecomeActiveNotification, object: nil, queue: .main
        ) { [weak self] _ in
            self?.resumeConnections()
        }

        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { [weak self] path in
            let interfaces: [NWInterface.InterfaceType] = [.wifi, .cellular, .wiredEthernet, .loopback, .other]
            let available = path.status == .satisfied
            let active = interfaces.filter { path.usesInterfaceType($0) }.map { String(describing: $0) }
            let current = available ? "available:" + active.joined(separator: ",") : "unavailable"
            DispatchQueue.main.async {
                guard let self, !self.destroyed else { return }
                let previousPath = self.previousPath
                self.previousPath = current
                if available, let previousPath, previousPath != current {
                    self.resumeConnections()
                }
            }
        }
        monitor.start(queue: DispatchQueue(label: "sh.paseo.et.network-monitor"))
        pathMonitor = monitor
    }

    private func resumeConnections() {
        guard !destroyed else { return }
        for (id, connection) in connections where connection.isOpen && !connection.resumePending {
            connection.resumePending = true
            DispatchQueue.global(qos: .userInitiated).async { [weak self] in
                let result = Result { try connection.socket.resume() }
                DispatchQueue.main.async {
                    connection.resumePending = false
                    if case .failure(let error) = result {
                        self?.finish(id: id, connection: connection, error: error)
                    }
                }
            }
        }
    }

    private func stopLifecycleObservers() {
        destroyed = true
        pathMonitor?.cancel()
        pathMonitor = nil
        if let foregroundObserver { NotificationCenter.default.removeObserver(foregroundObserver) }
        foregroundObserver = nil
        picker?.finish(nil)
        picker = nil
        let abandoned = connections.values
        connections.removeAll()
        for connection in abandoned {
            DispatchQueue.global(qos: .userInitiated).async {
                connection.socket.close()
            }
        }
    }
    #endif
}
