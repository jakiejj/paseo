// @vitest-environment jsdom
import React from "react";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

vi.mock("react-native", async (importOriginal) => {
  const actual = await importOriginal<typeof import("react-native")>();
  const ReactModule = await import("react");
  const Pressable = ({
    children,
    accessibilityLabel,
    disabled,
    focusable,
    onPress,
  }: {
    children?:
      | React.ReactNode
      | ((state: { pressed: boolean; hovered: boolean }) => React.ReactNode);
    accessibilityLabel?: string;
    disabled?: boolean;
    focusable?: boolean;
    onPress?: () => void;
  }) =>
    ReactModule.createElement(
      "button",
      {
        type: "button",
        "aria-label": accessibilityLabel,
        "data-focusable": focusable,
        disabled,
        onClick: onPress,
        tabIndex: focusable === false ? -1 : 0,
      },
      typeof children === "function" ? children({ pressed: false, hovered: false }) : children,
    );
  return {
    ...actual,
    View: ({ children, onTouchStart }: { children?: React.ReactNode; onTouchStart?: () => void }) =>
      ReactModule.createElement("div", { onTouchStart }, children),
    Text: ({
      children,
      accessibilityRole,
    }: {
      children?: React.ReactNode;
      accessibilityRole?: string;
    }) => ReactModule.createElement("span", { role: accessibilityRole }, children),
    Pressable,
  };
});
vi.mock("react-native-unistyles", async () => import("../../test-stubs/react-native-unistyles"));
vi.mock("react-i18next", () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock("@/feature-usage", () => ({ recordFeatureUse: vi.fn() }));
vi.mock("lucide-react-native", async () => {
  const ReactModule = await import("react");
  const Icon = () => ReactModule.createElement("span");
  return { ArrowUp: Icon, Check: Icon, Mic: Icon, Pencil: Icon, RefreshCcw: Icon, X: Icon };
});
vi.mock("@/components/ui/button", () => ({
  Button: ({
    children,
    disabled,
    onPress,
  }: {
    children: React.ReactNode;
    disabled?: boolean;
    onPress: () => void;
  }) => React.createElement("button", { type: "button", onClick: onPress, disabled }, children),
}));
vi.mock("@/components/ui/form-field", async () => {
  const ReactModule = await import("react");
  return {
    FormTextInput: ReactModule.forwardRef(
      (
        props: Record<string, unknown>,
        ref: React.ForwardedRef<{
          focus(): void;
          getText(): string;
          replaceText(text: string, selection?: { start: number; end: number }): void;
        }>,
      ) => {
        const inputRef = ReactModule.useRef<HTMLTextAreaElement>(null);
        ReactModule.useImperativeHandle(ref, () => ({
          focus: () => inputRef.current?.focus(),
          getText: () => inputRef.current?.value ?? "",
          replaceText: (text, selection) => {
            if (!inputRef.current) return;
            inputRef.current.value = text;
            if (selection) inputRef.current.setSelectionRange(selection.start, selection.end);
          },
        }));
        return ReactModule.createElement("textarea", {
          ref: inputRef,
          "data-testid": props.testID,
          "aria-label": props.accessibilityLabel,
          placeholder: props.placeholder,
          defaultValue: props.initialValue,
          autoFocus: props.autoFocus,
          onBlur: props.onBlur,
          readOnly: props.editable === false,
          onKeyDown: (event: React.KeyboardEvent<HTMLTextAreaElement>) => {
            if (event.key === "Enter") (props.onSubmitEditing as () => void)();
          },
          onChange: (event: React.ChangeEvent<HTMLTextAreaElement>) =>
            (props.onChangeText as ((text: string) => void) | undefined)?.(event.target.value),
        });
      },
    ),
  };
});
import { QuoteReplyInput } from "./quote-reply-input";

afterEach(() => {
  cleanup();
});

function renderQuoteReplyInput(onSubmit = vi.fn(), onCancel = vi.fn()) {
  const view = render(
    React.createElement(QuoteReplyInput, {
      onSubmit,
      onCancel,
    }),
  );
  return { ...view, onSubmit, onCancel };
}

it("hands the typed reply to the composer for dictation from the mic", async () => {
  const view = renderQuoteReplyInput();
  const input = view.getByTestId("assistant-quote-reply-input");
  fireEvent.change(input, { target: { value: "typed reply" } });
  const mic = view.getByLabelText("message.dictation.start");
  expect(mic.getAttribute("data-focusable")).toBe("false");

  await act(async () => fireEvent.click(mic));

  expect(view.onSubmit).toHaveBeenCalledExactlyOnceWith("typed reply", "dictate");
  expect(view.onCancel).not.toHaveBeenCalled();
});

it("keeps a rejected reply editable and prevents duplicate submissions while pending", async () => {
  const pending = Promise.withResolvers<void>();
  const submit = vi
    .fn<(text: string) => Promise<void>>()
    .mockReturnValueOnce(pending.promise)
    .mockResolvedValueOnce(undefined);
  const view = renderQuoteReplyInput(submit);
  const input = view.getByTestId("assistant-quote-reply-input") as HTMLTextAreaElement;
  fireEvent.change(input, { target: { value: "keep this draft" } });
  fireEvent.keyDown(input, { key: "Enter" });
  fireEvent.keyDown(input, { key: "Enter" });
  expect(submit).toHaveBeenCalledOnce();
  expect(input.readOnly).toBe(true);

  await act(async () => pending.reject(new Error("send failed")));
  expect(input.value).toBe("keep this draft");
  expect(input.readOnly).toBe(false);
  expect(view.getByRole("alert").textContent).toBe("composer.errors.failedToSend");

  await act(async () =>
    fireEvent.click(view.getByRole("button", { name: "common.actions.retry" })),
  );
  expect(submit.mock.calls).toEqual([["keep this draft"], ["keep this draft"]]);
  expect(view.queryByRole("alert")).toBeNull();
});
