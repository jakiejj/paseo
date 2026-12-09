// Web: finds each reaction's quoted span in the rendered reply; placement is shared with native
// (`reaction-placement.ts`). Layout runs when the reply's text changes and when the reply resizes,
// never per frame: a resize observer on the reply is the only other trigger.

import { useCallback, useEffect, useLayoutEffect, useState, type RefObject } from "react";
import type { View } from "react-native";
import type { EnrichedMarkdownTextInstance } from "react-native-enriched-markdown";
import { lineBoxes, locateQuoteRange } from "@/assistant-selection-copy/reaction-anchor.web";
import {
  anchorReactions,
  type AnchoredReactions,
  type AnchorRect,
} from "@/assistant-selection-copy/reaction-placement";
import type { QuoteReply } from "@/assistant-selection-copy/quote-replies";
import type { ReplyReaction } from "@/types/stream";

export type {
  AnchoredReactionGroup,
  AnchoredReactions,
  AnchorRect,
} from "@/assistant-selection-copy/reaction-placement";

/** DOM measurement: the span's line boxes relative to the reply element. */
function measure(
  el: HTMLElement,
  reactions: readonly ReplyReaction[],
  replies: readonly QuoteReply[],
): AnchoredReactions {
  const base = el.getBoundingClientRect();
  return anchorReactions(
    reactions,
    (quote, occurrence) => {
      const range = locateQuoteRange(el, quote, occurrence);
      if (!range) return undefined;
      return lineBoxes(range).map<AnchorRect>((line) => ({
        left: line.left - base.left,
        top: line.top - base.top,
        width: line.width,
        height: line.height,
      }));
    },
    undefined,
    replies,
  );
}

const NO_REPLIES: readonly QuoteReply[] = [];

export function useAnchoredReactions(
  containerRef: RefObject<View | null>,
  reactions: readonly ReplyReaction[] | undefined,
  contentKey: string,
  // Native only: the text view, the row size it is placed against, and the row's width.
  _text: RefObject<EnrichedMarkdownTextInstance | null>,
  _layoutKey: string,
  _rowWidth?: number,
  replies: readonly QuoteReply[] = NO_REPLIES,
): AnchoredReactions {
  const [layout, setLayout] = useState<AnchoredReactions | null>(null);

  const place = useCallback(() => {
    const el = containerRef.current as unknown as HTMLElement | null;
    if (!el) return;
    setLayout(measure(el, reactions ?? [], replies));
  }, [containerRef, reactions, replies]);

  // Before the first layout the chips sit in the row, so nothing moves once the spans are found.
  useLayoutEffect(() => {
    place();
  }, [place, contentKey]);

  useEffect(() => {
    const el = containerRef.current as unknown as HTMLElement | null;
    if (!el || typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(() => place());
    observer.observe(el);
    return () => observer.disconnect();
  }, [containerRef, place]);

  if (layout) return layout;
  return { groups: [], unplaced: reactions ? [...reactions] : [], unplacedReplies: [...replies] };
}
