// FORK(rs-relay): DaemonTransportFactory for a host reached through the relay. Each connect opens a
// fresh encrypted pipe to the daemon and runs the daemon's own HTTP upgrade and WebSocket inside
// it. The token goes in that inner upgrade, so the relay sees routing and ciphertext only.

import { shouldUseTlsForDefaultHostedRelay } from "@getpaseo/protocol/daemon-endpoints";
import type { DaemonClientConfig } from "@getpaseo/client/internal/daemon-client";
import type {
  DaemonTransport,
  DaemonTransportFactory,
  WebSocketFactory,
} from "@getpaseo/client/internal/daemon-client-transport-types";
import { PROTECTED_HANDSHAKE_FAILED_CLOSE_CODE } from "@getpaseo/relay/e2ee";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { createAppWebSocketFactory } from "@/runtime/websocket-factory";
import type { HostConnection } from "@/types/host-connection";
import { HandlerSet, TOKEN_REVOKED_CLOSE } from "../et/et-transport";
import {
  type StreamWebSocket,
  WebSocketHandshakeError,
  openStreamWebSocket,
} from "../et/ws-over-stream";
import { type RelayRoute, RelayStreamError, openRelayByteStream } from "./relay-byte-stream";

/** The daemon's WebSocket inside the pipe. The host is a placeholder: nothing dials it. */
const INNER_WEBSOCKET_URL = "ws://127.0.0.1/ws";

export interface RelayTransportOptions {
  route: RelayRoute;
  daemonPublicKeyB64: string;
  webSocketFactory: WebSocketFactory;
}

/** Read by the Rust adapter: the URL looks like loopback, and the token goes in a header. */
type RelayTransportFactory = DaemonTransportFactory & { relayed: true; headerAuth: true };

function authorizationOf(headers: Record<string, string> | undefined): Record<string, string> {
  const entry = Object.entries(headers ?? {}).find(
    ([name]) => name.toLowerCase() === "authorization",
  );
  return entry ? { Authorization: entry[1] } : {};
}

function closeEventFor(error: unknown): { code: number; reason: string } {
  const reason = error instanceof Error ? error.message : String(error);
  // Either security failure is this code to the adapter: 4003 there means a revoked token.
  if (error instanceof RelayStreamError && error.isSecurityFailure) {
    return { code: PROTECTED_HANDSHAKE_FAILED_CLOSE_CODE, reason };
  }
  if (error instanceof WebSocketHandshakeError && error.status === 401) {
    return { code: TOKEN_REVOKED_CLOSE, reason };
  }
  return { code: 1006, reason };
}

export function createRelayTransportFactory(options: RelayTransportOptions): RelayTransportFactory {
  const connect: DaemonTransportFactory = ({ headers, protocols }): DaemonTransport => {
    const message = new HandlerSet<[unknown, boolean]>();
    const open = new HandlerSet<[]>();
    const close = new HandlerSet<[unknown]>();
    const error = new HandlerSet<[unknown]>();
    const connecting = new AbortController();
    let socket: StreamWebSocket | null = null;
    let finished = false;
    let streamError: unknown = null;

    const finish = (event: { code: number; reason: string }) => {
      if (finished) return;
      finished = true;
      close.emit(event);
    };
    const fail = (cause: unknown) => {
      if (finished) return;
      const event = closeEventFor(cause);
      error.emit({ message: event.reason });
      finish(event);
    };

    const run = async () => {
      const stream = await openRelayByteStream({ ...options, signal: connecting.signal });
      // Also ends an HTTP upgrade in progress, which waits on the stream.
      connecting.signal.addEventListener("abort", () => stream.close(), { once: true });
      if (connecting.signal.aborted) {
        stream.close();
        return;
      }
      const opened = await openStreamWebSocket(
        { stream, url: INNER_WEBSOCKET_URL, headers: authorizationOf(headers), protocols },
        {
          onMessage: (data, isBinary) => {
            if (!finished) message.emit(data, isBinary);
          },
          onError: (cause) => {
            streamError = cause;
          },
          onClose: (event) => {
            if (streamError) fail(streamError);
            else finish(event);
          },
        },
      );
      if (connecting.signal.aborted) {
        opened.close();
        return;
      }
      socket = opened;
      if (!finished) open.emit();
    };
    run().catch(fail);

    return {
      supportsDrain: false,
      send: (data) => {
        if (!socket) throw new Error("Transport not open");
        const sent = socket.send(data);
        // A failed send also closes the transport, so a caller may ignore this promise.
        sent.catch(() => undefined);
        return sent;
      },
      close: (code = 1000, reason = "") => {
        if (socket) socket.close(code, reason);
        else connecting.abort();
        finish({ code, reason });
      },
      onMessage: (handler) => message.add((data, isBinary) => void handler(data, isBinary)),
      onOpen: (handler) => open.add(handler),
      onClose: (handler) => close.add(handler),
      onError: (handler) => error.add(handler),
    };
  };
  return Object.assign(connect, { relayed: true, headerAuth: true } as const);
}

/**
 * How a Rust adapter build reaches a host through the relay; null in other builds, whose client has
 * its own relay encryption.
 */
export function relayClientConfig(
  connection: Extract<HostConnection, { type: "relay" }>,
  serverId: string,
): Pick<DaemonClientConfig, "url" | "transportFactory"> | null {
  if (!isRustDaemonAdapterBuild) return null;
  return {
    url: INNER_WEBSOCKET_URL,
    transportFactory: createRelayTransportFactory({
      route: {
        endpoint: connection.relayEndpoint,
        useTls: connection.useTls ?? shouldUseTlsForDefaultHostedRelay(connection.relayEndpoint),
        serverId,
        ...(connection.routeId ? { routeId: connection.routeId } : {}),
      },
      daemonPublicKeyB64: connection.daemonPublicKeyB64,
      webSocketFactory: createAppWebSocketFactory(),
    }),
  };
}
