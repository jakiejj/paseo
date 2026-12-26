import type { AgentSnapshotPayload } from "@getpaseo/protocol/messages";

export type DaemonAuthFailureReason = "password_required" | "incorrect_password";

/** Why a host refused the hello, in the old client's shape. */
export interface DaemonHelloRejection {
  readonly reason: string;
  readonly accepts: readonly string[];
  readonly message?: string;
}

const MAX_TOKEN_CODE_POINTS = 64;
const MAX_ACCEPTS = 16;
const MAX_MESSAGE_CODE_POINTS = 200;

// The rejection comes from the host, so drop ANSI CSI sequences, control and bidi/format
// characters before the app shows it, as the old client does.
function stripAnsiCsi(input: string): string {
  let out = "";
  let i = 0;
  while (i < input.length) {
    if (input.charCodeAt(i) === 0x1b && input.charCodeAt(i + 1) === 0x5b) {
      i += 2;
      while (i < input.length) {
        const code = input.charCodeAt(i);
        i += 1;
        if (code >= 0x40 && code <= 0x7e) break;
      }
      continue;
    }
    out += input[i];
    i += 1;
  }
  return out;
}

function isBidiOrFormat(cp: number): boolean {
  return (
    (cp >= 0x200b && cp <= 0x200f) ||
    (cp >= 0x202a && cp <= 0x202e) ||
    (cp >= 0x2060 && cp <= 0x2069) ||
    cp === 0x061c ||
    cp === 0xfeff
  );
}

function stripControls(input: string, whitespaceToSpace: boolean): string {
  let out = "";
  for (const ch of stripAnsiCsi(input)) {
    const cp = ch.codePointAt(0) ?? 0;
    if (whitespaceToSpace && cp >= 0x09 && cp <= 0x0d) {
      out += " ";
      continue;
    }
    if (cp <= 0x1f || cp === 0x7f || isBidiOrFormat(cp)) continue;
    out += ch;
  }
  return out;
}

function truncate(text: string, max: number, ellipsis?: string): string {
  const codePoints = Array.from(text);
  if (codePoints.length <= max) return text;
  if (!ellipsis) return codePoints.slice(0, max).join("");
  const keep = Math.max(0, max - Array.from(ellipsis).length);
  return `${codePoints.slice(0, keep).join("").trimEnd()}${ellipsis}`;
}

function sanitizeToken(raw: string): string {
  return truncate(stripControls(raw, false).trim(), MAX_TOKEN_CODE_POINTS);
}

export function normalizeHelloRejection(raw: {
  reason: string;
  accepts?: readonly string[];
  message?: string;
}): DaemonHelloRejection {
  const reason = sanitizeToken(raw.reason) || "connection_refused";
  const accepts: string[] = [];
  if (reason !== "incompatible_protocol" && Array.isArray(raw.accepts)) {
    for (const entry of raw.accepts) {
      if (typeof entry !== "string") continue;
      const token = sanitizeToken(entry);
      if (token.length === 0 || accepts.includes(token)) continue;
      accepts.push(token);
      if (accepts.length >= MAX_ACCEPTS) break;
    }
  }
  const cleaned =
    typeof raw.message === "string"
      ? stripControls(raw.message, true).replace(/\s+/g, " ").trim()
      : "";
  return cleaned.length > 0
    ? { reason, accepts, message: truncate(cleaned, MAX_MESSAGE_CODE_POINTS, "\u2026") }
    : { reason, accepts };
}

function describeHelloRejection(rejection: DaemonHelloRejection): string {
  switch (rejection.reason) {
    case "password_required":
      return "Password required";
    case "incorrect_password":
      return "Incorrect password";
    case "incompatible_protocol":
      return "Incompatible protocol version";
    default:
      return `Connection refused (${rejection.reason})`;
  }
}

export class DaemonHelloRejectedError extends Error {
  readonly rejection: DaemonHelloRejection;
  readonly reason: string;
  readonly accepts: readonly string[];
  constructor(rejection: DaemonHelloRejection, message?: string) {
    super(message ?? describeHelloRejection(rejection));
    this.name = "DaemonHelloRejectedError";
    this.rejection = rejection;
    this.reason = rejection.reason;
    this.accepts = rejection.accepts;
  }
}

