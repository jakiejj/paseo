import { useCallback, useState } from "react";
import { View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useTranslation } from "react-i18next";
import { FormTextInput } from "@/components/ui/form-field";

const styles = StyleSheet.create((theme) => ({
  row: {
    marginTop: theme.spacing[2],
  },
}));

interface QuoteReplyRowProps {
  onSubmit: (reply: string) => void;
  onCancel: () => void;
}

/**
 * The reply input under a quoted reply, on native. One line that grows with its text. Return
 * quotes with the reply (`submitBehavior="submit"` keeps Return from adding a line). Losing focus,
 * which a tap outside the input does, cancels.
 */
export function QuoteReplyRow({ onSubmit, onCancel }: QuoteReplyRowProps) {
  const { t } = useTranslation();
  const [reply, setReply] = useState("");
  const submit = useCallback(() => onSubmit(reply), [onSubmit, reply]);

  return (
    <View style={styles.row}>
      <FormTextInput
        multiline
        numberOfLines={1}
        initialValue=""
        autoFocus
        submitBehavior="submit"
        onChangeText={setReply}
        onSubmitEditing={submit}
        onBlur={onCancel}
        placeholder={t("message.actions.quoteReplyPlaceholder")}
        accessibilityLabel={t("message.actions.quoteReplyPlaceholder")}
        testID="assistant-quote-reply-input"
      />
    </View>
  );
}
