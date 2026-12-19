import { useCallback, useEffect, useRef, useState } from "react";
import {
  Text,
  View,
  type GestureResponderEvent,
  type StyleProp,
  type TextInputKeyPressEvent,
  type ViewStyle,
} from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useTranslation } from "react-i18next";
import type { EditingTextInputHandle } from "@/components/ui/text-input";
import { Button } from "@/components/ui/button";
import { FormTextInput } from "@/components/ui/form-field";
import { DictationControls, DictationMicButton } from "@/components/dictation-controls";
import { isWeb } from "@/constants/platform";
import { recordFeatureUse } from "@/feature-usage";
import {
  quoteReplySendActionFromPress,
  type QuoteReplySendAction,
  type SubmitQuoteReply,
} from "./quote";
import { useQuoteReplyDictation } from "./quote-reply-dictation";

const styles = StyleSheet.create((theme) => ({
  container: { width: "100%" },
  row: { position: "relative", flexDirection: "row", alignItems: "center" },
  input: { flex: 1, minWidth: 0 },
  controls: { marginLeft: 4 },
  errorText: { color: theme.colors.destructive, fontSize: theme.fontSize.sm },
  submitError: { flexDirection: "row", alignItems: "center", gap: theme.spacing[1] },
  pending: { color: theme.colors.foregroundMuted },
  dictation: { marginTop: theme.spacing[1] },
}));

interface QuoteReplyInputProps {
  /** The host the agent runs on, which transcribes dictation. */
  serverId: string;
  /**
   * Opened from the selection bar's mic: record at once instead of raising the keyboard. A
   * recording that cannot start leaves the input focused for typing.
   */
  startDictation?: boolean;
  style?: StyleProp<ViewStyle>;
  onSubmit: SubmitQuoteReply;
  onCancel: () => void;
  onTouchStart?: () => void;
  onKeyPress?: (event: TextInputKeyPressEvent, reply: string, submit: SubmitQuoteReply) => void;
}

