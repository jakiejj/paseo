// @vitest-environment jsdom
import React from "react";
import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const dictationMock = vi.hoisted(() => ({
  failNextConfirmation: false,
  transcript: "spoken words",
}));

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
vi.mock("@/stores/session-store", () => ({
  useSessionStore: (select: (state: { sessions: Record<string, never> }) => unknown) =>
    select({ sessions: {} }),
}));
vi.mock("@/contexts/toast-context", () => ({ useToast: () => ({ error: vi.fn() }) }));
vi.mock("@/utils/server-info-capabilities", () => ({ resolveVoiceUnavailableMessage: () => null }));
vi.mock("@/feature-usage", () => ({ recordFeatureUse: vi.fn() }));
vi.mock("@/hooks/use-dictation", async () => {
  const ReactModule = await import("react");
  return {
    useDictation: ({ onTranscript }: { onTranscript: (text: string) => void }) => {
      const [view, setView] = ReactModule.useState({
        isRecording: false,
        isProcessing: false,
        status: "idle" as "idle" | "recording" | "failed",
      });
      return {
        ...view,
        partialTranscript: view.isRecording ? "draft preview" : "",
        volume: 0.5,
        duration: 2,
        error: view.status === "failed" ? "transcription failed" : null,
        startDictation: async () =>
          setView({ isRecording: true, isProcessing: false, status: "recording" }),
        confirmDictation: async () => {
          if (dictationMock.failNextConfirmation) {
            dictationMock.failNextConfirmation = false;
            setView({ isRecording: false, isProcessing: false, status: "failed" });
            return;
          }
          setView({ isRecording: false, isProcessing: false, status: "idle" });
          onTranscript(dictationMock.transcript);
        },
        cancelDictation: async () =>
          setView({ isRecording: false, isProcessing: false, status: "idle" }),
        retryFailedDictation: async () => {
          setView({ isRecording: false, isProcessing: false, status: "idle" });
          onTranscript("retried words");
        },
        discardFailedDictation: () =>
          setView({ isRecording: false, isProcessing: false, status: "idle" }),
      };
    },
  };
});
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
vi.mock("@/components/ui/loading-spinner", () => ({ LoadingSpinner: () => null }));
vi.mock("@/components/volume-meter", () => ({ VolumeMeter: () => null }));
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
  dictationMock.failNextConfirmation = false;
  dictationMock.transcript = "spoken words";
});

function renderQuoteReplyInput(onSubmit = vi.fn(), onCancel = vi.fn()) {
  const view = render(
    React.createElement(QuoteReplyInput, {
      client: null,
      serverId: "server",
      onSubmit,
      onCancel,
    }),
  );
  return { ...view, onSubmit, onCancel };
}

async function startDictation(view: ReturnType<typeof renderQuoteReplyInput>) {
  await act(async () => {
    fireEvent.click(view.getByLabelText("message.dictation.start"));
  });
}

function clickLast(view: ReturnType<typeof renderQuoteReplyInput>, label: string) {
  const buttons = view.getAllByLabelText(label);
  fireEvent.click(buttons[buttons.length - 1]!);
}

describe("quoted-reply dictation input", () => {
  it("inserts into the editable field and keeps the row open when recording blurs it", async () => {
    const view = renderQuoteReplyInput();
    const input = view.getByTestId("assistant-quote-reply-input") as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: "typed reply" } });
    expect(view.getByLabelText("message.dictation.start").getAttribute("data-focusable")).toBe(
      "false",
    );
    await startDictation(view);

    expect(view.getByText("draft preview")).toBeTruthy();
    expect(input.value).toBe("typed reply");
    fireEvent.blur(input);
    expect(view.onCancel).not.toHaveBeenCalled();
    clickLast(view, "message.dictation.insert");

    await waitFor(() => expect(input.value).toBe("typed reply spoken words"));
    expect(view.queryByText("draft preview")).toBeNull();
    await waitFor(() => expect(document.activeElement).toBe(input));
    expect(view.onSubmit).not.toHaveBeenCalled();
  });

  it("submits the completed reply once from the dictation arrow", async () => {
    const view = renderQuoteReplyInput();
    const input = view.getByTestId("assistant-quote-reply-input") as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: "typed reply" } });
    await startDictation(view);
    clickLast(view, "message.dictation.insertAndSend");

    await waitFor(() => expect(view.onSubmit).toHaveBeenCalledOnce());
    expect(view.onSubmit).toHaveBeenCalledWith("typed reply spoken words");
    expect(view.onCancel).not.toHaveBeenCalled();
  });

  it("does not submit a failed confirmation when retry later inserts text", async () => {
    dictationMock.failNextConfirmation = true;
    const view = renderQuoteReplyInput();
    const input = view.getByTestId("assistant-quote-reply-input") as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: "typed reply" } });
    await startDictation(view);
    clickLast(view, "message.dictation.insertAndSend");

    await waitFor(() => expect(view.getAllByLabelText("message.dictation.retry").length).toBe(2));
    expect(view.onSubmit).not.toHaveBeenCalled();
    clickLast(view, "message.dictation.retry");

    await waitFor(() => expect(input.value).toBe("typed reply retried words"));
    expect(view.onSubmit).not.toHaveBeenCalled();
  });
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
