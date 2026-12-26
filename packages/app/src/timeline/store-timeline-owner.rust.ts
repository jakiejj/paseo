// Rust builds: viewed chats read `agent.timeline` from the subscription store (DESIGN.md D10),
// replacing the adapter's `observeTimeline` / `fetch_agent_timeline` emulation. The store holds
// each opened chat's items; this owner maps them through view-models/timeline.ts into the session
// store's tail and head, once per frame.
//
// Streaming text only changes the head: the tail keeps its array, so the chat's per-tail caches
// (turn-time.ts) hold, and the render layer paces the revealed text (docs/agent-stream-performance.md).

import { subscriptions } from "@/subscriptions/store";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import {
  agentTimelineTopic,
  loadOlderTimelinePage,
  prependTimelinePage,
  readTimelinePage,
  TIMELINE_PAGE_LIMIT,
  TIMELINE_PAGE_MAX,
  type AgentTimeline,
  type AgentTimelineParams,
} from "@/subscriptions/timeline";
import type { TopicState } from "@/subscriptions/store";
import { useSessionStore, type AgentTimelineCursorState } from "@/stores/session-store";
import { getInitKey, resolveInitDeferred } from "@/utils/agent-initialization";
import {
  isUnreconciledLocalUserMessage,
  type StreamItem,
  type UserMessageItem,
} from "@/types/stream";
import { RUST_TIMELINE_EPOCH, toTimelineRows } from "@/view-models/timeline";
import {
  searchTimelineText,
  timelinePrompts,
  toTimelineTextItem,
  type TimelineTextItem,
} from "@/view-models/timeline-index";
import type {
  TimelineResponseOutcome,
  ViewedTimelineStatus,
} from "@/timeline/viewed-timeline-sync";
import type {
  AgentTimelinePromptIndexPayload,
  AgentTimelineSearchPayload,
} from "@getpaseo/client/internal/daemon-client";
import type {
  CreateStoreTimelineOwner,
  StoreTimelineOwner,
  StoreTimelineOwnerInput,
  TimelineFetchRequest,
  TimelineFetchResult,
} from "./store-timeline-owner-contract";

/** The longest a commit waits for a frame (a hidden web tab gets none). */
const COMMIT_CEILING_MS = 100;

interface LocalMessage {
  /** The last index committed when the message was first seen; its echo comes after. */
  after: number;
}

/** What an echo keeps of the optimistic message it matched, as the TypeScript daemon's rows do. */
interface MatchedMessage {
  clientMessageId: string;
  images?: UserMessageItem["images"];
  attachments?: UserMessageItem["attachments"];
}

/** The text items below the oldest one the store held when they were read, for index and find. */
interface TimelineArchive {
  generation: number | undefined;
  /** Every item with a smaller index is in `items`. */
  below: number;
  items: TimelineTextItem[];
}

interface HeldTimeline {
  host: string;
  params: AgentTimelineParams;
  release: () => void;
  /** The store value last committed, and what it became. */
  committed: AgentTimeline | null;
  tail: StreamItem[];
  head: StreamItem[];
  lastIndex: number;
  synchronized: boolean;
  /** Optimistic user messages still waiting for their echo, by client message id. */
  locals: Map<string, LocalMessage>;
  /** Wire user items matched to an optimistic message, by item id. */
  matched: Map<string, MatchedMessage>;
  archive: TimelineArchive | null;
  archiveLoad: Promise<TimelineArchive> | null;
  status: ViewedTimelineStatus;
  error: string | null;
}

/**
 * A matched echo keeps its client message id and the images and attachments sent with it (already
 * on this device, so the host's saved copies are not read back); cached so the row keeps its
 * identity.
 */
const stampedRows = new WeakMap<StreamItem, { match: MatchedMessage; row: StreamItem }>();

function stamp(row: UserMessageItem, match: MatchedMessage): StreamItem {
  const cached = stampedRows.get(row);
  if (cached && cached.match === match) return cached.row;
  const stamped: UserMessageItem = {
    ...row,
    clientMessageId: match.clientMessageId,
    ...(match.images?.length ? { images: match.images } : {}),
    ...(match.attachments?.length ? { attachments: match.attachments } : {}),
  };
  stampedRows.set(row, { match, row: stamped });
  return stamped;
}

function sameRows(previous: StreamItem[], next: StreamItem[]): boolean {
  if (previous.length !== next.length) return false;
  for (let at = 0; at < next.length; at += 1) {
    if (previous[at] !== next[at]) return false;
  }
  return true;
}

