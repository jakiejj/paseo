// @vitest-environment jsdom
import React from "react";
import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { QuoteRepliesContext, type QuoteReply } from "@/assistant-selection-copy/quote-replies";
import type { AnchoredReactionGroup } from "./assistant-reaction-anchors";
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
  }: {
    visible: boolean;
    onClose: () => void;
    header: { title: string };
    children: React.ReactNode;
  }) =>
    visible
      ? React.createElement(
          "div",
          { role: "dialog", "aria-label": header.title },
          children,
          React.createElement("button", { type: "button", onClick: onClose }, "close"),
        )
      : null,
}));

afterEach(cleanup);

const line = { left: 10, top: 20, width: 80, height: 20 };
const group = (replies: QuoteReply[]): AnchoredReactionGroup => ({
  key: "0\u0000the cache",
  left: 94,
  top: 20,
  emojis: ["👍"],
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

function renderGroup(replies: QuoteReply[], jumpToReply = vi.fn()) {
  return render(
    React.createElement(
      QuoteRepliesContext.Provider,
      { value: { replies: new Map(), jumpToReply } },
      <AnchoredReaction group={group(replies)}>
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
  expect(jumpToReply).toHaveBeenCalledWith(replies[0]);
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

it("keeps a reaction-only group a quote highlight with no replies to open", () => {
  const view = renderGroup([]);
  fireEvent.click(view.getByRole("button", { name: "message.actions.showReactionQuote:👍" }));
  expect(view.queryByRole("dialog")).toBeNull();
  expect(view.getAllByTestId("assistant-reaction-highlight")).toHaveLength(1);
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

it("keeps a settled reply with no answer yet from jumping", () => {
  const view = renderGroup([reply(1, "Why?", "unanswered")]);
  fireEvent.click(view.getByRole("button", { name: "message.actions.viewQuotedReply" }));
  expect(view.getByTestId("quote-reply-row")).toHaveProperty("disabled", true);
});
