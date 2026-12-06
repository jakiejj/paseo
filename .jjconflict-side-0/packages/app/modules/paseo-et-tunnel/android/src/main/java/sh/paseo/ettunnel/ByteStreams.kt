package sh.paseo.ettunnel

import java.io.IOException
import java.net.InetSocketAddress
import java.net.Socket
import java.net.SocketTimeoutException
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** A byte stream JS reads and writes by id. One read and one write may overlap. */
internal interface ByteStream {
  /** Returns null at orderly EOF. */
  suspend fun read(maxBytes: Int): ByteArray?
  suspend fun write(bytes: ByteArray)
  fun close()
  fun pathChanged()
}

/** Owns every open stream. Ids are small integers so they survive the JS number bridge. */
internal class StreamRegistry {
  private val next = AtomicInteger(1)
  private val streams = ConcurrentHashMap<Int, ByteStream>()

  fun add(stream: ByteStream): Int {
    val id = next.getAndIncrement()
    streams[id] = stream
    return id
  }

  fun get(id: Int): ByteStream = streams[id] ?: throw etClosed()

  fun remove(id: Int): ByteStream? = streams.remove(id)

  fun pathChangedAll() {
    streams.values.forEach { it.pathChanged() }
  }

  fun closeAll() {
    val all = streams.values.toList()
    streams.clear()
    all.forEach { it.close() }
  }
}

internal const val MAX_CHUNK = 65536

/** A plain TCP connection, used by JS for the SSH host-key probe. */
internal class TcpByteStream private constructor(private val socket: Socket) : ByteStream {
  private val closed = AtomicBoolean(false)
  private val input = socket.getInputStream()
  private val output = socket.getOutputStream()

  companion object {
    suspend fun connect(host: String, port: Int, timeoutMs: Int): TcpByteStream {
      if (host.isEmpty() || port !in 1..65535 || timeoutMs <= 0) {
        throw EtException("ERR_TCP", "Invalid TCP address")
      }
      return withContext(Dispatchers.IO) {
        val socket = Socket()
        try {
          socket.tcpNoDelay = true
          socket.connect(InetSocketAddress(host, port), timeoutMs)
          TcpByteStream(socket)
        } catch (error: SocketTimeoutException) {
          socket.close()
          throw EtException("ERR_TCP", "Timed out connecting to $host:$port", error)
        } catch (error: IOException) {
          socket.close()
          throw EtException("ERR_TCP", error.message ?: "Could not connect to $host:$port", error)
        }
      }
    }
  }

  override suspend fun read(maxBytes: Int): ByteArray? {
    if (maxBytes <= 0) throw etInvalid("maxBytes must be positive")
    if (closed.get()) throw etClosed()
    return withContext(Dispatchers.IO) {
      val buffer = ByteArray(minOf(maxBytes, MAX_CHUNK))
      val count = try {
        input.read(buffer)
      } catch (error: IOException) {
        if (closed.get()) throw etClosed()
        throw EtException("ERR_TCP", error.message ?: "TCP read failed", error)
      }
      when {
        count < 0 -> null
        count == buffer.size -> buffer
        else -> buffer.copyOf(count)
      }
    }
  }

  override suspend fun write(bytes: ByteArray) {
    if (closed.get()) throw etClosed()
    withContext(Dispatchers.IO) {
      try {
        output.write(bytes)
        output.flush()
      } catch (error: IOException) {
        if (closed.get()) throw etClosed()
        throw EtException("ERR_TCP", error.message ?: "TCP write failed", error)
      }
    }
  }

  override fun close() {
    if (closed.compareAndSet(false, true)) {
      try {
        socket.close()
      } catch (_: IOException) {
      }
    }
  }

  override fun pathChanged() {}
}
