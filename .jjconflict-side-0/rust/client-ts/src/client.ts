// The D1 wire protocol over one connection: hello/welcome, calls with ids,
// subscriptions with snapshot + deltas, binary channel frames. Typed by the
// generated `Methods` / `Topics` maps. No codec is offered, so control
// messages are JSON text frames; binary frames carry byte subscriptions
// (`terminal.output`). Reconnecting is the caller's job: make a new client
// and resubscribe with each subscription's last `seq` as `from`.

import type { Methods, Topics } from "./generated/api";

export const PROTOCOL_VERSION = 1;

/** What the client needs from a WebSocket (or any message pipe). */
export interface Transport {
  send(data: string): void;
  /** Text frames arrive as strings, binary frames as bytes. */
  onMessage(handler: (data: string | Uint8Array) => void): void;
  /** Called once when the connection ends; pending calls fail. */
  onClose?(handler: (reason?: unknown) => void): void;
}

export interface Welcome {
  protocol: number;
  version: string;
  /** `version` plus the build revision: what to display. Absent from older daemons. */
  version_label?: string;
  codec?: string;
  host: string;
  cluster?: string;
  capabilities: string[];
  caller: string;
}

export interface ApiErrorBody {
  code: string;
  message: string;
  data?: unknown;
}

export class RpcError extends Error {
  readonly code: string;
  readonly data: unknown;
  constructor(body: ApiErrorBody) {
    super(body.message);
    this.name = "RpcError";
    this.code = body.code;
    this.data = body.data;
  }
}

/** Structural `AbortSignal`, so the package needs no DOM or Node types. */
export interface Signal {
  readonly aborted: boolean;
  addEventListener(type: "abort", listener: () => void): void;
}

export interface CallOptions {
  /** Cluster host to run on; default is the host this connection is on. */
  host?: string;
  /** Aborting sends `cancel` and rejects with code `cancelled`. */
  signal?: Signal;
}

export interface SubscribeOptions {
  host?: string;
  /** Resume after this `seq`: the daemon sends the missed deltas or a fresh snapshot. */
  from?: number;
}

export interface SubscriptionHandlers<K extends keyof Topics> {
  /** Live event after the snapshot. */
  delta?(delta: Topics[K]["delta"], seq: number): void;
  /** Bytes on the subscription's binary channel (`terminal.output`). */
  bytes?(payload: Uint8Array, flags: number): void;
  /** The subscriber fell behind: resubscribe without `from`. */
  resync?(): void;
  /** The subscription ended on the daemon's side. */
  closed?(error: RpcError): void;
}

export interface Subscription<K extends keyof Topics> {
  /** Full state, absent when the daemon resumed from `from` with deltas only. */
  snapshot?: Topics[K]["snapshot"];
  seq: number;
  /** Binary channel of a byte subscription. */
  channel?: number;
  close(): void;
}

export const FRAME_COMPRESSED = 1;
export const FRAME_END = 2;

interface Pending {
  resolve(msg: ServerMsg): void;
  reject(err: RpcError): void;
}

interface ServerMsg {
  welcome?: Welcome;
  id?: number;
  ok?: unknown;
  err?: ApiErrorBody;
  snapshot?: unknown;
  sub?: number;
  seq?: number;
  delta?: unknown;
  channel?: number;
  resync?: boolean;
  closed?: ApiErrorBody;
}

type AnyHandlers = SubscriptionHandlers<keyof Topics>;

export class PaseoClient {
  private nextId = 1;
  private readonly pending = new Map<number, Pending>();
  private readonly subs = new Map<number, AnyHandlers>();
  private readonly channels = new Map<number, AnyHandlers>();
  private welcomeWaiter: Pending | null = null;
  private closedError: RpcError | null = null;

  constructor(private readonly transport: Transport) {
    transport.onMessage((data) => this.receive(data));
    transport.onClose?.(() =>
      this.fail(new RpcError({ code: "disconnected", message: "connection closed" })),
    );
  }

  /** Send `hello` once the transport is open; resolves with the daemon's `welcome`. */
  hello(client?: string): Promise<Welcome> {
    return new Promise((resolve, reject) => {
      this.welcomeWaiter = { resolve: (m) => resolve(m.welcome as Welcome), reject };
      this.transport.send(
        JSON.stringify({ hello: { protocol: PROTOCOL_VERSION, codecs: [], client } }),
      );
    });
  }

