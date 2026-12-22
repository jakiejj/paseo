// Pure view logic for the v2 surfaces; components stay thin over these.

import type { AssistantTurnForkBoundary } from "@/agent-stream/turn-boundary";
import type { Collection } from "@/subscriptions/collection";
import type {
  Change,
  CloneProgress,
  Operation,
  Post,
  PullRequest,
  QueuedPrompt,
  Thread,
  ThreadMember,
  TimelineItem,
  WorkspaceJj,
} from "./wire";

/** Agent capabilities (`Agent.capabilities`). */
export const AGENT_CAPABILITY = { steer: "steer", rewind: "rewind" } as const;
/** Host capabilities (`host.info` `capabilities`). */
export const HOST_CAPABILITY = {
  github: "github",
  githubDetails: "github.pr.details",
  llm: "llm",
} as const;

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

export function pullRequestBadge(pr: PullRequest): {
  label: PullRequestLabel;
  tone: PullRequestTone;
} {
  if (pr.state === "merged") return { label: "merged", tone: "success" };
  if (pr.state === "closed") return { label: "closed", tone: "muted" };
  if (pr.draft) return { label: "draft", tone: "muted" };
  if (pr.mergeable === "conflicting") return { label: "conflicting", tone: "error" };
  if (pr.checks_state === "failure") return { label: "checksFailing", tone: "error" };
  if (pr.review_decision === "changes_requested")
    return { label: "changesRequested", tone: "error" };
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
      points.push({
        itemId: item.id,
        text: textOf(item),
        createdAt: item.created_at,
        // A tool row above a steered message can be updated after the message arrives.
        rev: item.rev === undefined ? lastRev : Math.min(lastRev, item.rev - 1),
      });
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
  if (
    typeof progress.current === "number" &&
    typeof progress.total === "number" &&
    progress.total > 0
  ) {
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

/**
 * The timeline item a footer Fork keeps history through: the reply's message id, else the row whose
 * cursor seq is the item's index (Rust rows: `view-models/timeline.ts`). A turn that ends without a
 * reply has only the cursor, so it forks at its own end rather than at the latest rev, as TS does.
 */
export function forkBoundaryItemId(
  items: readonly TimelineItem[],
  boundary: AssistantTurnForkBoundary | undefined,
): string | undefined {
  if (boundary?.boundaryMessageId) return boundary.boundaryMessageId;
  const seq = boundary?.boundaryCursor?.seq;
  if (seq === undefined) return undefined;
  return items.find((item) => item.index === seq)?.id;
}

/**
 * The rev a fork at `itemId` keeps: the newest rev up to and including the item, or null when the
 * item is not in `items` (fork at the latest rev).
 */
export function revAtItem(items: readonly TimelineItem[], itemId: string): number | null {
  const ordered = [...items].sort((a, b) => a.index - b.index);
  const at = ordered.findIndex((item) => item.id === itemId);
  if (at === -1) return null;
  let rev: number | null = null;
  for (const item of ordered.slice(0, at + 1)) {
    if (typeof item.rev === "number") rev = Math.max(rev ?? item.rev, item.rev);
  }
  return rev;
}

/** The thread ids with an open `thread_post` attention item (its target is the thread id). */
export function unreadThreadIds(
  attention: Collection<{ kind: string; target: string }> | null,
): Set<string> {
  const ids = new Set<string>();
  if (!attention) return ids;
  for (const item of attention.values()) {
    if (item.kind === "thread_post") ids.add(item.target);
  }
  return ids;
}

// ---------------------------------------------------------------- agent refs

export interface AgentRef {
  /** The agent's host id, which is also its host's server id in the app; null for this host. */
  host: string | null;
  /** The bare agent id, what `agent.get` and `agent.timeline.page` take on the agent's host. */
  id: string;
}

/** `<host>/<agent id>`, or a bare id on this host. */
export function parseAgentRef(ref: string): AgentRef {
  const slash = ref.lastIndexOf("/");
  if (slash < 0) return { host: null, id: ref };
  return { host: ref.slice(0, slash) || null, id: ref.slice(slash + 1) };
}

// ---------------------------------------------------------------- seeded conversations

/**
 * The part of a source agent's timeline a seeded agent carried over: everything up to and
 * including the newest item at or before `rev`, oldest first. This is the daemon's cut
 * (`read_items` in rust/crates/agents/src/seed.rs), where an item without a rev counts as rev 0.
 * Without a rev the whole timeline was carried.
 */
export function itemsUpToRev<T extends { index: number; rev?: number }>(
  items: readonly T[],
  rev: number | undefined,
): T[] {
  const ordered = [...items].sort((a, b) => a.index - b.index);
  if (rev === undefined) return ordered;
  for (let at = ordered.length - 1; at >= 0; at -= 1) {
    if ((ordered[at]?.rev ?? 0) <= rev) return ordered.slice(0, at + 1);
  }
  return [];
}

// ---------------------------------------------------------------- authors

/**
 * Whether a thread post is this client's own. The daemon records the client's token name as the
 * author (`callerName`); without it (before a welcome) a user post counts as yours.
 */
export function isOwnPost(
  post: Pick<Post, "author_kind" | "author_name">,
  callerName: string | null,
): boolean {
  if (post.author_kind !== "user") return false;
  return callerName === null || post.author_name === callerName;
}

// ---------------------------------------------------------------- jj changes

/** How much of a change id jj prints (`jj log` shows `change_id.shortest(8)`). */
const CHANGE_ID_LENGTH = 8;

/** A change id as jj prints it: the unique prefix (shown strong), then the rest up to 8 characters. */
export function changeIdParts(change: Pick<Change, "change_id" | "short_change_id">): {
  prefix: string;
  rest: string;
} {
  const prefix = change.short_change_id;
  const length = Math.max(CHANGE_ID_LENGTH, prefix.length);
  return { prefix, rest: change.change_id.slice(prefix.length, length) };
}

/** The description's first line, or null when the change has none ("No description"). */
export function changeSubject(change: Pick<Change, "description">): string | null {
  const first = change.description.split("\n").find((line) => line.trim() !== "");
  return first?.trim() ?? null;
}

/** The working copy counts once it holds files or a description. */
function workingCopyHoldsWork(change: Change): boolean {
  return !change.empty || changeSubject(change) !== null;
}

/** The changes the workspace's header counts ("3 changes"): the stack, plus `@` when it holds work. */
export function stackChangeCount(status: WorkspaceJj): number {
  return status.stack.length + (workingCopyHoldsWork(status.working_copy) ? 1 : 0);
}

/** Trunk moved since the stack started: its oldest change is not on top of trunk ("trunk moved"). */
export function isBehindTrunk(status: WorkspaceJj): boolean {
  const oldest = status.stack.at(-1) ?? status.working_copy;
  return !oldest.parents.includes(status.trunk.change_id);
}

/** Changes with conflicts in the stack or the working copy ("2 changes have conflicts"). */
export function conflictedChangeCount(status: WorkspaceJj): number {
  return new Set(status.conflicts.map((conflict) => conflict.change_id)).size;
}

/** The oldest conflicted change of the stack, which the conflicts alert's Show scrolls to. */
export function firstConflictedChangeId(status: WorkspaceJj): string | null {
  const changes = [status.working_copy, ...status.stack];
  return changes.findLast((change) => change.conflict)?.change_id ?? null;
}

/**
 * `@` resolves its parent's conflict: it sits on a conflicted change, has no conflict itself and
 * holds edits. Squashing it into the parent records the resolution there ("Squash resolution").
 */
export function canSquashResolution(status: WorkspaceJj): boolean {
  const workingCopy = status.working_copy;
  const parent = status.stack[0];
  if (!parent || workingCopy.conflict || workingCopy.empty) return false;
  return parent.conflict && workingCopy.parents.includes(parent.change_id);
}

/** Other workspaces whose working copy this change is (the row names them). */
export function otherWorkingCopies(
  change: Pick<Change, "working_copies">,
  workspaceId: string,
): string[] {
  return change.working_copies.filter((id) => id !== workspaceId);
}

/** The split button promotes one of the same actions the menu offers. */
export function workspaceActionPolicy(status: WorkspaceJj | null) {
  const commit = Boolean(status?.files.length);
  const push = status !== null && hasPushableWork(status);
  const fetch = status !== null && (status.action_remotes?.fetch ?? true);
  const rebase = status !== null && isBehindTrunk(status);
  let primary: "commit" | "rebase" | "push" = "commit";
  if (!commit && rebase) primary = "rebase";
  else if (!commit && push) primary = "push";
  return { commit, push, fetch, rebase, primary } as const;
}

/** Implicit jj.git.push moves the workspace bookmark to the first non-empty change below @. */
export function hasPushableWork(status: WorkspaceJj): boolean {
  const tip = status.stack.find((change) => !change.empty);
  if (!tip || status.conflicts.length || status.bookmark?.conflict) return false;
  const destinations = status.action_remotes?.push;
  if (!destinations) return true;
  return destinations.some((name) => {
    const remote = status.bookmark?.remotes.find((entry) => entry.remote === name);
    return remote?.commit_id !== tip.commit_id;
  });
}

// ---------------------------------------------------------------- archive warning

/**
 * Work in the workspace that no remote has: what archiving would leave behind only in the repo.
 * The archive confirmation keys on this, not on changed files (docs/jj.md, workspace.archive).
 */
export const ARCHIVE_WARNING_REVSET = "trunk()..@ ~ empty() ~ ::remote_bookmarks()";

/** `jj.log` params for the archive confirmation of a workspace. */
export function archiveWarningParams(workspaceId: string): {
  workspace_id: string;
  revset: string;
  limit: number;
} {
  return { workspace_id: workspaceId, revset: ARCHIVE_WARNING_REVSET, limit: 100 };
}

/** What the archive confirmation names, from that `jj.log`; null when everything is pushed. */
export function unpushedChanges(
  changes: readonly Pick<Change, "description">[],
): { count: number; subjects: (string | null)[] } | null {
  if (changes.length === 0) return null;
  return { count: changes.length, subjects: changes.map(changeSubject) };
}

// ---------------------------------------------------------------- jj operations

export type OperationAction =
  | "snapshot"
  | "commit"
  | "describe"
  | "new"
  | "edit"
  | "rebase"
  | "squash"
  | "split"
  | "abandon"
  | "resolve"
  | "bookmarkSet"
  | "bookmarkCreate"
  | "bookmarkRename"
  | "bookmarkDelete"
  | "bookmarkTrack"
  | "push"
  | "fetch"
  | "undo"
  | "revert"
  | "opRestore"
  | "workspaceAdd"
  | "import"
  | "other";

/**
 * An operation as the History sheet words it: an action the view translates, with what it names.
 * `message` is the `-m` the command ran with; `text` is jj's description for `other`.
 */
export interface OperationSummary {
  action: OperationAction;
  message?: string;
  name?: string;
  to?: string;
  count?: number;
  text?: string;
}

const SHORT_OP_ID = 12;

/** jj 0.48's operation descriptions, most specific first. Unknown ones fall through to `other`. */
const OPERATION_PATTERNS: {
  pattern: RegExp;
  summary: (m: RegExpExecArray) => Omit<OperationSummary, "message">;
}[] = [
  { pattern: /^snapshot working copy$/, summary: () => ({ action: "snapshot" }) },
  { pattern: /^undo: /, summary: () => ({ action: "undo" }) },
  { pattern: /^commit [0-9a-f]+$/, summary: () => ({ action: "commit" }) },
  { pattern: /^describe commit /, summary: () => ({ action: "describe" }) },
  { pattern: /^new empty commit$/, summary: () => ({ action: "new" }) },
  { pattern: /^edit commit /, summary: () => ({ action: "edit" }) },
  {
    pattern: /^rebase (\d+) commits\b/,
    summary: (m) => ({ action: "rebase", count: Number(m[1]) }),
  },
  { pattern: /^rebase commit /, summary: () => ({ action: "rebase" }) },
  { pattern: /^squash commits? /, summary: () => ({ action: "squash" }) },
  { pattern: /^split commit /, summary: () => ({ action: "split" }) },
  {
    pattern: /^abandon (\d+) commits$/,
    summary: (m) => ({ action: "abandon", count: Number(m[1]) }),
  },
  { pattern: /^abandon commit /, summary: () => ({ action: "abandon" }) },
  { pattern: /^resolve conflicts in commit /i, summary: () => ({ action: "resolve" }) },
  {
    pattern: /^point bookmarks? (\S+) to commit /,
    summary: (m) => ({ action: "bookmarkSet", name: m[1] }),
  },
  {
    pattern: /^create bookmarks? (\S+) pointing to commit /,
    summary: (m) => ({ action: "bookmarkCreate", name: m[1] }),
  },
  {
    pattern: /^rename bookmark (\S+) to (\S+)$/,
    summary: (m) => ({ action: "bookmarkRename", name: m[1], to: m[2] }),
  },
  {
    pattern: /^delete bookmarks? (\S+)$/,
    summary: (m) => ({ action: "bookmarkDelete", name: m[1] }),
  },
  {
    pattern: /^track remote bookmarks? (\S+)$/,
    summary: (m) => ({ action: "bookmarkTrack", name: m[1] }),
  },
  {
    pattern: /^push (?:bookmarks? )?(.+?) to git remote \S+$/,
    summary: (m) => ({ action: "push", name: m[1] }),
  },
  {
    pattern: /^fetch from git remote\(s\) (.+)$/,
    summary: (m) => ({ action: "fetch", name: m[1] }),
  },
  {
    pattern: /^revert operation ([0-9a-f]+)/,
    summary: (m) => ({ action: "revert", name: m[1]?.slice(0, SHORT_OP_ID) }),
  },
  {
    pattern: /^restore to operation ([0-9a-f]+)/,
    summary: (m) => ({ action: "opRestore", name: m[1]?.slice(0, SHORT_OP_ID) }),
  },
  { pattern: /^add workspace '(.+)'$/, summary: (m) => ({ action: "workspaceAdd", name: m[1] }) },
  {
    pattern: /^create initial working-copy commit in workspace (.+)$/,
    summary: (m) => ({ action: "workspaceAdd", name: m[1] }),
  },
  { pattern: /^import git (?:refs|head)$/, summary: () => ({ action: "import" }) },
];

/** Actions whose `-m` the History sheet shows after the action ("Commit · Fix flaky test"). */
const MESSAGE_ACTIONS: ReadonlySet<OperationAction> = new Set([
  "commit",
  "describe",
  "new",
  "split",
  "squash",
]);

export function summarizeOperation(op: Pick<Operation, "description" | "args">): OperationSummary {
  for (const { pattern, summary } of OPERATION_PATTERNS) {
    const match = pattern.exec(op.description);
    if (!match) continue;
    const found = summary(match);
    const message = MESSAGE_ACTIONS.has(found.action) && op.args ? messageArg(op.args) : null;
    return message ? { ...found, message } : found;
  }
  return { action: "other", text: op.description };
}

/** The first line of the command's `-m` / `--message`, from the command line jj recorded. */
function messageArg(args: string): string | null {
  const words = shellWords(args);
  for (let at = 0; at < words.length; at += 1) {
    const word = words[at] ?? "";
    let value: string | undefined;
    if (word === "-m" || word === "--message") value = words[at + 1];
    else if (word.startsWith("--message=")) value = word.slice("--message=".length);
    else if (word.startsWith("-m") && word.length > 2) value = word.slice(2);
    if (value === undefined) continue;
    const first = value.split("\n").find((line) => line.trim() !== "");
    return first?.trim() || null;
  }
  return null;
}

/** POSIX shell words: jj records args quoted that way (`'Fix flaky test'`, `'It'\\''s'`). */
function shellWords(line: string): string[] {
  const words: string[] = [];
  let word = "";
  let inWord = false;
  let quote: "'" | '"' | null = null;
  for (let at = 0; at < line.length; at += 1) {
    const ch = line.charAt(at);
    if (quote === "'") {
      if (ch === "'") quote = null;
      else word += ch;
      continue;
    }
    if (quote === '"') {
      if (ch === '"') quote = null;
      else if (ch === "\\" && /["\\$`]/.test(line.charAt(at + 1))) {
        at += 1;
        word += line.charAt(at);
      } else word += ch;
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      inWord = true;
    } else if (ch === "\\") {
      at += 1;
      word += line.charAt(at);
      inWord = true;
    } else if (/\s/.test(ch)) {
      if (inWord) words.push(word);
      word = "";
      inWord = false;
    } else {
      word += ch;
      inWord = true;
    }
  }
  if (inWord) words.push(word);
  return words;
}

export type OperationActor =
  | { kind: "agent"; agentId: string }
  | { kind: "paseo" }
  | { kind: "user"; name: string };

/** Who ran an operation: an agent (the shim sets its id as the username), Paseo, or a person. */
export function operationActor(op: Pick<Operation, "username" | "agent_id">): OperationActor {
  if (op.agent_id) return { kind: "agent", agentId: op.agent_id };
  if (op.username === "paseo") return { kind: "paseo" };
  return { kind: "user", name: op.username };
}

export type HistoryRow =
  | { kind: "op"; op: Operation }
  /** Two or more consecutive unlabelled snapshots ("5 snapshots"), newest first. */
  | { kind: "snapshots"; ops: Operation[] };

/** A labelled or turn snapshot is a checkpoint and keeps its own row. */
function isPlainSnapshot(op: Operation): boolean {
  return op.is_snapshot && !op.label && !op.kind;
}

/** The History sheet's rows from `jj.op.log` (newest first): runs of plain snapshots collapse. */
export function groupOperations(ops: readonly Operation[]): HistoryRow[] {
  const rows: HistoryRow[] = [];
  let run: Operation[] = [];
  const flush = () => {
    if (run.length === 1 && run[0]) rows.push({ kind: "op", op: run[0] });
    else if (run.length > 1) rows.push({ kind: "snapshots", ops: run });
    run = [];
  };
  for (const op of ops) {
    if (isPlainSnapshot(op)) {
      run.push(op);
      continue;
    }
    flush();
    rows.push({ kind: "op", op });
  }
  flush();
  return rows;
}
