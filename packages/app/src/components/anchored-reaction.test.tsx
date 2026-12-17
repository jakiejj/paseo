// @vitest-environment jsdom
import React from "react";
import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import {
  QuoteRepliesContext,
  type QuoteReaction,
  type QuoteReply,
} from "@/assistant-selection-copy/quote-replies";
import type { ReplyReaction } from "@/types/stream";
import type { AnchoredReactionGroup } from "./assistant-reaction-anchors";
import { AnswerQuoteChips } from "./answer-quote-chips";
import { AnchoredReaction } from "./anchored-reaction";

vi.mock("react-native", async (importOriginal) => {
  const actual = await importOriginal<typeof import("react-native")>();
  const ReactModule = await import("react");
  return {
    ...actual,
    View: ({ children, testID }: { children?: React.ReactNode; testID?: string }) =>
      ReactModule.createElement("div", { "data-testid": testID }, children),
    Text: ({ children, testID }: { children?: React.ReactNode; testID?: string }) =>
      ReactModule.createElement("span", { "data-testid": testID }, children),
  };
});
vi.mock("react-native-unistyles", async () => import("../../test-stubs/react-native-unistyles"));
vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: { reactions?: string }) =>
      values?.reactions ? `${key}:${values.reactions}` : key,
  }),
}));
vi.mock("@/components/ui/press-highlight", () => ({
  PressHighlight: ({
    children,
    accessibilityLabel,
    onPress,
    disabled,
    testID,
  }: {
    children: React.ReactNode;
    accessibilityLabel?: string;
    onPress?: () => void;
    disabled?: boolean;
    testID?: string;
  }) =>
    React.createElement(
      "button",
      {
        type: "button",
        "aria-label": accessibilityLabel,
        onClick: onPress,
        disabled,
        "data-testid": testID,
      },
      children,
    ),
}));
// Touch: the hover card renders its trigger alone, as on a phone.
vi.mock("@/components/ui/hover-card", () => ({
  HoverCard: ({ children }: { children: React.ReactNode }) => children,
  HoverCardTrigger: ({ children }: { children: React.ReactNode }) => children,
  HoverCardContent: () => null,
}));
vi.mock("@/components/adaptive-modal-sheet", () => ({
  AdaptiveModalSheet: ({
    visible,
    onClose,
    header,
    children,
    footer,
  }: {
    visible: boolean;
    onClose: () => void;
    header: { title: string };
    footer?: React.ReactNode;
    children: React.ReactNode;
  }) =>
    visible
      ? React.createElement(
          "div",
          { role: "dialog", "aria-label": header.title },
          children,
          footer,
          React.createElement("button", { type: "button", onClick: onClose }, "close"),
        )
      : null,
}));

afterEach(cleanup);

const line = { left: 10, top: 20, width: 80, height: 20 };
const group = (replies: QuoteReply[], reactions: ReplyReaction[] = []): AnchoredReactionGroup => ({
  key: "0\u0000the cache",
  left: 94,
  top: 20,
  emojis: reactions.map((reaction) => reaction.emoji),
  reactions,
  replies,
  highlights: [line],
});
const reply = (n: number, text: string, waiting?: "pending" | "unanswered"): QuoteReply => ({
  id: `u${n}:0`,
  promptId: `u${n}`,
  quote: "the cache",
  occurrence: 0,
  text,
  sentAt: new Date(2026, 11, 9, 10, n),
  ...(waiting ? {} : { responseId: `a${n}` }),
  ...(waiting === "pending" ? { pending: true } : {}),
});

function renderGroup(
  replies: QuoteReply[],
  jumpToReply = vi.fn(),
  reactions: ReplyReaction[] = [],
  sent: QuoteReaction[] = [],
) {
  return render(
    React.createElement(
      QuoteRepliesContext.Provider,
      { value: { replies: new Map(), jumpToReply } },
      <AnchoredReaction group={group(replies, reactions)} sent={sent}>
        <span>👍💬</span>
      </AnchoredReaction>,
    ),
  );
}

