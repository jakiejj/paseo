// What the subscription store needs from one host's connection (DESIGN.md D1: calls and
// subscriptions). The connection owns reconnects and resumes each subscription with its last
// `seq`; it reports a resumed answer as `resumed`, so the store keeps its state and applies the
// deltas that follow.

export interface TopicSnapshotInfo {
  /** The daemon resumed from the subscription's last `seq`: no snapshot, deltas continue. */
  resumed: boolean;
  /** The reply's position; on `terminal.output` the byte offset the following bytes start at. */
  seq?: number;
}

export interface TopicHandlers {
  snapshot(value: unknown, info: TopicSnapshotInfo): void;
  delta(value: unknown): void;
  /** Raw bytes of a binary topic (`terminal.output`); each advances the subscription's seq. */
  binary?(payload: Uint8Array): void;
  /** The daemon ended the subscription or refused it. The store reopens it with backoff. */
  closed(error: Error): void;
  /**
   * The connection dropped. The subscription stays registered and the connection resubscribes
   * after it reconnects, so a snapshot (or a resume) follows.
   */
  interrupted?(error: Error): void;
  /**
   * No snapshot is coming: the connection stopped reconnecting (auth failure, version mismatch)
   * or was disposed. The store keeps the subscription and does not reopen it; a new source for
   * the host, or the connection coming back, starts it again.
   */
  stalled?(error: Error): void;
}

export interface TopicHandle {
  close(): void;
}

export interface TopicSubscribeOptions {
  /** Resume from this seq (a byte offset on `terminal.output`) instead of taking a snapshot. */
  from?: number;
  /**
   * `false`: never resume with `from` after a reconnect; the params (a function, read on every
   * send) carry the resume point instead, as `agent.timeline`'s `since_rev` does.
   */
  resume?: boolean;
}

export interface TopicSource {
  subscribe(
    topic: string,
    params: unknown,
    handlers: TopicHandlers,
    options?: TopicSubscribeOptions,
  ): TopicHandle;
  /** `timeoutMs` replaces the connection's default call timeout (`project.clone` runs long). */
  call(method: string, params: unknown, options?: TopicCallOptions): Promise<unknown>;
  /**
   * `listener(method, params)` after each call on this connection succeeds, the app's own and the
   * adapter's: state read with calls (an agent's session options) refetches after a change.
   */
  onCalled?(listener: (method: string, params: unknown) => void): () => void;
  /**
   * `listener()` each time the connection (re)connects. Subscriptions waiting out a reopen
   * backoff reopen then, so an error from the outage does not outlast it.
   */
  onConnected?(listener: () => void): () => void;
  /**
   * The name the daemon knows this client by (the token's name): the author name it records on
   * this client's posts, checkpoints and prompts. Null before the connection's first welcome.
   */
  callerName?(): string | null;
}

export interface TopicCallOptions {
  timeoutMs?: number;
}

interface RustTopicSourceProvider {
  rustTopicSource(): TopicSource;
}

function providesTopicSource(client: object): client is RustTopicSourceProvider {
  return typeof Reflect.get(client, "rustTopicSource") === "function";
}

/**
 * The Rust daemon connection behind `client`, or null for the TypeScript daemon's client. The Rust
 * adapter (rust/app-adapter) stands in for @getpaseo/client in Rust builds and exposes it by name.
 */
export function getTopicSource(client: object): TopicSource | null {
  return providesTopicSource(client) ? client.rustTopicSource() : null;
}
