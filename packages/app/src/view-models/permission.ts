// A Rust daemon permission request (`agent.permissions`, with its timeline items) as the app's
// permission card. The TypeScript daemon sends the app's shape as it is.

import type { AgentPermissionRequest, ToolCallDetail } from "@getpaseo/protocol/agent-types";
import type { WirePendingPermission, WireTimelineItem } from "@/subscriptions/wire";
import { toolCallDetail, wireMcpTool } from "./timeline";

type Table = Record<string, unknown>;

function str(value: unknown): string | undefined {
  return typeof value === "string" && value.length > 0 ? value : undefined;
}

/** ACP option kinds: allow_once, allow_always, reject_once, reject_always. */
function isAllowKind(kind: string): boolean {
  return kind.startsWith("allow");
}

function permissionKind(question: boolean, plan: boolean): "question" | "plan" | "tool" {
  if (question) return "question";
  return plan ? "plan" : "tool";
}

/**
 * The question form's `input.questions` from the item's `detail.questions`. The form needs a
 * `header` on each question and keys its answers by it, so headers are made unique (`Path (2)`).
 * `field` is the daemon's name for the question, which its answers are keyed by.
 */
function questionFormInput(detail: ToolCallDetail | undefined): Table[] | undefined {
  const raw = (detail as { questions?: unknown } | undefined)?.questions;
  if (!Array.isArray(raw) || raw.length === 0) return undefined;
  const headers = new Set<string>();
  return raw.map((entry) => {
    const q = (entry && typeof entry === "object" ? entry : {}) as Table;
    const base = str(q.header) ?? String(q.question ?? "");
    let header = base;
    for (let n = 2; headers.has(header); n++) header = `${base} (${n})`;
    headers.add(header);
    const out: Table = {
      question: q.question,
      header,
      options: Array.isArray(q.options) ? q.options : [],
      multiSelect: q.multiSelect === true,
      allowOther: q.allowOther !== false,
    };
    const field = str(q.field);
    if (field) out.field = field;
    return out;
  });
}

/** The permission item a row names, as the row describes it, for when the timeline lacks it. */
function rowItem(row: WirePendingPermission): WireTimelineItem {
  return {
    id: row.item_id,
    agent_id: row.agent_id,
    index: -1,
    kind: "permission",
    done: false,
    created_at: row.created_at,
    data: {
      request_id: row.request_id,
      title: row.title,
      options: row.options,
      ...(row.questions
        ? {
            question: true,
            detail: { type: "plain_text", label: row.title, questions: row.questions },
          }
        : {}),
    },
  };
}

/**
 * The card for a pending permission. `item` is its `permission` timeline item, which carries the
 * ACP tool call (`kind`, `input`, `detail`); older daemons only name the call, so `tool`, the
 * call's own item, stands in. Without either the card shows the row's title and options.
 */
export function toPermissionRequest(
  row: WirePendingPermission,
  provider: string,
  item?: WireTimelineItem,
  tool?: WireTimelineItem,
): AgentPermissionRequest {
  const permission = item ?? rowItem(row);
  const source = permission.data.kind !== undefined || permission.data.detail ? permission : tool;
  const detail = source ? toolCallDetail(source) : undefined;
  let input = source?.data.input as Table | undefined;
  if (input !== undefined && (typeof input !== "object" || input === null)) input = undefined;
  // The card shows a plan from `input.plan`, and a plan request as a plan card.
  const plan = detail?.type === "plan" ? detail.text : undefined;
  if (plan !== undefined) input = { ...input, plan };
  // A question (an ACP form elicitation, such as AskUserQuestion) is the app's question form.
  const questions = permission.data.question === true ? questionFormInput(detail) : undefined;
  if (questions) input = { questions };
  const title = str(permission.data.title) ?? row.title;
  const mcp =
    wireMcpTool(permission.data.mcp) ?? wireMcpTool(row.mcp) ?? wireMcpTool(tool?.data.mcp);
  return {
    id: row.request_id,
    provider,
    name: title || "permission",
    ...(mcp ? { mcp } : {}),
    kind: permissionKind(questions !== undefined, plan !== undefined),
    title,
    ...(detail ? { detail } : {}),
    ...(input ? { input } : {}),
    actions: row.options.map((o) => ({
      id: o.id,
      label: o.name,
      behavior: isAllowKind(o.kind) ? ("allow" as const) : ("deny" as const),
    })),
  };
}
