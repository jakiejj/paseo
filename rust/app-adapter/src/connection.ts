// One WebSocket to a Rust daemon: hello/welcome, calls with ids, subscriptions
// that resume with `from` after a reconnect, and binary channels. Hello offers
// deflate; once the daemon picks it, every message arrives as a compressed binary
// frame and control JSON rides channel 0 (see inflate.ts). The adapter still sends
// text and uncompressed upload frames, which the daemon accepts either way.
//
// Routed hosts in a cluster share their origin's Connection; every message for
// them carries `host`, so this class takes `host` per call and per subscription.
//
// Failover (DESIGN.md D11): in a cluster, the socket learns the other members'
// addresses from `host.list` after each welcome. When the entry host (the
// configured URL) fails `afterAttempts` reconnects in a row, attempts rotate
// through those members and back to the entry. Client tokens are cluster-wide
// (D6), so the same token works everywhere. On a fallback member, messages
// without `host` still mean the entry host except for cluster discovery,
// and a probe keeps dialing the entry host to move back once it answers.

import {
  DaemonAuthenticationError,
  DaemonConnectionError,
  DaemonRpcError,
  normalizeHelloRejection,
} from "./errors";
import { ChannelInflaters, decoderFactoryFor, isLocalDaemonUrl, offeredCodecs } from "./inflate";
import type { DaemonTransport, DaemonTransportFactory } from "./transport-types";
import {
  CONTROL_CHANNEL,
  FRAME_COMPRESSED,
  FRAME_END,
  PROTOCOL_VERSION,
  decodeFrame,
  encodeFrame,
  type ApiErrorBody,
  type HostInfo,
  type ServerMsg,
  type Welcome,
} from "./wire";

export type ConnectionState =
  | { status: "idle" }
  | { status: "connecting"; attempt: number }
  | {
      status: "connected";
      /** The host that answered this socket. */
      host?: string;
      /** The host at the configured URL; differs from `host` while failed over. */
      entryHost?: string;
    }
  | { status: "disconnected"; reason?: string }
  | { status: "disposed" };

/** What the app's own description of its device says, as the app's client config carries it. */
export interface HelloClientInfo {
  name?: string;
  appKind?: string;
  platform?: string;
  osName?: string;
  osVersion?: string;
  deviceModel?: string;
  browserName?: string;
}

/**
 * What the hello says about this client. The daemon lists it in the Devices view and records
 * the device on each prompt sent over the connection (an agent reads it with `message_origin`).
 */
export interface HelloIdentity {
  clientId?: string;
  /** `mobile`, `browser` or `cli`. */
  clientType?: string;
  appVersion?: string;
  clientInfo?: HelloClientInfo;
}

/** The device kind a message origin records; `undefined` when the identity names none. */
export function deviceKindOf(
  identity: HelloIdentity,
): "desktop" | "web" | "ios" | "android" | "cli" | undefined {
  if (identity.clientType === "cli") return "cli";
  const info = identity.clientInfo;
  if (info?.appKind === "desktop") return "desktop";
  if (info?.appKind === "web") return "web";
  if (info?.platform === "ios") return "ios";
  if (info?.platform === "android") return "android";
  return undefined;
}

export interface ConnectionOptions {
  url: string;
  transportFactory: DaemonTransportFactory;
  /**
   * The factory reaches this one daemon through an encrypted relay tunnel, whatever the URL says:
   * the token goes in the header only, no other member is dialed, and compression is worth it.
   */
  relayed?: boolean;
  token?: string;
  clientName?: string;
  /** The device this client is; sent in every hello. */
  identity?: HelloIdentity;
  /** Frame codecs to offer; unset, a loopback or Unix-socket connection offers none. */
  frameCodecs?: string[];
  connectTimeoutMs?: number;
  reconnect?: { enabled?: boolean; baseDelayMs?: number; maxDelayMs?: number };
  /**
   * Probe the daemon with `host.info` while connected. Browsers answer the daemon's
   * WebSocket pings but never see them, so a half-open socket (network change, sleep)
   * is only found by a call that does not come back. A missed probe closes the socket
   * and reconnects. `false` turns it off.
   */
  liveness?: false | { intervalMs?: number; timeoutMs?: number };
  /**
   * Where the token goes. `header` sends only `Authorization: Bearer`; `query` also
   * adds `?token=`, which a browser WebSocket needs because it cannot set headers.
   * Default: `header` on React Native or when the transport factory sets
   * `headerAuth: true`, else `query`.
   */
  tokenIn?: "header" | "query";
  /**
   * Fail over to other cluster members when the entry host is unreachable. After
   * `afterAttempts` failed reconnects (default 3) attempts rotate through the members;
   * while on one, the entry host is probed every `returnProbeMs` (default 30s) and the
   * socket moves back when it answers and no call is in flight. `false` turns it off.
   */
  failover?: false | { afterAttempts?: number; returnProbeMs?: number };
  /**
   * Read before every attempt; a token it returns wins over `token`. The desktop app
   * passes the token of the daemon it manages, which it may reissue between attempts.
   */
  credential?: () => string | null | undefined | Promise<string | null | undefined>;
  /**
   * An invitation secret (`paseo_inv_…`) the hello redeems for `token`, which the client chose
   * (docs/rs-accounts.md, "Invitations"). Sent until a welcome arrives, then dropped: a retried
   * hello with the same token connects as it, so a lost welcome costs nothing.
   */
  invite?: string;
  /** Called once, after the welcome that redeemed `invite`. */
  onInviteConsumed?: () => void;
  /**
   * Whether to sign in to the daemon that answered, asked once per host. With an `invite`, the
   * daemon names itself before the invite is redeemed. False ends the attempt with
   * `DAEMON_IDENTITY_MISMATCH` and no retry.
   */
  acceptServerId?: (serverId: string) => boolean;
  /** Called when `acceptServerId` turned down a daemon that had already redeemed `invite`. */
  onInviteSpentUnaccepted?: () => void;
}

