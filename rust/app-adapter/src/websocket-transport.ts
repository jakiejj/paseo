import type {
  DaemonTransport,
  DaemonTransportFactory,
  WebSocketFactory,
  WebSocketLike,
} from "./transport-types";
import { assertNotRelay, assertRelayRoutingOnly } from "./relay-guard";

type GlobalWebSocketConstructor = new (
  url: string,
  protocols?: string | string[],
  options?: { headers?: Record<string, string> },
) => WebSocketLike;

function globalWebSocket(): GlobalWebSocketConstructor {
  const ws = (globalThis as { WebSocket?: GlobalWebSocketConstructor }).WebSocket;
  if (!ws) throw new Error("WebSocket is not available in this runtime");
  return ws;
}

/** Browser WebSocket: cannot set headers, so the token travels as `?token=`. */
export function defaultWebSocketFactory(
  url: string,
  options?: { headers?: Record<string, string>; protocols?: string[] },
): WebSocketLike {
  assertRelayRoutingOnly(url, options);
  const Ws = globalWebSocket();
  return options?.protocols === undefined ? new Ws(url) : new Ws(url, options.protocols);
}

/** React Native and Node accept a third options argument carrying headers. */
export function nativeWebSocketFactory(
  url: string,
  options?: { headers?: Record<string, string>; protocols?: string[] },
): WebSocketLike {
  assertRelayRoutingOnly(url, options);
  return new (globalWebSocket())(url, options?.protocols, { headers: options?.headers });
}
nativeWebSocketFactory.supportsDrain = false;

function bind(ws: WebSocketLike, event: string, handler: (arg: unknown, extra?: unknown) => void) {
  if (typeof ws.addEventListener === "function") {
    const listener = (e: unknown) => handler(e);
    ws.addEventListener(event, listener);
    return () => ws.removeEventListener?.(event, listener);
  }
  if (typeof ws.on === "function") {
    const listener = (...args: unknown[]) => handler(args[0], args[1]);
    ws.on(event, listener);
    return () => (ws.off ?? ws.removeListener)?.call(ws, event, listener);
  }
  const key = `on${event}` as "onopen" | "onclose" | "onerror" | "onmessage";
  ws[key] = (e: unknown) => handler(e);
  return () => {
    ws[key] = null;
  };
}

/** Unwrap a DOM MessageEvent or a `ws` (data, isBinary) pair into string | Uint8Array. */
function unwrap(arg: unknown, isBinaryHint?: unknown): { data: unknown; isBinary: boolean } {
  const data =
    arg && typeof arg === "object" && "data" in (arg as object) && !(arg instanceof Uint8Array)
      ? (arg as { data: unknown }).data
      : arg;
  if (typeof data === "string") return { data, isBinary: false };
  if (isBinaryHint === false && data instanceof Uint8Array) {
    return { data: new TextDecoder().decode(data), isBinary: false };
  }
  if (data instanceof ArrayBuffer) return { data: new Uint8Array(data), isBinary: true };
  if (ArrayBuffer.isView(data)) {
    return {
      data: new Uint8Array(data.buffer, data.byteOffset, data.byteLength),
      isBinary: true,
    };
  }
  return { data, isBinary: true };
}

export function createWebSocketTransportFactory(factory: WebSocketFactory): DaemonTransportFactory {
  return ({ url, headers, protocols }): DaemonTransport => {
    assertNotRelay(url);
    const ws = factory(url, { headers, protocols });
    try {
      ws.binaryType = "arraybuffer";
    } catch {
      // Some implementations expose a read-only binaryType.
    }
    return {
      send: (data) => ws.send(data),
      close: (code, reason) => {
        try {
          ws.close(code === 1000 || (code && code >= 3000 && code <= 4999) ? code : 1000, reason);
        } catch {
          // Closing a socket that never opened can throw; nothing to clean up.
        }
      },
      onOpen: (handler) => bind(ws, "open", () => handler()),
      onClose: (handler) => bind(ws, "close", (e) => handler(e)),
      onError: (handler) => bind(ws, "error", (e) => handler(e)),
      onMessage: (handler) =>
        bind(ws, "message", (arg, extra) => {
          const m = unwrap(arg, extra);
          void handler(m.data, m.isBinary);
        }),
    };
  };
}
