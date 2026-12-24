// A small in-process stand-in for the Rust daemon's /ws endpoint (rust/API.md):
// hello/welcome, calls, collection topics with seq and `from` resume, resync,
// binary channels, and upload frames. Listens on port 0. With `codecs` set, it
// negotiates deflate like the daemon and then sends every message as a compressed
// binary frame, one sync-flushed raw deflate stream per channel.

import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import zlib from "node:zlib";
import { WebSocket, WebSocketServer } from "ws";

export type Json = Record<string, unknown>;

export class FakeError extends Error {
  constructor(
    readonly code: string,
    message: string,
    readonly data?: unknown,
  ) {
    super(message);
  }
}

interface Topic {
  /** Current items for collection topics, or a snapshot value for others. */
  snapshot(params: Json, host?: string): unknown;
  binary?: boolean;
}

interface Sub {
  ws: WebSocket;
  wireId: number;
  key: string;
  channel?: number;
}

interface Upload {
  flags: number;
  channel: number;
  payload: Uint8Array;
}

export class FakeDaemon {
  private http!: Server;
  private wss!: WebSocketServer;
  url = "";
  token = "secret";
  hostId = "host-a";
  /** Sent in the welcome when set, as a cluster member's daemon does. */
  cluster: string | undefined;
  /** The caller's connection id, sent as the welcome's `session_id` when set. */
  sessionId: string | undefined;
  /** The welcome's capability list. */
  capabilities: string[] = ["dictation"];
  /** Invitation secrets a hello may redeem once, for the token it presents. */
  readonly invites = new Set<string>();
  /** Tokens redeemed with an invitation; they connect like `token`. */
  readonly redeemed = new Set<string>();
  /** Answers `hello { identify }`; a daemon from before the field redeems at once. */
  identifies = true;
  /** Refuse new sockets, as an unreachable host would. */
  down = false;
  /** Codecs this fake can pick from a hello's offer (`deflate`, or `zstd` as a passthrough). Empty: never compress. */
  codecs: string[] = [];
  /** Codec picked per socket, in connection order. */
  negotiated: (string | undefined)[] = [];
  private readonly deflaters = new WeakMap<
    WebSocket,
    { send(channel: number, bytes: Uint8Array): void }
  >();
  received: Json[] = [];
  uploads: Upload[] = [];
  /** `emit` streams an event on the call before its answer (`{id, event, data}`). */
  readonly methods = new Map<
    string,
    (params: Json, msg: Json, emit: (event: string, data: unknown) => void) => unknown
  >();
  readonly topics = new Map<string, Topic>();
  private readonly subs = new Set<Sub>();

  /** Open subscriptions across every socket (the daemon caps them at 256 per connection). */
  get subCount(): number {
    return this.subs.size;
  }
  /** Per topic key: seq of the last delta and the deltas kept for resume. */
  private readonly logs = new Map<
    string,
    { seq: number; deltas: { seq: number; delta: unknown }[] }
  >();
  /** Per binary topic key: the byte offset of the next byte and the bytes kept for `from` resume. */
  private readonly outputs = new Map<
    string,
    { offset: number; chunks: { start: number; bytes: Uint8Array }[] }
  >();
  private nextChannel = 1;

  async start(): Promise<void> {
    this.http = createServer();
    this.wss = new WebSocketServer({ server: this.http, path: "/ws" });
    this.wss.on("connection", (ws, req) => this.onConnection(ws, req.url ?? ""));
    await new Promise<void>((resolve) => this.http.listen(0, "127.0.0.1", resolve));
    const { port } = this.http.address() as AddressInfo;
    this.url = `ws://127.0.0.1:${port}/ws`;
  }

  async stop(): Promise<void> {
    for (const c of this.wss.clients) c.terminate();
    await new Promise<void>((resolve) => this.wss.close(() => resolve()));
    await new Promise<void>((resolve) => this.http.close(() => resolve()));
  }

  /** Close every client socket with a close code, as the daemon does on token revoke. */
  closeClients(code: number, reason: string): void {
    for (const c of this.wss.clients) c.close(code, reason);
  }

  /** Send raw bytes as a binary message to every client socket. */
  sendRaw(bytes: Uint8Array): void {
    for (const c of this.wss.clients) c.send(bytes, { binary: true });
  }

