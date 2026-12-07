import { useCallback, useContext, useEffect, useRef, useState } from "react";
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { View, type LayoutChangeEvent } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useSettledKeyboardHeight } from "@/keyboard/shift";
import { QuoteReplyVisibilityContext } from "./quote-reply-visibility";
import { QuoteReplyInput } from "./quote-reply-input";

const styles = StyleSheet.create((theme) => ({
  row: {
    marginTop: theme.spacing[2],
  },
}));

interface QuoteReplyRowProps {
  client: DaemonClient | null;
  serverId: string;
  onSubmit: (reply: string) => void | Promise<void>;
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
  const rowRef = useRef<View>(null);
  const requestReveal = useContext(QuoteReplyVisibilityContext);
  const keyboardHeight = useSettledKeyboardHeight();
  const [rowHeight, setRowHeight] = useState(0);
  const measureRow = useCallback((event: LayoutChangeEvent) => {
    setRowHeight(event.nativeEvent.layout.height);
  }, []);
  useEffect(() => {
    if (!requestReveal || rowHeight <= 0) return;
    const frame = requestAnimationFrame(() => {
      if (rowRef.current) requestReveal(rowRef.current);
    });
    return () => cancelAnimationFrame(frame);
  }, [keyboardHeight, requestReveal, rowHeight]);

  return (
    <View ref={rowRef} collapsable={false} style={styles.row} onLayout={measureRow}>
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
