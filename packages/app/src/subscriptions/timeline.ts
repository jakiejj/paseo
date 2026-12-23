// `agent.timeline {id}`: one agent's timeline items, ordered by `index`. The first open loads the
// latest page (`agent.timeline.page`) and subscribes with `since_rev` past it, so a long history is
// not sent whole; every later (re)send resumes from the largest `rev` held and merges by item id
// (rust/API.md). The topic's seq repeats and has holes, so it never resumes with `from`.
//
// Streaming text arrives as `append` deltas. One that does not line up with the text held (a missed
// upsert) is a `TopicParseError`: the store reopens the subscription, which resumes with
// `since_rev` and gets the item's latest checkpoint.

import { TopicParseError, type TopicDefinition } from "./store";
import type { TopicSource } from "./source";
import {
  wireTimelineDelta,
  wireTimelineItem,
  wireTimelinePage,
  type WireTimelineItem,
  type WireTimelinePage,
} from "./wire";
import { z } from "zod";

const TOPIC = "agent.timeline";
/** Items per `agent.timeline.page` call: the first load and each older page. */
export const TIMELINE_PAGE_LIMIT = 200;
/** The daemon's cap on one page. */
export const TIMELINE_PAGE_MAX = 1000;

export interface AgentTimelineParams {
  id: string;
}

export interface AgentTimeline {
  /** Ordered by `index`; an unchanged item keeps its object identity across updates. */
  items: readonly WireTimelineItem[];
  /** Each item's position in `items`, by id. */
  positions: ReadonlyMap<string, number>;
  /** The largest `rev` held; the subscription resumes past it. */
  maxRev: number;
  /** A rewind invalidates outstanding page reads, even for rows outside the window. */
  generation?: number;
  /** Consecutive appends share one immutable base until a structural change. */
  streaming?: { base: readonly WireTimelineItem[]; item: WireTimelineItem };
  /** Older items exist: page them with `before` = `items[0].index`. */
  hasOlder: boolean;
}

export const EMPTY_TIMELINE: AgentTimeline = {
  items: [],
  positions: new Map(),
  maxRev: 0,
  hasOlder: false,
};

const snapshotSchema = z.array(wireTimelineItem);

function parse<T>(schema: z.ZodType<T>, value: unknown): T {
  const parsed = schema.safeParse(value);
  if (!parsed.success) throw new TopicParseError(TOPIC, parsed.error.message);
  return parsed.data;
}

function insertionPoint(items: readonly WireTimelineItem[], index: number): number {
  let low = 0;
  let high = items.length;
  while (low < high) {
    const mid = (low + high) >> 1;
    if ((items[mid]?.index ?? 0) < index) low = mid + 1;
    else high = mid;
  }
  return low;
}

function positionsOf(items: readonly WireTimelineItem[]): Map<string, number> {
  return new Map(items.map((item, position) => [item.id, position]));
}

/**
 * Inserts a new item in index order and returns the positions: `own` when this merge already
 * copied them, else a copy of `base`, which belongs to the previous state.
 */
function insertItem(
  items: WireTimelineItem[],
  own: Map<string, number> | null,
  base: ReadonlyMap<string, number>,
  item: WireTimelineItem,
): Map<string, number> {
  const point = insertionPoint(items, item.index);
  items.splice(point, 0, item);
  if (point < items.length - 1) return positionsOf(items);
  const next = own ?? new Map(base);
  next.set(item.id, point);
  return next;
}

/**
 * Upserts `incoming` by id. An item older than the oldest one held while older pages are still
 * unloaded is skipped: its page brings its latest version.
 */
export function mergeTimelineItems(
  state: AgentTimeline,
  incoming: readonly WireTimelineItem[],
  hasOlder = state.hasOlder,
): AgentTimeline {
  const merged = mergeItems(state, incoming, hasOlder);
  // Rewind markers name the rows they retired (and the marker an undo retired): a client that
  // missed the live removals drops them when the marker reaches it.
  const drops = rewindDrops(incoming);
  return drops.size > 0 ? removeTimelineItems(merged, drops) : merged;
}

