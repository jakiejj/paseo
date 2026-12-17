import { createElement as h } from "react";
import { flushSync } from "react-dom";
import type { Root } from "react-dom/client";
import { PortalProvider } from "@gorhom/portal";
import { I18nextProvider } from "react-i18next";
import { afterEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import {
  QuoteRepliesContext,
  type QuoteReaction,
  type QuoteReply,
} from "@/assistant-selection-copy/quote-replies";
import { FloatingPanelPortalHost } from "@/components/ui/floating-panel-portal";
import { createRegistriesRoot } from "@/core-actions/testing";
import { i18n } from "@/i18n/i18next";
import { AnswerQuoteChips } from "./answer-quote-chips";
import { AnchoredReaction } from "./anchored-reaction";
import type { AnchoredReactionGroup } from "./assistant-reaction-anchors";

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

function mount(
  group: AnchoredReactionGroup,
  sent: QuoteReaction[],
  jumpToReply: () => void,
  answer?: { entry: { sourceMessageId: string; reply: QuoteReply }; jump: () => void },
) {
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
            {
              value: {
                replies: new Map(),
                jumpToReply,
                answers: answer ? new Map([["a1", [answer.entry]]]) : undefined,
                jumpToOriginal: answer?.jump,
              },
            },
            h(
              "div",
              { style: { position: "relative", width: 400, height: 200, marginTop: 200 } },
              answer
                ? h(AnswerQuoteChips, { answerId: "a1" })
                : h(AnchoredReaction, { group, sent, children: h("span", null, "👍💬") }),
            ),
          ),
          h(FloatingPanelPortalHost),
        ),
      ),
    ),
  );
}

const groupOf = (
  replies: QuoteReply[],
  reactions: AnchoredReactionGroup["reactions"] = [],
): AnchoredReactionGroup => ({
  key: "0\u0000the cache is shared",
  left: 120,
  top: 0,
  emojis: reactions.map((reaction) => reaction.emoji),
  reactions,
  replies,
  highlights: [{ left: 0, top: 0, width: 116, height: 20 }],
});

// Mac: the browser tests run with a mouse, so the chip previews its replies on hover.
it("lists your replies newest first on hover, and a click on one jumps to its message", async () => {
  const replies = [reply(1, "Why is it shared?"), reply(2, "And how big can it get?")];
  const jumpToReply = vi.fn();
  mount(groupOf(replies), [], jumpToReply);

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
  expect(jumpToReply).toHaveBeenCalledWith(expect.objectContaining({ responseId: "a1" }));
});

it("previews an emoji chip the same way: who reacted, when, and the jump or why not", async () => {
  const quote = "the cache is shared";
  const jumpToReply = vi.fn();
  mount(
    groupOf(
      [],
      [
        { emoji: "👍", anchor: { quote, occurrence: 0 } },
        { emoji: "🎉", anchor: { quote, occurrence: 0 }, at: new Date(2026, 11, 9, 9, 0) },
      ],
    ),
    [
      {
        id: "u1:0",
        promptId: "u1",
        quote,
        emoji: "👍",
        sentAt: new Date(2026, 11, 9, 10, 0),
        responseId: "a1",
      },
    ],
    jumpToReply,
  );

  await page.getByRole("button", { name: "Show quote for 👍 🎉" }).hover();
  const card = page.getByTestId("quote-replies-hover");
  await expect.element(card).toBeVisible();
  expect(
    card
      .getByTestId("quote-reaction-emoji")
      .elements()
      .map((node) => node.textContent),
  ).toEqual(["👍", "🎉"]);
  await expect.element(card.getByText("Never sent to the agent")).toBeVisible();
  expect(card.getByTestId("quote-reply-jump").elements()).toHaveLength(1);
  await card.getByRole("button", { name: "Jump to answer: 👍 You" }).click();
  expect(jumpToReply).toHaveBeenCalledWith(expect.objectContaining({ responseId: "a1" }));
});

it("previews the source and question on hover and jumps on click", async () => {
  const entry = { sourceMessageId: "source", reply: reply(1, "Why shared?") };
  const jump = vi.fn();
  mount(groupOf([]), [], vi.fn(), { entry, jump });
  const chip = page.getByTestId("answer-quote-chip");
  await chip.hover();
  const card = page.getByTestId("answer-quote-preview");
  await expect.element(card.getByText("the cache is shared")).toBeVisible();
  await expect.element(card.getByText("Why shared?")).toBeVisible();
  expect(jump).not.toHaveBeenCalled();
  await chip.click();
  expect(jump).toHaveBeenCalledWith(entry);
});