  /** Drop every client socket, as a network blip would. */
  dropClients(): void {
    for (const c of this.wss.clients) c.terminate();
  }

  private static key(topic: string, params: unknown): string {
    return `${topic} ${JSON.stringify(params ?? {})}`;
  }

  private log(key: string) {
    let l = this.logs.get(key);
    if (!l) {
      l = { seq: 0, deltas: [] };
      this.logs.set(key, l);
    }
    return l;
  }

  /** Publish a delta on a topic; subscribers get it with the next seq. */
  publish(topic: string, params: Json, delta: unknown, options: { skipSend?: boolean } = {}): void {
    const key = FakeDaemon.key(topic, params);
    const l = this.log(key);
    l.seq += 1;
    l.deltas.push({ seq: l.seq, delta });
    if (options.skipSend) return;
    for (const s of this.subs) {
      if (s.key === key) this.sendJson(s.ws, { sub: s.wireId, seq: l.seq, delta });
    }
  }

  /** Inject a sequenced delta without changing the log, for duplicate/reordering tests. */
  publishAt(topic: string, params: Json, seq: number, delta: unknown): void {
    const key = FakeDaemon.key(topic, params);
    for (const s of this.subs) {
      if (s.key === key) this.sendJson(s.ws, { sub: s.wireId, seq, delta });
    }
  }

  private output(key: string) {
    let out = this.outputs.get(key);
    if (!out) {
      out = { offset: 0, chunks: [] };
      this.outputs.set(key, out);
    }
    return out;
  }

  /** Forget old deltas (or kept output bytes), so a resume from before them needs a full snapshot. */
  truncateLog(topic: string, params: Json): void {
    const key = FakeDaemon.key(topic, params);
    this.log(key).deltas = [];
    this.output(key).chunks = [];
  }

  resync(topic: string, params: Json): void {
    const key = FakeDaemon.key(topic, params);
    for (const s of this.subs)
      if (s.key === key) this.sendJson(s.ws, { sub: s.wireId, resync: true });
  }

  close(topic: string, params: Json, code: string, message: string): void {
    const key = FakeDaemon.key(topic, params);
    for (const s of Array.from(this.subs)) {
      if (s.key !== key) continue;
      this.sendJson(s.ws, { sub: s.wireId, closed: { code, message } });
      this.subs.delete(s);
    }
  }

  /** Send raw bytes on the channel of every subscriber to a binary topic; they advance its offset. */
  sendBinary(topic: string, params: Json, bytes: Uint8Array): void {
    const key = FakeDaemon.key(topic, params);
    const out = this.output(key);
    out.chunks.push({ start: out.offset, bytes });
    out.offset += bytes.length;
    for (const s of this.subs) {
      if (s.key === key) this.sendOnChannel(s, bytes);
    }
  }

  /** seq is a byte offset: `from` resumes while the bytes after it are kept. */
  private subscribeBinary(sub: Sub, snapshot: unknown, from: number | undefined): void {
    const channel = this.nextChannel++;
    sub.channel = channel;
    const out = this.output(sub.key);
    const kept = out.chunks[0]?.start ?? out.offset;
    if (from === undefined || from < kept || from > out.offset) {
      this.sendJson(sub.ws, { id: sub.wireId, snapshot, seq: out.offset, channel });
      return;
    }
    this.sendJson(sub.ws, { id: sub.wireId, seq: from, channel });
    for (const c of out.chunks) {
      const skip = Math.max(0, from - c.start);
      if (skip < c.bytes.length) this.sendOnChannel(sub, c.bytes.subarray(skip));
    }
  }

  private sendOnChannel(s: Sub, bytes: Uint8Array): void {
    if (s.channel === undefined) return;
    const deflater = this.deflaters.get(s.ws);
    if (deflater) {
      deflater.send(s.channel, bytes);
      return;
    }
    s.ws.send(frame(0, s.channel, bytes), { binary: true });
  }

  /** Send control JSON: text, or a compressed frame on channel 0 after deflate was picked. */
  private sendJson(ws: WebSocket, msg: Json): void {
    const deflater = this.deflaters.get(ws);
    if (deflater) deflater.send(0, new TextEncoder().encode(JSON.stringify(msg)));
    else ws.send(JSON.stringify(msg));
  }

