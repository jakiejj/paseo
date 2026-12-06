package sh.paseo.ettunnel

import expo.modules.kotlin.records.Field
import expo.modules.kotlin.records.Record

class OpenTunnelOptions : Record {
  @Field val host: String = ""
  @Field val sshPort: Int = 22
  @Field val etPort: Int = 2022
  @Field val user: String = ""
  @Field val privateKey: String = ""
  @Field val passphrase: String? = null
  @Field val hostKeyB64: String = ""
  @Field val targetPort: Int = 7767
  @Field val timeoutMs: Int = 15000
}

class SshExecOptions : Record {
  @Field val host: String = ""
  @Field val sshPort: Int = 22
  @Field val user: String = ""
  @Field val privateKey: String = ""
  @Field val passphrase: String? = null
  @Field val hostKeyB64: String = ""
  @Field val command: String = ""
  @Field val timeoutMs: Int = 15000
}

internal fun requirePort(value: Int, name: String): Int {
  if (value !in 1..65535) throw etInvalid("$name is not a valid port")
  return value
}

internal fun requireTimeout(value: Int): Int {
  if (value <= 0) throw etInvalid("timeoutMs must be positive")
  return value
}

internal fun decodeHostKey(base64: String): ByteArray {
  val blob = try {
    android.util.Base64.decode(base64, android.util.Base64.NO_WRAP)
  } catch (error: IllegalArgumentException) {
    throw etInvalid("hostKeyB64 is not a base64 SSH host key")
  }
  if (blob.isEmpty()) throw etInvalid("hostKeyB64 is not a base64 SSH host key")
  return blob
}
