import ExpoModulesCore
import Foundation

struct OpenTunnelOptions: Record {
  @Field var host: String = ""
  @Field var sshPort: Int = 22
  @Field var etPort: Int = 2022
  @Field var user: String = ""
  @Field var privateKey: String = ""
  @Field var passphrase: String? = nil
  @Field var hostKeyB64: String = ""
  @Field var targetPort: Int = 7767
  @Field var timeoutMs: Int = 15000
}

struct SshExecOptions: Record {
  @Field var host: String = ""
  @Field var sshPort: Int = 22
  @Field var user: String = ""
  @Field var privateKey: String = ""
  @Field var passphrase: String? = nil
  @Field var hostKeyB64: String = ""
  @Field var command: String = ""
  @Field var timeoutMs: Int = 15000
}

private func port(_ value: Int, _ name: String) throws -> UInt16 {
  guard let port = UInt16(exactly: value), port > 0 else { throw etInvalid("\(name) is not a valid port") }
  return port
}

private func timeout(_ value: Int) throws -> UInt32 {
  guard let timeout = UInt32(exactly: value), timeout > 0 else { throw etInvalid("timeoutMs must be positive") }
  return timeout
}

private func hostKey(_ base64: String) throws -> Data {
  guard let blob = Data(base64Encoded: base64), !blob.isEmpty else {
    throw etInvalid("hostKeyB64 is not a base64 SSH host key")
  }
  return blob
}

#if PASEO_ET_TUNNEL

// TunnelStream, SSHBootstrap and TunnelError come from the vendored SDK sources,
// compiled into this module (see PaseoEtTunnel.podspec).

private func mapSdkError(_ error: Error) -> Error {
  if let error = error as? TunnelError { return etStatusError(error.rawValue) }
  if error is CancellationError { return etClosed() }
  return error
}

final class EtTunnelByteStream: EtByteStream, @unchecked Sendable {
  private let stream: TunnelStream

  init(_ stream: TunnelStream) { self.stream = stream }

  func read(maxBytes: Int) async throws -> Data? {
    guard maxBytes > 0 else { throw etInvalid("maxBytes must be positive") }
    do { return try await stream.read(maxBytes: maxBytes) } catch { throw mapSdkError(error) }
  }

  func write(_ data: Data) async throws {
    if data.isEmpty { return }
    do { try await stream.write(data) } catch { throw mapSdkError(error) }
  }

  func close() { stream.close() }

  func pathChanged() { stream.pathChanged() }
}

enum EtBackend {
  static var available: Bool { SSHBootstrap.isAvailable }

  static func openTunnel(_ options: OpenTunnelOptions) async throws -> EtByteStream {
    guard available else { throw etUnavailable() }
    let sshPort = try port(options.sshPort, "sshPort")
    let etPort = try port(options.etPort, "etPort")
    let targetPort = try port(options.targetPort, "targetPort")
    let budget = try timeout(options.timeoutMs)
    let pin = try hostKey(options.hostKeyB64)
    do {
      let session = try await SSHBootstrap.register(
        host: options.host, sshPort: sshPort, etPort: etPort, username: options.user,
        authentication: .privateKey(options.privateKey, passphrase: options.passphrase),
        expectedHostKey: pin, timeoutMilliseconds: budget)
      let stream = try await TunnelStream.open(
        session: session, targetHost: "127.0.0.1", targetPort: targetPort,
        timeoutMilliseconds: budget)
      return EtTunnelByteStream(stream)
    } catch {
      throw mapSdkError(error)
    }
  }

  static func sshExec(_ options: SshExecOptions) async throws -> [String: Any] {
    guard available else { throw etUnavailable() }
    let sshPort = try port(options.sshPort, "sshPort")
    let budget = try timeout(options.timeoutMs)
    let pin = try hostKey(options.hostKeyB64)
    let host = options.host, user = options.user, key = options.privateKey
    let passphrase = options.passphrase, command = options.command
    guard !host.isEmpty, !user.isEmpty, !key.isEmpty, !command.isEmpty else {
      throw etInvalid("host, user, privateKey and command are required")
    }
    let (exitStatus, stdout) = try await runBlocking { () throws -> (Int, String) in
      var exitStatus: Int32 = -1
      var output: UnsafeMutablePointer<CChar>?
      var outputLength = 0
      let messageCapacity = 256
      var message = [CChar](repeating: 0, count: messageCapacity)
      let status: Int32 = pin.withUnsafeBytes { pinBytes in
        Self.withOptionalCString(passphrase) { phrase in
          paseo_ssh_exec(host, sshPort, user, key, phrase,
                         pinBytes.bindMemory(to: UInt8.self).baseAddress, pinBytes.count,
                         command, budget, &exitStatus, &output, &outputLength,
                         &message, messageCapacity)
        }
      }
      defer { free(output) }
      guard status == 0 else {
        throw etError(Self.execCode(status), String(cString: message))
      }
      let text = output.map {
        String(decoding: UnsafeRawBufferPointer(start: $0, count: outputLength), as: UTF8.self)
      } ?? ""
      return (Int(exitStatus), text)
    }
    return ["exitStatus": exitStatus, "stdout": stdout]
  }

  private static func execCode(_ status: Int32) -> String {
    switch status {
    case 1: return "ERR_ET_INVALID_ARGUMENT"
    case 2: return "ERR_ET_CONNECT_FAILED"
    case 3: return "ERR_ET_TIMEOUT"
    case 4: return "ERR_SSH_HOST_KEY_MISMATCH"
    case 5: return "ERR_SSH_AUTH_FAILED"
    case 7: return "ERR_ET_LIMIT_EXCEEDED"
    default: return "ERR_ET_IO"
    }
  }

  private static func withOptionalCString<T>(_ value: String?, _ body: (UnsafePointer<CChar>?) -> T) -> T {
    if let value { return value.withCString { body($0) } }
    return body(nil)
  }
}

#else

enum EtBackend {
  static var available: Bool { false }

  static func openTunnel(_ options: OpenTunnelOptions) async throws -> EtByteStream {
    throw etUnavailable()
  }

  static func sshExec(_ options: SshExecOptions) async throws -> [String: Any] {
    throw etUnavailable()
  }
}

#endif
