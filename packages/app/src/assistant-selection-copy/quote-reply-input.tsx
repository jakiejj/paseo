import { useCallback, useRef, useState } from "react";
import {
  Text,
  View,
  type StyleProp,
  type TextInputKeyPressEvent,
  type ViewStyle,
} from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useTranslation } from "react-i18next";
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import type { EditingTextInputHandle } from "@/components/ui/text-input";
import { Button } from "@/components/ui/button";
import { FormTextInput } from "@/components/ui/form-field";
import { DictationControls, DictationOverlay } from "@/components/dictation-controls";
import { useDictation } from "@/hooks/use-dictation";
import { useSessionStore } from "@/stores/session-store";
import { useToast } from "@/contexts/toast-context";
import { isWeb } from "@/constants/platform";
import { resolveVoiceUnavailableMessage } from "@/utils/server-info-capabilities";
import { recordFeatureUse } from "@/feature-usage";
import { appendDictatedReplyText } from "./quote";

const styles = StyleSheet.create((theme) => ({
  container: { width: "100%" },
  row: { position: "relative", flexDirection: "row", alignItems: "center" },
  input: { flex: 1, minWidth: 0 },
  controls: { marginLeft: 4 },
  activeOverlay: { position: "absolute", top: 0, right: 0, bottom: 0, left: 0 },
  errorText: { color: theme.colors.destructive, fontSize: theme.fontSize.sm },
  submitError: { flexDirection: "row", alignItems: "center", gap: theme.spacing[1] },
  pending: { color: theme.colors.foregroundMuted },
}));

interface QuoteReplyInputProps {
  client: DaemonClient | null;
  serverId: string;
  style?: StyleProp<ViewStyle>;
  onSubmit: (reply: string) => void | Promise<void>;
  onCancel: () => void;
  onTouchStart?: () => void;
  onKeyPress?: (
    event: TextInputKeyPressEvent,
    reply: string,
    submit: (reply: string) => void,
  ) => void;
}

