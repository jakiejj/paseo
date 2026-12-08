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
import type { EditingTextInputHandle } from "@/components/ui/text-input";
import { Button } from "@/components/ui/button";
import { FormTextInput } from "@/components/ui/form-field";
import { DictationMicButton } from "@/components/dictation-controls";
import { isWeb } from "@/constants/platform";
import { recordFeatureUse } from "@/feature-usage";

import type { SubmitQuoteReply } from "./quote";

const styles = StyleSheet.create((theme) => ({
  container: { width: "100%" },
  row: { position: "relative", flexDirection: "row", alignItems: "center" },
  input: { flex: 1, minWidth: 0 },
  controls: { marginLeft: 4 },
  errorText: { color: theme.colors.destructive, fontSize: theme.fontSize.sm },
  submitError: { flexDirection: "row", alignItems: "center", gap: theme.spacing[1] },
  pending: { color: theme.colors.foregroundMuted },
}));

interface QuoteReplyInputProps {
  style?: StyleProp<ViewStyle>;
  onSubmit: SubmitQuoteReply;
  onCancel: () => void;
  onTouchStart?: () => void;
  onKeyPress?: (
    event: TextInputKeyPressEvent,
    reply: string,
    submit: (reply: string) => void,
  ) => void;
}

export function QuoteReplyInput({
  style,
  onSubmit,
  onCancel,
  onTouchStart,
  onKeyPress,
}: QuoteReplyInputProps) {
  const inputRef = useRef<EditingTextInputHandle>(null);
  const submittingRef = useRef(false);
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState(false);
  const { t } = useTranslation();
  const handleBlur = useCallback(() => {
    if (!submittingRef.current && !submitError) onCancel();
  }, [onCancel, submitError]);
  const submit = useCallback(
    async (text: string, intent?: "dictate") => {
      if (submittingRef.current) return;
      submittingRef.current = true;
      setSubmitting(true);
      setSubmitError(false);
      recordFeatureUse(
        intent === "dictate" ? "composer.quoteReplyDictation" : "composer.quoteReply",
      );
      try {
        if (intent) await onSubmit(text, intent);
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
  const submitEditing = useCallback(() => {
    void submit(inputRef.current?.getText() ?? "");
  }, [submit]);
  const dictate = useCallback(() => {
    void submit(inputRef.current?.getText() ?? "", "dictate");
  }, [submit]);
  const handleKeyPress = useCallback(
    (event: TextInputKeyPressEvent) => {
      onKeyPress?.(event, inputRef.current?.getText() ?? "", submit);
    },
    [onKeyPress, submit],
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
          autoFocus
          editable={!submitting}
          submitBehavior="submit"
          onSubmitEditing={submitEditing}
          onKeyPress={handleKeyPress}
          onBlur={isWeb ? undefined : handleBlur}
          placeholder={t("message.actions.quoteReplyPlaceholder")}
          accessibilityLabel={t("message.actions.quoteReplyPlaceholder")}
          testID="assistant-quote-reply-input"
        />
        <View style={styles.controls}>
          <DictationMicButton onPress={dictate} disabled={submitting} />
        </View>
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
    </View>
  );
}