  subscribers(topic: string): number {
    let n = 0;
    for (const s of this.subs) if (s.key.startsWith(`${topic} `)) n += 1;
    return n;
  }

  private onConnection(ws: WebSocket, url: string): void {
    if (this.down) {
      ws.terminate();
      return;
    }
    let welcomed = false;
    const token = new URL(url, "http://x").searchParams.get("token");
    ws.on("message", (data, isBinary) => {
      if (isBinary) {
        const b = new Uint8Array(data as Buffer);
        this.uploads.push({ flags: b[0], channel: (b[1] << 8) | b[2], payload: b.slice(3) });
        return;
      }
      const msg = JSON.parse(String(data)) as Json;
      this.received.push(msg);
      if (!welcomed) {
        if (!msg.hello) return;
        const hello = msg.hello as Json;
        if (hello.identify === true && this.identifies) {
          ws.send(JSON.stringify({ identity: { host: this.hostId } }));
          return;
        }
        const known = token === this.token || (token !== null && this.redeemed.has(token));
        if (!known && typeof hello.invite === "string" && hello.token === token && token) {
          if (!this.invites.delete(hello.invite)) {
            ws.send(
              JSON.stringify({
                err: {
                  code: "unauthorized",
                  message: "Invitation was already used or cancelled",
                  data: { reason: "invite_used" },
                },
              }),
            );
            ws.close(4003, "invite_used");
            return;
          }
          this.redeemed.add(token);
        } else if (!known) {
          ws.send(JSON.stringify({ err: { code: "unauthorized", message: "bad token" } }));
          ws.close();
          return;
        }
        welcomed = true;
        const offered = ((msg.hello as Json).codecs as string[] | undefined) ?? [];
        const codec = this.codecs.find(
          (c) => (c === "deflate" || c === "zstd") && offered.includes(c),
        );
        this.negotiated.push(codec);
        ws.send(
          JSON.stringify({
            welcome: {
              protocol: 1,
              version: "0.0.0-test",
              ...(codec ? { codec } : {}),
              host: this.hostId,
              ...(this.cluster ? { cluster: this.cluster } : {}),
              ...(this.sessionId ? { session_id: this.sessionId } : {}),
              capabilities: this.capabilities,
              caller: "c1",
            },
          }),
        );
        if (codec) {
          this.deflaters.set(
            ws,
            codec === "zstd" ? new PassthroughSender(ws) : new DeflateSender(ws),
          );
        }
        return;
      }
      this.onMessage(ws, msg);
    });
    ws.on("close", () => {
      for (const s of Array.from(this.subs)) if (s.ws === ws) this.subs.delete(s);
    });
  }

  private onMessage(ws: WebSocket, msg: Json): void {
    const id = msg.id as number;
    if (typeof msg.call === "string") {
      const fn = this.methods.get(msg.call);
      if (!fn) {
        this.sendJson(ws, { id, err: { code: "not_found", message: `no method ${msg.call}` } });
        return;
      }
      Promise.resolve()
        .then(() =>
          fn((msg.params as Json) ?? {}, msg, (event, data) =>
            this.sendJson(ws, { id, event, data }),
          ),
        )
        .then(
          (ok) => this.sendJson(ws, { id, ok: ok ?? null }),
          (e) =>
            this.sendJson(ws, {
              id,
              err: {
                code: e instanceof FakeError ? e.code : "internal",
                message: String(e.message ?? e),
                ...(e instanceof FakeError && e.data !== undefined ? { data: e.data } : {}),
              },
            }),
        );
      return;
    }
    if (typeof msg.sub === "string") {
      const topic = this.topics.get(msg.sub);
      if (!topic) {
        this.sendJson(ws, { id, err: { code: "not_found", message: `no topic ${msg.sub}` } });
        return;
      }
      const params = (msg.params as Json) ?? {};
      const key = FakeDaemon.key(msg.sub, params);
      const l = this.log(key);
      const sub: Sub = { ws, wireId: id, key };
      let snapshot: unknown;
      try {
        snapshot = topic.snapshot(params, msg.host as string | undefined);
      } catch (e) {
        const code = e instanceof FakeError ? e.code : "internal";
        this.sendJson(ws, { id, err: { code, message: String((e as Error).message) } });
        return;
      }
      this.subs.add(sub);
      const from = msg.from as number | undefined;
      if (topic.binary) {
        this.subscribeBinary(sub, snapshot, from);
        return;
      }
      const oldest = l.deltas[0]?.seq ?? l.seq + 1;
      if (from !== undefined && from >= oldest - 1 && from <= l.seq) {
        // Resume: no snapshot, replay the missed deltas.
        this.sendJson(ws, { id, seq: from });
        for (const d of l.deltas) {
          if (d.seq > from) this.sendJson(ws, { sub: id, seq: d.seq, delta: d.delta });
        }
        return;
      }
      this.sendJson(ws, { id, snapshot, seq: l.seq });
      return;
    }
    if (typeof msg.unsub === "number") {
      for (const s of Array.from(this.subs))
        if (s.ws === ws && s.wireId === msg.unsub) this.subs.delete(s);
    }
  }
}

