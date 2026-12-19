// @vitest-environment jsdom
import React, { useCallback } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { MessageInputProps } from "@/composer/input/input";
import type { TopicSource } from "@/subscriptions/source";
import { SideChatInput } from "./side-chat-input";

const recording = vi.hoisted(() => ({
  client: { isConnected: true },
  host: vi.fn(),
  start: vi.fn(),
  transcript: "check the side chat",
}));

vi.mock("@/runtime/host-runtime", () => ({
  useHostRuntimeClient: (serverId: string) => {
    recording.host(serverId);
    return recording.client;
  },
  useHostRuntimeIsConnected: () => true,
  useHostRuntimeAgentDirectoryStatus: () => "ready",
}));
vi.mock("@/hooks/use-is-dictation-ready", () => ({
  useIsDictationReady: () => true,
}));
vi.mock("@/composer/keyboard-scope", () => ({
  ComposerKeyboardScopeProvider: ({ children }: React.PropsWithChildren) => children,
}));
vi.mock("react-i18next", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react-i18next")>()),
  useTranslation: () => ({ t: (key: string) => key }),
}));

vi.mock("@/composer/input/input", async () => {
  const { applyDictationTranscript } = await import("@/composer/input/state");
  const { resolveComposerInputMode } = await import("@/composer/input-mode");
  return {
    MessageInput(props: MessageInputProps) {
      const mode = props.inputMode ?? "chat";
      const presentation = resolveComposerInputMode(mode);
      const change = useCallback(
        (event: React.ChangeEvent<HTMLTextAreaElement>) =>
          props.onChangeText(event.currentTarget.value),
        [props],
      );
      const dictate = useCallback(() => {
        recording.start(props.client);
        applyDictationTranscript(recording.transcript, {
          value: props.value,
          replaceText: props.onChangeText,
          onSubmit: props.onSubmit,
          onQueue: props.onQueue,
          attachments: props.attachments,
          cwd: props.cwd,
          defaultSendBehavior: props.defaultSendBehavior,
          isAgentRunning: props.isAgentRunning ?? false,
          autoSend: true,
          isSubmitDisabled: props.isSubmitDisabled ?? false,
        });
      }, [props]);
      const send = useCallback(() => {
        props.onSubmit({ text: props.value, attachments: props.attachments, cwd: props.cwd });
      }, [props]);
      return (
        <>
          <textarea
            data-testid={props.inputTestID}
            data-mode={mode}
            data-replacement={props.textReplacement.key}
            value={props.value}
            onChange={change}
          />
          {presentation.showVoice ? (
            <button
              type="button"
              disabled={!props.isReadyForDictation || props.disabled}
              onClick={dictate}
            >
              Dictate and send
            </button>
          ) : null}
          <button
            type="button"
            data-testid={props.submitButtonTestID}
            disabled={props.isSubmitDisabled || props.disabled}
            onClick={send}
          >
            Send
          </button>
        </>
      );
    },
  };
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

const HOST_ID = "side-chat-host";
const SECOND_CHAT = { agent_id: "agent-1", id: "second", busy: false, closed: false, messages: [] };

function renderSideChats(source: TopicSource, onError: (error: unknown) => void) {
  const query = new QueryClient({ defaultOptions: { mutations: { retry: false } } });
  return render(
    <QueryClientProvider client={query}>
      <section aria-label="First side chat">
        <SideChatInput
          source={source}
          serverId={HOST_ID}
          sideId="first"
          busy={false}
          onError={onError}
        />
      </section>
      <section aria-label="Second side chat">
        <SideChatInput
          source={source}
          serverId={HOST_ID}
          sideId="second"
          busy={false}
          onError={onError}
        />
      </section>
    </QueryClientProvider>,
  );
}

it("dictates into the selected side chat and resets its draft only after a successful send", async () => {
  const failure = new Error("Side chat unavailable");
  const call = vi
    .fn<TopicSource["call"]>()
    .mockRejectedValueOnce(failure)
    .mockResolvedValue(SECOND_CHAT);
  const source: TopicSource = { call, subscribe: () => ({ close: () => {} }) };
  const onError = vi.fn();
  const view = renderSideChats(source, onError);
  const first = within(view.getByRole("region", { name: "First side chat" }));
  const second = within(view.getByRole("region", { name: "Second side chat" }));
  const firstInput = first.getByRole<HTMLTextAreaElement>("textbox");
  const secondInput = second.getByRole<HTMLTextAreaElement>("textbox");
  fireEvent.change(firstInput, { target: { value: "keep this separate" } });

  expect(secondInput.dataset.mode).toBe("side-chat");
  fireEvent.click(second.getByRole("button", { name: "Dictate and send" }));

  await waitFor(() => expect(onError.mock.calls.map(([error]) => error)).toEqual([failure]));
  expect(recording.host).toHaveBeenCalledWith(HOST_ID);
  expect(recording.start).toHaveBeenCalledWith(recording.client);
  const expectedCall = ["agent.btw.send", { side_id: "second", text: recording.transcript }];
  expect(call.mock.calls).toEqual([expectedCall]);
  expect(secondInput.value).toBe(recording.transcript);
  expect(secondInput.dataset.replacement).toBe("0");
  expect(firstInput.value).toBe("keep this separate");

  const retry = second.getByTestId<HTMLButtonElement>("rust-side-chat-send");
  await waitFor(() => expect(retry.disabled).toBe(false));
  fireEvent.click(retry);
  await waitFor(() => expect(secondInput.value).toBe(""));
  expect(secondInput.dataset.replacement).toBe("1");
  expect(call.mock.calls).toEqual([expectedCall, expectedCall]);
  expect(firstInput.value).toBe("keep this separate");
});