export interface CallOptions {
  host?: string;
  /** Idempotency key for calls that create things. */
  op?: string;
  timeoutMs?: number;
  signal?: AbortSignal;
  /**
   * Events the daemon streams on this call before it answers (`{id, event, data}`), e.g.
   * `usage.list`'s `usage.report`. Events after the answer are dropped.
   */
  onEvent?(event: string, data: unknown): void;
}

export interface SubHandlers {
  /**
   * `channel` is set for binary topics. `resumed` means deltas continue from before. `seq` is the
   * reply's position; on `terminal.output` it is the byte offset the following bytes start at.
   */
  snapshot(value: unknown, info: { channel?: number; resumed: boolean; seq?: number }): void;
  delta?(value: unknown): void;
  binary?(payload: Uint8Array): void;
  /** The topic ended (`closed`), the subscribe was refused, or the client closed. The sub is gone. */
  closed?(error: DaemonRpcError): void;
  /**
   * The socket dropped while connected. The sub stays registered: it is resent (resuming from its
   * last seq) after the next welcome, so a snapshot follows unless `stalled` comes first.
   */
  interrupted?(error: DaemonConnectionError): void;
  /**
   * The connection stopped reconnecting (auth failure, version mismatch, reconnect off), so
   * no snapshot is coming. The sub stays registered and resumes if the connection comes back.
   */
  stalled?(error: Error): void;
}

export interface SubOptions {
  host?: string;
  /**
   * Resume with `from` after a reconnect. Off for `agent.timeline`, which resumes with
   * `since_rev` in its params instead. A binary topic's seq is a byte offset (`terminal.output`):
   * each payload advances it by its length.
   */
  resume?: boolean;
  /** Resume from this seq on the first subscribe, as after a reconnect. */
  from?: number;
}

/** Subscribe params, or a function read each time the subscription is (re)sent. */
export type SubParams = unknown | (() => unknown);

export interface SubHandle {
  close(): void;
}

interface SubRecord {
  topic: string;
  params: SubParams;
  opts: SubOptions;
  handlers: SubHandlers;
  wireId: number | null;
  lastSeq: number | null;
  channel: number | null;
  closed: boolean;
}

interface Waiter {
  resolve(): void;
  reject(e: unknown): void;
}

interface PendingCall {
  resolve(value: unknown): void;
  reject(error: unknown): void;
  event?(event: string, data: unknown): void;
}

const DEFAULT_CALL_TIMEOUT_MS = 60_000;
const LIVENESS_INTERVAL_MS = 10_000;
const LIVENESS_TIMEOUT_MS = 15_000;
/** The daemon closes a connection whose token was revoked with this code. */
const TOKEN_REVOKED_CLOSE = 4003;
/**
 * The relay tunnel's endpoint security failed (TS `PROTECTED_HANDSHAKE_FAILED_CLOSE_CODE`). Another
 * attempt meets the same key, so it stops here until the user or the app asks again.
 */
export const ENDPOINT_SECURITY_CLOSE = 4002;
/** The daemon evicted this session. Nothing is revoked, so the device may sign in again. */
const SESSION_EVICTED_CLOSE = 4401;
const utf8 = new TextDecoder();
const FAILOVER_AFTER_ATTEMPTS = 3;
const RETURN_PROBE_MS = 30_000;
/** How long a switch back to the entry host waits for in-flight calls before trying later. */
const RETURN_DRAIN_MS = 15_000;

/** A member address (`host:port`, `ws://host:port`, `ws://host:port/ws`) as a socket URL. */
export function memberUrl(address: string): string {
  const a = address.trim().replace(/\/+$/, "");
  const base = /^wss?:\/\//.test(a) ? a : `ws://${a}`;
  return base.endsWith("/ws") ? base : `${base}/ws`;
}

function rpcError(e: ApiErrorBody): DaemonRpcError {
  return new DaemonRpcError(e.code, e.message, e.data);
}

const INVITE_REFUSALS = new Set([
  "invalid_invite",
  "invite_expired",
  "invite_used",
  "account_revoked",
  "invalid_credential",
  "update_required",
]);

/** The reason a hello error names for a refused invitation, if it is one. */
function inviteRefusalReason(err: ApiErrorBody): string | undefined {
  const reason = (err.data as { reason?: unknown } | undefined)?.reason;
  return typeof reason === "string" && INVITE_REFUSALS.has(reason) ? reason : undefined;
}

function closedError(): DaemonRpcError {
  return new DaemonRpcError("closed", "Daemon client closed");
}

export class Connection {
  private transport: DaemonTransport | null = null;
  private detach: (() => void)[] = [];
  private state: ConnectionState = { status: "idle" };
  private readonly stateListeners = new Set<(s: ConnectionState) => void>();
  private readonly welcomeListeners = new Set<(w: Welcome) => void>();
  private nextId = 1;
  private readonly calls = new Map<number, PendingCall>();
  private readonly subs = new Set<SubRecord>();
  private readonly subsByWireId = new Map<number, SubRecord>();
  private readonly subsByChannel = new Map<number, SubRecord>();
  /** Per-channel decoders when this socket negotiated deflate, else null. */
  private inflaters: ChannelInflaters | null = null;
  /** `connect()` callers: settled by the next attempt, like the old client. */
  private connectWaiters: Waiter[] = [];
  /** Calls waiting for a connection: they wait through retries until their timeout or abort. */
  private readonly callWaiters = new Set<Waiter>();
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private attempt = 0;
  private shouldReconnect: boolean;
  private livenessTimer: ReturnType<typeof setTimeout> | null = null;
  /** URL of the current or last attempt: the configured one, or a member's while failed over. */
  private url: string;
  /** Host id behind the configured URL, from its last welcome. */
  private entryHost: string | null = null;
  /** Other members' socket URLs, from the last `host.list`. */
  private members: string[] = [];
  private returnTimer: ReturnType<typeof setTimeout> | null = null;
  private returnProbe: DaemonTransport | null = null;
  /** Set while a switch back waits for in-flight calls to settle. */
  private returnDrain: { timer: ReturnType<typeof setTimeout>; done: () => void } | null = null;
  /** Round trip of the last successful liveness probe or latency measurement. */
  lastRttMs: number | null = null;
  welcome: Welcome | null = null;
  lastError: string | null = null;
  authFailure: DaemonAuthenticationError | null = null;
  /** The last `credential()` result, when it gave one. */
  private credentialToken: string | undefined;
  /** `credential()` tokens the daemon refused; never sent again (TS `rejectedLocalCredentials`). */
  private readonly rejectedCredentials = new Set<string>();
  /** Set after a refused credential, so the retry sends `token`; cleared by a welcome. */
  private credentialSkipped = false;
  /** Bumped by every attempt, so a credential that resolves late does not open a stale one. */
  private openSeq = 0;
  /** The invitation the hello still redeems; cleared by the first welcome. */
  private pendingInvite: string | undefined;
  /** Hosts `acceptServerId` said yes to. */
  private readonly acceptedHosts = new Set<string>();