it("opens your replies newest first on a tap, and a reply jumps to the agent's answer", () => {
  const replies = [reply(1, "Why is it shared?"), reply(2, "And how big?")];
  const jumpToReply = vi.fn();
  const view = renderGroup(replies, jumpToReply);
  expect(view.queryByRole("dialog")).toBeNull();
  fireEvent.click(view.getByRole("button", { name: "message.actions.viewQuotedReply" }));
  const dialog = view.getByRole("dialog", { name: "message.actions.quoteRepliesTitle" });
  expect(dialog.textContent).toContain("the cache");
  expect(view.getAllByTestId("quote-reply-text").map((node) => node.textContent)).toEqual([
    "And how big?",
    "Why is it shared?",
  ]);
  // Each row shows when it was sent and offers the jump.
  expect(view.getAllByTestId("quote-reply-time").every((node) => node.textContent !== "")).toBe(
    true,
  );
  expect(view.getAllByTestId("quote-reply-jump").map((node) => node.textContent)).toEqual([
    "message.actions.jumpToQuotedReply",
    "message.actions.jumpToQuotedReply",
  ]);
  // The quote stays marked while its replies are open.
  expect(view.getAllByTestId("assistant-reaction-highlight")).toHaveLength(1);
  fireEvent.click(view.getAllByTestId("quote-reply-row")[1]!);
  expect(jumpToReply).toHaveBeenCalledWith(expect.objectContaining({ responseId: "a1" }));
  expect(view.queryByRole("dialog")).toBeNull();
});

it("closes the replies without jumping", () => {
  const jumpToReply = vi.fn();
  const view = renderGroup([reply(1, "Why?")], jumpToReply);
  fireEvent.click(view.getByRole("button", { name: "message.actions.viewQuotedReply" }));
  fireEvent.click(view.getByRole("button", { name: "close" }));
  expect(view.queryByRole("dialog")).toBeNull();
  expect(jumpToReply).not.toHaveBeenCalled();
});

const chip = (emoji: string, extra: Partial<ReplyReaction> = {}): ReplyReaction => ({
  emoji,
  anchor: { quote: "the cache", occurrence: 0 },
  ...extra,
});
const sentEmoji = (n: number, emoji: string, answered: boolean): QuoteReaction => ({
  id: `r${n}:0`,
  promptId: `r${n}`,
  quote: "the cache",
  emoji,
  sentAt: new Date(2026, 11, 9, 10, n),
  ...(answered ? { responseId: `a${n}` } : {}),
});

it("opens the same card for an emoji chip: who reacted and when, newest first", () => {
  const jumpToReply = vi.fn();
  const view = renderGroup(
    [],
    jumpToReply,
    [chip("👍"), chip("🎉", { by: "laptop" })],
    [sentEmoji(1, "👍", true), sentEmoji(3, "🎉", true)],
  );
  fireEvent.click(view.getByRole("button", { name: "message.actions.showReactionQuote:👍 🎉" }));
  const dialog = view.getByRole("dialog", { name: "message.actions.quoteRepliesTitle" });
  expect(dialog.textContent).toContain("the cache");
  expect(view.getAllByTestId("quote-reaction-emoji").map((node) => node.textContent)).toEqual([
    "🎉",
    "👍",
  ]);
  expect(view.getAllByTestId("quote-reaction-by").map((node) => node.textContent)).toEqual([
    "laptop",
    "message.actions.reactionByYou",
  ]);
  expect(view.getAllByTestId("quote-reply-time").every((node) => node.textContent !== "")).toBe(
    true,
  );
  expect(view.getAllByTestId("quote-reply-jump")).toHaveLength(2);
  fireEvent.click(view.getAllByTestId("quote-reply-row")[1]!);
  expect(jumpToReply).toHaveBeenCalledWith(expect.objectContaining({ responseId: "a1" }));
  expect(view.queryByRole("dialog")).toBeNull();
});

it("says so when an emoji never got an answer, instead of offering a jump", () => {
  const jumpToReply = vi.fn();
  const view = renderGroup(
    [],
    jumpToReply,
    // 👍 was sent but its turn ended with no reply; 🎉 has a chip but no prompt in the chat.
    [chip("👍"), chip("🎉", { at: new Date(2026, 11, 9, 9, 0) })],
    [sentEmoji(2, "👍", false)],
  );
  fireEvent.click(view.getByRole("button", { name: "message.actions.showReactionQuote:👍 🎉" }));
  const rows = view.getAllByTestId("quote-reply-row");
  expect(rows.map((row) => row.getAttribute("aria-label"))).toEqual([
    "👍 message.actions.reactionByYou, message.actions.quotedReplyUnanswered",
    "🎉 message.actions.reactionByYou, message.actions.reactionNotSent",
  ]);
  expect(view.getByTestId("quote-reply-unanswered").textContent).toBe(
    "message.actions.quotedReplyUnanswered",
  );
  expect(view.getByTestId("quote-reply-unsent").textContent).toBe(
    "message.actions.reactionNotSent",
  );
  expect(view.queryByTestId("quote-reply-jump")).toBeNull();
  for (const row of rows) {
    expect(row).toHaveProperty("disabled", true);
    fireEvent.click(row);
  }
  expect(jumpToReply).not.toHaveBeenCalled();
});

