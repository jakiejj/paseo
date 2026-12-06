// Timeline search (rust/V2-SPEC.md V12): `agent.search` answers for one host, so the app asks
// every connected host, across every cluster, and merges the hits here.

import { z } from "zod";
import type { MatchRange } from "@getpaseo/protocol/search/text-match";

/** One `agent.search` hit as the daemon sends it (rust/API.md, `agent.search`). */
export const wireTimelineSearchHitSchema = z.object({
  agent_id: z.string(),
  workspace_id: z.string(),
  title: z.string(),
  archived: z.boolean(),
  item_id: z.string(),
  index: z.number(),
  kind: z.string(),
  rev: z.number(),
  snippet: z.string(),
  score: z.number(),
  created_at: z.number(),
});
export const wireTimelineSearchHitsSchema = z.array(wireTimelineSearchHitSchema);
export type WireTimelineSearchHit = z.infer<typeof wireTimelineSearchHitSchema>;

/** Where a host's hits came from, as the results name it. */
export interface TimelineSearchHostRef {
  serverId: string;
  hostLabel: string;
  /** The cluster's name when the app holds more than one cluster; null otherwise. */
  clusterName: string | null;
}

export type TimelineSearchHitKind = "user" | "assistant" | "tool";

export interface TimelineSearchHit {
  /** Unique across hosts: `<serverId>:<agentId>:<itemId>`. */
  id: string;
  serverId: string;
  hostLabel: string;
  clusterName: string | null;
  agentId: string;
  workspaceId: string;
  agentTitle: string;
  archived: boolean;
  itemId: string;
  /** The item's timeline index. */
  index: number;
  kind: TimelineSearchHitKind;
  /** The snippet without its match markers. */
  text: string;
  /** The matched words in `text`. */
  ranges: MatchRange[];
  /** Relevance (negated FTS5 bm25): higher is better, comparable across hosts. */
  score: number;
  createdAt: Date;
}

const OPEN_MARK = "[";
const CLOSE_MARK = "]";

/**
 * Splits the daemon's snippet into plain text and the ranges it wrapped in `[` `]`. A bracket in
 * the message itself is indistinguishable from a marker; an unclosed `[` is kept as text.
 */
export function parseSnippet(snippet: string): { text: string; ranges: MatchRange[] } {
  let text = "";
  const ranges: MatchRange[] = [];
  let cursor = 0;
  while (cursor < snippet.length) {
    const open = snippet.indexOf(OPEN_MARK, cursor);
    const close = open < 0 ? -1 : snippet.indexOf(CLOSE_MARK, open + 1);
    if (open < 0 || close < 0) {
      text += snippet.slice(cursor);
      break;
    }
    text += snippet.slice(cursor, open);
    const marked = snippet.slice(open + 1, close);
    if (marked.length > 0) ranges.push({ start: text.length, length: marked.length });
    text += marked;
    cursor = close + 1;
  }
  return { text: collapse(text, ranges), ranges: ranges.filter((range) => range.length > 0) };
}

/**
 * Snippets keep the message's line breaks; the result row is one line, so whitespace runs collapse
 * to a space and the ranges shift with them.
 */
function collapse(text: string, ranges: MatchRange[]): string {
  let out = "";
  const map: number[] = [];
  let pendingSpace = false;
  for (let i = 0; i < text.length; i += 1) {
    const char = text[i];
    if (/\s/.test(char)) {
      pendingSpace = out.length > 0;
      map.push(out.length);
      continue;
    }
    if (pendingSpace) {
      out += " ";
      pendingSpace = false;
    }
    map.push(out.length);
    out += char;
  }
  map.push(out.length);
  for (const range of ranges) {
    const start = map[range.start] ?? out.length;
    const end = map[range.start + range.length] ?? out.length;
    range.start = start;
    range.length = Math.max(0, end - start);
  }
  return out;
}

function hitKind(kind: string): TimelineSearchHitKind {
  if (kind === "user_message") return "user";
  if (kind === "assistant_message") return "assistant";
  return "tool";
}

export function toTimelineSearchHit(
  host: TimelineSearchHostRef,
  wire: WireTimelineSearchHit,
): TimelineSearchHit {
  const { text, ranges } = parseSnippet(wire.snippet);
  return {
    id: `${host.serverId}:${wire.agent_id}:${wire.item_id}`,
    serverId: host.serverId,
    hostLabel: host.hostLabel,
    clusterName: host.clusterName,
    agentId: wire.agent_id,
    workspaceId: wire.workspace_id,
    agentTitle: wire.title,
    archived: wire.archived,
    itemId: wire.item_id,
    index: wire.index,
    kind: hitKind(wire.kind),
    text,
    ranges,
    score: wire.score,
    createdAt: new Date(wire.created_at),
  };
}

/** Best score first; equal scores newest first; then a fixed order so the list never shuffles. */
export function compareTimelineSearchHits(left: TimelineSearchHit, right: TimelineSearchHit) {
  return (
    right.score - left.score ||
    right.createdAt.getTime() - left.createdAt.getTime() ||
    left.id.localeCompare(right.id)
  );
}

/** Each host's hits, merged by score and cut to `limit`. */
export function mergeTimelineSearchHits(
  perHost: readonly (readonly TimelineSearchHit[])[],
  limit: number,
): TimelineSearchHit[] {
  return perHost.flat().sort(compareTimelineSearchHits).slice(0, limit);
}