  constructor(private readonly opts: ConnectionOptions) {
    this.shouldReconnect = opts.reconnect?.enabled !== false;
    this.url = opts.url;
    this.pendingInvite = opts.invite;
  }

  /** Socket URLs of the other cluster members this connection can fail over to. */
  get failoverUrls(): readonly string[] {
    return this.members;
  }

  /** Connected to a member other than the entry host. */
  private onFallback(): boolean {
    return this.url !== this.opts.url && this.entryHost !== null;
  }

  /** Messages without `host` mean the entry host, also while on a fallback member. */
  private routeHost(host: string | undefined): string | undefined {
    if (host) return host;
    return this.onFallback() ? (this.entryHost ?? undefined) : undefined;
  }

  /** `host` for a call that must reach the host on the other end of this socket. */
  private socketHost(): string | undefined {
    return this.onFallback() ? this.welcome?.host : undefined;
  }

  private failover(): ConnectionOptions["failover"] {
    return this.opts.relayed ? false : this.opts.failover;
  }

  /** The entry URL first; after `afterAttempts` failures, rotate through the members. */
  private pickUrl(): string {
    const f = this.failover();
    if (f === false || this.members.length === 0) return this.opts.url;
    const after = Math.max(1, f?.afterAttempts ?? FAILOVER_AFTER_ATTEMPTS);
    if (this.attempt <= after) return this.opts.url;
    const ring = [...this.members, this.opts.url];
    return ring[(this.attempt - after - 1) % ring.length];
  }

  getState(): ConnectionState {
    return this.state;
  }

  onState(listener: (s: ConnectionState) => void): () => void {
    this.stateListeners.add(listener);
    return () => this.stateListeners.delete(listener);
  }

  onWelcome(listener: (w: Welcome) => void): () => void {
    this.welcomeListeners.add(listener);
    return () => this.welcomeListeners.delete(listener);
  }

  /** The token for later attempts. The socket already admitted stays open. */
  setToken(token: string | undefined): void {
    this.opts.token = token;
  }

  setReconnect(enabled: boolean): void {
    this.shouldReconnect = enabled;
  }

  private setState(s: ConnectionState): void {
    this.state = s;
    for (const l of Array.from(this.stateListeners)) l(s);
  }

  /** Resolves on welcome. Rejects on an auth failure or when the first attempt fails. */
  connect(): Promise<void> {
    if (this.state.status === "disposed")
      return Promise.reject(new Error("Daemon client is disposed"));
    if (this.state.status === "connected") return Promise.resolve();
    const p = new Promise<void>((resolve, reject) => this.connectWaiters.push({ resolve, reject }));
    if (this.state.status !== "connecting") {
      this.credentialSkipped = false;
      this.open();
    }
    return p;
  }

  /**
   * Why nothing more will arrive: the client closed, or it is disconnected with no
   * reconnect coming. `null` while connected, connecting or retrying.
   */
  deadError(): Error | null {
    if (this.state.status === "disposed") return new Error("Daemon client is disposed");
    if (this.state.status !== "disconnected" || this.shouldReconnect || this.reconnectTimer)
      return null;
    return this.authFailure ?? new DaemonConnectionError(this.lastError ?? "Connection closed");
  }

  /**
   * Wait for the connection, opening it if idle. Used by calls made while reconnecting:
   * a failed attempt does not fail them, only their timeout, their abort signal, or the
   * end of reconnecting (auth failure, version mismatch, close).
   */
  private whenConnected(timeoutMs: number, signal?: AbortSignal): Promise<void> {
    if (this.state.status === "connected") return Promise.resolve();
    const dead = this.deadError();
    if (dead) return Promise.reject(dead);
    return new Promise<void>((resolve, reject) => {
      const done = () => {
        clearTimeout(timer);
        signal?.removeEventListener("abort", onAbort);
        this.callWaiters.delete(waiter);
      };
      const waiter: Waiter = {
        resolve: () => {
          done();
          resolve();
        },
        reject: (e: unknown) => {
          done();
          reject(e);
        },
      };
      const timer = setTimeout(() => {
        waiter.reject(new DaemonConnectionError("Transport not connected"));
      }, timeoutMs);
      const onAbort = () => waiter.reject(signal?.reason ?? new Error("aborted"));
      signal?.addEventListener("abort", onAbort, { once: true });
      this.callWaiters.add(waiter);
      if (this.state.status === "idle") this.open();
    });
  }

  private tokenInHeaderOnly(): boolean {
    if (this.opts.relayed) return true;
    if (this.opts.tokenIn) return this.opts.tokenIn === "header";
    if ((this.opts.transportFactory as { headerAuth?: boolean }).headerAuth === true) return true;
    // React Native's WebSocket takes headers; a browser's cannot.
    const nav = (globalThis as { navigator?: { product?: string } }).navigator;
    return nav?.product === "ReactNative";
  }

