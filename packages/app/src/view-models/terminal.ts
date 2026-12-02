// Terminals as the app lists them (tabs, panels, plugins), mapped from the Rust daemon's `terminals`
// topic (D10 stage 2). The TypeScript daemon sends the same shape in `list_terminals_response`.

import type { ListTerminalsResponse } from "@getpaseo/protocol/messages";
import type {
  TerminalActivity,
  TerminalActivityAttentionReason,
} from "@getpaseo/protocol/terminal-activity";
import type { WireAttention, WireTerminal, WireWorkspace } from "@/subscriptions/wire";
import type { Collection } from "@/subscriptions/collection";

export type TerminalListEntry = ListTerminalsResponse["payload"]["terminals"][number];

/** Each terminal's `terminal_waiting` item: it went quiet or finished while nobody watched. */
export function waitingByTerminal(
  items: Iterable<WireAttention>,
): ReadonlyMap<string, WireAttention> {
  const byTerminal = new Map<string, WireAttention>();
  for (const item of items) {
    if (item.kind === "terminal_waiting") byTerminal.set(item.target, item);
  }
  return byTerminal;
}

function attentionReason(reason: string | undefined): TerminalActivityAttentionReason {
  return reason === "needs_input" ? "needs_input" : "finished";
}

/**
 * Shell integration's `activity` drives the indicator: `running` is working and `needs_input` asks
 * for input. At a prompt, a `terminal_waiting` item shows its reason. Without shell integration only
 * that item shows.
 */
function terminalActivity(
  terminal: WireTerminal,
  waiting: WireAttention | undefined,
): TerminalActivity | null {
  const changedAt = waiting?.created_at ?? terminal.created_at;
  if (terminal.activity === "needs_input") {
    return { state: "attention", attentionReason: "needs_input", changedAt };
  }
  if (terminal.activity === "running") return { state: "working", changedAt };
  if (waiting) {
    return { state: "attention", attentionReason: attentionReason(waiting.reason), changedAt };
  }
  if (terminal.activity === "idle") return { state: "idle", changedAt };
  return null;
}

export function toTerminalListEntry(
  terminal: WireTerminal,
  context: { workspace: WireWorkspace | undefined; waiting: WireAttention | undefined },
): TerminalListEntry {
  return {
    id: terminal.id,
    name: terminal.script ?? terminal.title,
    title: terminal.title,
    cwd: context.workspace?.path ?? "",
    workspaceId: terminal.workspace_id,
    createdAt: new Date(terminal.created_at).toISOString(),
    isScript: terminal.script != null,
    activity: terminalActivity(terminal, context.waiting),
  };
}

export interface TerminalListScope {
  /** Only this workspace's terminals; every terminal when null. */
  workspaceId: string | null;
}

/** The terminals of one workspace (or all), oldest first, as the app lists them. */
export function toTerminalList(
  scope: TerminalListScope,
  topics: {
    terminals: Collection<WireTerminal>;
    workspaces: Collection<WireWorkspace>;
    attention: Collection<WireAttention>;
  },
): TerminalListEntry[] {
  const waiting = waitingByTerminal(topics.attention.values());
  const entries: TerminalListEntry[] = [];
  for (const terminal of topics.terminals.values()) {
    if (scope.workspaceId !== null && terminal.workspace_id !== scope.workspaceId) continue;
    entries.push(
      toTerminalListEntry(terminal, {
        workspace: topics.workspaces.get(terminal.workspace_id),
        waiting: waiting.get(terminal.id),
      }),
    );
  }
  return entries;
}
