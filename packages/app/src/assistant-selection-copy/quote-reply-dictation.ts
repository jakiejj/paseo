// Dictation in the quoted-reply input, with the composer's recorder and controls: the mic starts
// recording, the live transcript shows in the input, Insert adds it to the reply, and the mic (now
// a send arrow) inserts it and sends the reply. The composer's own flow is `composer/input/input.tsx`.

import { useCallback, useRef, type RefObject } from "react";
import type { EditingTextInputHandle } from "@/components/ui/text-input";
import { computeCanStartDictation } from "@/composer/input/state";
import { useToast } from "@/contexts/toast-context";
import { appendDictationTranscript } from "@/dictation/draft";
import { useDictationPreview } from "@/dictation/use-dictation-preview";
import { recordFeatureUse } from "@/feature-usage";
import { awaitsDictationDecision, useDictation } from "@/hooks/use-dictation";
import { useIsDictationReady } from "@/hooks/use-is-dictation-ready";
import {
  useHostRuntimeAgentDirectoryStatus,
  useHostRuntimeClient,
  useHostRuntimeIsConnected,
} from "@/runtime/host-runtime";
import { useSessionStore } from "@/stores/session-store";
import { resolveVoiceUnavailableMessage } from "@/utils/server-info-capabilities";
import type { QuoteReplySendAction } from "./quote";

export function useQuoteReplyDictation({
  serverId,
  inputRef,
  replyRef,
  send,
}: {
  /** The host the agent runs on; its daemon transcribes. */
  serverId: string;
  inputRef: RefObject<EditingTextInputHandle | null>;
  /** The reply as typed so far. The transcript is appended to it. */
  replyRef: RefObject<string>;
  /** Sends the reply, after the mic's insert-and-send. */
  send: (reply: string, sendAction: QuoteReplySendAction) => void;
}) {
  const toast = useToast();
  const client = useHostRuntimeClient(serverId);
  const isConnected = useHostRuntimeIsConnected(serverId);
  const agentDirectoryStatus = useHostRuntimeAgentDirectoryStatus(serverId);
  const isReady = useIsDictationReady({ serverId, isConnected, agentDirectoryStatus });
  const serverInfo = useSessionStore((state) => state.sessions[serverId]?.serverInfo ?? null);
  const unavailableMessage = resolveVoiceUnavailableMessage({ serverInfo, mode: "dictation" });
  const sendActionAfterTranscriptRef = useRef<QuoteReplySendAction | null>(null);

  const handleTranscript = useCallback(
    (text: string) => {
      const sendAction = sendActionAfterTranscriptRef.current;
      sendActionAfterTranscriptRef.current = null;
      if (!text) return;
      const next = appendDictationTranscript(replyRef.current, text);
      replyRef.current = next;
      inputRef.current?.replaceText(next, { start: next.length, end: next.length });
      if (sendAction) send(next, sendAction);
    },
    [inputRef, replyRef, send],
  );
  const handleError = useCallback((error: Error) => toast.error(error.message), [toast]);
  const canStart = useCallback(
    () =>
      computeCanStartDictation({
        client,
        isReadyForDictation: isReady,
        disabled: false,
        dictationUnavailableMessage: unavailableMessage,
      }),
    [client, isReady, unavailableMessage],
  );
  const canConfirm = useCallback(() => client?.isConnected ?? false, [client]);
  const dictation = useDictation({
    // The input mounts fresh for each quote, so its target never changes while it records.
    targetKey: serverId,
    client,
    onTranscript: handleTranscript,
    onError: handleError,
    canStart,
    canConfirm,
    enableDuration: true,
  });
  const { isRecording, isProcessing, status, clearStartError, startDictation, confirmDictation } =
    dictation;
  /** Recording, transcribing, or awaiting a retry decision: the controls show and the input is read-only. */
  const active = isRecording || isProcessing || awaitsDictationDecision(status);
  useDictationPreview(inputRef, replyRef, active, status, dictation.partialTranscript);

  const start = useCallback(async () => {
    clearStartError();
    if (unavailableMessage) {
      toast.error(unavailableMessage);
      return;
    }
    if (!canStart()) return;
    recordFeatureUse("composer.quoteReplyDictation");
    await startDictation();
  }, [canStart, clearStartError, startDictation, toast, unavailableMessage]);
  const insert = useCallback(async () => {
    sendActionAfterTranscriptRef.current = null;
    await confirmDictation();
  }, [confirmDictation]);
  const insertAndSend = useCallback(
    async (sendAction: QuoteReplySendAction) => {
      sendActionAfterTranscriptRef.current = sendAction;
      await confirmDictation();
    },
    [confirmDictation],
  );
  /** The mic: start recording, or while recording insert the transcript and send. */
  const pressMic = useCallback(
    (sendAction: QuoteReplySendAction = "default") => {
      void (isRecording ? insertAndSend(sendAction) : start());
    },
    [insertAndSend, isRecording, start],
  );

  return {
    ...dictation,
    active,
    /** The mic can start (the host is ready) or finish a recording. */
    micEnabled: (isRecording || isReady) && !isProcessing && !awaitsDictationDecision(status),
    pressMic,
    start,
    insert,
  };
}
