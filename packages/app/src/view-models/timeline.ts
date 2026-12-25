// The chat rows of a Rust daemon agent timeline (`agent.timeline`, subscriptions/timeline.ts), as
// the stream items the TypeScript daemon's projected timeline gives the chat.
//
// Every row carries the wire item's id: `id`, and `messageId` on user and assistant rows, which is
// how fork and rewind find an item's `rev` (rust-v2/rewind-button.tsx). Its `timelineCursor` is
// `{epoch: RUST_TIMELINE_EPOCH, seq: index}`. Rows are cached per wire item object, and the store
// keeps an unchanged item's object, so a streamed append maps one item.

import type {
  AgentProvider,
  AgentTimelineItem,
  McpToolIdentity,
  ToolCallDetail,
} from "@getpaseo/protocol/agent-types";
import type { AgentMessage } from "@getpaseo/protocol/agent-message";
import { i18n } from "@/i18n/i18next";
import { toCatalogToolCall } from "@/rust-v2/paseo-tools";
import type { WireTimelineItem } from "@/subscriptions/wire";
import {
  reduceStreamUpdate,
  type AssistantMessageItem,
  type NotificationItem,
  type ProviderSwitchItem,
  type ReactionAnchor,
  type ReplyReaction,
  type SeededFrom,
  type StreamItem,
  type ThoughtItem,
  toDaemonUploadedImageAttachments,
  type UserMessageItem,
} from "@/types/stream";
import type { UploadedImage } from "@getpaseo/protocol/agent-types";

/** The epoch of every Rust timeline cursor: an item's index never changes. */
export const RUST_TIMELINE_EPOCH = "rs";

type Table = Record<string, unknown>;

function str(value: unknown): string | undefined {
  return typeof value === "string" && value.length > 0 ? value : undefined;
}

function num(value: unknown): number | undefined {
  return typeof value === "number" ? value : undefined;
}

function textOf(item: WireTimelineItem): string {
  return typeof item.data.text === "string" ? item.data.text : "";
}

function anchorOf(raw: unknown): ReactionAnchor | undefined {
  const anchor = (raw as { anchor?: unknown } | null)?.anchor as
    | { quote?: unknown; occurrence?: unknown }
    | null
    | undefined;
  if (typeof anchor?.quote !== "string" || !anchor.quote) return undefined;
  const occurrence = typeof anchor.occurrence === "number" ? anchor.occurrence : 0;
  return { quote: anchor.quote, occurrence };
}

/**
 * The reply's `data.reactions`, in the order they came; a reaction without an emoji is dropped.
 * `by` is the reacting client's name: kept only when it is not this client (`callerName`), so a
 * reaction without one is yours. Without a caller name (before a welcome) every reaction is yours.
 */
function reactionsOf(
  item: WireTimelineItem,
  callerName: string | null | undefined,
): { reactions?: ReplyReaction[] } {
  const raw = item.data.reactions;
  if (!Array.isArray(raw)) return {};
  const reactions: ReplyReaction[] = [];
  for (const reaction of raw) {
    const fields = (reaction ?? {}) as { emoji?: unknown; by?: unknown; at?: unknown };
    const emoji = str(fields.emoji);
    if (!emoji) continue;
    const anchor = anchorOf(reaction);
    const by = str(fields.by);
    const at = num(fields.at);
    reactions.push({
      emoji,
      ...(anchor ? { anchor } : {}),
      ...(by && callerName && by !== callerName ? { by } : {}),
      ...(at !== undefined ? { at: new Date(at) } : {}),
    });
  }
  return reactions.length > 0 ? { reactions } : {};
}

function revOf(item: WireTimelineItem): { rev?: number } {
  return item.rev == null ? {} : { rev: item.rev };
}

// ---------------------------------------------------------------- tool calls

function toolStatus(status: unknown): "running" | "completed" | "failed" | "canceled" {
  switch (status) {
    case "completed":
      return "completed";
    case "failed":
      return "failed";
    case "canceled":
    case "cancelled":
      return "canceled";
    default:
      return "running";
  }
}

/** ACP tool call content: text blocks, file diffs, embedded terminals. */
type ToolContent =
  | { type: "content"; content?: { type?: string; text?: string } }
  | { type: "diff"; path: string; oldText?: string | null; newText: string }
  | { type: string };
