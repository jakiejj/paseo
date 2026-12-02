package sh.paseo.ettunnel

import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger

internal object ZstdNative {
  init {
    System.loadLibrary("paseo_et_tunnel")
  }

  @JvmStatic external fun create(): Long

  @JvmStatic external fun decompress(handle: Long, input: ByteArray): ByteArray

  @JvmStatic external fun free(handle: Long)
}

/** Per-channel zstd decoders, addressed from JS by small integer handles. */
internal class ZstdDecoders {
  private val next = AtomicInteger(1)
  private val decoders = ConcurrentHashMap<Int, Long>()

  fun create(): Int {
    val pointer = ZstdNative.create()
    if (pointer == 0L) throw EtException("ERR_ZSTD", "Could not allocate a zstd decoder")
    val id = next.getAndIncrement()
    decoders[id] = pointer
    return id
  }

  fun decompress(id: Int, input: ByteArray): ByteArray {
    val pointer = decoders[id] ?: throw EtException("ERR_ZSTD", "zstd decoder $id is closed")
    // A decoder belongs to one channel, so calls for one id never overlap.
    return try {
      ZstdNative.decompress(pointer, input)
    } catch (error: IllegalStateException) {
      throw EtException("ERR_ZSTD", "zstd: ${error.message}", error)
    }
  }

  fun free(id: Int) {
    decoders.remove(id)?.let { ZstdNative.free(it) }
  }

  fun freeAll() {
    val all = decoders.values.toList()
    decoders.clear()
    all.forEach { ZstdNative.free(it) }
  }
}