function sameText(a: string, b: string): boolean {
  return a.trim() === b.trim();
}

function statusOf(state: TopicState<AgentTimeline>): ViewedTimelineStatus {
  if (state.status === "live") return "ready";
  if (state.status === "loading") return state.error ? "retrying" : "checking";
  return state.error ? "retrying" : "reattaching";
}

function emptyPage(agentId: string, direction: "tail" | "before" | "after"): TimelineFetchResult {
  return {
    requestId: "",
    agentId,
    agent: null,
    direction,
    projection: "projected",
    epoch: RUST_TIMELINE_EPOCH,
    reset: false,
    staleCursor: false,
    gap: false,
    window: { minSeq: 0, maxSeq: 0, nextSeq: 0 },
    startCursor: null,
    endCursor: null,
    hasOlder: false,
    hasNewer: false,
    entries: [],
    error: null,
  };
}

/** Records the topic's status on `held`; true when it changed. */
function updateStatus(held: HeldTimeline, state: TopicState<AgentTimeline>): boolean {
  const status = statusOf(state);
  const error = state.status === "live" ? null : (state.error?.message ?? null);
  const changed = status !== held.status || error !== held.error;
  held.status = status;
  held.error = error;
  return changed;
}

/**
 * The optimistic user messages in the session's rows, by client message id. A new one remembers the
 * last index committed, so only a later user item can be its echo.
 */
function trackLocals(held: HeldTimeline, rows: StreamItem[]): Map<string, UserMessageItem> {
  const present = new Map<string, UserMessageItem>();
  for (const row of rows) {
    if (row.kind === "user_message" && row.clientMessageId && isUnreconciledLocalUserMessage(row)) {
      present.set(row.clientMessageId, row);
    }
  }
  for (const clientMessageId of present.keys()) {
    if (!held.locals.has(clientMessageId)) {
      held.locals.set(clientMessageId, { after: held.lastIndex });
    }
  }
  for (const clientMessageId of Array.from(held.locals.keys())) {
    if (!present.has(clientMessageId)) held.locals.delete(clientMessageId);
  }
  return present;
}

function stampRows(held: HeldTimeline, list: StreamItem[]): StreamItem[] {
  if (held.matched.size === 0) return list;
  return list.map((row) => {
    const match = row.kind === "user_message" ? held.matched.get(row.id) : undefined;
    return match ? stamp(row as UserMessageItem, match) : row;
  });
}

/**
 * The wire items as tail and head rows: echoes carry their client message id, optimistic messages
 * still waiting go last, and an unchanged list keeps the array committed before.
 */
function buildRows(
  held: HeldTimeline,
  value: AgentTimeline,
  provider: string,
  present: ReadonlyMap<string, UserMessageItem>,
): { tail: StreamItem[]; head: StreamItem[] } {
  const callerName = subscriptions.getSource(held.host)?.callerName?.() ?? null;
  const rows = toTimelineRows(value.items, provider, { callerName });
  let tail = stampRows(held, rows.tail);
  let head = stampRows(held, rows.head);
  const pending = Array.from(held.locals.keys()).flatMap((id) => {
    const row = present.get(id);
    return row ? [row] : [];
  });
  if (pending.length > 0) {
    if (head.length > 0) head = [...head, ...pending];
    else tail = [...tail, ...pending];
  }
  return {
    tail: sameRows(held.tail, tail) ? held.tail : tail,
    head: sameRows(held.head, head) ? held.head : head,
  };
}

/** The session's cursor range: Rust timelines use one epoch, with each item's index as its seq. */
function timelineRange(value: AgentTimeline): AgentTimelineCursorState | null {
  const first = value.items[0];
  const last = value.items[value.items.length - 1];
  if (!first || !last) return null;
  return { epoch: RUST_TIMELINE_EPOCH, startSeq: first.index, endSeq: last.index };
}

function timelineRangeChanged(previous: AgentTimeline | null, value: AgentTimeline): boolean {
  if (!previous) return true;
  return (
    previous.hasOlder !== value.hasOlder ||
    previous.items[0]?.index !== value.items[0]?.index ||
    previous.items[previous.items.length - 1]?.index !== value.items[value.items.length - 1]?.index
  );
}

