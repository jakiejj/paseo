package sh.paseo.ettunnel

import com.jcraft.jsch.ChannelExec
import com.jcraft.jsch.HostKey
import com.jcraft.jsch.HostKeyRepository
import com.jcraft.jsch.JSch
import com.jcraft.jsch.JSchException
import com.jcraft.jsch.UserInfo
import java.io.ByteArrayOutputStream
import java.net.SocketTimeoutException
import kotlin.coroutines.cancellation.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.et.tunnel.SSHAuthentication
import org.et.tunnel.SSHBootstrap
import org.et.tunnel.Tunnel
import org.et.tunnel.TunnelException

/** Built when android/vendor/et-tunnel-sdk.aar is present. Same surface as src/noet. */
internal object EtBackend {
  val available: Boolean
    get() = try {
      SSHBootstrap.isAvailable
    } catch (error: Throwable) {
      false
    }

  suspend fun openTunnel(options: OpenTunnelOptions): ByteStream {
    if (!available) throw etUnavailable()
    val sshPort = requirePort(options.sshPort, "sshPort")
    val etPort = requirePort(options.etPort, "etPort")
    val targetPort = requirePort(options.targetPort, "targetPort")
    val timeout = requireTimeout(options.timeoutMs)
    val pin = decodeHostKey(options.hostKeyB64)
    if (options.host.isEmpty() || options.user.isEmpty() || options.privateKey.isEmpty()) {
      throw etInvalid("host, user and privateKey are required")
    }
    return mapSdk {
      val session = SSHBootstrap.register(
        options.host, sshPort, etPort, options.user,
        SSHAuthentication.PrivateKey(options.privateKey, options.passphrase),
        pin, timeout
      )
      try {
        TunnelByteStream(
          Tunnel.open(session.host, session.port, session.sessionId, session.key, "127.0.0.1", targetPort, timeout)
        )
      } finally {
        session.key.fill(0)
      }
    }
  }

  suspend fun sshExec(options: SshExecOptions): Map<String, Any> {
    if (!available) throw etUnavailable()
    val sshPort = requirePort(options.sshPort, "sshPort")
    val timeout = requireTimeout(options.timeoutMs)
    val pin = decodeHostKey(options.hostKeyB64)
    if (options.host.isEmpty() || options.user.isEmpty() || options.privateKey.isEmpty() || options.command.isEmpty()) {
      throw etInvalid("host, user, privateKey and command are required")
    }
    return withContext(Dispatchers.IO) { JschExec.run(options, sshPort, timeout, pin) }
  }

  private inline fun <T> mapSdk(body: () -> T): T = try {
    body()
  } catch (error: TunnelException) {
    throw EtException(etStatusCode(error.status), error.message ?: "ET failed", error)
  } catch (error: IllegalArgumentException) {
    throw EtException("ERR_ET_INVALID_ARGUMENT", error.message ?: "Invalid tunnel argument", error)
  }
}

private class TunnelByteStream(private val tunnel: Tunnel) : ByteStream {
  override suspend fun read(maxBytes: Int): ByteArray? {
    if (maxBytes <= 0) throw etInvalid("maxBytes must be positive")
    return mapIo { tunnel.read(maxBytes) }
  }

  override suspend fun write(bytes: ByteArray) {
    if (bytes.isEmpty()) return
    mapIo { tunnel.write(bytes) }
  }

  override fun close() = tunnel.close()

  override fun pathChanged() = tunnel.pathChanged()

  private inline fun <T> mapIo(body: () -> T): T = try {
    body()
  } catch (error: TunnelException) {
    throw EtException(etStatusCode(error.status), error.message ?: "ET failed", error)
  } catch (error: CancellationException) {
    throw error
  }
}

/** One SSH command with a pinned host key. The SDK's .so hides libssh2, so this uses JSch. */
private object JschExec {
  private const val MAX_OUTPUT = 1024 * 1024

  init {
    // Android's JCA lacks Ed25519 and X25519 before API 33; use JSch's Bouncy Castle classes.
    JSch.setConfig("ssh-ed25519", "com.jcraft.jsch.bc.SignatureEd25519")
    JSch.setConfig("keypairgen.eddsa", "com.jcraft.jsch.bc.KeyPairGenEdDSA")
    JSch.setConfig("xdh", "com.jcraft.jsch.bc.XDH")
  }

