# In-place quoted replies

### Compose and send

- **Quote Reply** opens an editor beside the selected span on desktop and below the source message on mobile. Mark the quoted span while editing.
- **Enter** sends the reply from the quote editor. **Command+Enter** or **Ctrl+Enter** appends the quote and reply to the chat draft without sending. **Shift+Enter** adds a line. Disable sending an empty reply.
- Dictation uses the composer's recorder (`useDictation`) and controls (`DictationControls`), transcribed by the host. The selection bar starts its emoji row with a mic, styled like the emojis: it opens the quote editor already recording, without raising the keyboard. The editor has the same mic for later recordings. The live transcript shows in the editor; **Insert transcription** adds it to the reply for review; the mic, now a send arrow, inserts it and sends the reply. While recording, the editor is read-only, Escape stops the recording, and losing focus does not close the draft (on a phone, a read-only field gives up focus). A recording that cannot start leaves the editor focused for typing.
- Typed replies, dictated sends and quick emoji use the main chat’s send behavior. Command-click or Ctrl-click an emoji to append the quote and emoji to the chat draft without posting a reaction. Shift-clicking an emoji or Shift, Command or Ctrl-clicking the dictation send arrow uses the main composer's alternate send action, matching its Mod+Enter shortcut. Shift+Enter continues to add a line in the editor. A quick reaction sends the selected passage and the literal emoji. Read 👍 as agreement, 👎 as disagreement, ❓ as a request for clarification, 🤔 as a reason to reconsider and ✋ as a request to pause. Use Stop to cancel a running turn. Leave the main composer's draft, attachments, and focus alone. The agent's answer appears in the main timeline.
- Collapse the editor into a 💬 chip after the send is accepted. While pending, prevent duplicate submissions. If sending fails, keep the draft visible with an inline error and a retry action.

### Shared quote chip

- Use one quote-chip component for reactions and replies. It owns placement, the shared dotted underline, span highlighting, and mouse, keyboard, and touch interaction. Use the same positioning and fallback rules for both. When a span cannot be located reliably, place its chip below the source message.
- Every chip on a span, emoji or 💬, highlights the source span on hover, focus, or activation, and opens the same card: the quote, then each reply and each reaction sent on it. The **reply chip** uses 💬. Distinguish them by stored type so 💬 can still be an ordinary reaction.
- The reply chip is labeled **View quoted reply** for assistive technology. Hover or focus previews the text. Click, keyboard activation, or tap pins the popover open so the text can be selected. Escape, outside click, or **Close** dismisses it. Use a sheet on a narrow screen.
- The first assistant message that answers a quoted reply shows a ↩ chip with the user’s question above the answer. Show one chip per quoted reply in prompt order. Include answered emoji reactions. Keep the chip and its answer visible when later messages in the same turn fold.
- Hover or focus the answer chip to preview the original passage and reply. Click to jump back. On touch, tap for a sheet with **Jump to original**. Highlight the quoted span briefly. When the span has no measured position, land on its message.

### Persistence and acceptance

- Store the quote snapshot and its source message ID and span with the sent reply. Both entry points open the saved quote and reply after reload. The chronological reference remains available when the source message is outside loaded history. The accepted outgoing message ID identifies both chips.
- Verify typed send and dictation on desktop and mobile, draft preservation and deduplication on failed or repeated sends, shared placement for wrapped quotes, hover and keyboard preview, tap and dismiss behavior, and restoration after reload. Check that an ordinary 💬 reaction keeps its reaction behavior.

## Delivery and compatibility

The outgoing user message owns the quote metadata. Store it with the same operation that accepts
the message, including when the daemon queues it. The provider receives the formatted quote and reply
as ordinary message text. The timeline reads the structured metadata to render the collapsed chip.
An old client can display the original message as regular text.

Use the same request ID when retrying an ambiguous send. Reconcile accepted sends with history
before trying a new request. A host that cannot preserve the metadata keeps the existing composer
handoff, so an accepted reply can always be reopened after a reload.

## Reply chips today

Until the metadata below exists, the chat reads replies back from its own history
(`assistant-selection-copy/quote-replies.ts`). Every prompt carries its quotes as block quotes,
whether it was sent from the quote reply input or the composer, so this covers both. Each block
quote and the text after it is a reply, filed under the newest earlier agent reply whose rendered
text has the quote, on its first occurrence. A reply that is a quick emoji, or matches a stored
reaction on the same quote, is a reaction and gets no 💬. The selection bar stores the chip with
`agent.reaction.add` before sending through the same quote handler as typed replies. Omit `text`
from that call so the daemon does not send a second prompt. The scan keeps reactions for the
card’s send times and jumps to answers.

Replies to a span join its reaction group, so one chip row and one underline serve both. The 💬 chip
shows the count when there is more than one reply. Any chip in the group opens one card for the
span, newest first: each reply (two lines), each time an emoji was sent (the emoji and who sent it,
from the daemon's `by` on the chip; your own show as "You"), and for every row when it was sent and
"Jump to answer". For Codex steers with a recorded client ID, use the first message started after
Codex echoes that ID. Output from the previous model call can arrive after the steer was accepted.
Leave the answer unlinked until the matching message arrives. For other prompts and older history,
use the first assistant message after the prompt in the same turn. A mouse-like
pointer opens the card on hover; a press or tap opens it in an `AdaptiveModalSheet`. The card and the sheet render through portals,
which React context does not cross, so their callers read the jump action and pass it in.

### Hidden from the chat

A prompt that is only quote replies and reactions, each found in an earlier reply, with no text
before the first quote and no images or attachments, does not render as a user message. It lives
in the chips. Anything else stays in the chat and still lists its replies on the chip, so no prompt
disappears without one. The agent's answer renders where it falls.

Hiding is display only. The prompt is sent and stored unchanged, so other clients, search, rewind
and the daemon see it. `agent-stream/presentation.ts` drops the rows after turns fold, because a
hidden prompt can still host its turn's summary row. It keeps the row arrays' identity while the
hidden set is unchanged, so the history window and list state survive live updates, and maps each
hidden row to the next shown one so the reading anchor and outline do not land on a row that is not
there. The scan runs over the loaded stream before presentation and is reused by identity.

A reply or reaction is pending while its prompt is unsent, its turn is running, or the Rust daemon
still queues it (`agent.queue`). A pending 💬 chip is dashed and dimmed. A row jumps only when the
agent answered; otherwise it says why: waiting, no answer (the turn ended without a message), or,
for an emoji chip with no prompt left in the chat (removed from the queue), never sent.

## Implementation checklist

- [x] Give the inline editor an asynchronous send contract, with pending feedback, duplicate protection, and retryable errors.
- [x] Dictate into the quote editor with the composer's recorder and controls.
- [ ] Add durable quote-reply metadata to the accepted user message and its timeline projection. Keep metadata separate from provider prompt text and gate direct in-place submission on host support.
- [x] Route the inline editor through the main chat submit path without changing the main draft, attachments, or focus.
- [x] Render the reply and reaction chips through the same placement and interaction code (derived from history, above).
- [x] Link the original passage and the first answer in both directions for loaded quote replies.
- [ ] Verify reload, history paging, wrapped spans, and typed and dictated sends on desktop and mobile. Verify rollout.
