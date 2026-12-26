import { useMutation } from "@tanstack/react-query";
import { useCallback, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { LocalComposerEditingScope } from "@/composer/editing-session";
import { MessageInput, type AttachmentMenuItem } from "@/composer/input/input";
import { ComposerKeyboardScopeProvider } from "@/composer/keyboard-scope";
import type { MessagePayload, TextReplacement } from "@/composer/types";
import { useIsDictationReady } from "@/hooks/use-is-dictation-ready";
import { useAppSettings } from "@/hooks/use-settings";
import { DEFAULT_CLIENT_SETTINGS } from "@/hooks/use-settings/storage";
import { useEnclosingPaneFocus } from "@/panels/pane-context";
import { useHostRuntimeClient, useHostRuntimeIsConnected } from "@/runtime/host-runtime";
import type { TopicSource } from "@/subscriptions/source";
import { callRust } from "./source";
import { sideChatSchema } from "./wire";

const NO_ATTACHMENTS: MessagePayload["attachments"] = [];
const noAttachmentMenuItems = (): AttachmentMenuItem[] => [];

interface SideChatInputProps {
  source: TopicSource;
  serverId: string;
  sideId: string;
  busy: boolean;
  onError: (error: unknown) => void;
}

export function SideChatInput({ source, serverId, sideId, busy, onError }: SideChatInputProps) {
  const { t } = useTranslation();
  const [draft, setDraft] = useState("");
  const [textKey, setTextKey] = useState(0);
  const textReplacement = useMemo<TextReplacement>(
    () => ({
      kind: textKey === 0 ? "initial" : "replace",
      key: String(textKey),
      documentKey: sideId,
      text: "",
    }),
    [sideId, textKey],
  );
  const sending = useRef(false);
  const client = useHostRuntimeClient(serverId);
  const isConnected = useHostRuntimeIsConnected(serverId);
  const readyForDictation = useIsDictationReady({ serverId });
  const { muteAudioWhileDictating } = useAppSettings().settings;
  const paneFocus = useEnclosingPaneFocus();
  const send = useMutation({
    mutationFn: (question: string) =>
      callRust(source, "agent.btw.send", { side_id: sideId, text: question }, sideChatSchema),
    onSuccess: () => {
      setDraft("");
      setTextKey((value) => value + 1);
    },
    onError,
    onSettled: () => {
      sending.current = false;
    },
  });
  const handleSend = useCallback(
    ({ text }: MessagePayload) => {
      const question = text.trim();
      if (!question || busy || !isConnected || sending.current) return;
      sending.current = true;
      send.mutate(question);
    },
    [busy, isConnected, send],
  );
  return (
    <ComposerKeyboardScopeProvider
      isPaneFocused={paneFocus?.isPaneFocused ?? true}
      isActiveComposer={false}
      isCommandCenterTarget={false}
    >
      <LocalComposerEditingScope>
        <MessageInput
          inputMode="side-chat"
          inputTestID="rust-side-chat-input"
          submitButtonTestID="rust-side-chat-send"
          submitButtonAccessibilityLabel={t("rustV2.sideChat.send")}
          placeholder={t("rustV2.sideChat.placeholder")}
          client={client}
          voiceServerId={serverId}
          muteAudioWhileDictating={muteAudioWhileDictating}
          isReadyForDictation={readyForDictation && !busy}
          disabled={send.isPending}
          isSubmitDisabled={busy || !isConnected}
          isSubmitLoading={send.isPending}
          preserveTextOnSubmit
          value={draft}
          textReplacement={textReplacement}
          onChangeText={setDraft}
          onSubmit={handleSend}
          attachments={NO_ATTACHMENTS}
          getAttachmentMenuItems={noAttachmentMenuItems}
          cwd=""
          defaultSendBehavior={DEFAULT_CLIENT_SETTINGS.sendBehavior}
          sendShortcut="enter"
          autoFocus={textKey > 0}
          autoFocusKey={textReplacement.key}
        />
      </LocalComposerEditingScope>
    </ComposerKeyboardScopeProvider>
  );
}
