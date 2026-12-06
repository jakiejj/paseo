package sh.paseo.ettunnel

/** Built when android/vendor/et-tunnel-sdk.aar is absent. Same surface as src/et. */
internal object EtBackend {
  val available: Boolean get() = false

  @Suppress("UNUSED_PARAMETER")
  suspend fun openTunnel(options: OpenTunnelOptions): ByteStream = throw etUnavailable()

  @Suppress("UNUSED_PARAMETER")
  suspend fun sshExec(options: SshExecOptions): Map<String, Any> = throw etUnavailable()
}
