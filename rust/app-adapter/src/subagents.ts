// Provider subagents: the Rust daemon's `agent.subagents` / `agent.subagent.timeline`
// (rust/API.md) as the app's `agent.provider_subagents.*` payloads.

import type { AgentTimelineItem } from "@getpaseo/protocol/agent-types";
import type { ProviderSubagentDescriptorPayload } from "@getpaseo/protocol/messages";
import { iso, toToolDetail } from "./map";
import type { TimelineItem } from "./wire";

export interface WireSubagent {
  id: string;
  parent_subagent_id?: string;
  title?: string;
  description?: string;
  status: "running" | "completed" | "failed" | "canceled";
  tool_call_id?: string;
  subtitle?: string;
  created_at: number;
  updated_at: number;
  archived_at?: number;
}

export interface WireSubagentList {
  subagents: WireSubagent[];
  /** The parent or a subagent is running: the list may still change. */
  active: boolean;
}

export interface WireSubagentTimeline {
  descriptor?: WireSubagent;
  items: TimelineItem[];
  has_older: boolean;
  has_newer: boolean;
}

/** Subagent timelines are read from transcripts whose item indexes never change. */
export const SUBAGENT_EPOCH = "rs-transcript";

/** The app's seq for an item: indexes start at 0, seqs at 1. */
export function subagentSeq(item: TimelineItem): number {
  return item.index + 1;
}

export function toSubagentDescriptor(
  s: WireSubagent,
  parentAgentId: string,
  provider: string,
  cwd: string | null,
): ProviderSubagentDescriptorPayload {
  return {
    id: s.id,
    parentAgentId,
    parentSubagentId: s.parent_subagent_id ?? null,
    provider,
    title: s.title ?? null,
    description: s.description ?? null,
    status: s.status,
    createdAt: iso(s.created_at),
    updatedAt: iso(s.updated_at),
    archivedAt: s.archived_at == null ? null : iso(s.archived_at),
    toolCallId: s.tool_call_id ?? null,
    cwd,
    subtitle: s.subtitle ?? null,
  };
}

function str(v: unknown): string | undefined {
  return typeof v === "string" && v.length > 0 ? v : undefined;
}

function toolStatus(v: unknown): "running" | "completed" | "failed" | "canceled" {
  switch (v) {
    case "failed":
      return "failed";
    case "pending":
    case "in_progress":
    case "running":
      return "running";
    case "canceled":
    case "cancelled":
      return "canceled";
    default:
      return "completed";
  }
}

/** The app's timeline item for a daemon one; `null` for kinds the subagent panel has no row for. */
export function toSubagentTimelineItem(item: TimelineItem): AgentTimelineItem | null {
  const d = item.data;
  const text = typeof d.text === "string" ? d.text : "";
  switch (item.kind) {
    case "user_message":
      return { type: "user_message", text, messageId: item.id };
    case "assistant_message":
      return { type: "assistant_message", text };
    case "thought":
      return { type: "reasoning", text };
    case "tool_call": {
      const base = {
        type: "tool_call" as const,
        callId: str(d.tool_call_id) ?? item.id,
        name: str(d.tool_name) ?? str(d.title) ?? "tool",
        detail: toToolDetail(item),
      };
      const status = toolStatus(d.status);
      return status === "failed"
        ? { ...base, status, error: d.error ?? null }
        : { ...base, status, error: null };
    }
    case "error":
      return { type: "error", message: text || (str(d.message) ?? "") };
    case "system":
      return text ? { type: "notification", level: "info", message: text } : null;
    default:
      return null;
  }
}
