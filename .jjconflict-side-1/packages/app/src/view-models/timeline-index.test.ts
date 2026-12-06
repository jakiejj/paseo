import { describe, expect, it } from "vitest";
import type { WireTimelineItem } from "@/subscriptions/wire";
import {
  searchTimelineText,
  timelinePrompts,
  toTimelineTextItem,
  type TimelineTextItem,
} from "./timeline-index";

function item(index: number, kind: string, text: string): WireTimelineItem {
  return {
    id: `it_${index}`,
    agent_id: "a1",
    index,
    kind,
    data: { text },
    done: true,
    created_at: Date.UTC(2026, 0, 1) + index * 1_000,
    rev: index + 1,
  };
}

function textItems(items: WireTimelineItem[]): TimelineTextItem[] {
  return items.flatMap((entry) => {
    const text = toTimelineTextItem(entry);
    return text ? [text] : [];
  });
}

describe("timeline index", () => {
  it("keeps user and assistant text only", () => {
    expect(
      textItems([
        item(0, "user_message", "hi"),
        item(1, "tool_call", "ignored"),
        item(2, "assistant_message", "hello"),
      ]),
    ).toEqual([
      { index: 0, role: "user", text: "hi", createdAt: Date.UTC(2026, 0, 1) },
      { index: 2, role: "assistant", text: "hello", createdAt: Date.UTC(2026, 0, 1) + 2_000 },
    ]);
  });

  it("lists each prompt with its time and a collapsed, bounded preview", () => {
    const long = "word ".repeat(40);
    const prompts = timelinePrompts(
      textItems([
        item(0, "user_message", "  fix\n\nthe   build "),
        item(1, "assistant_message", "done"),
        item(2, "user_message", long),
      ]),
    );

    expect(prompts[0]).toEqual({
      seq: 0,
      timestamp: "2026-01-01T00:00:00.000Z",
      preview: "fix the build",
    });
    expect(prompts[1]?.seq).toBe(2);
    expect(prompts[1]?.preview).toHaveLength(120);
    expect(prompts[1]?.preview.endsWith("…")).toBe(true);
  });

  it("counts matches per message, case-insensitively and across any whitespace", () => {
    const items = textItems([
      item(0, "user_message", "Run the Tests\nthen run the\ntests again"),
      item(1, "assistant_message", "No match here"),
      item(2, "assistant_message", "I ran `the tests`."),
    ]);

    expect(searchTimelineText(items, "the tests")).toEqual([
      { seq: 0, role: "user", count: 2 },
      { seq: 2, role: "assistant", count: 1 },
    ]);
    expect(searchTimelineText(items, "   ")).toEqual([]);
  });

  it("reads assistant Markdown as rendered: no syntax, no match across blocks", () => {
    const items = textItems([
      item(0, "assistant_message", "**bold** text\n\n# end\n\n```\ncode (x)\n```"),
    ]);

    expect(searchTimelineText(items, "bold text")).toEqual([
      { seq: 0, role: "assistant", count: 1 },
    ]);
    expect(searchTimelineText(items, "**bold**")).toEqual([]);
    expect(searchTimelineText(items, "text end")).toEqual([]);
    expect(searchTimelineText(items, "code (x)")).toEqual([
      { seq: 0, role: "assistant", count: 1 },
    ]);
  });
});