/** For successive text appends, leave the settled rows and earlier live rows in place. */
function streamingHead(
  held: HeldTimeline,
  value: AgentTimeline,
  provider: string,
  synchronized: boolean,
  currentTail: StreamItem[],
  currentHead: StreamItem[],
): StreamItem[] | null {
  const stream = value.streaming;
  if (
    stream &&
    held.committed &&
    stream.base === (held.committed.streaming?.base ?? held.committed.items) &&
    currentTail === held.tail &&
    currentHead === held.head &&
    held.locals.size === 0 &&
    synchronized === held.synchronized
  ) {
    const callerName = subscriptions.getSource(held.host)?.callerName?.() ?? null;
    const { head } = toTimelineRows([stream.item], provider, { callerName });
    const previous = held.committed.streaming?.item ?? stream.base.at(-1);
    const oldHead = previous ? toTimelineRows([previous], provider, { callerName }).head : [];
    return [...currentHead.slice(0, currentHead.length - oldHead.length), ...head];
  }
  return null;
}

class StoreTimelineOwnerImpl implements StoreTimelineOwner {
  private readonly held = new Map<string, HeldTimeline>();
  private readonly visibleBySource = new Map<string, readonly string[]>();
  private openTabs: ReadonlySet<string> | null = null;
  private readonly listeners = new Set<() => void>();
  private readonly stopWatching: () => void;
  private frame: number | null = null;
  private ceiling: ReturnType<typeof setTimeout> | null = null;
  private disposed = false;

  constructor(private readonly input: StoreTimelineOwnerInput) {
    const stopSubscriptions = subscriptions.subscribe(() => this.schedule());
    // A reconnect bumps the host's history generation; a resumed chat with nothing new
    // changes no rows, so it is re-marked here or it reads as catching up until the next item.
    let generation = this.historySyncGeneration();
    const stopSession = useSessionStore.subscribe(() => {
      const next = this.historySyncGeneration();
      if (next === generation) return;
      generation = next;
      this.schedule();
    });
    this.stopWatching = () => {
      stopSubscriptions();
      stopSession();
    };
  }

  private historySyncGeneration(): number | undefined {
    return useSessionStore.getState().sessions[this.input.serverId]?.historySyncGeneration;
  }

  // ------------------------------------------------------------ membership

  replaceVisibleAgentIds(sourceId: string, agentIds: string[]): void {
    if (agentIds.length > 0) this.visibleBySource.set(sourceId, [...agentIds]);
    else this.visibleBySource.delete(sourceId);
    for (const agentId of this.visibleAgentIds()) this.hold(agentId);
    this.input.replaceDemandedAgentIds([...this.held.keys()]);
    this.schedule();
  }

  replaceOpenTabAgentIds(agentIds: string[]): void {
    this.openTabs = new Set(agentIds);
    const visible = new Set(this.visibleAgentIds());
    for (const agentId of Array.from(this.held.keys())) {
      if (!visible.has(agentId) && !this.openTabs.has(agentId)) this.drop(agentId);
    }
    this.input.replaceDemandedAgentIds([...this.held.keys()]);
    this.notify();
  }

  private visibleAgentIds(): string[] {
    return [...new Set([...this.visibleBySource.values()].flat())];
  }

  private hold(agentId: string): HeldTimeline {
    const existing = this.held.get(agentId);
    if (existing) return existing;
    const host = subscriptionHostKey(this.input.serverId);
    const params: AgentTimelineParams = { id: agentId };
    const held: HeldTimeline = {
      host,
      params,
      release: subscriptions.acquire(host, agentTimelineTopic, params),
      committed: null,
      tail: [],
      head: [],
      lastIndex: -1,
      synchronized: false,
      locals: new Map(),
      matched: new Map(),
      archive: null,
      archiveLoad: null,
      status: "checking",
      error: null,
    };
    this.held.set(agentId, held);
    return held;
  }

  private drop(agentId: string): void {
    const held = this.held.get(agentId);
    if (!held) return;
    this.held.delete(agentId);
    held.release();
  }

  // ------------------------------------------------------------ UI bridge

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  getAgentTimelineStatus(agentId: string): ViewedTimelineStatus {
    return this.held.get(agentId)?.status ?? "checking";
  }

  getAgentTimelineError(agentId: string): string | null {
    return this.held.get(agentId)?.error ?? null;
  }

  retryVisibleAgentTimeline(agentId: string): void {
    // The store reopens a closed subscription itself; a retry starts it afresh now.
    const held = this.held.get(agentId);
    if (!held) return;
    this.drop(agentId);
    this.hold(agentId);
    this.schedule();
  }