/** The ids a rewind marker retired, or an undo marker dropped: the rows the conversation lost. */
function rewindDrops(items: readonly WireTimelineItem[]): Set<string> {
  const drops = new Set<string>();
  for (const item of items) {
    if (item.kind !== "system") continue;
    const rewind = item.data.rewind as { retired?: unknown } | undefined;
    const undone = item.data.rewind_undone as { dropped?: unknown } | undefined;
    for (const id of [...arrayOfStrings(rewind?.retired), ...arrayOfStrings(undone?.dropped)]) {
      drops.add(id);
    }
  }
  return drops;
}

function arrayOfStrings(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((id): id is string => typeof id === "string") : [];
}

function isOlderRevision(item: WireTimelineItem | undefined, rev?: number | null): boolean {
  return item?.rev != null && rev != null && rev < item.rev;
}

function mergeItems(
  state: AgentTimeline,
  incoming: readonly WireTimelineItem[],
  hasOlder: boolean,
): AgentTimeline {
  const oldest = state.items[0]?.index;
  // A page normally precedes the whole window. Index the combined window once,
  // keeping the general merge for overlapping requests and out-of-order rows.
  const prepended = prependUniquePage(state, incoming, oldest, hasOlder);
  if (prepended) return prepended;

  const progress: MergeProgress = { items: null, positions: null, maxRev: state.maxRev };
  for (const item of incoming) mergeIncomingItem(state, item, oldest, progress);
  if (!progress.items && progress.maxRev === state.maxRev && hasOlder === state.hasOlder)
    return state;
  return {
    generation: state.generation,
    items: progress.items ?? state.items,
    positions: progress.positions ?? state.positions,
    maxRev: progress.maxRev,
    hasOlder,
  };
}

function prependUniquePage(
  state: AgentTimeline,
  incoming: readonly WireTimelineItem[],
  oldest: number | undefined,
  hasOlder: boolean,
): AgentTimeline | null {
  const last = incoming.at(-1);
  if (state.hasOlder || oldest === undefined || !last || last.index >= oldest) return null;
  const combined = [...incoming, ...state.items];
  const indexed = positionsOf(combined);
  if (
    indexed.size !== combined.length ||
    !incoming.every((item, index) => index === 0 || incoming[index - 1]!.index < item.index)
  )
    return null;
  let maxRev = state.maxRev;
  for (const item of incoming) maxRev = Math.max(maxRev, item.rev ?? 0);
  return { items: combined, positions: indexed, maxRev, generation: state.generation, hasOlder };
}

interface MergeProgress {
  items: WireTimelineItem[] | null;
  positions: Map<string, number> | null;
  maxRev: number;
}

function mergeIncomingItem(
  state: AgentTimeline,
  item: WireTimelineItem,
  oldest: number | undefined,
  progress: MergeProgress,
): void {
  if (item.rev != null && item.rev > progress.maxRev) progress.maxRev = item.rev;
  const at = (progress.positions ?? state.positions).get(item.id);
  if (at === undefined && state.hasOlder && oldest !== undefined && item.index < oldest) return;
  if (at === undefined) {
    progress.items ??= [...state.items];
    progress.positions = insertItem(progress.items, progress.positions, state.positions, item);
    return;
  }
  const previous = progress.items ? progress.items[at] : timelineItemAt(state, item.id, at);
  // Open rows can change between checkpoints without a new revision.
  if (
    isOlderRevision(previous, item.rev) ||
    (item.done && previous?.done && item.rev != null && item.rev === previous.rev)
  )
    return;
  progress.items ??= [...state.items];
  progress.items[at] = item;
}

/** An older page: its items go before what is held. */
export function prependTimelinePage(state: AgentTimeline, page: WireTimelinePage): AgentTimeline {
  // Merging below the oldest item held needs the skip rule off for this page's own items.
  const opened = state.hasOlder ? { ...state, hasOlder: false } : state;
  return mergeTimelineItems(opened, page.items, page.has_more && page.items.length > 0);
}

/** Drops the item `id` (a rewind retired it). The rows after it keep their order and positions. */
export function removeTimelineItem(state: AgentTimeline, id: string): AgentTimeline {
  return removeTimelineItems(state, new Set([id]));
}

function removeTimelineItems(state: AgentTimeline, ids: ReadonlySet<string>): AgentTimeline {
  if (!state.hasOlder && !Array.from(ids).some((id) => state.positions.has(id))) return state;
  const items = state.items.filter((item) => !ids.has(item.id));
  return {
    ...state,
    generation: (state.generation ?? 0) + 1,
    streaming: undefined,
    items,
    positions: positionsOf(items),
  };
}

