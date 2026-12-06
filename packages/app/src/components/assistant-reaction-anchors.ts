// Places a reply's reaction chips on the span they answer. Native asks the text view where the
// span's line boxes are (`assistant-selection-copy/span-rects.ts`). Web finds the span in the
// rendered reply (`assistant-reaction-anchors.web.ts`). A reaction whose span cannot be measured
// (before layout, span not found, call failed) stays in the chip row under the reply.

import { useMemo, type RefObject } from "react";
import { Platform, type View } from "react-native";
import type { EnrichedMarkdownTextInstance } from "react-native-enriched-markdown";
import {
  anchorKey,
  placeReactions,
  useSpanRects,
  type SpanAnchor,
} from "@/assistant-selection-copy/span-rects";
import type { ReplyReaction } from "@/types/stream";

export const NATIVE_REACTION_GUTTER = Platform.OS === "ios" ? 44 : 0;

export interface AnchorRect {
  left: number;
  top: number;
  width: number;
  height: number;
  lineRight?: number;
}

/** The chips of one quoted span, and the span's line boxes. Positions are relative to the reply. */
export interface AnchoredReactionGroup {
  key: string;
  /** After the span’s endpoint or in the gutter on its final line. */
  left: number;
  top: number;
  emojis: string[];
  highlights: AnchorRect[];
}

export interface AnchoredReactions {
  groups: AnchoredReactionGroup[];
  /** Reactions drawn in the chip row under the reply. */
  unplaced: ReplyReaction[];
}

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
  gutterLeft?: number,
): AnchoredReactions {
  const anchors = useMemo(() => spanAnchorsOf(reactions), [reactions]);
  const rects = useSpanRects(container, text, contentKey, anchors, layoutKey);

  return useMemo(
    () => placeReactions(reactions, rects, gutterLeft),
    [reactions, rects, gutterLeft],
  );
}
