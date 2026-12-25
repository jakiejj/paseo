# Native text selection

Keep completed assistant prose in one native text view so selection crosses paragraphs, headings and lists. The shared [Markdown renderer](markdown-renderer.md) owns that view.

## GPUI desktop

The Rust engine in `packages/react-native-enriched-markdown/desktop` owns selection itself, because the renderer paints each paragraph, code block and table cell as a separate run of text. `selection.rs` reads them as one document top to bottom: a position is a block and a byte offset, and a selection is two positions. `selectable={false}` turns all of it off.

- A drag follows the pointer outside the text. Above the first block it reaches the start, below the last the end, and in a gap the nearest block.
- A double click selects a word and a triple click a block; a drag after either grows by that unit.
- Copy writes plain text: a line break between blocks and a tab between table cells. List markers, table borders and the code block's language label are not text, so they are not copied.
- An inline image is one character in the selection. A selection never ends inside one, and copy writes its alt text.
- A wide table or code block scrolls sideways. The pointer is mapped through the scroll offset the view tracks, so a drag on scrolled text selects the text under it.
- A press without a drag clears the selection and still fires `onLinkPress`, `onImagePress` and the other press events. A press that turns into a drag does not.

A right click on a link does not open that menu: the view sends `onLinkContextMenu` and the app opens its link menu, also when `selectable={false}`.

The view holds the selection through `InputContext::claim_selection`, so Cmd/Ctrl+C and Cmd/Ctrl+A, the right-click Copy and Select All menu, and a click anywhere else all reach it through the renderer's hooks. Selection state lives in the engine, keyed by node tag and tied to the Markdown's content hash: a relayout keeps it, a change of text drops it.

A press on the Markdown must also take keyboard focus from a text input, or the host sends Cmd/Ctrl+C and Cmd/Ctrl+A to the input. `claim_selection` does not move focus. The view is therefore `accessible` on GPUI (`src/native/hostViewProps.gpui.ts`), which lets the host focus it without adding a tab stop, as it does a `Text`. `focusable_by_default` is not an alternative: paseo-12 reads it only when props update, and it adds a tab stop.

## Tables

On Android, a long press on text inside a table cell starts native selection within that cell, so the selection action mode copies the selected text or its Markdown. Selection stays inside the cell; the table is not one selectable run. A long press on the cell background opens the whole-table menu when `enableBlockContextMenu` is on. iOS table cells are not selectable yet (upstream #1100).

## Diagrams in lists and quotes

Selection stops at a Mermaid diagram. Native cuts fences with a [renderer](markdown-renderer.md#code-fence-renderers) into separate views because the library exposes no native block renderer override. A diagram inside a list or quote therefore appears outside that container, and its following prose starts a separate Markdown fragment.

Reopening a list marker or quote prefix on the following fragment cannot place the diagram inside the original container or continue its quote rule. Preserving the group requires a native block renderer hook or a host that owns the whole group. Keep native diagrams at the top level until that exists; nested grouping remains a known limitation.

## Leading inline images

Native image decoders do not support SVG badges, so the renderer shows their alt text. Pending images share the web placeholder: a reserved image box with a small centred image glyph; confirmed acquisition or decoding failures show alt text.

The native library classifies an image from the text preceding it. A raster image at the start of a paragraph uses block sizing even when text follows; the inline size setting only affects images the library recognizes as inline. Correcting that classification requires a native library change and new app builds. JavaScript-only updates retain that classification until native app builds include a library fix.

## Selection bar

Selecting reply text shows one bar on every platform: Quote, then the quick emojis (`assistant-selection-copy/selection-bar.tsx`). Web reads the DOM selection and puts the bar above it. iOS keeps its system edit menu (Copy, Look Up, Share) next to the selection, so the native bar goes below the selection, or on whichever side keeps it clear of that menu, past the menu if neither side fits. Both use `placeSelectionBar`.

iOS puts the menu above the selection, but below it when there is no room above, and inside a selection that fills the screen, so no fixed side stays clear of it. The text view hears the menu show and hide (`textView:willPresentEditMenuWithAnimator:`, iOS 16) and sends the selection again with `editMenuShown` and the menu's frame. UIKit has no API for that frame: `ENRMEditMenuFrameInWindow` looks for the menu's views by class name (`_UIEditMenu…`). When it finds none, or the binary predates the fields, the app predicts the menu from that above-or-below rule (`predictEditMenu`). A shown bar moves only when a reported menu covers it, never back when the menu hides: tapping the bar dismisses the menu, and a bar that moved then would slip from under the tap.

Native learns the selection from the library's `onTextSelectionChange` event: the selected text and its box in window coordinates. Passing the handler sets the native `customSelectionActions` prop, which also takes Quote and the emojis out of the edit menu. A binary built before the event ignores the prop and never fires the event, so a JavaScript update on an old binary keeps those items in the edit menu. Android has no event and always uses the menu items.

A reply that loses its selection reports it only from the text view that reported it, so moving the selection between text views of one reply does not hide the new bar. The bar waits 250 ms for the selection to settle, and hides when the list starts to scroll or a touch lands outside it. Unlike web, an emoji leaves the native selection in place: the library has no command to clear it.

## Span rects

Reaction chips go where they go on web: just after the last line of the quoted span, over any text that follows it, with every reaction on that span in one group and a dotted underline on each of its lines. `assistant-selection-copy/reaction-placement.ts` owns that rule for both platforms; each platform only measures the span's line boxes. Native also keeps a group inside the reply, since a phone has no margin past it. The quote input takes its own row below the reply, and the chat scrolls that row above the composer when the keyboard opens.

Native asks the text view for the line boxes with `Commands.requestSpanRects` and reads the answer from `onRequestSpanRectsResult` (a JSON `lines` payload, matched by `requestId`). Web measures the DOM.

- iOS finds the quote in the rendered text, so generated list markers and separators do not shift the span. Matching is case-sensitive and the app strips Markdown from the quote first, as web's matching does; otherwise both count different occurrences and a chip lands on another span.
- `EnrichedMarkdown` (the `github` flavor the chat uses) reads its segments in order, joined with `"\n"`, including text views nested in quote containers. A code block is drawn rather than laid out in a text view: its code counts toward occurrences but has no line boxes. Table cells and math add nothing, so a quote that also appears in a table earlier in the reply can count differently from web.
- The request reaches the text view only when the reply is one Markdown part and not a Mermaid split (`spanTextRef` in `components/markdown/renderer.tsx`). Other replies keep the under-the-reply fallback.
- Android has no command; the handle answers an empty list there. Chips without a measured position stay below the reply.