  private request(target: string): { url: string; headers: Record<string, string> } {
    const url = new URL(target);
    const headers: Record<string, string> = {};
    const token = this.token();
    if (token) {
      headers.Authorization = `Bearer ${token}`;
      // Browsers cannot set WebSocket headers, so they need `?token=`. Elsewhere the
      // header alone keeps the token out of proxy and access logs.
      if (!this.tokenInHeaderOnly()) url.searchParams.set("token", token);
    }
    return { url: url.toString(), headers };
  }

  private hello(options: { identify?: boolean } = {}): string {
    const identity = this.opts.identity ?? {};
    const kind = deviceKindOf(identity);
    const info = identity.clientInfo || kind ? { ...identity.clientInfo, kind } : undefined;
    const token = this.token();
    const redeem = this.pendingInvite && token ? { invite: this.pendingInvite, token } : {};
    return JSON.stringify({
      hello: {
        protocol: PROTOCOL_VERSION,
        codecs: this.offeredCodecNames(),
        client: this.opts.clientName ?? "app",
        client_id: identity.clientId,
        client_type: identity.clientType,
        app_version: identity.appVersion,
        client_info: info,
        ...redeem,
        ...(options.identify ? { identify: true } : {}),
      },
    });
  }

  /**
   * The codec names the hello offers. The daemon accepts only names, and a non-string entry
   * makes it refuse the hello, so entries that are not strings are dropped. An app passes its
   * native codec objects here; with none left, the default applies. Compression costs CPU and
   * saves no bandwidth on loopback or a Unix socket, so the default offers none there.
   */
  private offeredCodecNames(): string[] {
    const configured = this.opts.frameCodecs;
    const names = configured?.filter((c): c is string => typeof c === "string") ?? [];
    if (configured && (configured.length === 0 || names.length > 0)) return names;
    return isLocalDaemonUrl(this.url) && !this.opts.relayed ? [] : offeredCodecs();
  }

  private token(): string | undefined {
    return this.credentialToken ?? this.opts.token;
  }

  private open(): void {
    this.attempt += 1;
    this.setState({ status: "connecting", attempt: this.attempt });
    const seq = ++this.openSeq;
    const credential = this.opts.credential;
    if (!credential || this.credentialSkipped) {
      this.openSocket();
      return;
    }
    void this.openWithCredential(seq, credential);
  }

  private async openWithCredential(
    seq: number,
    credential: NonNullable<ConnectionOptions["credential"]>,
  ): Promise<void> {
    let token: string | undefined;
    try {
      token = (await credential()) || undefined;
    } catch {
      token = undefined;
    }
    if (seq !== this.openSeq || this.state.status !== "connecting") return;
    this.credentialToken = token && this.rejectedCredentials.has(token) ? undefined : token;
    this.openSocket();
  }

  private openSocket(): void {
    this.url = this.pickUrl();
    let transport: DaemonTransport;
    try {
      transport = this.opts.transportFactory(this.request(this.url));
    } catch (e) {
      this.handleClose(e instanceof Error ? e.message : String(e));
      return;
    }
    this.transport = transport;
    let welcomed = false;
    // Only an invite is spent by the hello, so only then is a round trip worth it.
    let identifying = Boolean(this.opts.acceptServerId && this.pendingInvite);
    const timeout = setTimeout(() => {
      if (!welcomed && this.transport === transport) {
        transport.close(1000, "connect timeout");
        this.handleClose("Connection timed out");
      }
    }, this.opts.connectTimeoutMs ?? 15_000);
    this.detach = [
      transport.onOpen(() => {
        transport.send(this.hello({ identify: identifying }));
      }),
      transport.onMessage((data, isBinary) => {
        if (this.transport !== transport) return;
        if (isBinary && data instanceof Uint8Array) {
          this.handleBinary(data);
          return;
        }
        let msg: ServerMsg;
        try {
          msg = JSON.parse(
            typeof data === "string" ? data : new TextDecoder().decode(data as Uint8Array),
          );
        } catch {
          return;
        }
        if (!welcomed) {
          if (msg.welcome) {
            welcomed = true;
            clearTimeout(timeout);
            const codec = msg.welcome.codec;
            const decoder = codec === undefined ? null : decoderFactoryFor(codec);
            if (codec !== undefined && !decoder) {
              this.failSocket(transport, `Daemon chose codec ${codec}, which was not offered`);
              return;
            }
            this.inflaters?.dispose();
            this.inflaters = decoder ? new ChannelInflaters(decoder) : null;
            this.handleWelcome(msg.welcome);
          } else if (msg.identity && identifying) {
            identifying = false;
            if (this.turnedDown(msg.identity.host)) clearTimeout(timeout);
            else transport.send(this.hello());
          } else if (msg.err) {
            clearTimeout(timeout);
            this.handleHelloError(msg.err);
          }
          return;
        }
        this.handleMessage(msg);
      }),
      transport.onClose((event) => {
        clearTimeout(timeout);
        if (this.transport !== transport) return;
        const reason =
          event &&
          typeof event === "object" &&
          "reason" in event &&
          (event as { reason?: string }).reason
            ? String((event as { reason: string }).reason)
            : "Connection closed";
        const code = (event as { code?: number } | undefined)?.code;
        // The answer to the next hello says whether access ended, so redial at once and leave the
        // close reason unreported. A redial closed before its welcome backs off, so none loops.
        if (code === SESSION_EVICTED_CLOSE && welcomed && this.shouldReconnect) {
          this.handleClose(undefined);
          return;
        }
        if (code === TOKEN_REVOKED_CLOSE) {
          // The token was revoked while connected: same as a rejected token, no retry.
          this.authFailure = new DaemonAuthenticationError("incorrect_password");
          this.shouldReconnect = false;
        }
        if (code === ENDPOINT_SECURITY_CLOSE && this.opts.relayed) {
          this.lastError = reason;
          this.shouldReconnect = false;
        }
        this.handleClose(reason);
      }),
      transport.onError((event) => {
        const message =
          event && typeof event === "object" && "message" in event
            ? String((event as { message: unknown }).message)
            : "WebSocket error";
        this.lastError = message;
      }),
    ];
  }