export function QuoteReplyInput({
  serverId,
  startDictation = false,
  style,
  onSubmit,
  onCancel,
  onTouchStart,
  onKeyPress,
}: QuoteReplyInputProps) {
  const inputRef = useRef<EditingTextInputHandle>(null);
  const replyRef = useRef("");
  const dictationActiveRef = useRef(false);
  const submittingRef = useRef(false);
  const retrySendActionRef = useRef<QuoteReplySendAction>("default");
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState(false);
  const { t } = useTranslation();
  // Recording makes the input read-only, which blurs it on a phone: that must not close the draft.
  const handleBlur = useCallback(() => {
    if (!dictationActiveRef.current && !submittingRef.current && !submitError) onCancel();
  }, [onCancel, submitError]);
  const submit = useCallback<SubmitQuoteReply>(
    async (text, destination, sendAction = "default") => {
      if (!destination && !text.trim()) return;
      if (submittingRef.current) return;
      retrySendActionRef.current = sendAction;
      submittingRef.current = true;
      setSubmitting(true);
      setSubmitError(false);
      recordFeatureUse("composer.quoteReply");
      try {
        if (sendAction === "alternate") await onSubmit(text, destination, sendAction);
        else if (destination) await onSubmit(text, destination);
        else await onSubmit(text);
      } catch {
        setSubmitError(true);
      } finally {
        submittingRef.current = false;
        setSubmitting(false);
      }
    },
    [onSubmit],
  );
  const send = useCallback(
    (reply: string, sendAction: QuoteReplySendAction) => void submit(reply, undefined, sendAction),
    [submit],
  );
  const dictation = useQuoteReplyDictation({ serverId, inputRef, replyRef, send });
  dictationActiveRef.current = dictation.active;
  const { cancelDictation, retryFailedDictation, discardFailedDictation, insert } = dictation;
  const pressMic = dictation.pressMic;
  const handleChangeText = useCallback((text: string) => {
    replyRef.current = text;
  }, []);
  const submitEditing = useCallback(() => {
    if (!dictationActiveRef.current) void submit(inputRef.current?.getText() ?? replyRef.current);
  }, [submit]);
  const retrySubmit = useCallback(() => {
    if (!dictationActiveRef.current) {
      void submit(
        inputRef.current?.getText() ?? replyRef.current,
        undefined,
        retrySendActionRef.current,
      );
    }
  }, [submit]);
  const handleKeyPress = useCallback(
    (event: TextInputKeyPressEvent) => {
      if (dictationActiveRef.current) {
        // Escape stops the recording first; the draft stays open.
        if (event.nativeEvent.key === "Escape") {
          event.preventDefault();
          void cancelDictation();
        }
        return;
      }
      onKeyPress?.(event, inputRef.current?.getText() ?? replyRef.current, submit);
    },
    [cancelDictation, onKeyPress, submit],
  );
  // Back to typing once the recording ends: the input is editable again (unless it just sent).
  const wasDictatingRef = useRef(false);
  useEffect(() => {
    if (wasDictatingRef.current && !dictation.active && !submittingRef.current) {
      inputRef.current?.focus();
    }
    wasDictatingRef.current = dictation.active;
  }, [dictation.active]);
  // Opened from the bar's mic: record as the input opens. The mic in the input starts later ones.
  const startOnOpenRef = useRef(startDictation);
  const startRecordingRef = useRef(dictation.start);
  useEffect(() => {
    if (!startOnOpenRef.current) return;
    let frame = 0;
    const startThenFallBack = async () => {
      await startRecordingRef.current();
      frame = requestAnimationFrame(() => {
        if (!dictationActiveRef.current) inputRef.current?.focus();
      });
    };
    void startThenFallBack();
    return () => cancelAnimationFrame(frame);
  }, []);
  const cancelRecording = useCallback(() => void cancelDictation(), [cancelDictation]);
  const insertRecording = useCallback(() => void insert(), [insert]);
  const retryRecording = useCallback(() => void retryFailedDictation(), [retryFailedDictation]);
  const handleMicPress = useCallback(
    (event: GestureResponderEvent) => pressMic(quoteReplySendActionFromPress(event)),
    [pressMic],
  );
  return (
    <View style={[styles.container, style]} onTouchStart={onTouchStart}>
      <View style={styles.row}>
        <FormTextInput
          ref={inputRef}
          style={styles.input}
          multiline
          numberOfLines={1}
          initialValue=""
          autoFocus={!startDictation}
          editable={!submitting && !dictation.active}
          submitBehavior="submit"
          onChangeText={handleChangeText}
          onSubmitEditing={submitEditing}
          onKeyPress={handleKeyPress}
          onBlur={isWeb ? undefined : handleBlur}
          placeholder={t("message.actions.quoteReplyPlaceholder")}
          accessibilityLabel={t("message.actions.quoteReplyPlaceholder")}
          testID="assistant-quote-reply-input"
        />
        <View style={styles.controls}>
          <DictationMicButton
            onPress={handleMicPress}
            disabled={submitting || !dictation.micEnabled}
            isDictating={dictation.isRecording}
          />
        </View>
      </View>
      {dictation.active ? (
        <View style={styles.dictation}>
          <DictationControls
            volume={dictation.volume}
            duration={dictation.duration}
            isRecording={dictation.isRecording}
            isProcessing={dictation.isProcessing}
            status={dictation.status}
            errorText={dictation.error ?? undefined}
            onCancel={cancelRecording}
            onAccept={insertRecording}
            onRetry={retryRecording}
            onDiscard={discardFailedDictation}
          />
        </View>
      ) : null}
      {dictation.startError ? (
        <Text accessibilityRole="alert" style={styles.errorText}>
          {t(`message.dictation.${dictation.startError}`)}
        </Text>
      ) : null}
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
          <Button size="sm" variant="ghost" onPress={retrySubmit} disabled={submitting}>
            {t("common.actions.retry")}
          </Button>
        </View>
      ) : null}
    </View>
  );
}
