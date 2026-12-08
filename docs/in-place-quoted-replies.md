# In-place quoted replies

### Compose and send

- **Quote Reply** opens an editor beside the selected span on desktop and below the source message on mobile. Mark the quoted span while editing.
- **Enter** and the visible **Send** button submit typed replies from the quote editor. **Shift+Enter** adds a line. Disable sending an empty reply.
- The quote editor’s microphone appends the quote and any typed reply to the existing composer draft, focuses the composer and starts dictation there. Insert and Send use the main composer’s controls.
- For typed replies sent in place, send the quote and reply as a regular message using the main chat's existing send behavior, including its busy-agent policy. Leave the main composer's draft, attachments, and focus alone. The agent's answer appears in the main timeline.
- Collapse the editor into a 💬 chip after the send is accepted. While pending, prevent duplicate submissions. If sending fails, keep the draft visible with an inline error and a retry action.

### Shared quote chip

- Use one quote-chip component for reactions and replies. It owns placement, the shared dotted underline, span highlighting, and mouse, keyboard, and touch interaction. Use the same positioning and fallback rules for both. When a span cannot be located reliably, place its chip below the source message.
- A **reaction chip** highlights the source span on hover, focus, or activation. A **reply chip** uses 💬 and also opens a preview of the original quote and the submitted reply. Both kinds highlight the source when it is visible. Distinguish them by stored type so 💬 can still be an ordinary reaction.
- The reply chip is labeled **View quoted reply** for assistive technology. Hover or focus previews the text. Click, keyboard activation, or tap pins the popover open so the text can be selected. Escape, outside click, or **Close** dismisses it. Use a sheet on a narrow screen.
- The source chip and a compact 💬 reference at the send position point to the same outgoing message. The chronological reference preserves turn order and opens the same preview.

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

## Implementation checklist

- [x] Give the inline editor an asynchronous send contract, with pending feedback, duplicate protection, and retryable errors.
- [x] Hand the quote and typed reply to the main composer when the inline microphone starts dictation.
- [ ] Add durable quote-reply metadata to the accepted user message and its timeline projection. Keep metadata separate from provider prompt text and gate direct in-place submission on host support.
- [ ] Route the inline editor through the main chat submit path without changing the main draft, attachments, or focus. Switch Enter to direct send when the host can preserve the reply and its anchor.
- [ ] Render the reply and reaction chips through the same placement and interaction code. Link the source chip and chronological reference to one preview.
- [ ] Verify reload, history paging, wrapped spans, and typed sends and dictation handoff on desktop and mobile. Verify rollout.
