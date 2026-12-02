// The chat outline's prompt index and chat find's locations for a Rust daemon agent, computed from
// its timeline items. The TypeScript daemon answers `agent.timeline.list_prompts` and
// `agent.timeline.search` itself (packages/server/src/server/agent/timeline-prompt-index.ts,
// chat-search/index.ts); the Rust daemon has neither, so the app runs the same rules on the items.
//
// A location's and a prompt's `seq` is the item's `index`, the seq of its row's `timelineCursor`
// (view-models/timeline.ts).

import type {
  AgentTimelinePromptIndexPayload,
  AgentTimelineSearchPayload,
} from "@getpaseo/client/internal/daemon-client";
import type { WireTimelineItem } from "@/subscriptions/wire";
import { createMarkdownParser } from "@/utils/markdown-parser";

const PROMPT_PREVIEW_MAX_LENGTH = 120;

/** What the index and search keep of an item: user and assistant text only. */
export interface TimelineTextItem {
  index: number;
  role: "user" | "assistant";
  text: string;
  createdAt: number;
}

export type TimelinePrompt = AgentTimelinePromptIndexPayload["prompts"][number];
export type TimelineSearchLocation = AgentTimelineSearchPayload["locations"][number];

/** The item's text, if the index or search reads it. */
export function toTimelineTextItem(item: WireTimelineItem): TimelineTextItem | null {
  if (item.kind !== "user_message" && item.kind !== "assistant_message") return null;
  return {
    index: item.index,
    role: item.kind === "user_message" ? "user" : "assistant",
    text: typeof item.data.text === "string" ? item.data.text : "",
    createdAt: item.created_at,
  };
}

function promptPreview(text: string): string {
  const collapsed = text.replace(/\s+/g, " ").trim();
  if (collapsed.length <= PROMPT_PREVIEW_MAX_LENGTH) return collapsed;
  return `${collapsed.slice(0, PROMPT_PREVIEW_MAX_LENGTH - 1)}…`;
}

/** Every user message, oldest first. */
export function timelinePrompts(items: readonly TimelineTextItem[]): TimelinePrompt[] {
  return items.flatMap((item) =>
    item.role === "user"
      ? [
          {
            seq: item.index,
            timestamp: new Date(item.createdAt).toISOString(),
            preview: promptPreview(item.text),
          },
        ]
      : [],
  );
}

let markdown: ReturnType<typeof createMarkdownParser> | null = null;

/**
 * The text a reader sees in an assistant message, block by block: a match across a block boundary
 * or on Markdown syntax cannot be highlighted, so it is not counted.
 */
function searchableBlocks(text: string): string[] {
  markdown ??= createMarkdownParser({ linkify: false });
  return markdown
    .parse(text, {})
    .map((token) => {
      if (token.type === "inline") {
        return (token.children ?? [])
          .map((child) => {
            if (child.type === "text" || child.type === "code_inline") return child.content;
            if (child.type === "softbreak" || child.type === "hardbreak") return "\n";
            return "";
          })
          .join("");
      }
      if (token.type === "fence" || token.type === "code_block") return token.content;
      return "";
    })
    .filter(Boolean);
}

function searchPattern(query: string): RegExp {
  const source = query
    .trim()
    .split(/\s+/)
    .map((part) => part.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"))
    .join("\\s+");
  return new RegExp(source, "giu");
}

function countMatches(text: string, pattern: RegExp): number {
  let count = 0;
  for (const _ of text.matchAll(pattern)) count += 1;
  return count;
}

/**
 * The messages containing `query`, oldest first, with an estimate of the occurrences in each; the
 * chat replaces the estimate with the rendered count once the message is on screen.
 */
export function searchTimelineText(
  items: readonly TimelineTextItem[],
  query: string,
): TimelineSearchLocation[] {
  if (!query.trim()) return [];
  const pattern = searchPattern(query);
  const locations: TimelineSearchLocation[] = [];
  for (const item of items) {
    const raw = item.text.replace(/\r/g, "");
    const blocks = item.role === "assistant" ? searchableBlocks(raw) : [raw];
    const count = blocks.reduce((sum, block) => sum + countMatches(block, pattern), 0);
    if (count > 0) locations.push({ seq: item.index, role: item.role, count });
  }
  return locations;
}
