// @vitest-environment jsdom
import React from "react";
import { cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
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
  }: {
    children: React.ReactNode;
    accessibilityLabel?: string;
    onPress?: () => void;
  }) =>
    React.createElement(
      "button",
      { type: "button", "aria-label": accessibilityLabel, onClick: onPress },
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
const group = (replies: AnchoredReactionGroup["replies"]): AnchoredReactionGroup => ({
  key: "0\u0000the cache",
  left: 94,
  top: 20,
  emojis: ["👍"],
  replies,
  highlights: [line],
});

it("opens your replies to the quote on a tap, and closes them", () => {
  const replies = [
    { id: "u1:0", quote: "the cache", occurrence: 0, text: "Why is it shared?" },
    { id: "u2:0", quote: "the cache", occurrence: 0, text: "And how big?" },
  ];
  const view = render(
    <AnchoredReaction group={group(replies)}>
      <span>👍💬</span>
    </AnchoredReaction>,
  );
  expect(view.queryByRole("dialog")).toBeNull();
  fireEvent.click(view.getByRole("button", { name: "message.actions.viewQuotedReply" }));
  const dialog = view.getByRole("dialog", { name: "message.actions.quoteRepliesTitle" });
  expect(dialog.textContent).toContain("the cache");
  expect(view.getAllByTestId("quote-reply-text").map((node) => node.textContent)).toEqual([
    "Why is it shared?",
    "And how big?",
  ]);
  // The quote stays marked while its replies are open.
  expect(view.getAllByTestId("assistant-reaction-highlight")).toHaveLength(1);
  fireEvent.click(view.getByRole("button", { name: "close" }));
  expect(view.queryByRole("dialog")).toBeNull();
});

it("keeps a reaction-only group a quote highlight with no replies to open", () => {
  const view = render(
    <AnchoredReaction group={group([])}>
      <span>👍</span>
    </AnchoredReaction>,
  );
  fireEvent.click(view.getByRole("button", { name: "message.actions.showReactionQuote:👍" }));
  expect(view.queryByRole("dialog")).toBeNull();
  expect(view.getAllByTestId("assistant-reaction-highlight")).toHaveLength(1);
});
