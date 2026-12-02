package sh.paseo.ettunnel

import expo.modules.kotlin.exception.CodedException

/** Every rejection carries one of the codes documented in the module README. */
internal class EtException(code: String, message: String, cause: Throwable? = null) :
  CodedException(code, message, cause)

/** Maps the SDK's TunnelException.status (1..11) to a JS error code. */
internal fun etStatusCode(status: Int): String = when (status) {
  1 -> "ERR_ET_INVALID_ARGUMENT"
  2 -> "ERR_ET_CONNECT_FAILED"
  3 -> "ERR_ET_AUTH_FAILED"
  4 -> "ERR_ET_TARGET_REFUSED"
  5 -> "ERR_ET_TIMEOUT"
  6 -> "ERR_ET_SESSION_LOST"
  7 -> "ERR_ET_CLOSED"
  8 -> "ERR_ET_IO"
  9 -> "ERR_ET_BUSY"
  10 -> "ERR_ET_LIMIT_EXCEEDED"
  11 -> "ERR_ET_UNAVAILABLE"
  else -> "ERR_ET_IO"
}

internal fun etUnavailable() = EtException("ERR_ET_UNAVAILABLE", "This build does not include the ET tunnel SDK")

internal fun etClosed() = EtException("ERR_ET_CLOSED", "Stream is closed")

internal fun etInvalid(message: String) = EtException("ERR_ET_INVALID_ARGUMENT", message)