type DiffContent = Extract<ToolContent, { type: "diff" }>;

interface AcpToolCall {
  title?: string;
  kind?: string;
  input?: unknown;
  output?: unknown;
  content?: ToolContent[];
  locations?: { path: string; line?: number }[];
}

/** The text blocks of a tool call's content, else a string raw output. */
function toolText(call: AcpToolCall): string | undefined {
  const blocks = (call.content ?? []).flatMap((block) => {
    const text =
      block.type === "content" ? (block as { content?: { text?: unknown } }).content?.text : null;
    return typeof text === "string" ? [text] : [];
  });
  return blocks.join("\n") || str(call.output);
}

function editDetail(
  diff: DiffContent | undefined,
  path: string | undefined,
  input: Table,
): ToolCallDetail | null {
  if (diff && (diff.oldText === null || diff.oldText === undefined)) {
    return { type: "write", filePath: diff.path, content: diff.newText };
  }
  if (diff) {
    return {
      type: "edit",
      filePath: diff.path,
      oldString: diff.oldText ?? "",
      newString: diff.newText,
    };
  }
  if (!path) return null;
  return {
    type: "edit",
    filePath: path,
    oldString: str(input.old_string),
    newString: str(input.new_string) ?? str(input.content),
  };
}

function readDetail(
  call: AcpToolCall,
  path: string | undefined,
  input: Table,
): ToolCallDetail | null {
  if (!path) return null;
  return {
    type: "read",
    filePath: path,
    content: toolText(call),
    offset: num(input.offset),
    limit: num(input.limit),
  };
}

function acpPath(
  call: AcpToolCall,
  diff: DiffContent | undefined,
  input: Table,
): string | undefined {
  return diff?.path ?? call.locations?.[0]?.path ?? str(input.file_path) ?? str(input.path);
}

/** The ACP tool call (`kind`, `input`, `content`, `locations`) as a typed detail. */
function acpDetail(call: AcpToolCall): ToolCallDetail | null {
  const input = (call.input && typeof call.input === "object" ? call.input : {}) as Table;
  const diff = call.content?.find((block): block is DiffContent => block.type === "diff");
  const title = call.title ?? "";
  switch (call.kind) {
    case "edit":
    case "delete":
    case "move":
      return editDetail(diff, acpPath(call, diff, input), input);
    case "read":
      return readDetail(call, acpPath(call, diff, input), input);
    case "execute":
      return { type: "shell", command: str(input.command) ?? title, output: toolText(call) };
    case "search":
      return {
        type: "search",
        query: str(input.pattern) ?? str(input.query) ?? title,
        content: toolText(call),
      };
    case "fetch":
      return {
        type: "fetch",
        url: str(input.url) ?? title,
        prompt: str(input.prompt),
        result: toolText(call),
      };
    default:
      return null;
  }
}

function camelKeys(table: Table): Table {
  const out: Table = {};
  for (const [key, value] of Object.entries(table)) {
    out[key.replace(/_([a-z])/g, (_, c: string) => c.toUpperCase())] = value;
  }
  return out;
}

/** The daemon's `detail` is the app's ToolCallDetail with snake_case keys, question keys too. */
function fromDaemonDetail(raw: Table): ToolCallDetail {
  const out = camelKeys(raw);
  if (Array.isArray(raw.questions)) {
    out.questions = raw.questions.map((question) =>
      question && typeof question === "object" ? camelKeys(question as Table) : question,
    );
  }
  return out as unknown as ToolCallDetail;
}

/** The daemon's `detail` when it sends one, else the detail read from the ACP tool call. */
export function toolCallDetail(item: WireTimelineItem): ToolCallDetail {
  const raw = item.data.detail;
  if (raw && typeof raw === "object" && typeof (raw as Table).type === "string") {
    return fromDaemonDetail(raw as Table);
  }
  const call = item.data as AcpToolCall;
  return (
    acpDetail(call) ?? { type: "unknown", input: call.input ?? null, output: call.output ?? null }
  );
}

/** The daemon's `mcp`: which MCP server and tool a call or permission request is for. */
export function wireMcpTool(value: unknown): McpToolIdentity | undefined {
  if (!value || typeof value !== "object") return undefined;
  const { server, tool } = value as Table;
  return typeof server === "string" && server && typeof tool === "string" && tool
    ? { server, tool }
    : undefined;
}

