import CryptoKit
import Foundation
import Network
import Security

// NWConnection, NWBrowser and their timeouts all run on the same serial queue.
private final class LanCompletion: @unchecked Sendable {
  var done = false
}

// The service name ends with the first 128 bits of the certificate digest.
// Discovery is untrusted. Compare a TLS exporter on both screens on first use.
final class LanStream: EtByteStream, @unchecked Sendable {
  private static let service = "_paseo-rs._tcp"
  private static let queue = DispatchQueue(label: "sh.paseo.lan")
  private let connection: NWConnection
  private init(_ connection: NWConnection) { self.connection = connection }

  static func browse() async throws -> [String] {
    let parameters = NWParameters.tcp
    parameters.requiredInterfaceType = .wifi
    let browser = NWBrowser(for: .bonjour(type: service, domain: "local."), using: parameters)
    return try await withCheckedThrowingContinuation { continuation in
      let state = LanCompletion()
      @Sendable func finish(_ result: Result<[String], Error>) {
        guard !state.done else { return }
        state.done = true
        browser.stateUpdateHandler = nil
        browser.cancel()
        continuation.resume(with: result)
      }
      browser.stateUpdateHandler = { state in
        switch state {
        case .failed(let error), .waiting(let error): finish(.failure(error))
        default: break
        }
      }
      browser.start(queue: queue)
      queue.asyncAfter(deadline: .now() + 3) {
        let names = browser.browseResults.compactMap { item -> String? in
          guard case let .service(name, _, _, _) = item.endpoint, valid(name) else { return nil }
          return name
        }
        finish(.success(Array(Set(names)).sorted()))
      }
    }
  }

  private static func valid(_ name: String) -> Bool {
    name.range(of: "^[a-z0-9]{1,24}-[0-9a-f]{32}$", options: .regularExpression) != nil
  }

  static func open(_ name: String, paired: Bool = false) async throws -> LanStream {
    // Only a previously paired device has a pinned identity. New approvals
    // always go to the desktop menu.
    if paired, let stream = try? await connect("peer-" + name.suffix(32), type: "_paseo-peer._tcp", timeout: 1.5) {
      return stream
    }
    return try await connect(name, type: service, timeout: 7)
  }

  private static func connect(_ name: String, type: String, timeout: Double) async throws -> LanStream {
    guard valid(name) else { throw URLError(.badURL) }
    let tls = NWProtocolTLS.Options()
    sec_protocol_options_set_min_tls_protocol_version(tls.securityProtocolOptions, .TLSv13)
    sec_protocol_options_set_verify_block(tls.securityProtocolOptions, { _, trust, complete in
      let chain = SecTrustCopyCertificateChain(sec_trust_copy_ref(trust).takeRetainedValue()) as? [SecCertificate]
      guard let leaf = chain?.first else { complete(false); return }
      #if PASEO_LAN
      let cert = SecCertificateCopyData(leaf) as Data
      complete(cert.withUnsafeBytes { bytes in
        paseo_lan_verify(bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count, name)
      })
      #else
      let hash = SHA256.hash(data: SecCertificateCopyData(leaf) as Data)
      complete(hash.prefix(16).map { String(format: "%02x", $0) }.joined() == String(name.suffix(32)))
      #endif
    }, queue)
    let parameters = NWParameters(tls: tls)
    parameters.requiredInterfaceType = .wifi
    let connection = NWConnection(to: .service(name: name, type: type, domain: "local.", interface: nil), using: parameters)
    return try await withCheckedThrowingContinuation { continuation in
      let state = LanCompletion()
      @Sendable func finish(_ result: Result<LanStream, Error>) {
        guard !state.done else { return }
        state.done = true
        connection.stateUpdateHandler = nil
        if case .failure = result { connection.cancel() }
        continuation.resume(with: result)
      }
      connection.stateUpdateHandler = { state in
        switch state {
        case .ready: finish(.success(LanStream(connection)))
        case .failed(let error): finish(.failure(error))
        case .cancelled: finish(.failure(URLError(.cancelled)))
        default: break
        }
      }
      connection.start(queue: queue)
      queue.asyncAfter(deadline: .now() + timeout) { finish(.failure(URLError(.timedOut))) }
    }
  }

  #if PASEO_LAN
  static func authenticated(_ name: String, token: String) async throws -> LanStream {
    guard valid(name) else { throw URLError(.badURL) }
    var request = [UInt8](repeating: 0, count: 160)
    let count = Array(token.utf8).withUnsafeBufferPointer { bytes in
      paseo_lan_open(bytes.baseAddress, bytes.count, &request, 160)
    }
    guard count > 0 else { throw URLError(.userAuthenticationRequired) }
    let stream = try await open(name, paired: true)
    let deadline = DispatchWorkItem { stream.close() }
    queue.asyncAfter(deadline: .now() + 7, execute: deadline)
    defer { deadline.cancel() }
    do {
      try await stream.write(Data(request.prefix(count)))
      var reply = Data()
      while reply.count < 3 {
        guard let part = try await stream.read(maxBytes: 3 - reply.count), !part.isEmpty else {
          throw URLError(.networkConnectionLost)
        }
        reply.append(part)
      }
      guard reply.withUnsafeBytes({ bytes in
        paseo_lan_accepted(bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count)
      }) else { throw URLError(.userAuthenticationRequired) }
      return stream
    } catch {
      stream.close()
      throw error
    }
  }
  #endif

  func code() throws -> String {
    let label = "EXPORTER-Paseo-LAN-v1"
    guard let tls = connection.metadata(definition: NWProtocolTLS.definition) as? NWProtocolTLS.Metadata,
      let bytes = sec_protocol_metadata_create_secret(tls.securityProtocolMetadata, label.utf8.count, label, 4)
    else { throw URLError(.secureConnectionFailed) }
    return (bytes as DispatchData).map { String(format: "%02X", $0) }.joined()
  }

  func read(maxBytes: Int) async throws -> Data? {
    try await withCheckedThrowingContinuation { continuation in
      connection.receive(minimumIncompleteLength: 1, maximumLength: min(65536, max(1,maxBytes))) { data, _, _, error in
        if let error { continuation.resume(throwing: error) }
        else { continuation.resume(returning: data) }
      }
    }
  }
  func write(_ data: Data) async throws {
    try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
      connection.send(content: data, completion: .contentProcessed { error in
        if let error { continuation.resume(throwing: error) }
        else { continuation.resume() }
      })
    }
  }
  func close() { connection.cancel() }
  func pathChanged() {}
  deinit { close() }
}
