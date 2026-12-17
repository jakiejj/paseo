import CryptoKit
import ExpoModulesCore
import Foundation
import Network

// Sendable: streams and zstd are lock-protected, pathMonitor is only set in OnCreate/OnDestroy.
public class PaseoEtTunnelModule: Module, @unchecked Sendable {
  private let streams = EtStreamRegistry()
  private let zstd = EtZstdDecoders()
  private var pathMonitor: NWPathMonitor?

  public func definition() -> ModuleDefinition {
    Name("PaseoEtTunnel")

    // Tell every open tunnel when the network path changes (Wi-Fi to cellular and back),
    // so ET recovers at once instead of waiting for its dead-path timeout. The first update
    // reports the current path and is skipped, and so are updates that keep the same status
    // and interfaces (cost or DNS changes), which would only trigger needless recoveries.
    OnCreate {
      let monitor = NWPathMonitor()
      let tracker = EtPathTracker()
      monitor.pathUpdateHandler = { [weak self] path in
        guard tracker.changed(path) else { return }
        self?.streams.all().forEach { $0.pathChanged() }
      }
      monitor.start(queue: DispatchQueue(label: "sh.paseo.et.path"))
      self.pathMonitor = monitor
    }

    OnDestroy {
      self.pathMonitor?.cancel()
      self.pathMonitor = nil
      for stream in self.streams.removeAll() { stream.close() }
    }

    Function("etAvailable") { () -> Bool in
      EtBackend.available
    }

    Function("zstdCreate") { () throws -> Int in
      try self.zstd.create()
    }

    Function("zstdDecompress") { (handle: Int, input: Data) throws -> Data in
      try self.zstd.decompress(handle, input)
    }

    Function("zstdFree") { (handle: Int) in
      self.zstd.free(handle)
    }

    Function("generateEd25519") { () -> [String: Any] in
      let key = Curve25519.Signing.PrivateKey()
      return ["seed": key.rawRepresentation, "publicKey": key.publicKey.rawRepresentation]
    }

    AsyncFunction("browseLan") { () async throws -> [String] in
      try await LanStream.browse()
    }
    AsyncFunction("openLan") { (name: String) async throws -> [String: Any] in
      let stream = try await LanStream.open(name)
      let code = try stream.code()
      return ["id": self.streams.add(stream), "code": code]
    }

    #if PASEO_LAN
    AsyncFunction("openAuthenticatedLan") { (name: String) async throws -> Int in
      guard let token = try EtSecrets.get("lan." + name.suffix(32)) else {
        throw URLError(.userAuthenticationRequired)
      }
      let stream = try await LanStream.authenticated(name, token: token)
      return self.streams.add(stream)
    }
    #endif
    AsyncFunction("openPairedLan") { (name: String) async throws -> Int in
      let stream = try await LanStream.open(name, paired: true)
      return self.streams.add(stream)
    }

    AsyncFunction("openTcp") { (host: String, port: Int, timeoutMs: Int) async throws -> Int in
      let stream = try await TcpByteStream.connect(host: host, port: port, timeoutMs: timeoutMs)
      return self.streams.add(stream)
    }

    AsyncFunction("openTunnel") { (options: OpenTunnelOptions) async throws -> Int in
      let stream = try await EtBackend.openTunnel(options)
      return self.streams.add(stream)
    }

    AsyncFunction("read") { (stream: Int, maxBytes: Int) async throws -> Data? in
      try await self.streams.get(stream).read(maxBytes: maxBytes)
    }

    AsyncFunction("write") { (stream: Int, data: Data) async throws in
      try await self.streams.get(stream).write(data)
    }

    Function("close") { (stream: Int) in
      if let removed = self.streams.remove(stream) { removed.close() }
    }

    Function("pathChanged") { (stream: Int) in
      if let open = try? self.streams.get(stream) { open.pathChanged() }
    }

    AsyncFunction("sshExec") { (options: SshExecOptions) async throws -> [String: Any] in
      try await EtBackend.sshExec(options)
    }

    AsyncFunction("secretGet") { (key: String) throws -> String? in
      try EtSecrets.get(key)
    }

    AsyncFunction("secretSet") { (key: String, value: String) throws in
      try EtSecrets.set(key, value)
    }

    AsyncFunction("secretDelete") { (key: String) throws in
      try EtSecrets.delete(key)
    }
  }
}

/// Remembers the last network path seen by the monitor. Only touched on the monitor's queue.
private final class EtPathTracker: @unchecked Sendable {
  private var last: (status: NWPath.Status, interfaces: [String])?

  func changed(_ path: NWPath) -> Bool {
    let current = (status: path.status, interfaces: path.availableInterfaces.map(\.name))
    defer { last = current }
    guard let last else { return false }
    return last.status != current.status || last.interfaces != current.interfaces
  }
}
