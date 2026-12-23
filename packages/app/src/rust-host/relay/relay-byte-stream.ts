// The daemon's byte pipe through the relay: one WebSocket to the relay, the TS relay E2EE channel
// (docs/relay-endpoint-security.md, protected mode only) over it, and binary records whose payloads
// join into one duplex stream. The relay sees routing in the URL and ciphertext in the messages.

import { buildRelayWebSocketUrl } from "@getpaseo/protocol/daemon-endpoints";
import type {
  WebSocketFactory,
  WebSocketLike,
} from "@getpaseo/client/internal/daemon-client-transport-types";
import {
  openClientSecureChannel,
  PROTECTED_HANDSHAKE_FAILED_CLOSE_CODE,
  PROTECTED_RECORD_FAILED_CLOSE_CODE,
  type SecureChannel,
  type Transport as SecureChannelTransport,
} from "@getpaseo/relay/e2ee";
import type { ByteStream } from "../et/byte-stream";
import { utf8 } from "../et/bytes";

/** One Noise chunk of data (`MAX_CHUNK_DATA_BYTES` in packages/relay/src/protected-records.ts). */
export const MAX_RECORD_DATA_BYTES = 65_513;
/** Received and not yet read. WebSocket has no receive window, so past this the stream ends. */
const MAX_UNREAD_BYTES = 32 * 1024 * 1024;
/** Handed to the socket and not yet sent, where the socket reports it. */
const MAX_UNSENT_BYTES = 1024 * 1024;
const DRAIN_POLL_MS = 10;
const MAX_CLOSE_REASON_BYTES = 123;

/** Where a daemon is. Everything the relay may learn about a connection. */
export interface RelayRoute {
  endpoint: string;
  useTls: boolean;
  serverId: string;
  routeId?: string;
}

/** The relay socket or its encryption ended. `code` is the WebSocket close code. */
export class RelayStreamError extends Error {
  constructor(
    readonly code: number,
    reason: string,
  ) {
    super(reason || `Relay connection closed (code ${code})`);
    this.name = "RelayStreamError";
  }

  /** The daemon's key or the ciphertext did not check out, so another attempt will not help. */
  get isSecurityFailure(): boolean {
    return (
      this.code === PROTECTED_HANDSHAKE_FAILED_CLOSE_CODE ||
      this.code === PROTECTED_RECORD_FAILED_CLOSE_CODE
    );
  }
}

export interface OpenRelayByteStreamOptions {
  route: RelayRoute;
  daemonPublicKeyB64: string;
  webSocketFactory: WebSocketFactory;
  /** Gives up while connecting. Afterwards, close the stream. */
  signal?: AbortSignal;
}

function toArrayBuffer(bytes: Uint8Array): ArrayBuffer {
  const copy = new Uint8Array(bytes.length);
  copy.set(bytes);
  return copy.buffer;
}

/** Bytes waiting for the reader. */
class ReadQueue {
  private chunks: Uint8Array[] = [];
  private waiter: (() => void) | null = null;
  private end: { error: Error | null } | null = null;
  size = 0;

  push(chunk: Uint8Array): void {
    this.chunks.push(chunk);
    this.size += chunk.length;
    this.wake();
  }

  /** What arrived before the end is still read first. */
  finish(error: Error | null): void {
    this.end ??= { error };
    this.wake();
  }

  discard(): void {
    this.chunks = [];
    this.size = 0;
  }

  async read(maxBytes: number): Promise<Uint8Array | null> {
    while (this.chunks.length === 0) {
      if (this.end?.error) throw this.end.error;
      if (this.end) return null;
      await new Promise<void>((resolve) => (this.waiter = resolve));
    }
    const head = this.chunks[0];
    const taken = head.subarray(0, maxBytes);
    if (taken.length === head.length) this.chunks.shift();
    else this.chunks[0] = head.subarray(maxBytes);
    this.size -= taken.length;
    return taken;
  }

  private wake(): void {
    const waiter = this.waiter;
    this.waiter = null;
    waiter?.();
  }
}

/** Unwraps a browser or React Native `message` event for the secure channel. */
function toChannelMessage(event: unknown): { data: string | ArrayBuffer; isBinary: boolean } {
  const data =
    typeof event === "object" && event !== null && "data" in event ? event.data : undefined;
  if (typeof data === "string") return { data, isBinary: false };
  if (data instanceof ArrayBuffer) return { data, isBinary: true };
  if (ArrayBuffer.isView(data)) {
    const view = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    return { data: toArrayBuffer(view), isBinary: true };
  }
  throw new Error("Unreadable relay message");
}

function closeDetails(event: unknown): { code: number; reason: string } {
  const { code, reason } = (event ?? {}) as { code?: unknown; reason?: unknown };
  return {
    code: typeof code === "number" ? code : 1006,
    reason: typeof reason === "string" ? reason : "",
  };
}

