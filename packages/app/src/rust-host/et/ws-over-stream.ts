// A minimal RFC 6455 client over a ByteStream, so the adapter's WebSocket protocol runs inside an
// ET tunnel. The far end is the daemon's own loopback listener, so the handshake carries no Origin
// (a native client to the daemon) and the token as a Bearer header.

import type { ByteStream } from "./byte-stream";
import { BufferedReader, READ_CHUNK } from "./byte-stream";
import { base64Encode, concatBytes, fromUtf8, utf8 } from "./bytes";

const OP_CONTINUATION = 0x0;
const OP_TEXT = 0x1;
const OP_BINARY = 0x2;
const OP_CLOSE = 0x8;
const OP_PING = 0x9;
const OP_PONG = 0xa;

const MAX_HEADER_BYTES = 16 * 1024;
const DEFAULT_MAX_MESSAGE = 256 * 1024 * 1024;

export class WebSocketHandshakeError extends Error {
  constructor(
    readonly status: number,
    message: string,
  ) {
    super(message);
    this.name = "WebSocketHandshakeError";
  }
}

export interface StreamWebSocketEvents {
  onMessage: (data: string | Uint8Array, isBinary: boolean) => void;
  onClose: (event: { code: number; reason: string }) => void;
  onError: (error: Error) => void;
}

export interface StreamWebSocket {
  send(data: string | Uint8Array | ArrayBuffer): Promise<void>;
  close(code?: number, reason?: string): void;
}

export interface OpenStreamWebSocketOptions {
  stream: ByteStream;
  /** `ws://host:port/path`; only the host and path are used. */
  url: string;
  headers?: Record<string, string>;
  protocols?: string[];
  maxMessageBytes?: number;
}

/** RFC 6455 §10.3: masks and the handshake key come from a strong source of entropy. */
function randomBytes(n: number): Uint8Array {
  return globalThis.crypto.getRandomValues(new Uint8Array(n));
}

export function encodeClientFrame(
  opcode: number,
  payload: Uint8Array,
  mask: Uint8Array,
): Uint8Array {
  const length = payload.length;
  let header: Uint8Array;
  if (length < 126) {
    header = new Uint8Array([0x80 | opcode, 0x80 | length]);
  } else if (length < 0x10000) {
    header = new Uint8Array([0x80 | opcode, 0x80 | 126, length >> 8, length & 0xff]);
  } else {
    header = new Uint8Array(10);
    header[0] = 0x80 | opcode;
    header[1] = 0x80 | 127;
    new DataView(header.buffer).setUint32(2, Math.floor(length / 0x100000000));
    new DataView(header.buffer).setUint32(6, length >>> 0);
  }
  const masked = new Uint8Array(length);
  for (let i = 0; i < length; i++) masked[i] = payload[i] ^ mask[i & 3];
  return concatBytes([header, mask, masked]);
}

function parseHandshake(raw: string): { status: number; headers: Map<string, string> } {
  const lines = raw.split("\r\n");
  const statusMatch = /^HTTP\/1\.[01] (\d{3})/.exec(lines[0] ?? "");
  if (!statusMatch) throw new WebSocketHandshakeError(0, "Malformed HTTP response");
  const headers = new Map<string, string>();
  for (const line of lines.slice(1)) {
    const colon = line.indexOf(":");
    if (colon > 0)
      headers.set(line.slice(0, colon).trim().toLowerCase(), line.slice(colon + 1).trim());
  }
  return { status: Number(statusMatch[1]), headers };
}

