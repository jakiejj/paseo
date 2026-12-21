import type { View } from 'react-native';
import { type SpanLineRect } from '../spanRects';
import type { MarkdownStyle, Md4cFlags } from '../types/MarkdownStyle';
import type { EnrichedMarkdownTextProps, StreamingConfig, ContextMenuItem, SelectionMenuConfig, SelectionMenuPluralLabels } from '../types/MarkdownTextProps';
import type { LinkPressEvent, LinkLongPressEvent, LinkContextMenuEvent, ImagePressEvent, TaskListItemPressEvent, CopyPressEvent, LatexErrorEvent, CodeBlockPressEvent } from '../types/events';
export type { MarkdownStyle, Md4cFlags };
export type { EnrichedMarkdownTextProps, StreamingConfig, ContextMenuItem, SelectionMenuConfig, SelectionMenuPluralLabels, };
export type { LinkPressEvent, LinkLongPressEvent, LinkContextMenuEvent, ImagePressEvent, TaskListItemPressEvent, CopyPressEvent, LatexErrorEvent, CodeBlockPressEvent, };
/** The imperative handle of `EnrichedMarkdownText` on iOS: layout queries over the rendered text. */
export type { SpanLineRect } from '../spanRects';
export interface EnrichedMarkdownTextInstance {
    /**
     * Line boxes of the rendered text from `start` to `end` (UTF-16 offsets into the text as
     * laid out, one line per source line), in window coordinates, one per line. Empty when the
     * range has no text or the platform has no layout query.
     */
    getSpanRects: (quote: string, occurrence: number) => Promise<SpanLineRect[]>;
  measureSpanHostLayout: (ancestor: View) => Promise<{ x: number; y: number } | null>;
}
export declare const EnrichedMarkdownText: import("react").ForwardRefExoticComponent<EnrichedMarkdownTextProps & import("react").RefAttributes<EnrichedMarkdownTextInstance>>;
export default EnrichedMarkdownText;
