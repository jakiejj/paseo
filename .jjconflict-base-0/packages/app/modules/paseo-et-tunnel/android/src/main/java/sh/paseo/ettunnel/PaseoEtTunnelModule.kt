package sh.paseo.ettunnel

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import expo.modules.kotlin.exception.Exceptions
import expo.modules.kotlin.functions.Coroutine
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition
import java.security.SecureRandom
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.bouncycastle.crypto.params.Ed25519PrivateKeyParameters

class PaseoEtTunnelModule : Module() {
  private val streams = StreamRegistry()
  private val zstd = ZstdDecoders()
  private val secrets by lazy {
    EtSecrets(appContext.reactContext ?: throw Exceptions.ReactContextLost())
  }

  private var networkCallback: ConnectivityManager.NetworkCallback? = null

  // Tell every open tunnel when the default network changes (Wi-Fi to cellular and back), so
  // ET recovers at once instead of waiting for its dead-path timeout. The first callback
  // reports the current network and is skipped.
  private fun watchNetwork() {
    val context = appContext.reactContext ?: return
    val connectivity =
      context.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
    val callback =
      object : ConnectivityManager.NetworkCallback() {
        private var current: Network? = null
        private var seenFirst = false

        override fun onAvailable(network: Network) {
          val changed = seenFirst && network != current
          seenFirst = true
          current = network
          if (changed) streams.pathChangedAll()
        }

        override fun onLost(network: Network) {
          if (network == current) {
            current = null
            streams.pathChangedAll()
          }
        }
      }
    try {
      connectivity.registerDefaultNetworkCallback(callback)
      networkCallback = callback
    } catch (_: RuntimeException) {
      // Without the callback ET still finds a dead path through its own ping timeout.
    }
  }

  private fun unwatchNetwork() {
    val callback = networkCallback ?: return
    networkCallback = null
    val context = appContext.reactContext ?: return
    val connectivity =
      context.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
    try {
      connectivity.unregisterNetworkCallback(callback)
    } catch (_: RuntimeException) {
    }
  }

  override fun definition() = ModuleDefinition {
    Name("PaseoEtTunnel")

    OnCreate { watchNetwork() }

    OnDestroy {
      unwatchNetwork()
      streams.closeAll()
      zstd.freeAll()
    }

    Function("etAvailable") { EtBackend.available }

    Function("zstdCreate") { zstd.create() }

    Function("zstdDecompress") { handle: Int, input: ByteArray -> zstd.decompress(handle, input) }

    Function("zstdFree") { handle: Int -> zstd.free(handle) }

    Function("generateEd25519") {
      val key = Ed25519PrivateKeyParameters(SecureRandom())
      mapOf("seed" to key.encoded, "publicKey" to key.generatePublicKey().encoded)
    }

    AsyncFunction("openTcp") Coroutine { host: String, port: Int, timeoutMs: Int ->
      streams.add(TcpByteStream.connect(host, port, timeoutMs))
    }

    AsyncFunction("openTunnel") Coroutine { options: OpenTunnelOptions ->
      streams.add(EtBackend.openTunnel(options))
    }

    AsyncFunction("read") Coroutine { stream: Int, maxBytes: Int ->
      streams.get(stream).read(maxBytes)
    }

    AsyncFunction("write") Coroutine { stream: Int, data: ByteArray ->
      streams.get(stream).write(data)
    }

    Function("close") { stream: Int -> streams.remove(stream)?.close() }

    Function("pathChanged") { stream: Int ->
      try {
        streams.get(stream).pathChanged()
      } catch (_: EtException) {
      }
    }

    AsyncFunction("sshExec") Coroutine { options: SshExecOptions ->
      EtBackend.sshExec(options)
    }

    AsyncFunction("secretGet") Coroutine { key: String ->
      withContext(Dispatchers.IO) { secrets.get(key) }
    }

    AsyncFunction("secretSet") Coroutine { key: String, value: String ->
      withContext(Dispatchers.IO) { secrets.set(key, value) }
    }

    AsyncFunction("secretDelete") Coroutine { key: String ->
      withContext(Dispatchers.IO) { secrets.delete(key) }
    }
  }
}