  setActive(): void {
    // The connection keeps or resumes the subscriptions; nothing to pause here.
  }

  setConnected(): void {
    // The store follows the host's source (set by the agent feed) and resumes on reconnect.
  }

  recoverGap(): void {
    // `since_rev` resumes close every gap; there is no cursor to catch up.
  }

  /** Stream events and pages of the TypeScript daemon do not reach this owner. */
  applyTimelineResponse(): TimelineResponseOutcome {
    return "discarded";
  }

  applyStreamEvent(): void {}

  flushStreamAgent(agentId: string): void {
    this.commitAgent(agentId);
  }

  // ------------------------------------------------------------ fetch

  async fetchTimeline(
    agentId: string,
    request: TimelineFetchRequest,
  ): Promise<TimelineFetchResult> {
    const held = this.hold(agentId);
    const direction = request?.direction ?? "tail";
    await subscriptions.whenLive(held.host, agentTimelineTopic, held.params);
    if (direction === "before" && request?.cursor) {
      await this.loadOlderThan(agentId, request.cursor.seq - (request.limit ?? 0));
    }
    this.commitAgent(agentId);
    return emptyPage(agentId, direction);
  }

  /** Loads older pages until the item at `index` is held, or none are left. */
  private async loadOlderThan(agentId: string, index: number): Promise<void> {
    for (;;) {
      const held = this.held.get(agentId);
      if (!held) return;
      const source = subscriptions.getSource(held.host);
      const state = subscriptions.read(held.host, agentTimelineTopic, held.params);
      const value = state.status === "loading" ? null : state.value;
      const oldest = value?.items[0]?.index;
      if (!source || !value || !value.hasOlder || oldest === undefined || oldest <= index) return;
      const page = await loadOlderTimelinePage(source, agentId, value);
      if (!page || this.held.get(agentId) !== held || subscriptions.getSource(held.host) !== source)
        return;
      subscriptions.update(held.host, agentTimelineTopic, held.params, (current) =>
        current.generation === value.generation ? prependTimelinePage(current, page) : current,
      );
      if (page.items.length === 0) return;
    }
  }

  // ------------------------------------------------------------ prompt index and find

  async listPrompts(agentId: string): Promise<AgentTimelinePromptIndexPayload> {
    const items = await this.textItems(agentId);
    return {
      requestId: "",
      agentId,
      epoch: RUST_TIMELINE_EPOCH,
      prompts: timelinePrompts(items),
      error: null,
    };
  }

  async findPromptBefore(agentId: string, seq: number): Promise<UserMessageItem | null> {
    const { host } = this.hold(agentId);
    let before = seq;
    let limit = TIMELINE_PAGE_LIMIT;
    for (;;) {
      const source = subscriptions.getSource(host);
      if (!source) throw new Error("Host disconnected");
      const page = await readTimelinePage(source, agentId, before, limit);
      const callerName = source.callerName?.() ?? null;
      // Notices are user messages on the wire too, but their rows are tool calls.
      const prompt = toTimelineRows(page.items, "", { callerName }).tail.findLast(
        (row): row is UserMessageItem => row.kind === "user_message",
      );
      if (prompt) return prompt;
      const first = page.items[0];
      if (!page.has_more || !first) return null;
      before = first.index;
      // The turn is a long one: take fewer, larger steps.
      limit = TIMELINE_PAGE_MAX;
    }
  }

  async searchTimeline(agentId: string, query: string): Promise<AgentTimelineSearchPayload> {
    const items = await this.textItems(agentId);
    return {
      requestId: "",
      agentId,
      epoch: RUST_TIMELINE_EPOCH,
      locations: searchTimelineText(items, query),
      nextCursor: null,
      error: null,
    };
  }

  /** Every user and assistant item of the agent, oldest first: the archive, then the store's. */
  private async textItems(agentId: string): Promise<TimelineTextItem[]> {
    const held = this.hold(agentId);
    await subscriptions.whenLive(held.host, agentTimelineTopic, held.params);
    const state = subscriptions.read(held.host, agentTimelineTopic, held.params);
    const value = state.status === "loading" ? null : state.value;
    if (!value) return [];
    const oldest = value.items[0]?.index ?? 0;
    const archive = value.hasOlder
      ? await this.loadArchive(agentId, held, oldest, value.generation)
      : null;
    if (archive) {
      if (this.held.get(agentId) !== held) return [];
      const latest = subscriptions.read(held.host, agentTimelineTopic, held.params);
      if (latest.status !== "loading" && latest.value.generation !== value.generation)
        return this.textItems(agentId);
    }
    const items: TimelineTextItem[] = archive
      ? archive.items.filter((item) => item.index < oldest)
      : [];
    for (const item of value.items) {
      const text = toTimelineTextItem(item);
      if (text) items.push(text);
    }
    return items;
  }