it("shows a reply the agent has not answered as waiting, without a jump", () => {
  const jumpToReply = vi.fn();
  const view = renderGroup(
    [reply(1, "Why is it shared?"), reply(2, "And how big?", "pending")],
    jumpToReply,
  );
  // The chip says a reply on this quote is still waiting.
  fireEvent.click(
    view.getByRole("button", {
      name: "message.actions.viewQuotedReply, message.actions.quotedReplyPending",
    }),
  );
  const rows = view.getAllByTestId("quote-reply-row");
  expect(rows.map((row) => row.getAttribute("aria-label"))).toEqual([
    "And how big?, message.actions.quotedReplyPending",
    "message.actions.jumpToQuotedReply: Why is it shared?",
  ]);
  expect(view.getAllByTestId("quote-reply-pending")).toHaveLength(1);
  // A waiting row offers no jump.
  expect(view.getAllByTestId("quote-reply-jump")).toHaveLength(1);
  expect(rows[0]).toHaveProperty("disabled", true);
  fireEvent.click(rows[0]!);
  expect(jumpToReply).not.toHaveBeenCalled();
  fireEvent.click(rows[1]!);
  expect(jumpToReply).toHaveBeenCalledWith(expect.objectContaining({ responseId: "a1" }));
});

it("says a settled reply got no answer, and does not jump", () => {
  const view = renderGroup([reply(1, "Why?", "unanswered")]);
  fireEvent.click(view.getByRole("button", { name: "message.actions.viewQuotedReply" }));
  expect(view.getByTestId("quote-reply-row")).toHaveProperty("disabled", true);
  expect(view.getByTestId("quote-reply-unanswered").textContent).toBe(
    "message.actions.quotedReplyUnanswered",
  );
});

vi.mock("@/hooks/pointer-capabilities", () => ({
  usePointerCapabilities: () => ({ finePointer: false }),
}));
vi.mock("./ui/button", () => ({
  Button: ({ children, onPress }: { children: React.ReactNode; onPress: () => void }) => (
    <button type="button" onClick={onPress}>
      {children}
    </button>
  ),
}));

it("previews a quoted answer on touch and jumps only on request", () => {
  const entry = { sourceMessageId: "source", reply: reply(1, "Why shared?") };
  const jumpToOriginal = vi.fn();
  const context = {
    replies: new Map(),
    answers: new Map([["a1", [entry]]]),
    jumpToOriginal,
    jumpToReply: vi.fn(),
  };
  const view = render(
    React.createElement(
      QuoteRepliesContext.Provider,
      { value: context },
      <>
        <AnswerQuoteChips answerId="a1" />
        <AnswerQuoteChips answerId="unrelated" />
      </>,
    ),
  );
  const answerChip = view.getByTestId("answer-quote-chip");
  fireEvent.click(answerChip);
  expect(view.getByRole("dialog").textContent).toContain("the cache");
  expect(view.getByRole("dialog").textContent).toContain("Why shared?");
  fireEvent.click(view.getByText("close"));
  expect(jumpToOriginal).not.toHaveBeenCalled();
  fireEvent.click(answerChip);
  fireEvent.click(view.getByText("message.actions.jumpToOriginal"));
  expect(jumpToOriginal).toHaveBeenCalledWith(entry);
  expect(view.queryByRole("dialog")).toBeNull();
});

it("highlights just the requested original passage", () => {
  const context = {
    replies: new Map(),
    jumpToReply: vi.fn(),
    original: { replyId: "u2:0", line: { current: null } },
  };
  const view = render(
    React.createElement(
      QuoteRepliesContext.Provider,
      { value: context },
      <>
        <AnchoredReaction group={group([reply(1, "One")])}>one</AnchoredReaction>
        <AnchoredReaction group={group([reply(2, "Two")])}>two</AnchoredReaction>
      </>,
    ),
  );
  expect(view.getAllByTestId("assistant-reaction-highlight")).toHaveLength(1);
});
