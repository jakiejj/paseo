export type DaemonAuthFailureReason = "password_required" | "incorrect_password";

export class DaemonAuthenticationError extends Error {
  readonly reason: DaemonAuthFailureReason;
  constructor(reason: DaemonAuthFailureReason) {
    super(reason === "password_required" ? "Password required" : "Incorrect password");
    this.name = "DaemonAuthenticationError";
    this.reason = reason;
  }
}

export function getDaemonAuthFailureReason(error: unknown): DaemonAuthFailureReason | null {
  return error instanceof DaemonAuthenticationError ? error.reason : null;
}

export type DaemonConnectionErrorCode = "DAEMON_CONNECTION_LOST" | "DAEMON_REQUEST_TIMEOUT";

/** Same codes as the old client: the app ignores lost connections and treats timeouts as transient. */
export class DaemonConnectionError extends Error {
  readonly code: DaemonConnectionErrorCode;
  constructor(message: string, code: DaemonConnectionErrorCode = "DAEMON_CONNECTION_LOST") {
    super(message);
    this.name = "DaemonConnectionError";
    this.code = code;
  }
}

/** An `{err}` answer from the Rust daemon, keeping its code. */
export class DaemonRpcError extends Error {
  readonly code: string;
  readonly data?: unknown;
  constructor(code: string, message: string, data?: unknown) {
    super(message);
    this.name = "DaemonRpcError";
    this.code = code;
    this.data = data;
  }
}

export function notSupported(what: string): DaemonRpcError {
  return new DaemonRpcError("unsupported", `${what} is not supported by this host`);
}