  /**
   * Reads the items below `oldest` that the archive lacks, a page of `TIMELINE_PAGE_MAX` at a
   * time, outside the store: the chat keeps its window, and an agent's older items do not change.
   */
  private loadArchive(
    agentId: string,
    held: HeldTimeline,
    oldest: number,
    generation: number | undefined,
  ): Promise<TimelineArchive> {
    const current = held.archive?.generation === generation ? held.archive : null;
    if (current && current.below >= oldest) return Promise.resolve(current);
    if (held.archiveLoad)
      return held.archiveLoad.then(() => this.loadArchive(agentId, held, oldest, generation));
    const source = subscriptions.getSource(held.host);
    if (!source) return Promise.reject(new Error("Host disconnected"));
    const floor = current?.below ?? Number.NEGATIVE_INFINITY;
    const load = (async () => {
      const pages: TimelineTextItem[][] = [];
      let before = oldest;
      for (;;) {
        const page = await readTimelinePage(source, agentId, before, TIMELINE_PAGE_MAX);
        pages.unshift(
          page.items.flatMap((item) => {
            const text = item.index >= floor ? toTimelineTextItem(item) : null;
            return text ? [text] : [];
          }),
        );
        const first = page.items[0];
        if (!page.has_more || !first || first.index <= floor) break;
        before = first.index;
      }
      const archive: TimelineArchive = {
        generation,
        below: oldest,
        items: [...(current?.items ?? []), ...pages.flat()],
      };
      if (this.held.get(agentId) === held) held.archive = archive;
      return archive;
    })();
    held.archiveLoad = load;
    const settle = () => {
      if (held.archiveLoad === load) held.archiveLoad = null;
    };
    load.then(settle, settle);
    return load;
  }

  // ------------------------------------------------------------ commit

  private schedule(): void {
    if (this.disposed || this.frame !== null || this.ceiling !== null) return;
    const run = () => this.flush();
    if (typeof requestAnimationFrame === "function") {
      this.frame = requestAnimationFrame(run);
    }
    this.ceiling = setTimeout(run, COMMIT_CEILING_MS);
  }

  private flush(): void {
    if (this.frame !== null && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(this.frame);
    }
    if (this.ceiling !== null) clearTimeout(this.ceiling);
    this.frame = null;
    this.ceiling = null;
    if (this.disposed) return;
    let statusChanged = false;
    for (const agentId of this.held.keys()) {
      if (this.commitAgent(agentId)) statusChanged = true;
    }
    if (statusChanged) this.notify();
  }

  /** Commits one agent's rows if they changed; true when its status changed. */
  private commitAgent(agentId: string): boolean {
    const held = this.held.get(agentId);
    if (!held) return false;
    const state = subscriptions.read(held.host, agentTimelineTopic, held.params);
    const statusChanged = updateStatus(held, state);
    const value = state.status === "loading" ? null : state.value;
    const store = useSessionStore.getState();
    const session = store.sessions[this.input.serverId];
    if (!value || !session) return statusChanged;
    const synchronized = state.status === "live";
    if (
      synchronized &&
      held.synchronized &&
      session.agentHistorySyncGeneration.get(agentId) !== session.historySyncGeneration
    )
      store.applyDiscardedTimelineResponse(this.input.serverId, agentId, {
        newer: false,
        synchronized: true,
        acknowledgedClientMessageIds: [],
      });
    const currentTail = session.agentStreamTail.get(agentId) ?? [];
    // The session deletes empty heads. Keep the array identity across unrelated topic flushes.
    const currentHead =
      session.agentStreamHead.get(agentId) ?? (held.head.length === 0 ? held.head : []);
    // Another topic changed, or nothing did: the rows committed still stand.
    if (
      value === held.committed &&
      synchronized === held.synchronized &&
      currentTail === held.tail &&
      currentHead === held.head
    ) {
      return statusChanged;
    }
    const provider = (session.agents.get(agentId) ?? session.agentDetails.get(agentId))?.provider;
    this.writeRows(agentId, held, value, synchronized, provider ?? "", currentTail, currentHead);
    if (synchronized) this.settleInitialization(agentId);
    return statusChanged;
  }

