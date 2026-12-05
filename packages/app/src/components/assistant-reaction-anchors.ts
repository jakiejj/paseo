// Places a reply's reaction chips on the span they answer. Only web can find that span in the
// rendered reply (`assistant-reaction-anchors.web.ts`). Everywhere else, and for a reaction whose
// span no longer occurs in the reply, the chip stays in the row under the reply. This file is that
// fallback: native has no line layout for the markdown renderer's text.

import type { RefObject } from "react";
import type { View } from "react-native";
import type { ReplyReaction } from "@/types/stream";

export interface AnchorRect {
  left: number;
  top: number;
  width: number;
  height: number;
}

/** The chips of one quoted span, and the span's line boxes. Positions are relative to the reply. */
export interface AnchoredReactionGroup {
  key: string;
  /** Just after the span's last line: where its chips start. */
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

export function useAnchoredReactions(
  _container: RefObject<View | null>,
  reactions: readonly ReplyReaction[] | undefined,
  _contentKey: string,
): AnchoredReactions {
  return { groups: [], unplaced: reactions ? [...reactions] : [] };
}
