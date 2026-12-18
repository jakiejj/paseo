// @vitest-environment jsdom
import React from "react";
import { cleanup, fireEvent, render, renderHook, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { useReactToReply } from "@/rust-v2/reactions";
import { clearPendingReactions } from "@/rust-v2/reaction-state";
import { QUICK_EMOJIS } from "./quote";
import { SelectionActionBar } from "./selection-bar";

vi.mock("react-native", async (importOriginal) => {
  const actual = await importOriginal<typeof import("react-native")>();
  const ReactModule = await import("react");
  return {
    ...actual,
    View: ({ children, testID }: { children?: React.ReactNode; testID?: string }) =>
      ReactModule.createElement("div", { "data-testid": testID }, children),
  };
});
vi.mock("react-native-unistyles", async () => import("../../test-stubs/react-native-unistyles"));
vi.mock("react-i18next", () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock("@/components/ui/button", () => ({
  Button: ({
    children,
    accessibilityLabel,
    leftIcon,
    onPress,
  }: {
    children: React.ReactNode;
    accessibilityLabel?: string;
    leftIcon?: unknown;
    onPress: () => void;
  }) =>
    React.createElement(
      "button",
      {
        type: "button",
        "aria-label": accessibilityLabel,
        "data-icon": leftIcon ? "yes" : "no",
        onClick: onPress,
      },
      children,
    ),
}));

const { call, error } = vi.hoisted(() => ({ call: vi.fn(), error: vi.fn() }));
vi.mock("@/contexts/toast-context", () => ({ useToast: () => ({ error }) }));
vi.mock("@/rust-v2/source", () => ({
  useRustSource: () => ({}),
  callRust: call,
  toRustCallError: () => ({ message: "failed" }),
}));

afterEach(clearPendingReactions);
afterEach(cleanup);

function buttonTexts(container: HTMLElement): string[] {
  return Array.from(container.querySelectorAll("button")).map((button) => button.textContent ?? "");
}

it("offers Quote, with its icon, then the five quick emojis in order", () => {
  const { container } = render(<SelectionActionBar onQuote={vi.fn()} onReact={vi.fn()} />);
  expect(buttonTexts(container)).toEqual(["message.actions.quote", ...QUICK_EMOJIS]);
  expect(QUICK_EMOJIS).toEqual(["👍", "👎", "❓", "🤔", "✋"]);
  expect(container.querySelector("button")?.getAttribute("data-icon")).toBe("yes");
});

it("leaves out what the surface does not offer", () => {
  const quoteOnly = render(<SelectionActionBar onQuote={vi.fn()} />);
  expect(buttonTexts(quoteOnly.container)).toEqual(["message.actions.quote"]);
  cleanup();
  const reactOnly = render(<SelectionActionBar onReact={vi.fn()} />);
  expect(buttonTexts(reactOnly.container)).toEqual([...QUICK_EMOJIS]);
});

it("quotes, and reacts with the pressed emoji", () => {
  const onQuote = vi.fn();
  const onReact = vi.fn();
  const { getByText, getByLabelText } = render(
    <SelectionActionBar onQuote={onQuote} onReact={onReact} />,
  );
  fireEvent.click(getByText("message.actions.quote"));
  fireEvent.click(getByLabelText("🤔"));
  expect(onQuote).toHaveBeenCalledTimes(1);
  expect(onReact).toHaveBeenCalledWith("🤔");
});

it("puts the mic before the quick emojis and dictates a quoted reply", () => {
  const onDictate = vi.fn();
  const { container, getByLabelText } = render(
    <SelectionActionBar onQuote={vi.fn()} onReact={vi.fn()} onDictate={onDictate} />,
  );
  const labels = Array.from(container.querySelectorAll("button")).map(
    (button) => button.getAttribute("aria-label") ?? button.textContent,
  );
  expect(labels.slice(1)).toEqual(["message.actions.dictateQuoteReply", ...QUICK_EMOJIS]);
  const mic = getByLabelText("message.actions.dictateQuoteReply");
  expect(mic.getAttribute("data-icon")).toBe("yes");
  fireEvent.click(mic);
  expect(onDictate).toHaveBeenCalledTimes(1);
});

it("stores the anchor without sending and submits once through the quote handler", async () => {
  const onQuote = vi.fn();
  const { result } = renderHook(() =>
    useReactToReply({ serverId: "s", agentId: "a", readOnly: false, onQuote }),
  );
  call.mockResolvedValueOnce({ item: { id: "m" } });
  result.current?.("m", "🤔", "review this", 1);
  expect(call.mock.calls[0]?.[2]).toEqual({
    id: "a",
    item: "m",
    emoji: "🤔",
    anchor: { quote: "review this", occurrence: 1 },
  });
  await waitFor(() => expect(onQuote).toHaveBeenCalledExactlyOnceWith("review this", "🤔"));
  call.mockRejectedValueOnce(new Error("still streaming"));
  result.current?.("m", "👍", "review this");
  await waitFor(() => expect(error).toHaveBeenCalledOnce());
  expect(onQuote).toHaveBeenCalledOnce();
});