/** Resolves once the daemon has proved its key. Rejects with `RelayStreamError`. */
export function openRelayByteStream(options: OpenRelayByteStreamOptions): Promise<ByteStream> {
  const { route, daemonPublicKeyB64, webSocketFactory, signal } = options;
  return new Promise((resolve, reject) => {
    const incoming = new ReadQueue();
    let channel: SecureChannel | null = null;
    let ended: RelayStreamError | null = null;

    // Called with nothing but the route: no header, protocol or credential is in scope here.
    const socket: WebSocketLike = webSocketFactory(
      buildRelayWebSocketUrl({ ...route, role: "client" }),
    );
    socket.binaryType = "arraybuffer";

    const closeSocket = (code: number, reason: string) => {
      try {
        // A reason over 123 bytes makes `close` throw and leaves the socket open.
        socket.close(code, utf8(reason).length <= MAX_CLOSE_REASON_BYTES ? reason : "");
      } catch {
        // Already closed, or never opened.
      }
    };

    /** The first reason wins: a socket close event repeats a close decided here. */
    const end = (error: RelayStreamError) => {
      if (ended) return;
      ended = error;
      signal?.removeEventListener("abort", abort);
      incoming.finish(error.isSecurityFailure ? error : null);
      reject(error);
    };
    const fail = (code: number, reason: string) => {
      end(new RelayStreamError(code, reason));
      closeSocket(code, reason);
    };
    function abort() {
      fail(1000, "Connection attempt ended");
    }
    if (signal?.aborted) {
      abort();
      return;
    }
    signal?.addEventListener("abort", abort, { once: true });

    const drained = async () => {
      if (webSocketFactory.supportsDrain === false) return;
      const isBlocked = () => !ended && (socket.bufferedAmount ?? 0) > MAX_UNSENT_BYTES;
      while (isBlocked()) {
        await new Promise((next) => setTimeout(next, DRAIN_POLL_MS));
      }
    };

    const stream: ByteStream = {
      read: (maxBytes) => incoming.read(maxBytes),
      async write(data) {
        for (let at = 0; at < data.length; at += MAX_RECORD_DATA_BYTES) {
          await drained();
          if (ended || !channel) throw ended ?? new RelayStreamError(1006, "");
          await channel.send(toArrayBuffer(data.subarray(at, at + MAX_RECORD_DATA_BYTES)));
        }
      },
      close() {
        incoming.discard();
        fail(1000, "Closed");
      },
    };

    const transport: SecureChannelTransport = {
      send: (data) => socket.send(data),
      // The channel decides the code here; the socket's close event may report another one.
      close: (code = 1000, reason = "") => fail(code, reason),
      onmessage: null,
      onclose: null,
      onerror: null,
    };

    const receive = (data: string | ArrayBuffer) => {
      if (ended) return;
      if (typeof data === "string") {
        fail(PROTECTED_RECORD_FAILED_CLOSE_CODE, "Unexpected text record");
        return;
      }
      if (data.byteLength === 0) return;
      if (incoming.size + data.byteLength > MAX_UNREAD_BYTES) {
        fail(1000, "Too much unread data");
        return;
      }
      incoming.push(new Uint8Array(data));
    };

    const startHandshake = async () => {
      let opened = () => {};
      const open = new Promise<void>((done) => (opened = done));
      try {
        channel = await openClientSecureChannel(transport, {
          daemonPublicKeyB64,
          minimumMode: "protected",
          events: {
            onopen: opened,
            onmessage: receive,
          },
        });
        // The channel can open before the call above returns it.
        await open;
        signal?.removeEventListener("abort", abort);
        resolve(stream);
      } catch (error) {
        // As in the TS client: starting failed, which says nothing about the daemon's key.
        fail(4001, error instanceof Error ? error.message : String(error));
      }
    };

    if (!socket.addEventListener) {
      fail(1000, "This WebSocket has no events");
      return;
    }
    socket.addEventListener("open", () => {
      if (!ended) void startHandshake();
    });
    socket.addEventListener("message", (event) => {
      if (ended) return;
      try {
        transport.onmessage?.(toChannelMessage(event));
      } catch (error) {
        fail(
          PROTECTED_RECORD_FAILED_CLOSE_CODE,
          error instanceof Error ? error.message : String(error),
        );
      }
    });
    socket.addEventListener("close", (event) => {
      const { code, reason } = closeDetails(event);
      transport.onclose?.(code, reason);
      // The relay picks this code, so it never counts as a verdict on the daemon's key.
      end(new RelayStreamError(isLocalVerdict(code) ? 1006 : code, reason));
    });
    // A close event with the code follows every socket error.
    socket.addEventListener("error", () => {});
  });
}

function isLocalVerdict(code: number): boolean {
  return new RelayStreamError(code, "").isSecurityFailure;
}
