import { connect } from "node:net";
import { type IncomingMessage, type Server, createServer } from "node:http";
import { afterEach, describe, expect, it } from "vitest";
import { WebSocketServer } from "ws";
import { nodeByteStream } from "./node-byte-stream.testutil";
import { WebSocketHandshakeError, openStreamWebSocket } from "./ws-over-stream";

const servers: Server[] = [];
afterEach(() => {
  for (const s of servers.splice(0)) {
    s.closeAllConnections();
    s.close();
  }
});

async function startServer(verify?: (req: IncomingMessage) => boolean) {
  const http = createServer();
  servers.push(http);
  const wss = new WebSocketServer({ noServer: true });
  const requests: IncomingMessage[] = [];
  http.on("upgrade", (req, socket, head) => {
    requests.push(req);
    if (verify && !verify(req)) {
      socket.end("HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n");
      return;
    }
    wss.handleUpgrade(req, socket, head, (ws) => {
      ws.send("hello", { binary: false });
      ws.on("message", (data, isBinary) => {
        const text = isBinary ? null : data.toString();
        if (text === "close-me") ws.close(4003, "revoked");
        else if (text === "big") ws.send(Buffer.alloc(200_000, 7), { binary: true });
        else if (text === "frag") {
          ws.send("ab", { fin: false });
          ws.send("cd", { fin: true });
        } else ws.send(data, { binary: isBinary });
      });
    });
  });
  const port = await new Promise<number>((resolve) =>
    http.listen(0, "127.0.0.1", () => resolve((http.address() as { port: number }).port)),
  );
  return { port, requests };
}

async function dial(port: number) {
  const socket = connect(port, "127.0.0.1");
  await new Promise((resolve, reject) => {
    socket.once("connect", resolve);
    socket.once("error", reject);
  });
  return nodeByteStream(socket);
}

function collector() {
  const messages: Array<{ data: string | Uint8Array; isBinary: boolean }> = [];
  const closes: Array<{ code: number; reason: string }> = [];
  let notify: (() => void) | null = null;
  const events = {
    onMessage: (data: string | Uint8Array, isBinary: boolean) => {
      messages.push({ data, isBinary });
      notify?.();
    },
    onClose: (event: { code: number; reason: string }) => {
      closes.push(event);
      notify?.();
    },
    onError: () => {},
  };
  const waitFor = async (check: () => boolean) => {
    while (!check()) await new Promise<void>((resolve) => (notify = resolve));
  };
  return { messages, closes, events, waitFor };
}

describe("openStreamWebSocket", () => {
  it("talks to a real ws server: text, binary, large and fragmented messages, server close", async () => {
    const server = await startServer();
    const c = collector();
    const ws = await openStreamWebSocket(
      {
        stream: await dial(server.port),
        url: "ws://127.0.0.1:7767/ws",
        headers: { Authorization: "Bearer t1" },
      },
      c.events,
    );
    expect(server.requests[0].url).toBe("/ws");
    expect(server.requests[0].headers.authorization).toBe("Bearer t1");
    expect(server.requests[0].headers.origin).toBeUndefined();
    expect(server.requests[0].headers.host).toBe("127.0.0.1:7767");
    await c.waitFor(() => c.messages.length >= 1);
    expect(c.messages[0]).toEqual({ data: "hello", isBinary: false });

    await ws.send(new Uint8Array([1, 2, 3]));
    await ws.send("x".repeat(70_000));
    await ws.send("big");
    await ws.send("frag");
    await c.waitFor(() => c.messages.length >= 5);
    expect(c.messages[1]).toEqual({ data: new Uint8Array([1, 2, 3]), isBinary: true });
    expect(c.messages[2].data).toBe("x".repeat(70_000));
    expect((c.messages[3].data as Uint8Array).length).toBe(200_000);
    expect(c.messages[4]).toEqual({ data: "abcd", isBinary: false });

    await ws.send("close-me");
    await c.waitFor(() => c.closes.length >= 1);
    expect(c.closes[0]).toEqual({ code: 4003, reason: "revoked" });
    await expect(ws.send("after")).rejects.toThrow("closed");
  });

  it("rejects a 401 with its status", async () => {
    const server = await startServer((req) => req.headers.authorization === "Bearer good");
    const c = collector();
    const attempt = openStreamWebSocket(
      {
        stream: await dial(server.port),
        url: "ws://127.0.0.1:7767/ws",
        headers: { Authorization: "Bearer bad" },
      },
      c.events,
    );
    await expect(attempt).rejects.toBeInstanceOf(WebSocketHandshakeError);
    await expect(attempt).rejects.toMatchObject({ status: 401 });
  });

  it("reports a client close once", async () => {
    const server = await startServer();
    const c = collector();
    const ws = await openStreamWebSocket(
      { stream: await dial(server.port), url: "ws://127.0.0.1:1/ws" },
      c.events,
    );
    ws.close(1000, "bye");
    ws.close();
    expect(c.closes).toEqual([{ code: 1000, reason: "bye" }]);
  });
});
