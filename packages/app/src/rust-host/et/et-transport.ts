// DaemonTransportFactory for et:// hosts: each connect opens a fresh ET tunnel to the daemon's
// loopback port on the far host and runs the WebSocket protocol inside it. The tunnel carries the
// client token this device issued itself over SSH (D6); a 401 at upgrade issues a new one once.

import type {
  DaemonTransport,
  DaemonTransportFactory,
} from "@getpaseo/client/internal/daemon-client-transport-types";
import type { ByteStream } from "./byte-stream";
import {
  type StreamWebSocket,
  WebSocketHandshakeError,
  openStreamWebSocket,
} from "./ws-over-stream";

export const TOKEN_REVOKED_CLOSE = 4003;

export interface EtTransportDeps {
  /** Open a byte stream to the daemon port on the far host (bootstraps a new ET session). */
  openStream: () => Promise<ByteStream>;
  loadToken: () => Promise<string | null>;
  /** Issue a new token over SSH and store it. */
  issueToken: () => Promise<string>;
  forgetToken: () => Promise<void>;
}

type Handler<A extends unknown[]> = (...args: A) => void;

export class HandlerSet<A extends unknown[]> {
  private readonly handlers = new Set<Handler<A>>();
  add(handler: Handler<A>): () => void {
    this.handlers.add(handler);
    return () => this.handlers.delete(handler);
  }
  emit(...args: A): void {
    for (const handler of Array.from(this.handlers)) handler(...args);
  }
}

export function createEtTransportFactory(deps: EtTransportDeps): DaemonTransportFactory {
  return ({ url, headers, protocols }): DaemonTransport => {
    const message = new HandlerSet<[unknown, boolean]>();
    const open = new HandlerSet<[]>();
    const close = new HandlerSet<[unknown]>();
    const error = new HandlerSet<[unknown]>();
    let socket: StreamWebSocket | null = null;
    let finished = false;
    let closeRequested: { code?: number; reason?: string } | null = null;

    const fail = (err: unknown) => {
      if (finished) return;
      finished = true;
      const messageText = err instanceof Error ? err.message : String(err);
      error.emit({ message: messageText });
      const status = err instanceof WebSocketHandshakeError ? err.status : 0;
      // 401 after a fresh token: the host rejects this device. Close like a revoked token so the
      // adapter reports an auth failure and stops retrying.
      close.emit(
        status === 401
          ? { code: TOKEN_REVOKED_CLOSE, reason: messageText }
          : { code: 1006, reason: messageText },
      );
    };

    const connectWith = async (token: string): Promise<StreamWebSocket> => {
      const stream = await deps.openStream();
      if (closeRequested) {
        stream.close();
        throw new Error("Closed");
      }
      const requestHeaders: Record<string, string> = {};
      for (const [name, value] of Object.entries(headers ?? {})) {
        if (name.toLowerCase() !== "authorization" && name.toLowerCase() !== "origin")
          requestHeaders[name] = value;
      }
      requestHeaders.Authorization = `Bearer ${token}`;
      return openStreamWebSocket(
        { stream, url, headers: requestHeaders, protocols },
        {
          onMessage: (data, isBinary) => message.emit(data, isBinary),
          onError: (err) => error.emit({ message: err.message }),
          onClose: (event) => {
            if (finished) return;
            finished = true;
            if (event.code === TOKEN_REVOKED_CLOSE) void deps.forgetToken().catch(() => undefined);
            close.emit(event);
          },
        },
      );
    };

    void (async () => {
      try {
        const stored = await deps.loadToken();
        let token = stored ?? (await deps.issueToken());
        try {
          socket = await connectWith(token);
        } catch (err) {
          if (!(err instanceof WebSocketHandshakeError && err.status === 401 && stored !== null))
            throw err;
          token = await deps.issueToken();
          socket = await connectWith(token);
        }
        // close() may have run while connecting.
        const requested = closeRequested as { code?: number; reason?: string } | null;
        if (requested) {
          socket.close(requested.code, requested.reason);
          return;
        }
        open.emit();
      } catch (err) {
        fail(err);
      }
    })();

    return {
      supportsDrain: false,
      send: (data) => {
        if (!socket) throw new Error("Transport not open");
        return socket.send(data);
      },
      close: (code, reason) => {
        if (socket) {
          socket.close(code, reason);
          return;
        }
        if (closeRequested) return;
        closeRequested = { code, reason };
        if (!finished) {
          finished = true;
          close.emit({ code: code ?? 1000, reason: reason ?? "" });
        }
      },
      onMessage: (handler) => message.add((data, isBinary) => void handler(data, isBinary)),
      onOpen: (handler) => open.add(handler),
      onClose: (handler) => close.add(handler),
      onError: (handler) => error.add(handler),
    };
  };
}
