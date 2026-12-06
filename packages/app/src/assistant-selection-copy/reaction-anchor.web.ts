// Where a reaction's quoted span sits in a rendered reply. The match runs over the reply's text
// (see quote.ts); this file maps the matched offsets back onto DOM text nodes.

import { findQuoteSpans, locateQuoteSpan } from "./quote";

// Room between a span's last character and what is placed after it: a reaction's chips or a quote's input.
export const ANCHOR_GAP = 4;

const MESSAGE_ROOT_SELECTOR = "[data-assistant-message-id]";
// Text in different blocks is separated by a space, so a quote matches across paragraphs.
const BLOCK_SELECTOR = "p,li,h1,h2,h3,h4,h5,h6,blockquote,pre,table,thead,tbody,tr,td,th,ul,ol,div";

interface TextPiece {
  node: Text;
  /** Offset of the node's first character in the reply's text. */
  start: number;
  end: number;
}

/** The reply's rendered text, and where each text node sits in it. */
function replyText(root: HTMLElement): { raw: string; pieces: TextPiece[] } {
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT | NodeFilter.SHOW_TEXT);
  const pieces: TextPiece[] = [];
  let raw = "";
  let block: Element | null = null;
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    if (node instanceof HTMLBRElement) {
      raw += " ";
      continue;
    }
    if (!(node instanceof Text) || node.data.length === 0) continue;
    const nextBlock: Element | null = node.parentElement?.closest(BLOCK_SELECTOR) ?? null;
    if (pieces.length > 0 && nextBlock !== block) raw += " ";
    block = nextBlock;
    pieces.push({ node, start: raw.length, end: raw.length + node.data.length });
    raw += node.data;
  }
  return { raw, pieces };
}

export function lineBoxes(range: Range): DOMRect[] {
  return Array.from(range.getClientRects()).filter((rect) => rect.width > 0 && rect.height > 0);
}

/** The line box a chip, or a quote's input, follows: the lowest, then the furthest right. */
export function lastLine(lines: readonly DOMRect[]): DOMRect | undefined {
  let last: DOMRect | undefined;
  for (const line of lines) {
    if (
      !last ||
      line.bottom > last.bottom ||
      (line.bottom === last.bottom && line.right > last.right)
    ) {
      last = line;
    }
  }
  return last;
}

/** The text-node point at `index` of the reply's text; `end` points just after the last character. */
function pointAt(
  pieces: readonly TextPiece[],
  index: number,
  end: boolean,
): { node: Text; offset: number } | null {
  for (const piece of pieces) {
    const inside = end
      ? index > piece.start && index <= piece.end
      : index >= piece.start && index < piece.end;
    if (inside) return { node: piece.node, offset: index - piece.start };
  }
  return null;
}

/** The range of the `occurrence`th match of `quote` in the reply `root`, or null when the text no longer has it. */
export function locateQuoteRange(
  root: HTMLElement,
  quote: string,
  occurrence: number,
): Range | null {
  const { raw, pieces } = replyText(root);
  const span = locateQuoteSpan(raw, quote, occurrence);
  if (!span) return null;
  const from = pointAt(pieces, span.start, false);
  const to = pointAt(pieces, span.end, true);
  if (!from || !to) return null;
  const range = document.createRange();
  range.setStart(from.node, from.offset);
  range.setEnd(to.node, to.offset);
  return range;
}

/** The reply element a selection sits in, or null when it is not inside one. */
export function replyRootOf(range: Range): HTMLElement | null {
  const node = range.commonAncestorContainer;
  const element = node instanceof Element ? node : node.parentElement;
  return element?.closest<HTMLElement>(MESSAGE_ROOT_SELECTOR) ?? null;
}

/**
 * Which occurrence of `quote` the selection is, counted the way `locateQuoteRange` counts. Undefined
 * when the selection does not start at a match of the quote.
 */
export function occurrenceOfSelection(range: Range, quote: string): number | undefined {
  const root = replyRootOf(range);
  if (!root) return undefined;
  const { raw, pieces } = replyText(root);
  const start = selectionStart(range, pieces);
  if (start === undefined) return undefined;
  const index = findQuoteSpans(raw, quote).findIndex((span) => span.start >= start);
  return index >= 0 ? index : undefined;
}

function selectionStart(range: Range, pieces: readonly TextPiece[]): number | undefined {
  for (const piece of pieces) {
    if (piece.node === range.startContainer) return piece.start + range.startOffset;
    if (range.comparePoint(piece.node, 0) === 0) return piece.start;
  }
  return undefined;
}