  /** Ends the attempt when `acceptServerId` says no to the daemon that answered. */
  private turnedDown(host: string): boolean {
    const accept = this.opts.acceptServerId;
    if (!accept || this.acceptedHosts.has(host)) return false;
    if (accept(host)) {
      this.acceptedHosts.add(host);
      return false;
    }
    const message = "Daemon not accepted";
    this.shouldReconnect = false;
    this.lastError = message;
    this.failWaiters(new DaemonConnectionError(message, "DAEMON_IDENTITY_MISMATCH"), true);
    this.transport?.close(1000, message);
    this.handleClose(message);
    return true;
  }

  private handleWelcome(welcome: Welcome): void {
    // COMPAT(helloIdentify): added 2026-12-23, remove after 2027-06-23. A daemon from before
    // `hello.identify` is first named here, with the invite already redeemed. Keep the
    // `turnedDown` call: a hello without an invite is always answered here.
    if (this.turnedDown(welcome.host)) {
      if (this.pendingInvite !== undefined) this.opts.onInviteSpentUnaccepted?.();
      return;
    }
    if (this.pendingInvite !== undefined) {
      this.pendingInvite = undefined;
      this.opts.onInviteConsumed?.();
    }
    const movedHost = this.welcome !== null && this.welcome.host !== welcome.host;
    this.welcome = welcome;
    if (this.url === this.opts.url) this.entryHost = welcome.host;
    this.attempt = 0;
    this.credentialSkipped = false;
    this.lastError = null;
    this.authFailure = null;
    this.setState({
      status: "connected",
      host: welcome.host,
      ...(this.entryHost ? { entryHost: this.entryHost } : {}),
    });
    this.lastRttMs = null;
    this.scheduleLiveness();
    if (welcome.cluster && this.failover() !== false) void this.learnMembers();
    if (this.onFallback()) this.scheduleReturnProbe();
    for (const l of Array.from(this.welcomeListeners)) l(welcome);
    // Resubscribe everything; topics with a seq resume where they left off. Another
    // member's seqs are not this one's, so a move between members starts over.
    for (const sub of this.subs) {
      if (movedHost) sub.lastSeq = null;
      this.sendSub(sub);
    }
    const waiters = [...this.connectWaiters, ...this.callWaiters];
    this.connectWaiters = [];
    for (const w of waiters) w.resolve();
  }

  /** Remember the other members' addresses for failover. Keeps the last list on failure. */
  private async learnMembers(): Promise<void> {
    const transport = this.transport;
    try {
      const hosts = await this.call<HostInfo[]>(
        "host.list",
        {},
        { timeoutMs: 10_000, host: this.socketHost() },
      );
      if (this.transport !== transport || !Array.isArray(hosts)) return;
      this.members = hosts
        .filter((h) => h.reachable && h.address && h.id !== this.entryHost)
        .map((h) => memberUrl(h.address as string));
    } catch {
      // A host without the cluster crate, or a slow answer: keep what we knew.
    }
  }

  private scheduleReturnProbe(): void {
    const f = this.failover();
    if (f === false || this.returnTimer || this.returnProbe || this.returnDrain) return;
    this.returnTimer = setTimeout(() => {
      this.returnTimer = null;
      this.probeEntry();
    }, f?.returnProbeMs ?? RETURN_PROBE_MS);
  }

  private stopReturnProbe(): void {
    if (this.returnTimer) clearTimeout(this.returnTimer);
    this.returnTimer = null;
    if (this.returnDrain) clearTimeout(this.returnDrain.timer);
    this.returnDrain = null;
    const probe = this.returnProbe;
    this.returnProbe = null;
    probe?.close(1000, "probe done");
  }

  /** Dial the entry host on the side; when it welcomes us, move the socket back to it. */
  private probeEntry(): void {
    if (!this.onFallback() || this.state.status !== "connected") return;
    let probe: DaemonTransport;
    try {
      probe = this.opts.transportFactory(this.request(this.opts.url));
    } catch {
      this.scheduleReturnProbe();
      return;
    }
    this.returnProbe = probe;
    const detach: (() => void)[] = [];
    const finish = (back: boolean) => {
      if (this.returnProbe !== probe) return;
      clearTimeout(timeout);
      for (const d of detach) d();
      this.returnProbe = null;
      probe.close(1000, "probe done");
      if (back) this.returnWhenIdle();
      else this.scheduleReturnProbe();
    };
    const timeout = setTimeout(() => finish(false), this.opts.connectTimeoutMs ?? 15_000);
    detach.push(
      probe.onOpen(() => probe.send(this.hello())),
      probe.onMessage((data, isBinary) => {
        if (isBinary) return;
        try {
          const msg = JSON.parse(
            typeof data === "string" ? data : new TextDecoder().decode(data as Uint8Array),
          ) as ServerMsg;
          finish(Boolean(msg.welcome));
        } catch {
          finish(false);
        }
      }),
      probe.onClose(() => finish(false)),
      probe.onError(() => finish(false)),
    );
  }

  /**
   * Switch back only with no call in flight, so a voluntary move drops none. Waits up
   * to RETURN_DRAIN_MS for calls to settle, then gives up until the next probe.
   */
  private returnWhenIdle(): void {
    if (this.calls.size === 0) {
      this.returnToEntry();
      return;
    }
    const timer = setTimeout(() => {
      this.returnDrain = null;
      this.scheduleReturnProbe();
    }, RETURN_DRAIN_MS);
    this.returnDrain = {
      timer,
      done: () => {
        clearTimeout(timer);
        this.returnDrain = null;
        this.returnToEntry();
      },
    };
  }

