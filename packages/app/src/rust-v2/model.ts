// Pure view logic for the v2 surfaces; components stay thin over these.

import type { Collection } from "@/subscriptions/collection";
import type {
  CloneProgress,
  Post,
  PullRequest,
  QueuedPrompt,
  Thread,
  ThreadMember,
  TimelineItem,
} from "./wire";

/** Agent capabilities (`Agent.capabilities`). */
export const AGENT_CAPABILITY = { steer: "steer", rewind: "rewind" } as const;
/** Host capabilities (`host.info` `capabilities`). */
export const HOST_CAPABILITY = { github: "github", llm: "llm" } as const;

/** What promoting a queued prompt does: steer it into the running turn, or cancel the turn. */
export function promoteActionFor(capabilities: readonly string[]): "steer" | "send_now" {
  return capabilities.includes(AGENT_CAPABILITY.steer) ? "steer" : "send_now";
}

export function sortQueue(queue: readonly QueuedPrompt[]): QueuedPrompt[] {
  return [...queue].sort((a, b) => a.position - b.position);
}

// ---------------------------------------------------------------- threads

/** The workspace's threads and the host-wide ones, open before archived, newest activity first. */
export function threadsForWorkspace(
  threads: Collection<Thread> | null,
  workspaceId: string,
): Thread[] {
  if (!threads) return [];
  return [...threads.values()]
    .filter((thread) => !thread.workspace || thread.workspace === workspaceId)
    .sort((a, b) => {
      if (a.archived !== b.archived) return a.archived ? 1 : -1;
      if (a.last_seq !== b.last_seq) return b.last_seq - a.last_seq;
      return b.created_at - a.created_at;
    });
}

export function sortPosts(posts: Collection<Post> | null): Post[] {
  if (!posts) return [];
  return [...posts.values()].sort((a, b) => a.seq - b.seq);
}

/**
 * The members named with `@name` in `text` (case-insensitive, whole names, spaces allowed). Longer
 * names win, so `@api tests` mentions "api tests" rather than "api".
 */
export function mentionedMembers(text: string, members: readonly ThreadMember[]): string[] {
  const lower = text.toLowerCase();
  const byLength = [...members].sort((a, b) => b.name.length - a.name.length);
  const found = new Set<string>();
  let consumed = lower;
  for (const member of byLength) {
    const name = member.name.trim().toLowerCase();
    if (!name) continue;
    const token = `@${name}`;
    let from = consumed.indexOf(token);
    while (from !== -1) {
      const next = consumed.charAt(from + token.length);
      if (next === "" || !/[\w-]/.test(next)) {
        found.add(member.agent);
        consumed = `${consumed.slice(0, from)}${" ".repeat(token.length)}${consumed.slice(from + token.length)}`;
      }
      from = consumed.indexOf(token, from + 1);
    }
  }
  for (const token of mentionTokens(text)) {
    const member = memberByRef(members, token);
    if (member) found.add(member.agent);
  }
  return members.filter((member) => found.has(member.agent)).map((member) => member.agent);
}

/** `@agt_…` and `@<host>/agt_…` tokens in `text`, as the daemon reads them (threads/mentions.rs). */
function mentionTokens(text: string): string[] {
  const tokens: string[] = [];
  for (const match of text.matchAll(MENTION_TOKEN)) {
    const token = (match[2] ?? "").replace(/[/-]+$/, "");
    if (token) tokens.push(token);
  }
  return tokens;
}

/** `@` not after a word character, then word characters, `/` and `-`. */
const MENTION_TOKEN = /(^|[^\p{L}\p{N}_])@([\p{L}\p{N}_/-]+)/gu;

/** The member a ref or bare agent id names. */
function memberByRef(members: readonly ThreadMember[], token: string): ThreadMember | undefined {
  return members.find(
    (member) => member.agent === token || parseAgentRef(member.agent).id === token,
  );
}

/** Post text with each `@<agent ref>` or `@<agent id>` of a member shown as `@<member name>`. */
export function displayMentions(text: string, members: readonly ThreadMember[]): string {
  if (members.length === 0) return text;
  return text.replace(MENTION_TOKEN, (whole, lead: string, raw: string) => {
    const token = raw.replace(/[/-]+$/, "");
    const member = memberByRef(members, token);
    if (!member?.name) return whole;
    return `${lead}@${member.name}${raw.slice(token.length)}`;
  });
}

/** The `@query` being typed at `cursor`: from an `@` not after a word character, no spaces. */
export function mentionQueryAt(
  text: string,
  cursor: number,
): { start: number; query: string } | null {
  const before = text.slice(0, cursor);
  const at = before.lastIndexOf("@");
  if (at < 0) return null;
  if (at > 0 && /[\p{L}\p{N}_]/u.test(before.charAt(at - 1))) return null;
  const query = before.slice(at + 1);
  if (/\s/.test(query)) return null;
  return { start: at, query };
}

