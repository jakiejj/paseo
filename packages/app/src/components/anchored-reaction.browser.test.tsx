import { createElement as h } from "react";
import { flushSync } from "react-dom";
import type { Root } from "react-dom/client";
import { PortalProvider } from "@gorhom/portal";
import { I18nextProvider } from "react-i18next";
import { afterEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { QuoteRepliesContext, type QuoteReply } from "@/assistant-selection-copy/quote-replies";
import { FloatingPanelPortalHost } from "@/components/ui/floating-panel-portal";
import { createRegistriesRoot } from "@/core-actions/testing";
import { i18n } from "@/i18n/i18next";
import { AnchoredReaction } from "./anchored-reaction";

let root: Root | null = null;
let host: HTMLElement | null = null;

afterEach(() => {
  root?.unmount();
  host?.remove();
  root = null;
  host = null;
});

const reply = (n: number, text: string): QuoteReply => ({
  id: `u${n}:0`,
  promptId: `u${n}`,
  responseId: `a${n}`,
  quote: "the cache is shared",
  occurrence: 0,
  text,
});

// Mac: the browser tests run with a mouse, so the chip previews its replies on hover.
it("lists your replies newest first on hover, and a click on one jumps to its message", async () => {
  const replies = [reply(1, "Why is it shared?"), reply(2, "And how big can it get?")];
  const jumpToReply = vi.fn();
  host = document.createElement("div");
  document.body.append(host);
  const mounted = createRegistriesRoot(host);
  root = mounted;
  flushSync(() =>
    mounted.render(
      h(
        I18nextProvider,
        { i18n },
        h(
          PortalProvider,
          null,
          h(
            QuoteRepliesContext.Provider,
            { value: { replies: new Map(), jumpToReply } },
            h(
              "div",
              { style: { position: "relative", width: 400, height: 200, marginTop: 200 } },
              h(AnchoredReaction, {
                group: {
                  key: "0\u0000the cache is shared",
                  left: 120,
                  top: 0,
                  emojis: ["👍"],
                  replies,
                  highlights: [{ left: 0, top: 0, width: 116, height: 20 }],
                },
                children: h("span", null, "👍💬"),
              }),
            ),
          ),
          h(FloatingPanelPortalHost),
        ),
      ),
    ),
  );

  await page.getByRole("button", { name: "View quoted reply" }).hover();
  const card = page.getByTestId("quote-replies-hover");
  await expect.element(card).toBeVisible();
  const texts = card
    .getByTestId("quote-reply-text")
    .elements()
    .map((node) => node.textContent);
  expect(texts).toEqual(["And how big can it get?", "Why is it shared?"]);
  // Headed "Your replies" with the count; each row shows "Jump to answer".
  await expect.element(card.getByText("Your replies")).toBeVisible();
  expect(card.getByTestId("quote-reply-jump").elements()).toHaveLength(2);
  await card.getByRole("button", { name: "Jump to answer: Why is it shared?" }).click();
  expect(jumpToReply).toHaveBeenCalledWith(replies[0]);
});