function toolCallEvent(item: WireTimelineItem): AgentTimelineItem {
  const mcp = wireMcpTool(item.data.mcp);
  const data = item.data as {
    tool_call_id?: string;
    title?: string;
    kind?: string;
    status?: string;
    tool_name?: string;
    error?: string;
  };
  const status = toolStatus(data.status);
  const shown = toCatalogToolCall({
    name: data.tool_name || data.title || data.kind || "tool",
    ...(mcp ? { mcp } : {}),
    detail: toolCallDetail(item),
  });
  return {
    type: "tool_call",
    callId: data.tool_call_id ?? item.id,
    ...shown,
    status,
    error: status === "failed" ? { message: data.error ?? "Tool call failed" } : null,
  } as AgentTimelineItem;
}

function planEvent(item: WireTimelineItem): AgentTimelineItem {
  const entries = Array.isArray(item.data.entries)
    ? (item.data.entries as { content?: unknown; status?: unknown }[])
    : [];
  return {
    type: "todo",
    items: entries.map((entry) => ({
      text: String(entry.content ?? ""),
      completed: entry.status === "completed",
      status:
        entry.status === "completed" || entry.status === "in_progress" ? entry.status : "pending",
    })),
  } as AgentTimelineItem;
}

/**
 * Tool calls and plans go through the stream reducer, which owns their row rules (task tools,
 * TodoWrite as a task list). The rows take the wire item's id.
 */
function reducedRows(
  item: WireTimelineItem,
  event: AgentTimelineItem,
  provider: AgentProvider,
): StreamItem[] {
  const timelineCursor = { epoch: RUST_TIMELINE_EPOCH, seq: item.index, anchorSeq: item.index };
  const rows = reduceStreamUpdate(
    [],
    { type: "timeline", provider, item: event },
    new Date(item.created_at),
    { source: "canonical", timelineCursor },
  );
  // The rows are new; they take the wire id.
  for (const [at, row] of rows.entries()) row.id = at === 0 ? item.id : `${item.id}:${at}`;
  return rows;
}

// ---------------------------------------------------------------- notices

function notice(
  item: WireTimelineItem,
  level: NotificationItem["level"],
  message: string,
): NotificationItem {
  return {
    kind: "notification",
    sourceType: level === "error" ? "error" : "notification",
    id: item.id,
    timelineCursor: { epoch: RUST_TIMELINE_EPOCH, seq: item.index, anchorSeq: item.index },
    timestamp: new Date(item.created_at),
    level,
    message,
  };
}

/**
 * `system {text, provider_switch: {from_provider, to_provider, from_model?, to_model?,
 * from_session_id?, context}}` from `agent.provider.switch`: the provider switch row, which the
 * composer's pending switch row reconciles against.
 */
function systemRows(item: WireTimelineItem): StreamItem[] {
  const switched = providerSwitchRow(item);
  if (switched) return [switched];
  if (item.data.rewind && typeof item.data.rewind === "object") {
    return [{ ...notice(item, "info", String(item.data.text ?? "")), rewindMarker: true }];
  }
  return [notice(item, "info", String(item.data.text ?? item.data.message ?? ""))];
}

function providerSwitchRow(item: WireTimelineItem): ProviderSwitchItem | null {
  const data = item.data.provider_switch;
  if (!data || typeof data !== "object") return null;
  const sw = data as Table;
  const from = str(sw.from_provider);
  const to = str(sw.to_provider);
  if (!from || !to) return null;
  const ctx = (sw.context && typeof sw.context === "object" ? sw.context : {}) as Table;
  const charCount = num(ctx.char_count) ?? 0;
  return {
    kind: "provider_switch",
    id: item.id,
    timelineCursor: { epoch: RUST_TIMELINE_EPOCH, seq: item.index, anchorSeq: item.index },
    timestamp: new Date(item.created_at),
    fromProvider: from,
    toProvider: to,
    fromModel: str(sw.from_model) ?? null,
    toModel: str(sw.to_model) ?? null,
    fromSessionId: str(sw.from_session_id) ?? null,
    context: {
      includedItems: num(ctx.included_items) ?? 0,
      truncated: ctx.truncated === true,
      charCount,
      budgetChars: num(ctx.budget_chars) ?? charCount,
    },
  };
}