  /** Maps the wire items to rows and writes them to the session when they changed. */
  private writeRows(
    agentId: string,
    held: HeldTimeline,
    value: AgentTimeline,
    synchronized: boolean,
    provider: string,
    currentTail: StreamItem[],
    currentHead: StreamItem[],
  ): void {
    const store = useSessionStore.getState();
    const streamed = streamingHead(held, value, provider, synchronized, currentTail, currentHead);
    if (streamed) {
      held.head = streamed;
      held.committed = value;
      store.setAgentStreamState(this.input.serverId, agentId, { head: held.head });
      return;
    }
    const present = trackLocals(held, [...currentTail, ...currentHead]);
    const acknowledged = this.reconcile(held, value, present);
    const { tail, head } = buildRows(held, value, provider, present);

    const rangeChanged = timelineRangeChanged(held.committed, value);
    const wasSynchronized = held.synchronized;
    const tailChanged = tail !== held.tail || currentTail !== held.tail;
    const headChanged = head !== held.head || currentHead !== held.head;
    held.committed = value;
    held.lastIndex = value.items[value.items.length - 1]?.index ?? -1;
    held.synchronized = synchronized;

    if (rangeChanged || tailChanged || synchronized !== wasSynchronized) {
      held.tail = tail;
      held.head = head;
      store.applyAgentTimelineResponseState(this.input.serverId, agentId, {
        items: tail,
        head,
        range: timelineRange(value),
        older: value.hasOlder ? "available" : "none",
        newer: false,
        synchronized,
        acknowledgedClientMessageIds: acknowledged,
      });
    } else if (headChanged || acknowledged.length > 0) {
      held.head = head;
      store.setAgentStreamState(this.input.serverId, agentId, {
        head,
        acknowledgedClientMessageIds: acknowledged,
      });
    }
  }

  /**
   * Matches each optimistic user message to the first echo after it: a user item with the same
   * text and an index past what was committed when the message was sent. The Rust daemon has no
   * client message id on its items, so text is the match.
   */
  private reconcile(
    held: HeldTimeline,
    value: AgentTimeline,
    present: ReadonlyMap<string, UserMessageItem>,
  ): string[] {
    if (held.locals.size === 0) return [];
    const taken = new Set(held.matched.keys());
    const acknowledged: string[] = [];
    for (const [clientMessageId, local] of held.locals) {
      const row = present.get(clientMessageId);
      if (!row) continue;
      const echo = value.items.find(
        (item) =>
          item.kind === "user_message" &&
          item.index > local.after &&
          !taken.has(item.id) &&
          typeof item.data.text === "string" &&
          sameText(item.data.text, row.text),
      );
      if (!echo) continue;
      taken.add(echo.id);
      held.matched.set(echo.id, {
        clientMessageId,
        ...(row.images ? { images: row.images } : {}),
        ...(row.attachments ? { attachments: row.attachments } : {}),
      });
      held.locals.delete(clientMessageId);
      acknowledged.push(clientMessageId);
    }
    return acknowledged;
  }

  /** The first live commit ends the chat's initialization. */
  private settleInitialization(agentId: string): void {
    const { serverId } = this.input;
    const store = useSessionStore.getState();
    if (store.sessions[serverId]?.initializingAgents.get(agentId) === true) {
      store.setInitializingAgents(serverId, (previous) => {
        if (previous.get(agentId) !== true) return previous;
        const next = new Map(previous);
        next.set(agentId, false);
        return next;
      });
    }
    resolveInitDeferred(getInitKey(serverId, agentId));
  }

  private notify(): void {
    for (const listener of this.listeners) listener();
  }

  dispose(): void {
    this.disposed = true;
    this.stopWatching();
    if (this.frame !== null && typeof cancelAnimationFrame === "function") {
      cancelAnimationFrame(this.frame);
    }
    if (this.ceiling !== null) clearTimeout(this.ceiling);
    for (const agentId of Array.from(this.held.keys())) this.drop(agentId);
    this.listeners.clear();
  }
}

export const createStoreTimelineOwner: CreateStoreTimelineOwner = (input) =>
  new StoreTimelineOwnerImpl(input);
