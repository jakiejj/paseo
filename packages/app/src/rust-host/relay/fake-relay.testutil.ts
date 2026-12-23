// Test helper: a relay with one daemon behind it. The relay half records everything it can see; the
// daemon half ends the encryption and pipes the bytes to a local HTTP server, as the Rust daemon
// does.

import { type IncomingHttpHeaders, type Server, createServer } from "node:http";
import { type AddressInfo, type Socket, connect } from "node:net";
import {
  type KeyPair,
  type SecureChannel,
  type Transport,
  exportPublicKey,
  generateKeyPair,
  openDaemonSecureChannel,
} from "@getpaseo/relay/e2ee";
import { type WebSocket, WebSocketServer } from "ws";

const RECORD_BYTES = 65_513;

export interface FakeRelay {
  endpoint: string;
  daemonPublicKeyB64: string;
  /** Request lines and headers, then message bodies: all the relay ever sees. */
  seen: { url: string; headers: IncomingHttpHeaders }[];
  frames: Buffer[];
  sockets: WebSocket[];
  /** The daemon's end of each open channel. */
  channels: SecureChannel[];
  /** Sockets to the HTTP server. */
  pipes: Socket[];
  close(): void;
}

function listen(server: Server): Promise<number> {
  return new Promise((resolve) =>
    server.listen(0, "127.0.0.1", () => resolve((server.address() as AddressInfo).port)),
  );
}

export async function startFakeRelay(options: {
  daemonPort: number;
  /** False for a relay whose daemon never answers. */
  daemonOnline?: boolean;
  daemonKeyPair?: KeyPair;
  /** Bytes per record the daemon sends; small ones split frames and headers. */
  recordBytes?: number;
}): Promise<FakeRelay> {
  const keyPair = options.daemonKeyPair ?? generateKeyPair();
  const http = createServer();
  const wss = new WebSocketServer({ server: http });
  const relay: FakeRelay = {
    endpoint: `127.0.0.1:${await listen(http)}`,
    daemonPublicKeyB64: exportPublicKey(keyPair.publicKey),
    seen: [],
    frames: [],
    sockets: [],
    channels: [],
    pipes: [],
    close() {
      for (const pipe of relay.pipes) pipe.destroy();
      for (const socket of relay.sockets) socket.terminate();
      wss.close();
      http.closeAllConnections();
      http.close();
    },
  };
  wss.on("connection", (ws, request) => {
    relay.seen.push({ url: request.url ?? "", headers: request.headers });
    relay.sockets.push(ws);
    const transport: Transport = {
      send: (data) => ws.send(data),
      close: (code, reason) => ws.close(code, reason),
      onmessage: null,
      onclose: null,
      onerror: null,
    };
    ws.on("message", (data: Buffer, isBinary) => {
      relay.frames.push(data);
      if (options.daemonOnline === false) return;
      transport.onmessage?.({
        data: isBinary ? new Uint8Array(data).buffer : data.toString("utf8"),
        isBinary,
      });
    });
    ws.on("close", (code, reason) => transport.onclose?.(code, reason.toString()));
    if (options.daemonOnline !== false) void serveDaemon(relay, transport, keyPair, options);
  });
  return relay;
}

async function serveDaemon(
  relay: FakeRelay,
  transport: Transport,
  daemonKeyPair: KeyPair,
  options: { daemonPort: number; recordBytes?: number },
): Promise<void> {
  const pipe = connect(options.daemonPort, "127.0.0.1");
  relay.pipes.push(pipe);
  pipe.on("error", () => undefined);
  try {
    const channel = await openDaemonSecureChannel(transport, {
      daemonKeyPair,
      minimumMode: "protected",
      events: {
        onmessage: (data) => {
          if (typeof data === "string") throw new Error("Text record");
          pipe.write(new Uint8Array(data));
        },
        onclose: () => pipe.destroy(),
      },
    });
    relay.channels.push(channel);
    const size = options.recordBytes ?? RECORD_BYTES;
    let sending = Promise.resolve();
    pipe.on("data", (chunk: Buffer) => {
      const previous = sending;
      sending = (async () => {
        await previous;
        for (let at = 0; at < chunk.length; at += size) {
          await channel.send(new Uint8Array(chunk.subarray(at, at + size)).buffer);
        }
      })();
      sending.catch(() => undefined);
    });
    pipe.on("close", () => void sending.catch(() => undefined).then(() => channel.close(1000)));
  } catch {
    pipe.destroy();
    transport.close(1008, "handshake failed");
  }
}