  fun run(options: SshExecOptions, sshPort: Int, timeout: Int, pin: ByteArray): Map<String, Any> {
    val deadline = System.currentTimeMillis() + timeout
    val repository = PinnedHostKeys(pin)
    val jsch = JSch()
    jsch.hostKeyRepository = repository
    try {
      jsch.addIdentity(
        "paseo-et", options.privateKey.toByteArray(Charsets.UTF_8), null,
        options.passphrase?.toByteArray(Charsets.UTF_8)
      )
    } catch (error: JSchException) {
      throw EtException("ERR_SSH_AUTH_FAILED", "The SSH private key could not be loaded: ${error.message}", error)
    }
    val session = jsch.getSession(options.user, options.host, sshPort)
    session.setConfig("StrictHostKeyChecking", "yes")
    session.setConfig("PreferredAuthentications", "publickey")
    // Negotiate the algorithm the pin was taken with, so the server presents that key.
    session.setConfig("server_host_key", hostKeyAlgorithms(pin))
    session.userInfo = NoPrompt
    // JSch's channel streams ignore socket timeouts, so a watchdog enforces the deadline.
    val timedOut = java.util.concurrent.atomic.AtomicBoolean(false)
    val watchdog = java.util.Timer("paseo-ssh-exec", true)
    watchdog.schedule(object : java.util.TimerTask() {
      override fun run() {
        timedOut.set(true)
        session.disconnect()
      }
    }, timeout.toLong())
    try {
      session.connect(remaining(deadline))
      val channel = session.openChannel("exec") as ChannelExec
      channel.setCommand(options.command)
      channel.setInputStream(null)
      val stdout = channel.getInputStream()
      channel.connect(remaining(deadline))
      val output = ByteArrayOutputStream()
      val buffer = ByteArray(8192)
      while (true) {
        val count = stdout.read(buffer)
        if (count < 0) break
        if (output.size() + count > MAX_OUTPUT) {
          throw EtException("ERR_ET_LIMIT_EXCEEDED", "SSH command output is too large")
        }
        output.write(buffer, 0, count)
      }
      while (!channel.isClosed) {
        if (System.currentTimeMillis() >= deadline) throw EtException("ERR_ET_TIMEOUT", "SSH timed out")
        Thread.sleep(10)
      }
      if (timedOut.get()) throw EtException("ERR_ET_TIMEOUT", "SSH timed out")
      val exitStatus = channel.exitStatus
      channel.disconnect()
      return mapOf("exitStatus" to exitStatus, "stdout" to output.toString("UTF-8"))
    } catch (error: EtException) {
      throw error
    } catch (error: Exception) {
      if (timedOut.get()) throw EtException("ERR_ET_TIMEOUT", "SSH timed out", error)
      throw when (error) {
        is JSchException -> classify(error, repository)
        is SocketTimeoutException -> EtException("ERR_ET_TIMEOUT", "SSH timed out", error)
        is java.io.IOException -> EtException("ERR_ET_IO", error.message ?: "SSH I/O failed", error)
        else -> error
      }
    } finally {
      watchdog.cancel()
      session.disconnect()
    }
  }

  private fun remaining(deadline: Long): Int {
    val left = deadline - System.currentTimeMillis()
    if (left <= 0) throw EtException("ERR_ET_TIMEOUT", "SSH timed out")
    return left.coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
  }

  private fun classify(error: JSchException, repository: PinnedHostKeys): EtException {
    val message = error.message ?: "SSH failed"
    return when {
      repository.mismatched -> EtException("ERR_SSH_HOST_KEY_MISMATCH", "The SSH host key does not match the pinned key", error)
      message.contains("Auth fail", ignoreCase = true) || message.contains("Auth cancel", ignoreCase = true) ->
        EtException("ERR_SSH_AUTH_FAILED", "SSH authentication failed", error)
      message.contains("timeout", ignoreCase = true) || error.cause is SocketTimeoutException ->
        EtException("ERR_ET_TIMEOUT", "SSH timed out", error)
      error.cause is java.io.IOException -> EtException("ERR_ET_CONNECT_FAILED", message, error)
      else -> EtException("ERR_ET_IO", message, error)
    }
  }

  /** The type string at the start of an SSH public key blob. */
  private fun hostKeyAlgorithms(blob: ByteArray): String {
    val type = if (blob.size >= 4) {
      val length = ((blob[0].toInt() and 0xff) shl 24) or ((blob[1].toInt() and 0xff) shl 16) or
        ((blob[2].toInt() and 0xff) shl 8) or (blob[3].toInt() and 0xff)
      if (length in 1..(blob.size - 4)) String(blob, 4, length, Charsets.US_ASCII) else null
    } else {
      null
    } ?: throw etInvalid("hostKeyB64 is not an SSH public key blob")
    // An RSA host key is offered under three signature algorithms; the blob is the same.
    return if (type == "ssh-rsa") "rsa-sha2-512,rsa-sha2-256,ssh-rsa" else type
  }
}

/** Accepts exactly one host key blob and records whether the server offered another. */
private class PinnedHostKeys(private val pin: ByteArray) : HostKeyRepository {
  @Volatile var mismatched = false

  override fun check(host: String?, key: ByteArray?): Int {
    if (key != null && key.contentEquals(pin)) return HostKeyRepository.OK
    mismatched = true
    return HostKeyRepository.CHANGED
  }

  override fun add(hostkey: HostKey?, ui: UserInfo?) {}

  override fun remove(host: String?, type: String?) {}

  override fun remove(host: String?, type: String?, key: ByteArray?) {}

  override fun getKnownHostsRepositoryID(): String = "paseo-et-pin"

  override fun getHostKey(): Array<HostKey> = emptyArray()

  override fun getHostKey(host: String?, type: String?): Array<HostKey> = emptyArray()
}

private object NoPrompt : UserInfo {
  override fun getPassphrase(): String? = null
  override fun getPassword(): String? = null
  override fun promptPassword(message: String?) = false
  override fun promptPassphrase(message: String?) = false
  override fun promptYesNo(message: String?) = false
  override fun showMessage(message: String?) {}
}
