import { useMemo, type ReactNode } from "react";
import { View, type StyleProp, type ViewStyle } from "react-native";
import { AssistantSelectionActionsContext } from "./actions";

interface AssistantSelectionCopySurfaceProps {
  children: ReactNode;
  style?: StyleProp<ViewStyle>;
  /** Quote the selected reply text. Native offers it in the text view's selection menu. */
  onQuote?: (markdown: string) => void;
  /** Reply to the message the selection is in with an emoji and the quoted text. */
  onReact?: (messageId: string, emoji: string, markdown: string, occurrence?: number) => void;
}

export function AssistantSelectionCopySurface({
  children,
  style,
  onQuote,
  onReact,
}: AssistantSelectionCopySurfaceProps) {
  const actions = useMemo(() => ({ onQuote, onReact }), [onQuote, onReact]);
  return (
    <AssistantSelectionActionsContext.Provider value={actions}>
      <View style={style}>{children}</View>
    </AssistantSelectionActionsContext.Provider>
  );
}