  call<K extends keyof Methods>(
    method: K,
    params: Methods[K]["params"],
    opts: CallOptions = {},
  ): Promise<Methods[K]["result"]> {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      if (this.closedError) return reject(this.closedError);
      this.pending.set(id, { resolve: (m) => resolve(m.ok as Methods[K]["result"]), reject });
      opts.signal?.addEventListener("abort", () => {
        if (!this.pending.delete(id)) return;
        this.trySend({ cancel: id });
        reject(new RpcError({ code: "cancelled", message: `${String(method)} cancelled` }));
      });
      this.trySend({ id, call: method, params, host: opts.host });
    });
  }

  async subscribe<K extends keyof Topics>(
    topic: K,
    params: Topics[K]["params"],
    handlers: SubscriptionHandlers<K>,
    opts: SubscribeOptions = {},
  ): Promise<Subscription<K>> {
    const id = this.nextId++;
    if (this.closedError) throw this.closedError;
    const answer = await new Promise<ServerMsg>((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      // Deltas can follow the answer in the same read; register before sending.
      this.subs.set(id, handlers as AnyHandlers);
      this.trySend({ id, sub: topic, params, from: opts.from, host: opts.host });
    }).catch((err: unknown) => {
      this.subs.delete(id);
      throw err;
    });
    if (answer.channel !== undefined) this.channels.set(answer.channel, handlers as AnyHandlers);
    return {
      snapshot: answer.snapshot as Topics[K]["snapshot"] | undefined,
      seq: answer.seq ?? 0,
      channel: answer.channel,
      close: () => {
        if (!this.subs.delete(id)) return;
        if (answer.channel !== undefined) this.channels.delete(answer.channel);
        this.trySend({ unsub: id });
      },
    };
  }

  private trySend(msg: Record<string, unknown>): void {
    try {
      this.transport.send(JSON.stringify(msg));
    } catch (err) {
      this.fail(new RpcError({ code: "disconnected", message: String(err) }));
    }
  }

  private receive(data: string | Uint8Array): void {
    if (typeof data !== "string") {
      if (data.length < 3) return;
      const channel = (data[1] << 8) | data[2];
      this.channels.get(channel)?.bytes?.(data.subarray(3), data[0]);
      return;
    }
    this.receiveMessage(JSON.parse(data) as ServerMsg);
  }

  private receiveMessage(msg: ServerMsg): void {
    if (msg.welcome) {
      this.welcomeWaiter?.resolve(msg);
      this.welcomeWaiter = null;
      return;
    }
    if (msg.sub !== undefined) {
      this.receiveSubscriptionMessage(msg as ServerMsg & { sub: number });
      return;
    }
    if (msg.id === undefined) {
      this.receiveHelloError(msg);
      return;
    }
    this.receiveCallResponse(msg as ServerMsg & { id: number });
  }

  private receiveSubscriptionMessage(msg: ServerMsg & { sub: number }): void {
    const handlers = this.subs.get(msg.sub);
    if (!handlers) return;
    if (msg.delta !== undefined) handlers.delta?.(msg.delta as never, msg.seq ?? 0);
    else if (msg.resync) handlers.resync?.();
    else if (msg.closed) {
      this.subs.delete(msg.sub);
      handlers.closed?.(new RpcError(msg.closed));
    }
  }

  private receiveHelloError(msg: ServerMsg): void {
    // An error before any id: a refused hello.
    if (msg.err && this.welcomeWaiter) {
      this.welcomeWaiter.reject(new RpcError(msg.err));
      this.welcomeWaiter = null;
    }
  }

  private receiveCallResponse(msg: ServerMsg & { id: number }): void {
    const p = this.pending.get(msg.id);
    if (!p) return;
    this.pending.delete(msg.id);
    if (msg.err) p.reject(new RpcError(msg.err));
    else p.resolve(msg);
  }

  private fail(err: RpcError): void {
    if (this.closedError) return;
    this.closedError = err;
    this.welcomeWaiter?.reject(err);
    this.welcomeWaiter = null;
    for (const p of this.pending.values()) p.reject(err);
    this.pending.clear();
    for (const h of this.subs.values()) h.closed?.(err);
    this.subs.clear();
    this.channels.clear();
  }
}