  /** Drop the fallback socket and reconnect to the entry host now. */
  private returnToEntry(): void {
    const transport = this.transport;
    if (!transport || this.state.status !== "connected" || !this.shouldReconnect) return;
    transport.close(1000, "returning to entry host");
    this.handleClose("Returning to entry host");
    if (this.reconnectTimer) clearTimeout(this.reconnectTimer);
    this.reconnectTimer = null;
    this.open();
  }

  private scheduleLiveness(): void {
    const opts = this.opts.liveness;
    if (opts === false || this.livenessTimer || this.state.status !== "connected") return;
    this.livenessTimer = setTimeout(() => {
      this.livenessTimer = null;
      void this.probeLiveness(opts?.timeoutMs ?? LIVENESS_TIMEOUT_MS);
    }, opts?.intervalMs ?? LIVENESS_INTERVAL_MS);
  }

  private stopLiveness(): void {
    if (this.livenessTimer) clearTimeout(this.livenessTimer);
    this.livenessTimer = null;
  }

  private async probeLiveness(timeoutMs: number): Promise<void> {
    const transport = this.transport;
    try {
      await this.measure(timeoutMs);
    } catch (e) {
      // Only a probe that got no answer means the socket is dead; a closed socket
      // already reconnects on its own.
      const timedOut = e instanceof DaemonConnectionError && e.code === "DAEMON_REQUEST_TIMEOUT";
      if (timedOut && transport && this.transport === transport) {
        transport.close(4000, "liveness timeout");
        this.handleClose("Liveness check timed out");
      } else if (transport && this.transport === transport) {
        // The daemon answered with an error: the socket is alive, keep probing.
        this.scheduleLiveness();
      }
      return;
    }
    this.scheduleLiveness();
  }

  /** Round trip of a `host.info` call, in ms. */
  async measure(timeoutMs: number): Promise<number> {
    const started = Date.now();
    await this.call("host.info", {}, { timeoutMs, host: this.socketHost() });
    this.lastRttMs = Date.now() - started;
    return this.lastRttMs;
  }

  private handleHelloError(err: ApiErrorBody): void {
    const inviteRefusal = inviteRefusalReason(err);
    if (!inviteRefusal && err.code === "unauthorized" && this.retryWithoutCredential()) return;
    if (err.code === "unauthorized") {
      // A refused invitation names the TS hello rejection reason (`invite_used`, ...).
      this.authFailure = new DaemonAuthenticationError(
        this.token() ? "incorrect_password" : "password_required",
        inviteRefusal
          ? normalizeHelloRejection({ reason: inviteRefusal, accepts: [], message: err.message })
          : undefined,
      );
      // Retrying with the same token cannot succeed.
      this.shouldReconnect = false;
      this.failWaiters(this.authFailure, true);
    } else {
      if (err.code === "version_mismatch") this.shouldReconnect = false;
      this.failWaiters(rpcError(err));
    }
    this.lastError = err.message;
    this.transport?.close(1000, err.message);
    this.handleClose(err.message);
  }

  /**
   * A refused `credential()` token (a stale local credential) falls back to the explicit `token`
   * once, as TS `tryFallbackFromRejectedLocalCredential` does; a second refusal is final.
   */
  private retryWithoutCredential(): boolean {
    const refused = this.credentialToken;
    if (!refused || !this.opts.token || this.credentialSkipped) {
      return false;
    }
    if (this.rejectedCredentials.size >= 8) this.rejectedCredentials.clear();
    this.rejectedCredentials.add(refused);
    this.lastError = null;
    this.credentialSkipped = true;
    this.credentialToken = undefined;
    const transport = this.transport;
    for (const d of this.detach) d();
    this.detach = [];
    this.transport = null;
    transport?.close(1000, "Retrying with password");
    // Keep the retry on the host that rejected the credential, even at the failover threshold.
    this.openSocket();
    return true;
  }

  /** Fail `connect()` callers, and waiting calls too when `calls` (no more retries). */
  private failWaiters(error: unknown, calls = false): void {
    const waiters = calls ? [...this.connectWaiters, ...this.callWaiters] : this.connectWaiters;
    this.connectWaiters = [];
    for (const w of waiters) w.reject(error);
  }

  /** Without a `reason` the drop is unreported and the redial skips the backoff. */
  private handleClose(reason: string | undefined): void {
    const wasConnected = this.state.status === "connected";
    this.stopLiveness();
    this.stopReturnProbe();
    for (const d of this.detach) d();
    this.detach = [];
    this.transport = null;
    if (this.state.status === "disposed") return;
    this.lastError = this.lastError ?? reason ?? null;
    const error = new DaemonConnectionError(reason ?? "Connection lost");
    for (const [, call] of this.calls) call.reject(error);
    this.calls.clear();
    this.subsByWireId.clear();
    this.subsByChannel.clear();
    this.inflaters?.dispose();
    this.inflaters = null;
    for (const sub of this.subs) {
      sub.wireId = null;
      sub.channel = null;
    }
    this.setState({ status: "disconnected", ...(reason === undefined ? {} : { reason }) });
    if (wasConnected) this.interruptSubs(error);
    // Like the old client, connect() fails on a failed attempt while reconnects go on.
    // Waiting calls fail only when no retry will come.
    this.failWaiters(this.authFailure ?? error, !this.shouldReconnect);
    if (reason === undefined) this.ensureOpen();
    else if (this.shouldReconnect) this.scheduleReconnect();
    else this.stallSubs();
  }

  /** The socket dropped: held subs keep their last value until the resubscribe answers. */
  private interruptSubs(error: DaemonConnectionError): void {
    for (const sub of Array.from(this.subs)) if (!sub.closed) sub.handlers.interrupted?.(error);
  }

