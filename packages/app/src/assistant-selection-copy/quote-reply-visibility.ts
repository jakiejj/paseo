import { createContext } from "react";
import type { View } from "react-native";

export const QuoteReplyVisibilityContext = createContext<((row: View) => void) | null>(null);

/** Reveal only the part hidden by the bottom of the chat, without overscrolling. */
export function quoteReplyScrollTarget(input: {
  rowBottom: number;
  viewportBottom: number;
  offset: number;
  maxOffset: number;
}): number | undefined {
  const overlap = input.rowBottom + 8 - input.viewportBottom;
  if (overlap <= 0) return undefined;
  const target = Math.min(input.offset + overlap, input.maxOffset);
  return target > input.offset ? target : undefined;
}
