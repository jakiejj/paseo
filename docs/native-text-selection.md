# Native text selection

Keep completed assistant prose in one native text view so selection crosses paragraphs, headings and lists. The shared [Markdown renderer](markdown-renderer.md) owns that view.

## Diagrams in lists and quotes

Selection stops at a Mermaid diagram. Native extracts Mermaid fences into separate views because the library exposes no native block renderer override. A diagram inside a list or quote therefore appears outside that container, and its following prose starts a separate Markdown fragment.

Reopening a list marker or quote prefix on the following fragment cannot place the diagram inside the original container or continue its quote rule. Preserving the group requires a native block renderer hook or a host that owns the whole group. Keep native diagrams at the top level until that exists; nested grouping remains a known limitation.

## Leading inline images

Native image decoders do not support SVG badges, so the renderer shows their alt text. Pending images share the web placeholder: a reserved image box with a small centred image glyph; confirmed acquisition or decoding failures show alt text.

The native library classifies an image from the text preceding it. A raster image at the start of a paragraph uses block sizing even when text follows; the inline size setting only affects images the library recognizes as inline. Correcting that classification requires a native library change and new app builds. JavaScript-only updates retain that classification until native app builds include a library fix.

## Span rects

Native reaction chips sit after the span’s endpoint when the final line is clear and the chip fits. If there is trailing text or insufficient room, the chip stays on the same line in reserved space to the right of the reply. The quote input takes its own row below the reply. The chat scrolls that row above the composer when the keyboard opens. Native asks the text view for the span's line boxes with `Commands.requestSpanRects` and reads the answer from `onRequestSpanRectsResult` (a JSON `lines` payload, matched by `requestId`). Web measures the DOM instead.

- iOS resolves the quoted text and occurrence against the actual rendered text. Generated list markers and separators do not shift the measured span.
- `EnrichedMarkdown` (the `github` flavor the chat uses) joins its text segments with `"\n"`. A segment that is not text (code block, table, math, quote container) makes it answer no rects.
- The request reaches the text view only when the reply is one Markdown part and not a Mermaid split (`spanTextRef` in `components/markdown/renderer.tsx`). Other replies keep the under-the-reply fallback.
- Android has no command; the handle answers an empty list there. Chips without a measured position stay below the reply.