function frame(flags: number, channel: number, payload: Uint8Array): Uint8Array {
  const out = new Uint8Array(3 + payload.length);
  out[0] = flags;
  out[1] = (channel >> 8) & 0xff;
  out[2] = channel & 0xff;
  out.set(payload, 3);
  return out;
}

/**
 * Stands in for the daemon's zstd streams: flags frames compressed but sends the bytes as
 * they are, for a test-registered decoder that passes them through.
 */
class PassthroughSender {
  constructor(private readonly ws: WebSocket) {}

  send(channel: number, bytes: Uint8Array): void {
    if (this.ws.readyState === WebSocket.OPEN)
      this.ws.send(frame(1, channel, bytes), { binary: true });
  }
}

/**
 * One raw deflate stream per channel, sync-flushed per frame like the daemon's.
 * Node's streaming zlib is async, so frames queue in order.
 */
class DeflateSender {
  private chain: Promise<void> = Promise.resolve();
  private readonly streams = new Map<number, { z: zlib.DeflateRaw; out: Buffer[] }>();

  constructor(private readonly ws: WebSocket) {}

  send(channel: number, bytes: Uint8Array): void {
    this.chain = this.chain.then(() => this.sendNow(channel, bytes));
  }

  private async sendNow(channel: number, bytes: Uint8Array): Promise<void> {
    const z = await this.compress(channel, bytes);
    if (this.ws.readyState === WebSocket.OPEN) this.ws.send(frame(1, channel, z), { binary: true });
  }

  private async compress(channel: number, bytes: Uint8Array): Promise<Buffer> {
    let s = this.streams.get(channel);
    if (!s) {
      const z = zlib.createDeflateRaw({ level: 1 });
      const out: Buffer[] = [];
      z.on("data", (c: Buffer) => out.push(c));
      s = { z, out };
      this.streams.set(channel, s);
    }
    const { z, out } = s;
    z.write(bytes);
    await new Promise<void>((resolve) => z.flush(zlib.constants.Z_SYNC_FLUSH, () => resolve()));
    // Let any 'data' events queued by the flush land.
    await new Promise((resolve) => setImmediate(resolve));
    return Buffer.concat(out.splice(0));
  }
}

/** A collection topic backed by a Map, publishing upsert/remove deltas. */
export class FakeCollection<T extends { id: string }> {
  readonly items = new Map<string, T>();
  constructor(
    private readonly daemon: FakeDaemon,
    readonly topic: string,
    private readonly params: Json = {},
  ) {
    daemon.topics.set(topic, { snapshot: () => [...this.items.values()] });
  }

  upsert(item: T, options?: { skipSend?: boolean }): void {
    this.items.set(item.id, item);
    this.daemon.publish(this.topic, this.params, { op: "upsert", item }, options);
  }

  remove(id: string): void {
    this.items.delete(id);
    this.daemon.publish(this.topic, this.params, { op: "remove", id });
  }
}

export async function until(check: () => boolean, timeoutMs = 3000): Promise<void> {
  const started = Date.now();
  while (!check()) {
    if (Date.now() - started > timeoutMs) throw new Error("condition not met in time");
    await new Promise((r) => setTimeout(r, 5));
  }
}