/** The Rust daemon refuses a password over HTTP auth, which the adapter reports as this. */
export class DaemonAuthenticationError extends DaemonHelloRejectedError {
  override readonly reason: DaemonAuthFailureReason;

  constructor(reason: DaemonAuthFailureReason, rejection?: DaemonHelloRejection) {
    super(
      rejection ?? normalizeHelloRejection({ reason, accepts: ["password"] }),
      reason === "password_required" ? "Password required" : "Incorrect password",
    );
    this.name = "DaemonAuthenticationError";
    this.reason = reason;
  }
}

export function createHelloRejectedError(
  rejection: DaemonHelloRejection,
): DaemonHelloRejectedError {
  if (rejection.reason === "password_required" || rejection.reason === "incorrect_password") {
    return new DaemonAuthenticationError(rejection.reason, rejection);
  }
  return new DaemonHelloRejectedError(rejection);
}

export function getDaemonHelloRejection(error: unknown): DaemonHelloRejection | null {
  return error instanceof DaemonHelloRejectedError ? error.rejection : null;
}

export function getDaemonAuthFailureReason(error: unknown): DaemonAuthFailureReason | null {
  return error instanceof DaemonAuthenticationError ? error.reason : null;
}

export type DaemonConnectionErrorCode =
  | "DAEMON_CONNECTION_LOST"
  | "DAEMON_REQUEST_TIMEOUT"
  | "DAEMON_IDENTITY_MISMATCH";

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
  /** The daemon's own message, without the old client's request details. */
  readonly userMessage: string;
  constructor(code: string, message: string, data?: unknown) {
    super(message);
    this.name = "DaemonRpcError";
    this.code = code;
    this.data = data;
    this.userMessage = message;
  }
}

/** The host's sentence and its error code, for logs and diagnostic reports. */
export function describeDaemonRpcError(error: DaemonRpcError): string {
  return [error.message, error.code && `code=${error.code}`].filter(Boolean).join(" ");
}

export interface DictationStreamErrorOptions {
  retryable: boolean;
  reasonCode?: string;
  missingModelIds?: string[];
  cause?: unknown;
}

/** A failed dictation stream. The app replays its recording unless `retryable` is false. */
export class DictationStreamError extends Error {
  readonly retryable: boolean;
  readonly reasonCode?: string;
  readonly missingModelIds?: string[];

  constructor(message: string, options: DictationStreamErrorOptions) {
    super(message, options.cause !== undefined ? { cause: options.cause } : undefined);
    this.name = "DictationStreamError";
    this.retryable = options.retryable;
    if (options.reasonCode !== undefined) this.reasonCode = options.reasonCode;
    if (options.missingModelIds !== undefined) this.missingModelIds = [...options.missingModelIds];
  }
}

/** Refusals that sending the same recording again cannot change, such as dictation being off. */
const FINAL_DICTATION_CODES = new Set(["failed_precondition", "bad_request", "unsupported"]);

export function toDictationStreamError(error: unknown): unknown {
  if (error instanceof DaemonConnectionError) {
    return new DictationStreamError(error.message, { retryable: true, cause: error });
  }
  if (error instanceof DaemonRpcError) {
    return new DictationStreamError(error.message, {
      retryable: !FINAL_DICTATION_CODES.has(error.code),
      reasonCode: error.code,
      cause: error,
    });
  }
  return error;
}

/** The old client's provider switch failure. The Rust daemon has no provider switch, so the
 * adapter never throws it; the app imports it for `instanceof` checks. */
export class AgentProviderSwitchError extends Error {
  constructor(
    message: string,
    readonly agent?: AgentSnapshotPayload,
  ) {
    super(message);
    this.name = "AgentProviderSwitchError";
  }
}

export function notSupported(what: string): DaemonRpcError {
  return new DaemonRpcError("unsupported", `${what} is not supported by this host`);
}