function timelineItemAt(state: AgentTimeline, id: string, at: number | undefined) {
  if (state.streaming?.item.id === id) return state.streaming.item;
  return at === undefined ? undefined : state.items[at];
}

function applyAppend(
  state: AgentTimeline,
  delta: { id: string; offset: number; text: string; rev?: number | null },
): AgentTimeline {
  const at = state.positions.get(delta.id);
  const item = timelineItemAt(state, delta.id, at);
  if (isOlderRevision(item, delta.rev)) return state;
  const text = item?.data.text;
  if (!item || at === undefined || typeof text !== "string" || text.length < delta.offset) {
    throw new TopicParseError(TOPIC, `append to ${delta.id} does not match the text held`);
  }
  const nextText = text.slice(0, delta.offset) + delta.text;
  const rev = delta.rev ?? item.rev;
  if (nextText === text && rev === item.rev) return state;
  const next = { ...item, data: { ...item.data, text: nextText }, rev };
  const maxRev = Math.max(state.maxRev, rev ?? 0);
  if (
    at === state.positions.size - 1 &&
    !item.done &&
    (item.kind === "assistant_message" || item.kind === "thought")
  ) {
    const base = state.streaming?.base ?? state.items;
    let materialized: WireTimelineItem[] | undefined;
    return {
      positions: state.positions,
      hasOlder: state.hasOlder,
      generation: state.generation,
      maxRev,
      streaming: { base, item: next },
      get items() {
        return (materialized ??= [...base.slice(0, -1), next]);
      },
    };
  }
  const items = [...state.items];
  items[at] = next;
  return { ...state, streaming: undefined, items, maxRev };
}

/** Archive searches page independently of the visible window, with the same wire contract. */
export async function readTimelinePage(
  source: TopicSource,
  id: string,
  before?: number,
  limit = TIMELINE_PAGE_LIMIT,
): Promise<WireTimelinePage> {
  return parse(
    wireTimelinePage,
    await source.call("agent.timeline.page", {
      id,
      ...(before !== undefined ? { before } : {}),
      limit: Math.min(TIMELINE_PAGE_MAX, Math.max(1, limit)),
    }),
  );
}

/**
 * The latest page, as the value the subscription starts from. It replaces `held` whole, since rows
 * kept from before could be out of date; the new generation drops older pages still being read
 * for the window it replaced.
 */
export async function loadLatestTimelinePage(
  source: TopicSource,
  agentId: string,
  held?: AgentTimeline,
): Promise<AgentTimeline> {
  const page = await readTimelinePage(source, agentId);
  const latest = mergeTimelineItems(
    EMPTY_TIMELINE,
    page.items,
    page.has_more && page.items.length > 0,
  );
  return held ? { ...latest, generation: (held.generation ?? 0) + 1 } : latest;
}

/** The page of items before the oldest one held. */
export async function loadOlderTimelinePage(
  source: TopicSource,
  agentId: string,
  state: AgentTimeline,
  limit = TIMELINE_PAGE_LIMIT,
): Promise<WireTimelinePage | null> {
  const oldest = state.items[0];
  if (!state.hasOlder || !oldest) return null;
  return readTimelinePage(source, agentId, oldest.index, limit);
}

function agentIdOf(params: unknown): string {
  const id = (params as Partial<AgentTimelineParams> | null)?.id;
  if (typeof id !== "string") throw new Error(`${TOPIC} needs {id}`);
  return id;
}

export const agentTimelineTopic: TopicDefinition<AgentTimeline> = {
  topic: TOPIC,
  snapshot: (value) => mergeTimelineItems(EMPTY_TIMELINE, parse(snapshotSchema, value)),
  delta(state, value) {
    const delta = parse(wireTimelineDelta, value);
    if (delta.op === "upsert") return mergeTimelineItems(state, [delta.item]);
    if (delta.op === "remove") return removeTimelineItem(state, delta.id);
    return applyAppend(state, delta);
  },
  resume: {
    load: (source, params, held) => loadLatestTimelinePage(source, agentIdOf(params), held),
    params: (params, state) =>
      state && state.maxRev > 0 ? { id: agentIdOf(params), since_rev: state.maxRev } : params,
    snapshot: (state, value) => mergeTimelineItems(state, parse(snapshotSchema, value)),
  },
};
