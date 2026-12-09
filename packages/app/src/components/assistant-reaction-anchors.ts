// Places a reply's reaction chips on the span they answer, as web does (`reaction-placement.ts`).
// Native asks the text view where the span's line boxes are (`assistant-selection-copy/span-rects.ts`).
// A reaction whose span cannot be measured (before layout, span not found, reply split into parts)
// stays in the chip row under the reply.

import { useCallback, useMemo, type RefObject } from "react";
import type { View } from "react-native";
import type { EnrichedMarkdownTextInstance } from "react-native-enriched-markdown";
import {
  anchorKey,
  anchorReactions,
  type AnchoredReactions,
  type ReactionBounds,
} from "@/assistant-selection-copy/reaction-placement";
import { useSpanRects, type SpanAnchor } from "@/assistant-selection-copy/span-rects";
import type { ReplyReaction } from "@/types/stream";

export type {
  AnchorRect,
  AnchoredReactionGroup,
  AnchoredReactions,
} from "@/assistant-selection-copy/reaction-placement";

// A chip's width and the space between chips in a group, for keeping a group inside the reply.
// They follow the chip style in `message.tsx` (8 px padding each side, 1 px border, a ~18 px emoji).
const CHIP_WIDTH = 36;
const CHIP_GAP = 4;

function spanAnchorsOf(reactions: readonly ReplyReaction[] | undefined): SpanAnchor[] {
  const seen = new Map<string, SpanAnchor>();
  for (const reaction of reactions ?? []) {
    const anchor = reaction.anchor;
    if (!anchor) continue;
    const key = anchorKey(anchor.occurrence, anchor.quote);
    if (!seen.has(key)) seen.set(key, { key, quote: anchor.quote, occurrence: anchor.occurrence });
  }
  return [...seen.values()];
}

export function useAnchoredReactions(
  container: RefObject<View | null>,
  reactions: readonly ReplyReaction[] | undefined,
  contentKey: string,
  text: RefObject<EnrichedMarkdownTextInstance | null>,
  layoutKey: string,
  /** The reply's width: a chip group stays inside it, since a phone has no margin past it. */
  rowWidth?: number,
): AnchoredReactions {
  const anchors = useMemo(() => spanAnchorsOf(reactions), [reactions]);
  const rects = useSpanRects(container, text, contentKey, anchors, layoutKey);
  const measure = useCallback(
    (_quote: string, _occurrence: number, key: string) => rects[key],
    [rects],
  );
  const bounds = useMemo<ReactionBounds | undefined>(
    () =>
      rowWidth && rowWidth > 0
        ? { right: rowWidth, groupWidth: (count) => count * CHIP_WIDTH + (count - 1) * CHIP_GAP }
        : undefined,
    [rowWidth],
  );

  return useMemo(() => anchorReactions(reactions, measure, bounds), [reactions, measure, bounds]);
}
