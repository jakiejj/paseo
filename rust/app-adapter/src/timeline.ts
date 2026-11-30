// Projects the Rust `agent.timeline` collection (items upserted by id, text
// items growing in place) onto the old app's timeline stream: rows with a
// contiguous seq per epoch, where text rows are appended suffixes. The app
// reducer (packages/app/src/timeline/session-stream-reducers.ts) appends
// assistant/user/reasoning chunks and treats a seq jump as a gap, so the
// projector must only ever emit new suffixes with seq = last + 1.

import type { AgentPermissionRequest, AgentTimelineItem } from "@getpaseo/protocol/agent-types";
import type { Connection, SubHandle } from "./connection";
import { DaemonConnectionError } from "./errors";
import {
  iso,
  pickPermissionOption,
  toPermissionRequest,
  toTodoItem,
  toToolCallItem,
  turnEndEvent,
} from "./map";
import { reopenDelay } from "./mirror";
import type {
  CollectionDelta,
  PermissionOption,
  TimelineAppend,
  TimelineItem,
  TimelinePage,
} from "./wire";

export interface TimelineRow {
  seq: number;
  /** Rust item id; consecutive rows of one item merge into one fetched entry. */
  itemId: string;
  item: AgentTimelineItem;
  timestamp: string;
}

/** An old `agent_stream` payload, minus the subscription id. */
export interface StreamMessage {
  type: "agent_stream";
  payload: {
    agentId: string;
    event: Record<string, unknown> & { type: string };
    timestamp: string;
    seq?: number;
    epoch?: string;
  };
}

export interface PendingPermission {
  request: AgentPermissionRequest;
  options: PermissionOption[];
}

export interface ProjectorEvents {
  stream(message: StreamMessage): void;
  /** A permission item was raised or answered; the pending list (`agent.permissions`) changed. */
  permissionChanged(agentId: string): void;
  /**
   * Nobody held the projector for `IDLE_EVICT_MS`. The owner may drop it; a later open
   * starts a new epoch, which the app treats as a stale cursor and refetches.
   */
  idle?(agentId: string): void;
}

/** How long an unheld projector keeps its rows, so a fetch followed by an observe shares an epoch. */
export const IDLE_EVICT_MS = 5 * 60_000;

/** Items per `agent.timeline.page` call: the first load and each older page. */
const PAGE_LIMIT = 200;
/**
 * The seq of the first loaded row. Older pages are prepended below it, so seqs
 * stay contiguous without renumbering what the app already holds.
 */
const FIRST_SEQ = 1_000_000_000;

interface Emitted {
  textLength: number;
  /** For text items: the text emitted so far, to tell growth from a rewrite. */
  text?: string;
  json: string;
  /** Local time the item was first applied; text rows are stamped by elapsed time since. */
  seenAt?: number;
}

