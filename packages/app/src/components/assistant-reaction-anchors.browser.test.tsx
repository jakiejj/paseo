import { createElement as h, useRef, type RefObject } from "react";
import { flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import type { View } from "react-native";
import { EnrichedMarkdownText } from "react-native-enriched-markdown";
import { I18nextProvider } from "react-i18next";
import { afterEach, describe, expect, it, vi } from "vitest";
import { locateQuoteRange } from "@/assistant-selection-copy/reaction-anchor.web";
import type { ToastApi } from "@/components/toast-host";
import { ToastApiProvider } from "@/contexts/toast-api-context";
import { i18n } from "@/i18n/i18next";
import type { ReplyReaction } from "@/types/stream";
import { useAnchoredReactions } from "./assistant-reaction-anchors.web";

// Two "the cache" in the first paragraph and two in the second, so occurrence indexes matter.
const MARKDOWN =
  "Requests read the cache first, and a miss falls back to the **database**, " +
  "and then the cache is refilled.\n\n" +
  "Keep the cache small, because the cache is shared by every worker.";

// A component mirrors how the message uses the hook: the reply element is the ref's target, and
// the chips are rendered from the hook's groups and its unplaced row.
function Reply({ reactions }: { reactions: ReplyReaction[] }) {
  const ref = useRef<HTMLDivElement>(null);
  const anchored = useAnchoredReactions(
    ref as unknown as RefObject<View>,
    reactions,
    MARKDOWN,
    { current: null },
    "",
  );
  return h(
    "div",
    {
      ref,
      "data-assistant-message-id": "reply-1",
      style: { position: "relative", zIndex: 0, width: 300, padding: "16px 12px" },
    },
    h(EnrichedMarkdownText, {
      markdown: MARKDOWN,
      flavor: "github",
      md4cFlags: { latexMath: false, admonitions: true },
    }),
    anchored.groups.map((group) =>
      h(
        "div",
        {
          key: group.key,
          "data-testid": "assistant-reaction-anchor",
          "data-left": String(group.left),
          style: { position: "absolute", left: group.left, top: group.top },
        },
        group.emojis.join(""),
      ),
    ),
    anchored.unplaced.length > 0
      ? h(
          "div",
          { "data-testid": "assistant-reactions" },
          anchored.unplaced.map((reaction) => reaction.emoji).join(""),
        )
      : null,
  );
}

const toast: ToastApi = { show: () => () => {}, copied: () => {}, error: () => {} };
let host: HTMLElement | null = null;
let root: ReturnType<typeof createRoot> | null = null;

function renderReply(reactions: ReplyReaction[]): HTMLElement {
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
  const mounted = root;
  flushSync(() =>
    mounted.render(
      h(
        I18nextProvider,
        { i18n },
        h(ToastApiProvider, { api: toast, children: h(Reply, { reactions }) }),
      ),
    ),
  );
  return host;
}

afterEach(() => {
  root?.unmount();
  host?.remove();
  root = null;
  host = null;
});

describe("useAnchoredReactions", () => {
  it("places each anchored chip just after its quoted occurrence and keeps the rest in the row", async () => {
    const rendered = renderReply([
      { emoji: "👎", anchor: { quote: "then the cache", occurrence: 0 } },
      { emoji: "👍", anchor: { quote: "the cache", occurrence: 3 } },
      { emoji: "❓" },
    ]);
    await vi.waitFor(() =>
      expect(rendered.querySelectorAll('[data-testid="assistant-reaction-anchor"]').length).toBe(2),
    );
    const thumbsDown = rendered.querySelector<HTMLElement>(
      '[data-testid="assistant-reaction-anchor"]',
    );
    const reply = rendered.querySelector<HTMLElement>("[data-assistant-message-id]");
    const span = reply ? locateQuoteRange(reply, "then the cache", 0) : null;
    const spanEnd = span?.getClientRects()[span.getClientRects().length - 1]?.right ?? NaN;
    const replyLeft = reply?.getBoundingClientRect().left ?? NaN;
    expect(thumbsDown?.textContent).toBe("👎");
    const chipLeft = Number(thumbsDown?.dataset.left);
    expect(chipLeft).toBeGreaterThanOrEqual(spanEnd - replyLeft);
    expect(chipLeft).toBeLessThan(spanEnd - replyLeft + 8);
    expect(rendered.querySelector('[data-testid="assistant-reactions"]')?.textContent).toBe("❓");
  });

  it("falls back to the row for a quote the reply no longer has", async () => {
    const rendered = renderReply([
      { emoji: "👍", anchor: { quote: "removed sentence", occurrence: 0 } },
    ]);
    await vi.waitFor(() =>
      expect(rendered.querySelector('[data-testid="assistant-reactions"]')?.textContent).toBe("👍"),
    );
    expect(rendered.querySelector('[data-testid="assistant-reaction-anchor"]')).toBeNull();
  });
});
