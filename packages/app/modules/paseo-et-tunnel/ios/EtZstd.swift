import ExpoModulesCore
import Foundation

/// Per-channel zstd decoders, addressed from JS by small integer handles.
final class EtZstdDecoders: @unchecked Sendable {
  private let lock = NSLock()
  private var next = 1
  private var decoders: [Int: OpaquePointer] = [:]

  deinit {
    for decoder in decoders.values { paseo_zstd_free(decoder) }
  }

  func create() throws -> Int {
    guard let decoder = paseo_zstd_create() else {
      throw etError("ERR_ZSTD", "Could not allocate a zstd decoder")
    }
    lock.lock()
    defer { lock.unlock() }
    let id = next
    next += 1
    decoders[id] = decoder
    return id
  }

  func decompress(_ id: Int, _ input: Data) throws -> Data {
    lock.lock()
    defer { lock.unlock() }
    guard let decoder = decoders[id] else {
      throw etError("ERR_ZSTD", "zstd decoder \(id) is closed")
    }
    var output: UnsafeMutablePointer<UInt8>?
    var outputLength = 0
    let messageCapacity = 160
    var message = [CChar](repeating: 0, count: messageCapacity)
    let status = input.withUnsafeBytes { bytes in
      paseo_zstd_decompress(decoder, bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count,
                            &output, &outputLength, &message, messageCapacity)
    }
    guard status == 0 else {
      throw etError("ERR_ZSTD", "zstd: \(String(cString: message))")
    }
    guard let output, outputLength > 0 else { return Data() }
    return Data(bytesNoCopy: output, count: outputLength, deallocator: .free)
  }

  func free(_ id: Int) {
    lock.lock()
    let decoder = decoders.removeValue(forKey: id)
    lock.unlock()
    if let decoder { paseo_zstd_free(decoder) }
  }
}