/** `seeded_from {agent: "<host>/<id>", rev, mode}`: the agent started from another's transcript. */
export function seededFromData(data: Table): SeededFrom {
  const rev = num(data.rev);
  return {
    agent: str(data.agent) ?? "",
    ...(rev !== undefined ? { rev } : {}),
    mode: data.mode === "summary" ? "summary" : "full",
  };
}

/**
 * The notice's plain text, for copy and search. It names the source by its agent id; the chat row
 * (rust-v2/seeded-from.tsx) shows the source's title instead.
 */
export function seededFromMessage(data: Table, agentName?: string): string {
  const ref = str(data.agent) ?? "?";
  const agent = agentName ?? ref.slice(ref.lastIndexOf("/") + 1);
  const rev = num(data.rev);
  const summary = data.mode === "summary";
  if (rev === undefined) {
    return i18n.t(summary ? "rustV2.agent.seededFrom.summary" : "rustV2.agent.seededFrom.full", {
      agent,
    });
  }
  return i18n.t(
    summary ? "rustV2.agent.seededFrom.summaryAtRev" : "rustV2.agent.seededFrom.fullAtRev",
    { agent, rev },
  );
}

/**
 * `data.from_agent = "<host>/<id>"`: the prompt came from another agent (`agent.prompt` by an
 * agent). The chat attributes it the way the TypeScript daemon's agent messages are attributed.
 * A thread delivery (`sender: "thread:<id>"`) has no agent and says so in its text.
 */
export function promptSender(data: Table): AgentMessage["sender"] | undefined {
  const ref = str(data.from_agent);
  if (!ref) return undefined;
  const slash = ref.lastIndexOf("/");
  if (slash < 0) return { id: ref };
  const id = ref.slice(slash + 1);
  const serverId = ref.slice(0, slash);
  if (!id) return undefined;
  return serverId ? { id, serverId } : { id };
}

/** Caller token names are separate from agent and automation senders. */
function otherClientCaller(
  raw: unknown,
  callerName: string | null | undefined,
): string | undefined {
  const name = str(raw);
  if (!name || name === callerName) return undefined;
  if (
    ["agent", "daemon", "internal", "schedule", "thread", "unattended", "auto"].includes(name) ||
    name.startsWith("schedule:") ||
    name.startsWith("thread:")
  ) {
    return undefined;
  }
  return name;
}

// ---------------------------------------------------------------- rows

/**
 * A thread delivery prompt names the post's author (rust/crates/threads/src/api.rs): `New post in
 * thread "<title>" from <author>:`. Your own posts name you by your token, which reads as someone
 * else; this says "You" instead, as the thread does.
 */
export function threadDeliveryText(text: string, callerName: string | null | undefined): string {
  if (!callerName) return text;
  const lineEnd = text.indexOf("\n");
  const firstLine = lineEnd < 0 ? text : text.slice(0, lineEnd);
  const suffix = ` from ${callerName}:`;
  if (!firstLine.startsWith("New post in thread ") || !firstLine.endsWith(suffix)) return text;
  const you = i18n.t("rustV2.threads.you");
  return `${firstLine.slice(0, -suffix.length)} from ${you}:${lineEnd < 0 ? "" : text.slice(lineEnd)}`;
}

export interface TimelineRowOptions {
  /** This client's name on the daemon (`TopicSource.callerName`), to show its own posts as yours. */
  callerName?: string | null;
}

/** The id Paseo RS gives the owner's account, as the TS daemon names its root account. */
const OWNER_ACCOUNT_ID = "owner";

/**
 * The account the prompt's origin names, as the TS-shaped author. Paseo RS hosts list no accounts
 * yet, so the label is the owner's or the account id.
 */
function promptAuthor(data: Record<string, unknown>): UserMessageItem["author"] {
  const origin = data.origin;
  if (!origin || typeof origin !== "object") return undefined;
  const accountId = str((origin as Record<string, unknown>).account_id);
  if (!accountId) return undefined;
  return { accountId, label: accountId === OWNER_ACCOUNT_ID ? "Owner" : accountId };
}

/**
 * `data.uploaded_images`: the prompt's images as files the host saved, read back with `file.read` as the
 * TypeScript daemon's uploaded images are. Older items hold only a count and show none.
 */