function requestTarget(url: string): { host: string; path: string } {
  const match = /^wss?:\/\/([^/?#]+)([^#]*)/i.exec(url);
  if (!match) throw new Error(`Bad WebSocket URL: ${url}`);
  const raw = match[2];
  let path = raw;
  if (raw === "") path = "/";
  else if (!raw.startsWith("/")) path = `/${raw}`;
  return { host: match[1], path };
}

interface Frame {
  fin: boolean;
  opcode: number;
  payload: Uint8Array;
}

function createFrameReader(stream: ByteStream, initial: Uint8Array, maxMessage: number) {
  let buffer = initial;
  const need = async (n: number) => {
    if (buffer.length >= n) return;
    // Join once: a large message arrives in thousands of chunks.
    const chunks = [buffer];
    let total = buffer.length;
    while (total < n) {
      const chunk = await stream.read(READ_CHUNK);
      if (chunk === null) throw new Error("Connection closed");
      chunks.push(chunk);
      total += chunk.length;
    }
    buffer = concatBytes(chunks);
  };
  const readLength = async (): Promise<{ length: number; offset: number }> => {
    const short = buffer[1] & 0x7f;
    if (short === 126) {
      await need(4);
      return { length: (buffer[2] << 8) | buffer[3], offset: 4 };
    }
    if (short === 127) {
      await need(10);
      const view = new DataView(buffer.buffer, buffer.byteOffset + 2, 8);
      return { length: view.getUint32(0) * 0x100000000 + view.getUint32(4), offset: 10 };
    }
    return { length: short, offset: 2 };
  };
  return {
    async next(): Promise<Frame> {
      await need(2);
      const fin = (buffer[0] & 0x80) !== 0;
      const opcode = buffer[0] & 0x0f;
      const masked = (buffer[1] & 0x80) !== 0;
      const { length, offset: maskOffset } = await readLength();
      if (length > maxMessage) throw new Error("WebSocket frame too large");
      const offset = masked ? maskOffset + 4 : maskOffset;
      await need(offset + length);
      const payload = buffer.slice(offset, offset + length);
      if (masked) {
        for (let i = 0; i < payload.length; i++) payload[i] ^= buffer[maskOffset + (i & 3)];
      }
      buffer = buffer.subarray(offset + length);
      return { fin, opcode, payload };
    },
  };
}

/** Joins data frames into messages; throws on a protocol error. */
function createMessageAssembler(maxMessage: number) {
  let fragments: Uint8Array[] = [];
  let fragmentOpcode = 0;
  let fragmentBytes = 0;
  return {
    push(frame: Frame): { data: Uint8Array; isBinary: boolean } | null {
      if (frame.opcode === OP_CONTINUATION) {
        if (fragmentOpcode === 0) throw new Error("Unexpected continuation frame");
      } else if (frame.opcode === OP_TEXT || frame.opcode === OP_BINARY) {
        if (fragmentOpcode !== 0) throw new Error("Interleaved WebSocket message");
        fragmentOpcode = frame.opcode;
      } else {
        throw new Error(`Unknown WebSocket opcode ${frame.opcode}`);
      }
      fragments.push(frame.payload);
      fragmentBytes += frame.payload.length;
      if (fragmentBytes > maxMessage) throw new Error("WebSocket message too large");
      if (!frame.fin) return null;
      const data = fragments.length === 1 ? fragments[0] : concatBytes(fragments);
      const isBinary = fragmentOpcode === OP_BINARY;
      fragments = [];
      fragmentOpcode = 0;
      fragmentBytes = 0;
      return { data, isBinary };
    },
  };
}

function parseClosePayload(payload: Uint8Array): { code: number; reason: string } {
  return {
    code: payload.length >= 2 ? (payload[0] << 8) | payload[1] : 1005,
    reason: payload.length > 2 ? fromUtf8(payload.subarray(2)) : "",
  };
}

/**
 * Upgrade `stream` to a WebSocket. Resolves once the server answers 101; rejects with
 * WebSocketHandshakeError on any other status (401 for a missing or rejected token).
 */
export async function openStreamWebSocket(
  options: OpenStreamWebSocketOptions,
  events: StreamWebSocketEvents,
): Promise<StreamWebSocket> {
  const maxMessage = options.maxMessageBytes ?? DEFAULT_MAX_MESSAGE;
  const { stream } = options;
  const { host, path } = requestTarget(options.url);
  const lines = [
    `GET ${path} HTTP/1.1`,
    `Host: ${host}`,
    "Upgrade: websocket",
    "Connection: Upgrade",
    `Sec-WebSocket-Key: ${base64Encode(randomBytes(16))}`,
    "Sec-WebSocket-Version: 13",
  ];
  if (options.protocols && options.protocols.length > 0) {
    lines.push(`Sec-WebSocket-Protocol: ${options.protocols.join(", ")}`);
  }
  for (const [name, value] of Object.entries(options.headers ?? {})) {
    if (/[\r\n]/.test(name) || /[\r\n]/.test(value)) throw new Error("Bad header");
    lines.push(`${name}: ${value}`);
  }
  const reader = new BufferedReader(stream);
  try {
    await stream.write(utf8(`${lines.join("\r\n")}\r\n\r\n`));
    const head = fromUtf8(await reader.until(utf8("\r\n\r\n"), MAX_HEADER_BYTES));
    const { status, headers } = parseHandshake(head);
    if (status !== 101) {
      throw new WebSocketHandshakeError(status, `WebSocket upgrade failed: HTTP ${status}`);
    }
    if (headers.get("upgrade")?.toLowerCase() !== "websocket") {
      throw new WebSocketHandshakeError(status, "WebSocket upgrade failed: no Upgrade header");
    }
  } catch (error) {
    stream.close();
    throw error;
  }

  let closed = false;
  let closeSent = false;
  let writeChain: Promise<void> = Promise.resolve();

  const write = (frame: Uint8Array): Promise<void> => {
    const next = writeChain.then(() => stream.write(frame));
    writeChain = next.catch(() => undefined);
    return next;
  };
  const sendFrame = (opcode: number, payload: Uint8Array) =>
    write(encodeClientFrame(opcode, payload, randomBytes(4)));

  const finish = (code: number, reason: string, error?: Error) => {
    if (closed) return;
    closed = true;
    if (error) events.onError(error);
    // Let a queued close frame go out before the stream closes.
    void writeChain.finally(() => stream.close());
    events.onClose({ code, reason });
  };

  const sendClose = (code: number, reason: string) => {
    if (closeSent) return;
    closeSent = true;
    const payload = concatBytes([new Uint8Array([code >> 8, code & 0xff]), utf8(reason)]);
    void sendFrame(OP_CLOSE, payload).catch(() => undefined);
  };

  void (async () => {
    // Bytes the handshake read past its end belong to the first frame.
    const frames = createFrameReader(stream, reader.takeBuffered(), maxMessage);
    const messages = createMessageAssembler(maxMessage);
    try {
      for (;;) {
        if (closed) return;
        const frame = await frames.next();
        if (frame.opcode === OP_PING) {
          void sendFrame(OP_PONG, frame.payload).catch(() => undefined);
          continue;
        }
        if (frame.opcode === OP_PONG) continue;
        if (frame.opcode === OP_CLOSE) {
          const { code, reason } = parseClosePayload(frame.payload);
          sendClose(code === 1005 ? 1000 : code, "");
          finish(code, reason);
          return;
        }
        const message = messages.push(frame);
        if (message) {
          events.onMessage(
            message.isBinary ? message.data : fromUtf8(message.data),
            message.isBinary,
          );
        }
      }
    } catch (error) {
      const err = error instanceof Error ? error : new Error(String(error));
      if (!closed) {
        sendClose(1002, "");
        finish(1006, err.message, err);
      }
    }
  })();

  return {
    async send(data) {
      if (closed || closeSent) throw new Error("WebSocket is closed");
      if (typeof data === "string") return sendFrame(OP_TEXT, utf8(data));
      const bytes = data instanceof Uint8Array ? data : new Uint8Array(data);
      return sendFrame(OP_BINARY, bytes);
    },
    close(code = 1000, reason = "") {
      if (closed) return;
      sendClose(code, reason);
      finish(code, reason);
    },
  };
}
