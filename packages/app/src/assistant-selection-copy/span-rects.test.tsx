// @vitest-environment jsdom
import { renderHook, waitFor } from "@testing-library/react";
import type { RefObject } from "react";
import type { View } from "react-native";
import type { EnrichedMarkdownTextInstance } from "react-native-enriched-markdown";
import { expect, it, vi } from "vitest";
import { anchorReactions } from "./reaction-placement";
import { useSpanRects } from "./span-rects";

it("asks the text view for the rendered quote and places its boxes relative to the row", async () => {
  const getSpanRects = vi.fn(async () => [
    { x: 130, y: 210, width: 170, height: 20, lineRight: 300 },
    { x: 30, y: 230, width: 60, height: 20, lineRight: 200 },
  ]);
  const handle = {
    getSpanRects,
    measureSpanHostLayout: vi.fn(async () => ({ x: 20, y: 10 })),
  } as unknown as EnrichedMarkdownTextInstance;
  const text: RefObject<EnrichedMarkdownTextInstance | null> = { current: handle };
  const container = { current: {} as View };
  const anchors = [
    { key: "0\u0000the **database** is read", quote: "the **database** is read", occurrence: 0 },
  ];

  const { result } = renderHook(() =>
    useSpanRects(container, text, "markdown", anchors, "390x200"),
  );
  await waitFor(() => expect(Object.keys(result.current)).toHaveLength(1));

  // A quote taken on web carries Markdown; the text view only has the rendered words.
  expect(getSpanRects).toHaveBeenCalledWith("the database is read", 0);
  const lines = result.current[anchors[0]!.key]!;
  expect(lines.map(({ left, top, width }) => [left, top, width])).toEqual([
    [150, 220, 170],
    [50, 240, 60],
  ]);
  // The same placement as web: after the last line's end.
  const placed = anchorReactions(
    [{ emoji: "👍", anchor: { quote: anchors[0]!.quote, occurrence: 0 } }],
    (_quote, _occurrence, key) => result.current[key],
  );
  expect(placed.groups[0]).toMatchObject({ left: 114, top: 240, emojis: ["👍"] });
});
