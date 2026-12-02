// Plain-language messages for native ET errors (codes from paseo-et-tunnel).

const MESSAGES: Record<string, string> = {
  ERR_ET_INVALID_ARGUMENT: "The et:// address or key is invalid",
  ERR_ET_CONNECT_FAILED: "Could not reach the host's SSH or ET server",
  ERR_ET_AUTH_FAILED:
    "SSH login failed. Check that this device's public key is in the host's authorized_keys and that the host key has not changed",
  ERR_ET_TARGET_REFUSED: "The Paseo daemon is not listening on the host",
  ERR_ET_TIMEOUT: "Timed out connecting through ET",
  ERR_ET_SESSION_LOST: "The ET session was lost",
  ERR_ET_CLOSED: "The ET tunnel closed",
  ERR_ET_IO: "Network error on the ET tunnel",
  ERR_ET_BUSY: "The ET tunnel is busy",
  ERR_ET_LIMIT_EXCEEDED: "The ET tunnel hit a resource limit",
  ERR_ET_UNAVAILABLE: "This build cannot open et:// connections",
  ERR_SSH_HOST_KEY_MISMATCH: "The host's SSH key changed since it was trusted",
  ERR_SSH_AUTH_FAILED:
    "SSH login failed. Add this device's public key to ~/.ssh/authorized_keys on the host",
  ERR_TCP: "Could not reach the host's SSH server",
};

export function describeEtError(error: unknown): string {
  const code =
    error && typeof error === "object" && "code" in error
      ? (error as { code: unknown }).code
      : null;
  if (typeof code === "string" && MESSAGES[code]) return MESSAGES[code];
  return error instanceof Error ? error.message : String(error);
}

/** An error whose message is already user-facing. */
export class EtConnectError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "EtConnectError";
  }
}