function randomEpoch(): string {
  return `rs-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

export class TimelineProjector {
  /** Fixed for the life of this client: the Rust daemon never rewrites history. */
  readonly epoch = randomEpoch();
  readonly rows: TimelineRow[] = [];
  readonly pending = new Map<string, PendingPermission>();
  private readonly emitted = new Map<string, Emitted>();
  /** The latest version of every item, so `append` deltas have text to extend. */
  private readonly items = new Map<string, TimelineItem>();
  private refs = 0;
  private sub: SubHandle | null = null;
  /** Set while the first page loads or the topic subscription is open. */
  private opening: object | null = null;
  private synced = false;
  /** The seq of `rows[0]`. */
  private baseSeq = FIRST_SEQ;
  /** Whether the first page was loaded; later opens resume with `since_rev`. */
  private seeded = false;
  private maxRev = 0;
  /** `index` of the oldest loaded item, for the next `before` page. */
  private oldestIndex: number | null = null;
  private hasMoreBefore = false;
  /** Rows collected while applying an older page; nothing is emitted. */
  private collecting: TimelineRow[] | null = null;
  private waiters: { resolve(): void; reject(e: unknown): void }[] = [];
  private reopenTimer: ReturnType<typeof setTimeout> | null = null;
  /** Failed opens since the last snapshot, for the reopen backoff. */
  private failures = 0;
  private idleTimer: ReturnType<typeof setTimeout> | null = null;
  lastUserMessageAt: number | null = null;
  /**
   * The prompt time of the turn in progress: the first user message since the last
   * `turn_end`. A later user message in the same turn (a steer, or a provider echoing the
   * prompt once it starts replying) does not move it.
   */
  turnStartedAt: number | null = null;

  constructor(
    readonly agentId: string,
    private readonly conn: Connection,
    private readonly host: string | undefined,
    private readonly provider: () => string,
    private readonly events: ProjectorEvents,
  ) {}

  get nextSeq(): number {
    return this.baseSeq + this.rows.length;
  }

  /** The agent left its turn; the next user message starts a new one. */
  endTurn(): void {
    this.turnStartedAt = null;
  }

  /** Keep the topic subscription open. Returns the release function. */
  acquire(): () => void {
    this.refs += 1;
    if (this.idleTimer) clearTimeout(this.idleTimer);
    this.idleTimer = null;
    if (!this.opening && !this.reopenTimer) this.open();
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.refs -= 1;
      if (this.refs === 0) {
        this.sub?.close();
        this.sub = null;
        this.opening = null;
        this.failures = 0;
        if (this.reopenTimer) clearTimeout(this.reopenTimer);
        this.reopenTimer = null;
        // Nobody holds the timeline, so no snapshot is coming for these.
        this.rejectWaiters(new DaemonConnectionError(`agent ${this.agentId} timeline released`));
        this.idleTimer = setTimeout(() => {
          this.idleTimer = null;
          if (this.refs === 0) this.events.idle?.(this.agentId);
        }, IDLE_EVICT_MS);
      }
    };
  }

  /** Whether anything holds the topic open. */
  get held(): boolean {
    return this.refs > 0;
  }

  /** Reopen after a failed page load or a `closed` topic, while the timeline is still held. */
  private scheduleReopen(): void {
    // A closed client never answers a reopen.
    if (this.reopenTimer || this.refs === 0 || this.conn.getState().status === "disposed") return;
    const delay = reopenDelay(this.failures);
    this.failures += 1;
    this.reopenTimer = setTimeout(() => {
      this.reopenTimer = null;
      if (this.refs > 0 && !this.opening) this.open();
    }, delay);
  }

  /** Resolves once the current subscription delivered its snapshot. */
  whenSynced(): Promise<void> {
    if (this.synced) return Promise.resolve();
    const dead = this.conn.deadError();
    if (dead) return Promise.reject(dead);
    return new Promise((resolve, reject) => this.waiters.push({ resolve, reject }));
  }

  /** The client closed: stop every timer and fail waiters. */
  dispose(): void {
    this.refs = 0;
    this.sub?.close();
    this.sub = null;
    this.opening = null;
    if (this.reopenTimer) clearTimeout(this.reopenTimer);
    this.reopenTimer = null;
    if (this.idleTimer) clearTimeout(this.idleTimer);
    this.idleTimer = null;
    this.rejectWaiters(new DaemonConnectionError("Daemon client closed"));
  }

  /**
   * The first open loads the latest page (`agent.timeline.page`) and then
   * subscribes with `since_rev` past it, so a long history is not sent whole.
   * Later opens resume from the largest `rev` seen and merge by item id.
   */
  private open(): void {
    const token = {};
    this.opening = token;
    const start = async () => {
      if (!this.seeded) {
        const page = await this.conn.call<TimelinePage>(
          "agent.timeline.page",
          { id: this.agentId, limit: PAGE_LIMIT },
          { host: this.host },
        );
        if (this.opening !== token) return;
        this.seeded = true;
        this.hasMoreBefore = page.has_more;
        this.oldestIndex = page.items[0]?.index ?? null;
        for (const item of page.items) this.apply(item);
      }
      if (this.opening === token) this.subscribe(token);
    };
    start().catch((error: unknown) => {
      if (this.opening !== token) return;
      this.opening = null;
      this.rejectWaiters(error);
      this.scheduleReopen();
    });
  }

  private rejectWaiters(error: unknown): void {
    this.synced = false;
    const waiters = this.waiters;
    this.waiters = [];
    for (const w of waiters) w.reject(error);
  }

  private subscribe(token: object): void {
    this.sub = this.conn.subscribe(
      "agent.timeline",
      // Read on every (re)send: a reconnect or resync resumes from the largest rev applied.
      () => (this.maxRev > 0 ? { id: this.agentId, since_rev: this.maxRev } : { id: this.agentId }),
      {
        snapshot: (value) => {
          // A resumed subscription has no snapshot; the deltas carry on.
          if (Array.isArray(value)) {
            for (const item of value as TimelineItem[]) this.apply(item);
          }
          this.synced = true;
          this.failures = 0;
          const waiters = this.waiters;
          this.waiters = [];
          for (const w of waiters) w.resolve();
        },
        delta: (value) => {
          const delta = value as CollectionDelta<TimelineItem> | TimelineAppend;
          if (delta.op === "upsert") this.apply(delta.item);
          else if (delta.op === "append") this.applyAppend(delta);
        },
        closed: (error) => {
          if (this.opening !== token) return;
          this.sub = null;
          this.opening = null;
          this.rejectWaiters(error);
          this.scheduleReopen();
        },
        stalled: (error) => {
          if (this.opening === token) this.rejectWaiters(error);
        },
      },
      // Timeline seq repeats and has holes (API.md), so never resume with `from`.
      { host: this.host, resume: false },
    );
  }

  /**
   * Extend an item's text. A missing item or one shorter than `offset` means an
   * `upsert` was missed: resubscribe from the largest `rev` applied.
   */
  private applyAppend(delta: TimelineAppend): void {
    const item = this.items.get(delta.id);
    const text = item?.data.text;
    if (!item || typeof text !== "string" || text.length < delta.offset) {
      this.resubscribe();
      return;
    }
    this.apply({
      ...item,
      data: { ...item.data, text: text.slice(0, delta.offset) + delta.text },
      ...(delta.rev !== undefined ? { rev: delta.rev } : {}),
    });
  }

  private resubscribe(): void {
    const old = this.sub;
    const token = {};
    this.opening = token;
    old?.close();
    this.subscribe(token);
  }

  /**
   * Load older items until `count` rows precede `seq` (or the history runs out).
   * They are prepended below the first row and emit nothing.
   */
  async loadBefore(seq: number, count: number): Promise<void> {
    while (this.hasMoreBefore && this.oldestIndex !== null && seq - this.baseSeq < count) {
      const page = await this.conn.call<TimelinePage>(
        "agent.timeline.page",
        {
          id: this.agentId,
          before: this.oldestIndex,
          limit: Math.min(1000, Math.max(count, PAGE_LIMIT)),
        },
        { host: this.host },
      );
      const collected: TimelineRow[] = [];
      this.collecting = collected;
      try {
        for (const item of page.items) {
          if (!this.emitted.has(item.id)) this.apply(item);
        }
      } finally {
        this.collecting = null;
      }
      this.hasMoreBefore = page.has_more && page.items.length > 0;
      this.oldestIndex = page.items[0]?.index ?? this.oldestIndex;
      this.baseSeq -= collected.length;
      collected.forEach((row, i) => {
        row.seq = this.baseSeq + i;
      });
      this.rows.unshift(...collected);
    }
  }

  /** Fold one Rust item into rows, emitting only what is new. */
  apply(item: TimelineItem): void {
    if (item.rev !== undefined && item.rev > this.maxRev) this.maxRev = item.rev;
    this.items.set(item.id, item);
    const timestamp = iso(item.created_at);
    switch (item.kind) {
      case "user_message":
      case "assistant_message":
      case "thought":
        this.applyText(item, timestamp);
        return;
      case "tool_call":
        this.pushIfChanged(item, toToolCallItem(item), timestamp);
        return;
      case "plan":
        this.pushIfChanged(item, toTodoItem(item), timestamp);
        return;
      case "error":
        this.pushIfChanged(
          item,
          { type: "error", message: String(item.data.message ?? "error") },
          timestamp,
        );
        return;
      case "system":
        this.pushIfChanged(
          item,
          {
            type: "notification",
            level: "info",
            message: String(item.data.text ?? item.data.message ?? ""),
          } as AgentTimelineItem,
          timestamp,
        );
        return;
      case "permission":
        this.applyPermission(item, timestamp);
        return;
      case "turn_end":
        this.applyTurnEnd(item, timestamp);
        return;
    }
  }

  private applyText(item: TimelineItem, start: string): void {
    let timestamp = start;
    const text = typeof item.data.text === "string" ? item.data.text : "";
    const prev = this.emitted.get(item.id);
    const already = prev?.textLength ?? 0;
    const prevText = prev?.text ?? "";
    if (prev && !text.startsWith(prevText) && !prevText.startsWith(text)) {
      this.rewriteText(item.id, text);
      this.emitted.set(item.id, { ...prev, textLength: text.length, text });
      return;
    }
    if (text.length <= already) return;
    const isNewUserMessage = item.kind === "user_message" && !prev;
    const seenAt = prev?.seenAt ?? Date.now();
    this.emitted.set(item.id, { textLength: text.length, text, json: "", seenAt });
    // Items only carry their start time. A later chunk is stamped with the daemon's start time
    // plus the local time since, so the app's turn duration counts streamed text.
    if (prev) timestamp = iso(item.created_at + (Date.now() - seenAt));
    const row = textRow(item, text.slice(already));
    if (item.kind === "user_message") {
      // An older page (loadBefore) must not move it back.
      this.lastUserMessageAt = Math.max(this.lastUserMessageAt ?? 0, item.created_at);
    }
    this.push(item.id, row, timestamp);
    if (isNewUserMessage) this.startTurn(item, timestamp);
  }

  /** A new user message starts a turn. */
  private startTurn(item: TimelineItem, timestamp: string): void {
    if (!this.collecting && this.turnStartedAt === null) this.turnStartedAt = item.created_at;
    // Stamped with the turn's prompt time, so the app's live timer counts from the prompt.
    const startedAt = this.collecting ? timestamp : iso(this.turnStartedAt ?? item.created_at);
    this.emitEvent({ type: "turn_started", provider: this.provider() }, startedAt);
  }

  /**
   * The provider rewrote a text item. The app's stream only appends, so a suffix would
   * graft new text onto the old: put the new text in the item's first row (and empty its
   * later rows) so the next fetched page shows it, and emit nothing live.
   */
  private rewriteText(itemId: string, text: string): void {
    let first = true;
    for (const rows of [this.collecting ?? [], this.rows]) {
      for (const row of rows) {
        if (row.itemId !== itemId || !TEXT_TYPES.has(row.item.type)) continue;
        row.item = { ...row.item, text: first ? text : "" } as AgentTimelineItem;
        first = false;
      }
    }
  }

  private applyTurnEnd(item: TimelineItem, timestamp: string): void {
    if (this.emitted.has(item.id)) return;
    this.emitted.set(item.id, { textLength: 0, json: "" });
    if (!this.collecting) this.turnStartedAt = null;
    // The turn ran until `turn_end`: stretch its last row so a fetched page times the turn
    // to the end, a cancel included.
    const last = (this.collecting ?? this.rows).at(-1);
    if (last && last.timestamp < timestamp) {
      if (!this.collecting && last.item.type === "tool_call") {
        // Live, the app times the turn by its last stream item, and a tool call keeps the
        // time of its last update. Emit it again at turn_end: same call, new seq, so the
        // app merges it and takes the later time.
        this.push(last.itemId, last.item, timestamp);
      } else {
        last.timestamp = timestamp;
      }
    }
    const type = turnEndEvent(item.data.reason);
    const reason = String(item.data.reason ?? "");
    const event: Record<string, unknown> & { type: string } = { type, provider: this.provider() };
    if (type === "turn_failed") event.error = reason || "turn failed";
    if (type === "turn_canceled") {
      const by = item.data.cancelled_by;
      event.reason = typeof by === "string" && by ? `cancelled by ${by}` : reason || "canceled";
    }
    this.emitEvent(event, timestamp);
  }

  private applyPermission(item: TimelineItem, timestamp: string): void {
    const request = toPermissionRequest(
      item,
      this.provider(),
      this.toolCall(item.data.tool_call_id),
    );
    const options = (item.data.options as PermissionOption[] | undefined) ?? [];
    const prev = this.emitted.get(item.id);
    if (!item.done) {
      if (prev) return;
      this.emitted.set(item.id, { textLength: 0, json: "pending" });
      this.pending.set(request.id, { request, options });
      this.emitEvent(
        { type: "permission_requested", provider: this.provider(), request },
        timestamp,
      );
      if (!this.collecting) this.events.permissionChanged(this.agentId);
      return;
    }
    if (prev?.json === "resolved") return;
    this.emitted.set(item.id, { textLength: 0, json: "resolved" });
    this.pending.delete(request.id);
    // A permission first seen already answered is history: nothing to resolve in the UI.
    if (!prev) return;
    this.events.permissionChanged(this.agentId);
    const answer = String(item.data.answer ?? "");
    const chosen = options.find((o) => o.id === answer);
    const behavior = chosen && chosen.kind.startsWith("allow") ? "allow" : "deny";
    this.emitEvent(
      {
        type: "permission_resolved",
        provider: this.provider(),
        requestId: request.id,
        resolution: { behavior, ...(chosen ? { selectedActionId: chosen.id } : {}) },
      },
      timestamp,
    );
  }

  /** The timeline's tool call item with this ACP `tool_call_id`. */
  toolCall(toolCallId: unknown): TimelineItem | undefined {
    if (typeof toolCallId !== "string") return undefined;
    for (const item of this.items.values()) {
      if (item.kind === "tool_call" && item.data.tool_call_id === toolCallId) return item;
    }
    return undefined;
  }

  /** The option id to answer `requestId` with, for an old allow/deny response. */
  optionFor(
    requestId: string,
    response: { behavior: "allow" | "deny"; selectedActionId?: string },
  ): string | null {
    const pending = this.pending.get(requestId);
    return pending ? pickPermissionOption(pending.options, response) : null;
  }

  private pushIfChanged(item: TimelineItem, row: AgentTimelineItem, timestamp: string): void {
    const json = JSON.stringify(row);
    if (this.emitted.get(item.id)?.json === json) return;
    this.emitted.set(item.id, { textLength: 0, json });
    this.push(item.id, row, timestamp);
  }

  private push(itemId: string, item: AgentTimelineItem, timestamp: string): void {
    if (this.collecting) {
      this.collecting.push({ seq: 0, itemId, item, timestamp });
      return;
    }
    const seq = this.nextSeq;
    this.rows.push({ seq, itemId, item, timestamp });
    this.events.stream({
      type: "agent_stream",
      payload: {
        agentId: this.agentId,
        event: {
          type: "timeline",
          provider: this.provider(),
          item,
        } as StreamMessage["payload"]["event"],
        timestamp,
        seq,
        epoch: this.epoch,
      },
    });
  }

  private emitEvent(event: StreamMessage["payload"]["event"], timestamp: string): void {
    if (this.collecting) return;
    this.events.stream({
      type: "agent_stream",
      payload: { agentId: this.agentId, event, timestamp },
    });
  }

  /**
   * One page in the old `fetch_agent_timeline_response` shape. Consecutive
   * text chunks of one item merge into one entry spanning their seqs, which is
   * what the old daemon's "projected" view returned.
   */
  page(options: {
    direction?: "tail" | "before" | "after";
    cursor?: { epoch: string; seq: number };
    limit?: number;
  }) {
    const limit = Math.max(1, options.limit ?? 200);
    const staleCursor = options.cursor !== undefined && options.cursor.epoch !== this.epoch;
    const direction = staleCursor ? "tail" : (options.direction ?? "tail");
    let slice: TimelineRow[];
    if (direction === "before" && options.cursor) {
      const end = Math.max(0, Math.min(this.rows.length, options.cursor.seq - this.baseSeq));
      slice = this.rows.slice(Math.max(0, end - limit), end);
    } else if (direction === "after" && options.cursor) {
      const start = Math.max(0, options.cursor.seq - this.baseSeq + 1);
      slice = this.rows.slice(start, start + limit);
    } else {
      slice = this.rows.slice(Math.max(0, this.rows.length - limit));
    }
    const entries = mergeRows(slice, this.provider());
    const first = slice[0];
    const last = slice[slice.length - 1];
    return {
      direction,
      projection: "projected" as const,
      epoch: this.epoch,
      reset: staleCursor,
      staleCursor,
      gap: false,
      window: {
        minSeq: this.rows.length > 0 ? this.baseSeq : 0,
        maxSeq: this.rows.length > 0 ? this.nextSeq - 1 : 0,
        nextSeq: this.nextSeq,
      },
      startCursor: first ? { epoch: this.epoch, seq: first.seq } : null,
      endCursor: last ? { epoch: this.epoch, seq: last.seq } : null,
      hasOlder: first ? first.seq > this.baseSeq || this.hasMoreBefore : this.hasMoreBefore,
      hasNewer: last ? last.seq < this.nextSeq - 1 : false,
      entries,
      error: null,
    };
  }
}

const TEXT_TYPES = new Set(["user_message", "assistant_message", "reasoning"]);

function mergeRows(rows: TimelineRow[], provider: string) {
  const out: {
    provider: string;
    item: AgentTimelineItem;
    timestamp: string;
    seqStart: number;
    seqEnd: number;
    sourceSeqRanges: { startSeq: number; endSeq: number }[];
    collapsed: never[];
  }[] = [];
  let lastItemId: string | null = null;
  for (const row of rows) {
    const prev = out[out.length - 1];
    if (prev && lastItemId === row.itemId && TEXT_TYPES.has(row.item.type)) {
      const merged = prev.item as { text: string };
      prev.item = {
        ...prev.item,
        text: merged.text + (row.item as { text: string }).text,
      } as AgentTimelineItem;
      prev.timestamp = row.timestamp;
      prev.seqEnd = row.seq;
      prev.sourceSeqRanges[0].endSeq = row.seq;
    } else {
      out.push({
        provider,
        item: row.item,
        timestamp: row.timestamp,
        seqStart: row.seq,
        seqEnd: row.seq,
        sourceSeqRanges: [{ startSeq: row.seq, endSeq: row.seq }],
        collapsed: [],
      });
    }
    lastItemId = row.itemId;
  }
  return out;
}

/** The app row for a chunk of a text item; a user message row carries its message id. */
function textRow(item: TimelineItem, text: string): AgentTimelineItem {
  const type =
    item.kind === "user_message" || item.kind === "assistant_message" ? item.kind : "reasoning";
  const row = { type, text } as AgentTimelineItem;
  if (item.kind === "user_message") (row as { messageId?: string }).messageId = item.id;
  return row;
}