/** Members matching a `@query` by title or id, those starting with it first. */
export function mentionSuggestions(
  members: readonly ThreadMember[],
  query: string,
  limit = 8,
): ThreadMember[] {
  const needle = query.toLowerCase();
  const scored: { member: ThreadMember; score: number }[] = [];
  for (const member of members) {
    const name = member.name.toLowerCase();
    const ref = member.agent.toLowerCase();
    const id = parseAgentRef(ref).id;
    let score = -1;
    if (name.startsWith(needle) || id.startsWith(needle)) score = 0;
    else if (name.includes(needle) || ref.includes(needle)) score = 1;
    if (score >= 0) scored.push({ member, score });
  }
  return scored
    .sort((a, b) => a.score - b.score || a.member.name.localeCompare(b.member.name))
    .slice(0, limit)
    .map((entry) => entry.member);
}

/** Replaces the `@query` from `start` to `cursor` with `@<ref> `; the cursor lands after it. */
export function insertMention(
  text: string,
  start: number,
  cursor: number,
  ref: string,
): { text: string; cursor: number } {
  const inserted = `@${ref} `;
  const rest = text.slice(cursor).replace(/^ /, "");
  return { text: `${text.slice(0, start)}${inserted}${rest}`, cursor: start + inserted.length };
}

/** A title cut to `max` characters, for one-line lists. */
export function shortTitle(title: string, max = 40): string {
  const trimmed = title.trim();
  return trimmed.length > max ? `${trimmed.slice(0, max - 1).trimEnd()}…` : trimmed;
}

// ---------------------------------------------------------------- forge

export type PullRequestTone = "success" | "warning" | "error" | "muted";

export type PullRequestLabel =
  | "merged"
  | "closed"
  | "draft"
  | "conflicting"
  | "checksFailing"
  | "checksPending"
  | "changesRequested"
  | "approved"
  | "open";

export function pullRequestBadge(pr: PullRequest): { label: PullRequestLabel; tone: PullRequestTone } {
  if (pr.state === "merged") return { label: "merged", tone: "success" };
  if (pr.state === "closed") return { label: "closed", tone: "muted" };
  if (pr.draft) return { label: "draft", tone: "muted" };
  if (pr.mergeable === "conflicting") return { label: "conflicting", tone: "error" };
  if (pr.checks_state === "failure") return { label: "checksFailing", tone: "error" };
  if (pr.review_decision === "changes_requested") return { label: "changesRequested", tone: "error" };
  if (pr.checks_state === "pending") return { label: "checksPending", tone: "warning" };
  if (pr.review_decision === "approved") return { label: "approved", tone: "success" };
  return { label: "open", tone: "muted" };
}

/** The host lets you merge; GitHub may still refuse (branch protection), which the call reports. */
export function canMergePullRequest(pr: PullRequest): boolean {
  return pr.state === "open" && !pr.draft && pr.mergeable !== "conflicting";
}

// ---------------------------------------------------------------- timelines

export interface RewindPoint {
  /** The user message you go back to; the new agent keeps everything before it. */
  itemId: string;
  text: string;
  createdAt: number;
  /** The newest rev before the message. */
  rev: number;
}

function textOf(item: TimelineItem): string {
  const data = item.data;
  if (data === null || typeof data !== "object") return "";
  const text = Reflect.get(data, "text");
  return typeof text === "string" ? text : "";
}

/** Each user message that has history before it, newest first. */
export function rewindPoints(items: readonly TimelineItem[]): RewindPoint[] {
  const ordered = [...items].sort((a, b) => a.index - b.index);
  const points: RewindPoint[] = [];
  let lastRev: number | null = null;
  for (const item of ordered) {
    if (item.kind === "user_message" && lastRev !== null) {
      points.push({ itemId: item.id, text: textOf(item), createdAt: item.created_at, rev: lastRev });
    }
    if (typeof item.rev === "number") lastRev = Math.max(lastRev ?? item.rev, item.rev);
  }
  return points.toReversed();
}

export interface TranscriptSize {
  messages: number;
  characters: number;
  /** More history than the page read; the counts are a lower bound. */
  partial: boolean;
}

/**
 * The messages a fork or handoff carries over. With `throughItemId` (a fork at a message) only the
 * items up to and including that one count; the rest stay behind.
 */
export function transcriptSize(
  items: readonly TimelineItem[],
  hasMore: boolean,
  throughItemId?: string,
): TranscriptSize {
  let messages = 0;
  let characters = 0;
  let carried: readonly TimelineItem[] = items;
  if (throughItemId) {
    const ordered = [...items].sort((a, b) => a.index - b.index);
    const at = ordered.findIndex((item) => item.id === throughItemId);
    if (at !== -1) carried = ordered.slice(0, at + 1);
  }
  for (const item of carried) {
    if (item.kind !== "user_message" && item.kind !== "assistant_message") continue;
    messages += 1;
    characters += textOf(item).length;
  }
  return { messages, characters, partial: hasMore };
}

// ---------------------------------------------------------------- moves

/** 0..1 when the phase reports progress, else null (an indeterminate phase). */
export function cloneFraction(progress: CloneProgress): number | null {
  if (typeof progress.percent === "number") return Math.max(0, Math.min(1, progress.percent / 100));
  if (typeof progress.current === "number" && typeof progress.total === "number" && progress.total > 0) {
    return Math.max(0, Math.min(1, progress.current / progress.total));
  }
  return null;
}

export function isCloneFinished(progress: CloneProgress): boolean {
  return progress.state === "done" || progress.state === "failed";
}

export function newMoveId(): string {
  return `move-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}
