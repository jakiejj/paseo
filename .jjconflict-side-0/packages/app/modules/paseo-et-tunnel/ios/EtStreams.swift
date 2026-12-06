import Darwin
import ExpoModulesCore
import Foundation

/// A byte stream JS reads and writes by id. One read and one write may overlap.
protocol EtByteStream: AnyObject, Sendable {
  func read(maxBytes: Int) async throws -> Data?
  func write(_ data: Data) async throws
  func close()
  func pathChanged()
}

/// Owns every open stream. Ids are small integers so they survive the JS number bridge.
final class EtStreamRegistry: @unchecked Sendable {
  private let lock = NSLock()
  private var next = 1
  private var streams: [Int: EtByteStream] = [:]

  func add(_ stream: EtByteStream) -> Int {
    lock.lock()
    defer { lock.unlock() }
    let id = next
    next += 1
    streams[id] = stream
    return id
  }

  func get(_ id: Int) throws -> EtByteStream {
    lock.lock()
    defer { lock.unlock() }
    guard let stream = streams[id] else { throw etClosed() }
    return stream
  }

  func remove(_ id: Int) -> EtByteStream? {
    lock.lock()
    defer { lock.unlock() }
    return streams.removeValue(forKey: id)
  }

  func all() -> [EtByteStream] {
    lock.lock()
    defer { lock.unlock() }
    return Array(streams.values)
  }

  func removeAll() -> [EtByteStream] {
    lock.lock()
    defer { lock.unlock() }
    let all = Array(streams.values)
    streams.removeAll()
    return all
  }
}

/// Runs a blocking call off the JS and main threads.
func runBlocking<T>(_ body: @escaping @Sendable () throws -> T) async throws -> T {
  try await withCheckedThrowingContinuation { continuation in
    DispatchQueue.global(qos: .userInitiated).async {
      continuation.resume(with: Result(catching: body))
    }
  }
}

/// A plain TCP connection, used by JS for the SSH host-key probe.
final class TcpByteStream: EtByteStream, @unchecked Sendable {
  private let fd: Int32
  private let lock = NSLock()
  private var closed = false
  private static let chunkSize = 64 * 1024

  private init(fd: Int32) { self.fd = fd }

  deinit { Darwin.close(fd) }

  static func connect(host: String, port: Int, timeoutMs: Int) async throws -> TcpByteStream {
    guard !host.isEmpty, (1...65535).contains(port), timeoutMs > 0 else {
      throw etError("ERR_TCP", "Invalid TCP address")
    }
    return try await runBlocking { try connectBlocking(host: host, port: port, timeoutMs: timeoutMs) }
  }

  private static func connectBlocking(host: String, port: Int, timeoutMs: Int) throws -> TcpByteStream {
    let deadline = Date().addingTimeInterval(Double(timeoutMs) / 1000)
    var hints = addrinfo()
    hints.ai_family = AF_UNSPEC
    hints.ai_socktype = SOCK_STREAM
    hints.ai_protocol = IPPROTO_TCP
    var list: UnsafeMutablePointer<addrinfo>?
    let status = getaddrinfo(host, String(port), &hints, &list)
    guard status == 0, let first = list else {
      throw etError("ERR_TCP", "Could not resolve \(host): \(String(cString: gai_strerror(status)))")
    }
    defer { freeaddrinfo(list) }

    var lastError = "Could not connect to \(host):\(port)"
    var cursor: UnsafeMutablePointer<addrinfo>? = first
    while let info = cursor {
      cursor = info.pointee.ai_next
      let remaining = Int32(max(0, deadline.timeIntervalSinceNow * 1000))
      if remaining <= 0 {
        throw etError("ERR_TCP", "Timed out connecting to \(host):\(port)")
      }
      let fd = socket(info.pointee.ai_family, info.pointee.ai_socktype, info.pointee.ai_protocol)
      if fd < 0 { continue }
      var on: Int32 = 1
      setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
      setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &on, socklen_t(MemoryLayout<Int32>.size))
      let flags = fcntl(fd, F_GETFL, 0)
      _ = fcntl(fd, F_SETFL, flags | O_NONBLOCK)
      var result = Darwin.connect(fd, info.pointee.ai_addr, info.pointee.ai_addrlen)
      if result != 0 && errno == EINPROGRESS {
        var pfd = pollfd(fd: fd, events: Int16(POLLOUT), revents: 0)
        let ready = poll(&pfd, 1, remaining)
        if ready > 0 {
          var socketError: Int32 = 0
          var length = socklen_t(MemoryLayout<Int32>.size)
          getsockopt(fd, SOL_SOCKET, SO_ERROR, &socketError, &length)
          result = socketError == 0 ? 0 : -1
          if socketError != 0 { lastError = String(cString: strerror(socketError)) }
        } else {
          lastError = ready == 0 ? "Timed out connecting to \(host):\(port)" : String(cString: strerror(errno))
          result = -1
        }
      } else if result != 0 {
        lastError = String(cString: strerror(errno))
      }
      if result == 0 {
        _ = fcntl(fd, F_SETFL, flags & ~O_NONBLOCK)
        return TcpByteStream(fd: fd)
      }
      Darwin.close(fd)
    }
    throw etError("ERR_TCP", lastError)
  }

  private var isClosed: Bool {
    lock.lock()
    defer { lock.unlock() }
    return closed
  }

  func read(maxBytes: Int) async throws -> Data? {
    guard maxBytes > 0 else { throw etInvalid("maxBytes must be positive") }
    if isClosed { throw etClosed() }
    return try await runBlocking {
      var buffer = Data(count: min(maxBytes, Self.chunkSize))
      var count: Int
      repeat {
        count = buffer.withUnsafeMutableBytes { bytes in
          Darwin.recv(self.fd, bytes.baseAddress, bytes.count, 0)
        }
      } while count < 0 && errno == EINTR
      // close() shuts the socket down, which ends a blocked recv like a remote EOF.
      if self.isClosed { throw etClosed() }
      if count < 0 { throw etError("ERR_TCP", String(cString: strerror(errno))) }
      if count == 0 { return nil }
      return buffer.prefix(count)
    }
  }

  func write(_ data: Data) async throws {
    if isClosed { throw etClosed() }
    try await runBlocking {
      try data.withUnsafeBytes { bytes in
        var offset = 0
        while offset < bytes.count {
          let sent = Darwin.send(self.fd, bytes.baseAddress!.advanced(by: offset), bytes.count - offset, 0)
          if sent < 0 {
            if errno == EINTR { continue }
            if self.isClosed { throw etClosed() }
            throw etError("ERR_TCP", String(cString: strerror(errno)))
          }
          offset += sent
        }
      }
    }
  }

  /// Shutting down wakes a blocked recv/send; the descriptor itself closes in deinit,
  /// after in-flight calls release their reference, so it is never reused under them.
  func close() {
    lock.lock()
    let wasClosed = closed
    closed = true
    lock.unlock()
    if !wasClosed { shutdown(fd, SHUT_RDWR) }
  }

  func pathChanged() {}
}