function promptImages(data: Record<string, unknown>): Pick<UserMessageItem, "images"> {
  if (!Array.isArray(data.uploaded_images)) return {};
  const uploaded: UploadedImage[] = [];
  for (const raw of data.uploaded_images) {
    const fields = (raw ?? {}) as Record<string, unknown>;
    const id = str(fields.id);
    const path = str(fields.path);
    if (!id || !path) continue;
    uploaded.push({
      id,
      path,
      fileName: str(fields.fileName) ?? "image",
      mimeType: str(fields.mimeType) ?? "",
      size: num(fields.size) ?? 0,
    });
  }
  const images = toDaemonUploadedImageAttachments(uploaded);
  return images ? { images } : {};
}

function userMessageRow(
  item: WireTimelineItem,
  options: TimelineRowOptions,
  timelineCursor: UserMessageItem["timelineCursor"],
  timestamp: Date,
): UserMessageItem {
  const sender = promptSender(item.data);
  const fromThread = str(item.data.sender)?.startsWith("thread:") ?? false;
  const caller = sender ? undefined : otherClientCaller(item.data.sender, options.callerName);
  const author = sender ? undefined : promptAuthor(item.data);
  return {
    kind: "user_message",
    id: item.id,
    messageId: item.id,
    timelineCursor,
    text: fromThread ? threadDeliveryText(textOf(item), options.callerName) : textOf(item),
    timestamp,
    ...(sender ? { sender } : {}),
    ...(caller ? { callerName: caller } : {}),
    ...(author ? { author } : {}),
    ...promptImages(item.data),
    ...(item.data.external === true ? { imported: true } : {}),
    ...(item.data.steered === true ? { steered: true } : {}),
    ...(str(item.data.steer_id) ? { steerId: str(item.data.steer_id) } : {}),
    ...revOf(item),
  };
}

/** TS `NOTIFICATION_TOOL_NAMES` (agent-messages/envelope.ts): each notice event is its own tool. */
const NOTICE_TOOL_NAMES: Record<string, string> = {
  finished: "agent_finished",
  errored: "agent_errored",
  "permission-required": "agent_needs_permission",
  closed: "agent_closed",
};

/**
 * `data.notice`: an agent subscription's notice about `data.from_agent` (rust/API.md, "Agent
 * subscriptions"). The TS daemon projects these as completed plain-text tool calls, and so does
 * this.
 */
function noticeEvent(item: WireTimelineItem): AgentTimelineItem | null {
  const name = NOTICE_TOOL_NAMES[str(item.data.notice) ?? ""];
  if (!name) return null;
  const sender = promptSender(item.data);
  return {
    type: "tool_call",
    callId: `paseo-agent-message:${item.id}`,
    name,
    status: "completed",
    error: null,
    detail: {
      type: "plain_text",
      label: str(item.data.from_title) ?? sender?.id,
      text: textOf(item),
      icon: "bot",
    },
  } as AgentTimelineItem;
}

export function toStreamItems(
  item: WireTimelineItem,
  provider: AgentProvider,
  options: TimelineRowOptions = {},
): StreamItem[] {
  const timelineCursor = { epoch: RUST_TIMELINE_EPOCH, seq: item.index, anchorSeq: item.index };
  const timestamp = new Date(item.created_at);
  switch (item.kind) {
    case "user_message": {
      const notified = noticeEvent(item);
      if (notified) return reducedRows(item, notified, provider);
      return [userMessageRow(item, options, timelineCursor, timestamp)];
    }
    case "assistant_message": {
      const row: AssistantMessageItem = {
        kind: "assistant_message",
        id: item.id,
        messageId: item.id,
        timelineCursor,
        text: textOf(item),
        timestamp,
        ...(Array.isArray(item.data.answer_to_steers)
          ? {
              answerToSteers: item.data.answer_to_steers.filter(
                (id): id is string => typeof id === "string" && id.length > 0,
              ),
            }
          : {}),
        ...reactionsOf(item, options.callerName),
        ...revOf(item),
      };
      return [row];
    }
    case "thought": {
      const row: ThoughtItem = {
        kind: "thought",
        id: item.id,
        timelineCursor,
        text: textOf(item),
        timestamp,
        status: item.done ? "ready" : "loading",
      };
      return [row];
    }
    case "tool_call":
      return reducedRows(item, toolCallEvent(item), provider);
    case "plan":
      return reducedRows(item, planEvent(item), provider);
    case "system":
      return systemRows(item);
    case "error":
      return [notice(item, "error", String(item.data.message ?? "error"))];
    case "seeded_from":
      return [
        {
          ...notice(item, "info", seededFromMessage(item.data)),
          seededFrom: seededFromData(item.data),
        },
      ];
    case "permission": {
      const by = item.done
        ? otherClientCaller(item.data.answered_by, options.callerName)
        : undefined;
      return by
        ? [
            notice(
              item,
              "info",
              i18n.t("rustV2.callerAttribution.permissionAnsweredBy", { caller: by }),
            ),
          ]
        : [];
    }
    case "turn_end": {
      const by =
        item.data.reason === "cancelled"
          ? otherClientCaller(item.data.cancelled_by, options.callerName)
          : undefined;
      return by
        ? [notice(item, "info", i18n.t("rustV2.callerAttribution.cancelledBy", { caller: by }))]
        : [];
    }
    default:
      return [];
  }
}

