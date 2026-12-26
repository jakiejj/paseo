// @vitest-environment jsdom
import React from "react";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { DictationStatus } from "@/hooks/use-dictation";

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

// The composer's recorder, driven by the tests: they start and stop it and deliver transcripts.
const fake = vi.hoisted(() => ({
  ready: true,
  options: null as null | { onTranscript: (text: string, meta: { requestId: string }) => void },
  setState: null as null | ((patch: Record<string, unknown>) => void),
  startDictation: vi.fn(),
  confirmDictation: vi.fn(),
  cancelDictation: vi.fn(),
  toastError: vi.fn(),
}));
vi.mock("@/hooks/use-dictation", async () => {
  const ReactModule = await import("react");
  return {
    awaitsDictationDecision: (status: DictationStatus) =>
      status.kind === "failed" || status.kind === "empty",
    useDictation: (options: NonNullable<typeof fake.options>) => {
      fake.options = options;
      const [state, setState] = ReactModule.useState<Record<string, unknown>>({
        isRecording: false,
        isProcessing: false,
        partialTranscript: "",
        status: { kind: "idle" },
      });
      fake.setState = (patch) => setState((current) => ({ ...current, ...patch }));
      return {
        ...state,
        volume: 0,
        duration: 0,
        error: null,
        startError: null,
        clearStartError: () => {},
        isRecordingActive: () => state.isRecording === true,
        startDictation: fake.startDictation,
        confirmDictation: fake.confirmDictation,
        cancelDictation: fake.cancelDictation,
        retryFailedDictation: vi.fn(),
        discardFailedDictation: vi.fn(),
      };
    },
  };
});
vi.mock("@/hooks/use-settings", () => ({
  useAppSettings: () => ({ settings: { muteAudioWhileDictating: true } }),
}));
vi.mock("@/hooks/use-is-dictation-ready", () => ({ useIsDictationReady: () => fake.ready }));
vi.mock("@/runtime/host-runtime", () => ({
  useHostRuntimeClient: () => ({ isConnected: true }),
  useHostRuntimeIsConnected: () => true,
  useHostRuntimeAgentDirectoryStatus: () => "ready",
}));
vi.mock("@/stores/session-store", () => ({
  useSessionStore: (select: (state: { sessions: Record<string, unknown> }) => unknown) =>
    select({ sessions: {} }),
}));
vi.mock("@/contexts/toast-context", () => ({ useToast: () => ({ error: fake.toastError }) }));
vi.mock("@/components/dictation-controls", () => ({
  DictationMicButton: ({
    onPress,
    disabled,
    isDictating,
  }: {
    onPress: () => void;
    disabled: boolean;
    isDictating?: boolean;
  }) =>
    React.createElement(
      "button",
      {
        type: "button",
        disabled,
        onClick: onPress,
        "aria-label": isDictating ? "message.dictation.insertAndSend" : "message.dictation.start",
      },
      "mic",
    ),
  DictationControls: ({ onCancel, onAccept }: { onCancel: () => void; onAccept: () => void }) =>
    React.createElement(
      "div",
      { "data-testid": "dictation-recording-controls" },
      React.createElement(
        "button",
        { type: "button", onClick: onCancel, "aria-label": "message.dictation.cancel" },
        "cancel",
      ),
      React.createElement(
        "button",
        { type: "button", onClick: onAccept, "aria-label": "message.dictation.insert" },
        "insert",
      ),
    ),
}));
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
            (props.onKeyPress as ((event: unknown) => void) | undefined)?.({
              nativeEvent: { key: event.key },
              preventDefault: () => event.preventDefault(),
            });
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
  vi.clearAllMocks();
  fake.ready = true;
});

beforeEach(() => {
  fake.startDictation.mockImplementation(async () =>
    fake.setState?.({ isRecording: true, status: { kind: "recording" } }),
  );
  fake.confirmDictation.mockImplementation(async () =>
    fake.setState?.({ isRecording: false, isProcessing: true, status: { kind: "uploading" } }),
  );
  fake.cancelDictation.mockImplementation(async () =>
    fake.setState?.({ isRecording: false, partialTranscript: "", status: { kind: "idle" } }),
  );
});

function renderQuoteReplyInput(
  onSubmit = vi.fn(),
  onCancel = vi.fn(),
  onKeyPress = vi.fn(),
  startDictation = false,
) {
  const view = render(
    React.createElement(QuoteReplyInput, {
      serverId: "srv",
      startDictation,
      onSubmit,
      onCancel,
      onKeyPress,
    }),
  );
  const input = view.getByTestId("assistant-quote-reply-input") as HTMLTextAreaElement;
  return { ...view, input, onSubmit, onCancel, onKeyPress };
}

/** The daemon's final transcript arrives, and the recorder goes idle. */
async function deliverTranscript(text: string) {
  await act(async () => {
    fake.options?.onTranscript(text, { requestId: "r1" });
    fake.setState?.({ isProcessing: false, partialTranscript: "", status: { kind: "idle" } });
  });
}

