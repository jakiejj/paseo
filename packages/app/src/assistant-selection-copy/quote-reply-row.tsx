import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { QuoteReplyInput } from "./quote-reply-input";

const styles = StyleSheet.create((theme) => ({
  row: {
    marginTop: theme.spacing[2],
  },
}));

interface QuoteReplyRowProps {
  client: DaemonClient | null;
  serverId: string;
  onSubmit: (reply: string) => void;
  onCancel: () => void;
  /** Marks a touch on the row as inside the draft, so the surface does not close it. */
  onTouchStart: () => void;
}

/**
 * The reply input under a quoted reply, on native. One line that grows with its text. Return
 * quotes with the reply (`submitBehavior="submit"` keeps Return from adding a line). A tap outside
 * the row, or the chat list scrolling, cancels (see the surface); losing focus also cancels.
 */
export function QuoteReplyRow({
  client,
  serverId,
  onSubmit,
  onCancel,
  onTouchStart,
}: QuoteReplyRowProps) {
  return (
    <View style={styles.row}>
      <QuoteReplyInput
        client={client}
        serverId={serverId}
        onSubmit={onSubmit}
        onCancel={onCancel}
        onTouchStart={onTouchStart}
      />
    </View>
  );
}