interface CachedRows {
  provider: AgentProvider;
  /** Notices are translated when mapped. */
  language: string;
  callerName: string | null;
  rows: readonly StreamItem[];
}

const rowsByItem = new WeakMap<WireTimelineItem, CachedRows>();
/** A row moved to its turn's end; keyed by the row, then by the end time. */
const stretchedRows = new WeakMap<StreamItem, { at: number; row: StreamItem }>();

function cachedRows(
  item: WireTimelineItem,
  provider: AgentProvider,
  options: TimelineRowOptions,
): readonly StreamItem[] {
  const cached = rowsByItem.get(item);
  const { language } = i18n;
  const callerName = options.callerName ?? null;
  if (
    cached &&
    cached.provider === provider &&
    cached.language === language &&
    cached.callerName === callerName
  ) {
    return cached.rows;
  }
  const rows = toStreamItems(item, provider, options);
  rowsByItem.set(item, { provider, language, callerName, rows });
  return rows;
}

/**
 * Items carry their start time only. The row before a `turn_end` takes the turn's end time, so
 * the chat's turn duration (timeline/turn-time.ts) counts the whole reply.
 */
function stretchTo(row: StreamItem, at: number): StreamItem {
  if (row.kind === "user_message" || row.timestamp.getTime() >= at) return row;
  const cached = stretchedRows.get(row);
  if (cached && cached.at === at) return cached.row;
  const stretched = { ...row, timestamp: new Date(at) } as StreamItem;
  stretchedRows.set(row, { at, row: stretched });
  return stretched;
}

/** A trailing item still streaming: its row belongs in the head, which changes every frame. */
function isLive(item: WireTimelineItem): boolean {
  return !item.done && (item.kind === "assistant_message" || item.kind === "thought");
}

export interface TimelineRows {
  /** Settled rows; an unchanged list keeps its array, so the chat's tail walks stay cached. */
  tail: StreamItem[];
  /** The trailing rows still streaming. */
  head: StreamItem[];
}

/** The chat's tail and head from the items held, oldest first. */
export function toTimelineRows(
  items: readonly WireTimelineItem[],
  provider: AgentProvider,
  options: TimelineRowOptions = {},
): TimelineRows {
  let split = items.length;
  while (split > 0 && isLive(items[split - 1] as WireTimelineItem)) split -= 1;
  const tail: StreamItem[] = [];
  const head: StreamItem[] = [];
  items.forEach((item, at) => {
    const into = at < split ? tail : head;
    if (item.kind === "turn_end") {
      const last = tail.length - 1;
      if (last >= 0 && into === tail) {
        tail[last] = stretchTo(tail[last] as StreamItem, item.created_at);
      }
      return;
    }
    for (const row of cachedRows(item, provider, options)) into.push(row);
  });
  return { tail, head };
}

/**
 * When the turn in progress began: the `created_at` of the user item that opened it, the last
 * prompt not steered into a running turn. Undefined when a `turn_end` follows it, or no prompt is
 * held. The daemon pushes that item before it marks the agent running.
 */
export function openTurnStartedAt(items: readonly WireTimelineItem[]): number | undefined {
  for (let at = items.length - 1; at >= 0; at -= 1) {
    const item = items[at] as WireTimelineItem;
    if (item.kind === "turn_end") return undefined;
    if (item.kind === "user_message" && item.data.steered !== true) return item.created_at;
  }
  return undefined;
}
