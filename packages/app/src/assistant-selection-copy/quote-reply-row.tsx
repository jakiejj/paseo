import { useCallback, useState } from "react";
import { View, type StyleProp, type ViewStyle } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useTranslation } from "react-i18next";
import { FormTextInput } from "@/components/ui/form-field";

export const QUOTE_REPLY_WIDTH = 320;

const styles = StyleSheet.create((theme) => ({
  row: {
    marginTop: theme.spacing[2],
  },
}));

interface QuoteReplyRowProps {
  onSubmit: (reply: string) => void;
  onCancel: () => void;
  /** Marks a touch on the row as inside the draft, so the surface does not close it. */
  onTouchStart: () => void;
  /** Places the row, e.g. after a span (see `message.tsx`). Unset keeps it under the reply. */
  style?: StyleProp<ViewStyle>;
}

/**
 * The reply input under a quoted reply, on native. One line that grows with its text. Return
 * quotes with the reply (`submitBehavior="submit"` keeps Return from adding a line). A tap outside
 * the row, or the chat list scrolling, cancels (see the surface); losing focus also cancels.
 */
export function QuoteReplyRow({ onSubmit, onCancel, onTouchStart, style }: QuoteReplyRowProps) {
  const { t } = useTranslation();
  const [reply, setReply] = useState("");
  const submit = useCallback(() => onSubmit(reply), [onSubmit, reply]);

  return (
    <View style={[styles.row, style]} onTouchStart={onTouchStart}>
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
