import ExpoModulesCore

/// Every rejection carries one of the codes documented in the module README.
func etError(_ code: String, _ message: String) -> Exception {
  Exception(name: "PaseoEtTunnelError", description: message, code: code)
}

/// Maps the SDK's numeric status (TunnelError raw values 1...11) to a JS error code.
func etStatusCode(_ status: Int32) -> String {
  switch status {
  case 1: return "ERR_ET_INVALID_ARGUMENT"
  case 2: return "ERR_ET_CONNECT_FAILED"
  case 3: return "ERR_ET_AUTH_FAILED"
  case 4: return "ERR_ET_TARGET_REFUSED"
  case 5: return "ERR_ET_TIMEOUT"
  case 6: return "ERR_ET_SESSION_LOST"
  case 7: return "ERR_ET_CLOSED"
  case 8: return "ERR_ET_IO"
  case 9: return "ERR_ET_BUSY"
  case 10: return "ERR_ET_LIMIT_EXCEEDED"
  case 11: return "ERR_ET_UNAVAILABLE"
  default: return "ERR_ET_IO"
  }
}

func etStatusMessage(_ status: Int32) -> String {
  switch status {
  case 1: return "Invalid tunnel argument"
  case 2: return "ET connection failed"
  case 3: return "SSH or ET authentication failed"
  case 4: return "The daemon port refused the forward"
  case 5: return "ET timed out"
  case 6: return "ET session lost"
  case 7: return "Tunnel closed"
  case 8: return "Tunnel I/O failed"
  case 9: return "Operation already in progress"
  case 10: return "Tunnel limit exceeded"
  case 11: return "Embedded SSH is unavailable"
  default: return "Unknown ET status \(status)"
  }
}

func etStatusError(_ status: Int32) -> Exception {
  etError(etStatusCode(status), etStatusMessage(status))
}

func etUnavailable() -> Exception {
  etError("ERR_ET_UNAVAILABLE", "This build does not include the ET tunnel SDK")
}

func etClosed() -> Exception {
  etError("ERR_ET_CLOSED", "Stream is closed")
}

func etInvalid(_ message: String) -> Exception {
  etError("ERR_ET_INVALID_ARGUMENT", message)
}