export function QuoteReplyInput({
  client,
  serverId,
  style,
  onSubmit,
  onCancel,
  onTouchStart,
  onKeyPress,
}: QuoteReplyInputProps) {
  const inputRef = useRef<EditingTextInputHandle>(null);
  const replyRef = useRef("");
  const transcriptRevisionRef = useRef(0);
  const dictationActiveRef = useRef(false);
  const submittingRef = useRef(false);
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState(false);
  const toast = useToast();
  const { t } = useTranslation();
  const serverInfo = useSessionStore((state) => state.sessions[serverId]?.serverInfo ?? null);
  const unavailableMessage = resolveVoiceUnavailableMessage({ serverInfo, mode: "dictation" });
  const handleTranscript = useCallback((text: string) => {
    const current = inputRef.current?.getText() ?? replyRef.current;
    const next = appendDictatedReplyText(current, text);
    replyRef.current = next;
    inputRef.current?.replaceText(next, { start: next.length, end: next.length });
    transcriptRevisionRef.current += 1;
    requestAnimationFrame(() => inputRef.current?.focus());
  }, []);
  const {
    isRecording,
    isProcessing,
    partialTranscript,
    volume,
    duration,
    error,
    startError,
    status,
    startDictation,
    cancelDictation,
    confirmDictation,
    retryFailedDictation,
    discardFailedDictation,
  } = useDictation({
    client,
    onTranscript: handleTranscript,
    onError: (dictationError) => toast.error(dictationError.message),
    canStart: () => Boolean(client?.isConnected && !unavailableMessage),
    canConfirm: () => client?.isConnected ?? false,
    enableDuration: true,
  });
  dictationActiveRef.current = isRecording || isProcessing || status === "failed";

  const start = useCallback(async () => {
    recordFeatureUse("composer.quoteReplyDictation");
    if (unavailableMessage) {
      toast.error(unavailableMessage);
      return;
    }
    await startDictation();
  }, [startDictation, toast, unavailableMessage]);
  const handleBlur = useCallback(() => {
    if (!dictationActiveRef.current && !submittingRef.current && !submitError) onCancel();
  }, [onCancel, submitError]);
  const accept = useCallback(() => confirmDictation(), [confirmDictation]);
  const cancel = useCallback(() => void cancelDictation(), [cancelDictation]);
  const retry = useCallback(() => void retryFailedDictation(), [retryFailedDictation]);
  const startRecording = useCallback(() => void start(), [start]);
  const submit = useCallback(
    async (text: string) => {
      if (submittingRef.current) return;
      submittingRef.current = true;
      setSubmitting(true);
      setSubmitError(false);
      recordFeatureUse("composer.quoteReply");
      try {
        await onSubmit(text);
      } catch {
        setSubmitError(true);
      } finally {
        submittingRef.current = false;
        setSubmitting(false);
      }
    },
    [onSubmit],
  );
  const acceptAndSubmit = useCallback(async () => {
    const transcriptRevision = transcriptRevisionRef.current;
    await confirmDictation();
    if (transcriptRevision === transcriptRevisionRef.current) return;
    submit(inputRef.current?.getText() ?? replyRef.current);
  }, [confirmDictation, submit]);
  const handleChangeText = useCallback((text: string) => {
    replyRef.current = text;
  }, []);
  const submitEditing = useCallback(
    () => submit(inputRef.current?.getText() ?? replyRef.current),
    [submit],
  );
  const handleKeyPress = useCallback(
    (event: TextInputKeyPressEvent) =>
      onKeyPress?.(event, inputRef.current?.getText() ?? replyRef.current, submit),
    [onKeyPress, submit],
  );
  return (
    <View style={[styles.container, style]} onTouchStart={onTouchStart}>
      <View style={styles.row}>
        <FormTextInput
          ref={inputRef}
          multiline
          numberOfLines={1}
          initialValue=""
          autoFocus
          editable={!submitting}
          submitBehavior="submit"
          onChangeText={handleChangeText}
          onSubmitEditing={submitEditing}
          onKeyPress={handleKeyPress}
          // The positioned web draft handles clicks outside. A mic click can blur this field
          // before the button receives its press.
          onBlur={isWeb ? undefined : handleBlur}
          style={styles.input}
          placeholder={t("message.actions.quoteReplyPlaceholder")}
          accessibilityLabel={t("message.actions.quoteReplyPlaceholder")}
          testID="assistant-quote-reply-input"
        />
        <View style={styles.controls}>
          <DictationControls
            volume={volume}
            duration={duration}
            isRecording={isRecording}
            isProcessing={isProcessing}
            status={status}
            onStart={startRecording}
            onCancel={cancel}
            onAccept={accept}
            onAcceptAndSend={acceptAndSubmit}
            onRetry={retry}
            onDiscard={discardFailedDictation}
            disabled={submitting || isRecording || isProcessing || status === "failed"}
            focusable={false}
          />
        </View>
        {isRecording || isProcessing || status === "failed" ? (
          <View style={styles.activeOverlay}>
            <DictationOverlay
              compact
              volume={volume}
              duration={duration}
              transcript={partialTranscript}
              isRecording={isRecording}
              isProcessing={isProcessing}
              status={status}
              errorText={status === "failed" ? (error ?? undefined) : undefined}
              onCancel={cancel}
              onAccept={accept}
              onAcceptAndSend={acceptAndSubmit}
              onRetry={retry}
              onDiscard={discardFailedDictation}
            />
          </View>
        ) : null}
      </View>
      {submitting ? (
        <Text accessibilityRole="progressbar" style={styles.pending}>
          {t("common.loading")}
        </Text>
      ) : null}
      {submitError ? (
        <View style={styles.submitError}>
          <Text accessibilityRole="alert" style={styles.errorText}>
            {t("composer.errors.failedToSend")}
          </Text>
          <Button size="sm" variant="ghost" onPress={submitEditing} disabled={submitting}>
            {t("common.actions.retry")}
          </Button>
        </View>
      ) : null}
      {startError ? (
        <Text accessibilityRole="alert" style={styles.errorText}>
          {t(`message.dictation.${startError}`)}
        </Text>
      ) : null}
    </View>
  );
}