  /** No reconnect is coming: tell held subs their snapshot will not arrive. */
  private stallSubs(): void {
    const error = this.deadError();
    if (!error) return;
    for (const sub of Array.from(this.subs)) if (!sub.closed) sub.handlers.stalled?.(error);
  }

  private scheduleReconnect(): void {
    if (this.reconnectTimer) return;
    const base = this.opts.reconnect?.baseDelayMs ?? 500;
    const max = this.opts.reconnect?.maxDelayMs ?? 15_000;
    const delay = Math.min(max, base * 2 ** Math.min(this.attempt, 8));
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      if (this.state.status === "disconnected") this.open();
    }, delay);
  }

  /** Redial without a timer, unless a listener closed or reopened the connection meanwhile. */
  private ensureOpen(): void {
    if (this.shouldReconnect && this.state.status === "disconnected" && !this.reconnectTimer) {
      this.open();
    }
  }

  /** Reconnect now if waiting for a backoff timer. */
  ensureConnected(): void {
    if (this.state.status === "disposed") return;
    this.shouldReconnect = true;
    if (this.state.status === "connected" || this.state.status === "connecting") return;
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.open();
  }

  close(): void {
    if (this.state.status === "disposed") return;
    this.shouldReconnect = false;
    this.stopLiveness();
    this.stopReturnProbe();
    if (this.reconnectTimer) clearTimeout(this.reconnectTimer);
    this.reconnectTimer = null;
    const transport = this.transport;
    for (const d of this.detach) d();
    this.detach = [];
    this.transport = null;
    transport?.close(1000, "client closed");
    for (const [, call] of this.calls)
      call.reject(new DaemonConnectionError("Daemon client closed"));
    this.calls.clear();
    const subs = Array.from(this.subs);
    for (const sub of subs) sub.closed = true;
    this.subs.clear();
    this.subsByWireId.clear();
    this.subsByChannel.clear();
    this.inflaters?.dispose();
    this.inflaters = null;
    this.failWaiters(new Error("Daemon client closed"), true);
    this.setState({ status: "disposed" });
    // After `disposed`, so holders see the state and do not reopen.
    for (const sub of subs) sub.handlers.closed?.(closedError());
  }

  private send(msg: Record<string, unknown>): void {
    if (!this.transport || this.state.status !== "connected") {
      throw new DaemonConnectionError("Transport not connected");
    }
    void this.transport.send(JSON.stringify(msg));
  }

  async call<T = unknown>(
    method: string,
    params: unknown = {},
    opts: CallOptions = {},
  ): Promise<T> {
    const total = opts.timeoutMs ?? DEFAULT_CALL_TIMEOUT_MS;
    opts.signal?.throwIfAborted();
    const started = Date.now();
    await this.whenConnected(total, opts.signal);
    opts.signal?.throwIfAborted();
    // One deadline covers waiting for the connection and the call itself.
    const timeoutMs = Math.max(1, total - (Date.now() - started));
    const id = this.nextId++;
    return new Promise<T>((resolve, reject) => {
      const cleanup = () => {
        clearTimeout(timer);
        opts.signal?.removeEventListener("abort", onAbort);
        this.calls.delete(id);
        // Deferred, so the caller sees its result before the socket moves.
        if (this.calls.size === 0 && this.returnDrain) queueMicrotask(() => this.drained());
      };
      const timer = setTimeout(() => {
        cleanup();
        this.trySend({ cancel: id });
        reject(
          new DaemonConnectionError(
            `${method} timed out after ${total}ms`,
            "DAEMON_REQUEST_TIMEOUT",
          ),
        );
      }, timeoutMs);
      const onAbort = () => {
        cleanup();
        this.trySend({ cancel: id });
        reject(opts.signal?.reason ?? new Error("aborted"));
      };
      opts.signal?.addEventListener("abort", onAbort, { once: true });
      this.calls.set(id, {
        resolve: (v) => {
          cleanup();
          resolve(v as T);
        },
        reject: (e) => {
          cleanup();
          reject(e);
        },
        event: opts.onEvent,
      });
      const host = this.routeHost(opts.host);
      try {
        this.send({
          id,
          call: method,
          params,
          ...(host ? { host } : {}),
          ...(opts.op ? { op: opts.op } : {}),
        });
      } catch (e) {
        cleanup();
        reject(e);
      }
    });
  }

  private drained(): void {
    if (this.calls.size === 0) this.returnDrain?.done();
  }

  private trySend(msg: Record<string, unknown>): void {
    try {
      this.send(msg);
    } catch {
      // The connection is gone, which ends the call or subscription anyway.
    }
  }

  subscribe(
    topic: string,
    params: SubParams,
    handlers: SubHandlers,
    opts: SubOptions = {},
  ): SubHandle {
    if (this.state.status === "disposed") {
      // Async, so the caller has the handle before `closed` runs.
      queueMicrotask(() => handlers.closed?.(closedError()));
      return { close: () => {} };
    }
    const sub: SubRecord = {
      topic,
      params,
      opts,
      handlers,
      wireId: null,
      lastSeq: opts.from ?? null,
      channel: null,
      closed: false,
    };
    this.subs.add(sub);
    if (this.state.status === "connected") this.sendSub(sub);
    else if (this.state.status === "idle") this.open();
    else {
      const dead = this.deadError();
      if (dead) queueMicrotask(() => !sub.closed && handlers.stalled?.(dead));
    }
    return {
      close: () => {
        if (sub.closed) return;
        sub.closed = true;
        this.subs.delete(sub);
        if (sub.wireId !== null) {
          this.subsByWireId.delete(sub.wireId);
          this.trySend({ unsub: sub.wireId });
        }
        if (sub.channel !== null) this.unmapChannel(sub.channel);
      },
    };
  }

  private sendSub(sub: SubRecord): void {
    const id = this.nextId++;
    if (sub.wireId !== null) this.subsByWireId.delete(sub.wireId);
    sub.wireId = id;
    this.subsByWireId.set(id, sub);
    const from = sub.opts.resume !== false && sub.lastSeq !== null ? sub.lastSeq : undefined;
    // Discovery must describe paths from the current socket. Routing it back to an
    // offline entry would also freeze reachability for every other destination.
    const host =
      sub.topic === "hosts" && !sub.opts.host ? this.socketHost() : this.routeHost(sub.opts.host);
    this.trySend({
      id,
      sub: sub.topic,
      params: typeof sub.params === "function" ? (sub.params as () => unknown)() : sub.params,
      ...(from !== undefined ? { from } : {}),
      ...(host ? { host } : {}),
    });
  }

  /** Send bytes on an upload channel the daemon allocated (dictation). */
  upload(channel: number, payload: Uint8Array, end: boolean): void {
    if (!this.transport || this.state.status !== "connected") {
      throw new DaemonConnectionError("Transport not connected");
    }
    void this.transport.send(encodeFrame(end ? FRAME_END : 0, channel, payload));
  }

  private handleBinary(data: Uint8Array): void {
    const transport = this.transport;
    const frame = decodeFrame(data);
    if (!frame || !transport) return;
    const control = frame.channel === CONTROL_CHANNEL;
    const sub = control ? undefined : this.subsByChannel.get(frame.channel);
    // Frames for a channel nobody holds are stale; skip them before they open a decoder.
    if (!control && !sub) return;
    let payload = frame.payload;
    if (frame.flags & FRAME_COMPRESSED) {
      if (!this.inflaters) {
        this.failSocket(transport, "Compressed frame without a negotiated codec");
        return;
      }
      try {
        payload = this.inflaters.decode(frame.channel, payload);
      } catch (e) {
        // A broken stream cannot recover; a new socket starts fresh decoders.
        this.failSocket(transport, `Undecodable frame: ${e instanceof Error ? e.message : e}`);
        return;
      }
    }
    if (!control) {
      if (sub && sub.lastSeq !== null) sub.lastSeq += payload.length;
      sub?.handlers.binary?.(payload);
      return;
    }
    let msg: ServerMsg;
    try {
      msg = JSON.parse(utf8.decode(payload));
    } catch {
      return;
    }
    this.handleMessage(msg);
  }

  /** Drop a socket the daemon broke the protocol on; the usual reconnect follows. */
  private failSocket(transport: DaemonTransport, reason: string): void {
    if (this.transport !== transport) return;
    this.lastError = reason;
    transport.close(4000, reason);
    this.handleClose(reason);
  }

  private handleMessage(msg: ServerMsg): void {
    if (msg.id !== undefined) {
      const call = this.calls.get(msg.id);
      if (call) {
        this.answerCall(call, msg);
        return;
      }
      const sub = this.subsByWireId.get(msg.id);
      if (!sub) return;
      if (msg.err) {
        this.dropSub(sub);
        sub.handlers.closed?.(rpcError(msg.err));
        return;
      }
      const resumed = msg.snapshot === undefined && sub.lastSeq !== null;
      // Snapshots establish a new baseline. A fresh snapshot may move the cursor backwards after
      // the log resets, or for a locally sequenced topic that does not resume from `from`.
      if (msg.seq !== undefined) sub.lastSeq = msg.seq;
      if (msg.channel !== undefined) {
        sub.channel = msg.channel;
        this.subsByChannel.set(msg.channel, sub);
        // The daemon starts a fresh stream on a channel it hands to a new subscription.
        this.inflaters?.reset(msg.channel);
      }
      sub.handlers.snapshot(msg.snapshot, { channel: msg.channel, resumed, seq: msg.seq });
      return;
    }
    if (msg.sub !== undefined) {
      const sub = this.subsByWireId.get(msg.sub);
      if (!sub) return;
      if (msg.resync) {
        // The daemon dropped deltas we needed: start over with a fresh snapshot.
        this.restartSub(sub);
        return;
      }
      if (msg.closed) {
        this.dropSub(sub);
        sub.handlers.closed?.(rpcError(msg.closed));
        return;
      }
      this.handleDelta(sub, msg);
    }
  }

  private handleDelta(sub: SubRecord, msg: ServerMsg): void {
    // Timeline revisions can share a sequence number. Binary subscriptions count bytes.
    const { seq, delta } = msg;
    if (
      seq !== undefined &&
      sub.channel === null &&
      sub.topic !== "agent.timeline" &&
      sub.lastSeq !== null &&
      seq <= sub.lastSeq
    ) {
      // Drop exact duplicates. A delayed delta may contain a change we missed.
      if (seq < sub.lastSeq) this.restartSub(sub);
      return;
    }
    if (seq !== undefined) sub.lastSeq = seq;
    sub.handlers.delta?.(delta);
  }

  private restartSub(sub: SubRecord): void {
    const oldWireId = sub.wireId;
    sub.lastSeq = null;
    if (sub.channel !== null) this.unmapChannel(sub.channel);
    sub.channel = null;
    if (oldWireId !== null) this.trySend({ unsub: oldWireId });
    this.sendSub(sub);
  }

  /** An event streamed on the call, or its answer. */
  private answerCall(call: PendingCall, msg: ServerMsg): void {
    if (msg.event !== undefined) call.event?.(msg.event, msg.data);
    else if (msg.err) call.reject(rpcError(msg.err));
    else call.resolve(msg.ok ?? null);
  }

  private dropSub(sub: SubRecord): void {
    sub.closed = true;
    this.subs.delete(sub);
    if (sub.wireId !== null) this.subsByWireId.delete(sub.wireId);
    if (sub.channel !== null) this.unmapChannel(sub.channel);
  }

  private unmapChannel(channel: number): void {
    this.subsByChannel.delete(channel);
    this.inflaters?.reset(channel);
  }
}