it("records into the quoted reply: the live transcript shows there and Insert adds it", async () => {
  const view = renderQuoteReplyInput();
  fireEvent.change(view.input, { target: { value: "typed reply" } });
  const mic = view.getByRole("button", { name: "message.dictation.start" });
  await act(async () => fireEvent.click(mic));
  expect(fake.startDictation).toHaveBeenCalledOnce();

  await act(async () => fake.setState?.({ partialTranscript: "and more" }));
  expect(view.input.value).toBe("typed reply and more");
  expect(view.input.readOnly).toBe(true);
  expect(view.getByTestId("dictation-recording-controls")).toBeTruthy();
  // Recording makes the input read-only, which blurs it on a phone: the draft stays open.
  fireEvent.blur(view.input);
  expect(view.onCancel).not.toHaveBeenCalled();

  await act(async () =>
    fireEvent.click(view.getByRole("button", { name: "message.dictation.insert" })),
  );
  expect(fake.confirmDictation).toHaveBeenCalledOnce();
  await deliverTranscript("and more words");
  expect(view.input.value).toBe("typed reply and more words");
  expect(view.input.readOnly).toBe(false);
  expect(view.queryByTestId("dictation-recording-controls")).toBeNull();
  expect(view.onSubmit).not.toHaveBeenCalled();

  // The dictated text is part of the reply Enter sends.
  fireEvent.keyDown(view.input, { key: "Enter" });
  expect(view.onSubmit).toHaveBeenCalledExactlyOnceWith("typed reply and more words");
});

it("sends the reply from the mic while recording, as the composer's send arrow does", async () => {
  const view = renderQuoteReplyInput();
  await act(async () =>
    fireEvent.click(view.getByRole("button", { name: "message.dictation.start" })),
  );
  await act(async () =>
    fireEvent.click(view.getByRole("button", { name: "message.dictation.insertAndSend" })),
  );
  expect(fake.confirmDictation).toHaveBeenCalledOnce();
  await deliverTranscript("ship it");
  expect(view.onSubmit).toHaveBeenCalledExactlyOnceWith("ship it");
});

it("stops the recording on cancel or Escape and keeps the draft open", async () => {
  const view = renderQuoteReplyInput();
  fireEvent.change(view.input, { target: { value: "draft" } });
  await act(async () =>
    fireEvent.click(view.getByRole("button", { name: "message.dictation.start" })),
  );
  // Enter and Escape belong to the recording while it runs.
  await act(async () => fireEvent.keyDown(view.input, { key: "Escape" }));
  expect(fake.cancelDictation).toHaveBeenCalledOnce();
  expect(view.onKeyPress).not.toHaveBeenCalled();
  expect(view.input.value).toBe("draft");
  expect(view.input.readOnly).toBe(false);

  await act(async () =>
    fireEvent.click(view.getByRole("button", { name: "message.dictation.start" })),
  );
  await act(async () =>
    fireEvent.click(view.getByRole("button", { name: "message.dictation.cancel" })),
  );
  expect(fake.cancelDictation).toHaveBeenCalledTimes(2);
  expect(view.onCancel).not.toHaveBeenCalled();
  expect(view.onSubmit).not.toHaveBeenCalled();
});

it("records as it opens from the selection bar's mic, and the transcript lands for review", async () => {
  const view = renderQuoteReplyInput(vi.fn(), vi.fn(), vi.fn(), true);
  await act(async () => {});
  expect(fake.startDictation).toHaveBeenCalledOnce();
  // Recording, not typing: no keyboard is raised.
  expect(view.input.autofocus).toBe(false);
  expect(view.getByTestId("dictation-recording-controls")).toBeTruthy();
  await act(async () =>
    fireEvent.click(view.getByRole("button", { name: "message.dictation.insert" })),
  );
  await deliverTranscript("why is it shared");
  expect(view.input.value).toBe("why is it shared");
  expect(document.activeElement).toBe(view.input);
  expect(view.onSubmit).not.toHaveBeenCalled();
});

it("opens for typing when the bar's mic cannot record", async () => {
  fake.ready = false;
  const view = renderQuoteReplyInput(vi.fn(), vi.fn(), vi.fn(), true);
  await act(async () => {
    await new Promise((resolve) => requestAnimationFrame(resolve));
  });
  expect(fake.startDictation).not.toHaveBeenCalled();
  expect(document.activeElement).toBe(view.input);
});

it("disables the mic until the host can transcribe", () => {
  fake.ready = false;
  const view = renderQuoteReplyInput();
  expect(view.getByRole("button", { name: "message.dictation.start" })).toHaveProperty(
    "disabled",
    true,
  );
});

it("keeps a rejected reply editable and prevents duplicate submissions while pending", async () => {
  const pending = Promise.withResolvers<void>();
  const submit = vi
    .fn<(text: string) => Promise<void>>()
    .mockReturnValueOnce(pending.promise)
    .mockResolvedValueOnce(undefined);
  const view = renderQuoteReplyInput(submit);
  const input = view.input;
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
