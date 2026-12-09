import { useMemo, type ReactNode } from "react";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useTranslation } from "react-i18next";
import type { QuoteReply } from "@/assistant-selection-copy/quote-replies";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { HoverCard, HoverCardContent, HoverCardTrigger } from "@/components/ui/hover-card";

/** Replies grouped under the quote they answer, in the order they were sent. */
export function groupRepliesByQuote(
  replies: readonly QuoteReply[],
): { quote: string; replies: QuoteReply[] }[] {
  const groups = new Map<string, QuoteReply[]>();
  for (const reply of replies) {
    const list = groups.get(reply.quote) ?? [];
    list.push(reply);
    groups.set(reply.quote, list);
  }
  return [...groups].map(([quote, list]) => ({ quote, replies: list }));
}

/** The quoted text, then each of your replies to it. */
export function QuoteRepliesPreview({ replies }: { replies: readonly QuoteReply[] }) {
  const groups = useMemo(() => groupRepliesByQuote(replies), [replies]);
  return (
    <View style={styles.preview} testID="quote-replies-preview">
      {groups.map((group) => (
        <View key={group.quote} style={styles.group}>
          <View style={styles.quote}>
            <Text selectable style={styles.quoteText}>
              {group.quote}
            </Text>
          </View>
          {group.replies.map((reply) => (
            <Text key={reply.id} selectable style={styles.reply} testID="quote-reply-text">
              {reply.text}
            </Text>
          ))}
        </View>
      ))}
    </View>
  );
}

/**
 * Shows your replies while a mouse-like pointer is on `children`. A touch screen renders the
 * children alone; there the chip's press opens `QuoteRepliesDialog`.
 */
export function QuoteRepliesHover({
  replies,
  children,
}: {
  replies: readonly QuoteReply[];
  children: ReactNode;
}) {
  if (replies.length === 0) return children;
  return (
    <HoverCard>
      <HoverCardTrigger>{children}</HoverCardTrigger>
      <HoverCardContent placement="top" style={styles.card} testID="quote-replies-hover">
        <QuoteRepliesPreview replies={replies} />
      </HoverCardContent>
    </HoverCard>
  );
}

/**
 * Your replies, pinned open by a press so the text can be selected: a sheet on a phone, a modal on
 * a wider screen. Close, the backdrop, Escape and Back dismiss it.
 */
export function QuoteRepliesDialog({
  replies,
  visible,
  onClose,
}: {
  replies: readonly QuoteReply[];
  visible: boolean;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const header = useMemo(() => ({ title: t("message.actions.quoteRepliesTitle") }), [t]);
  return (
    <AdaptiveModalSheet
      header={header}
      visible={visible}
      onClose={onClose}
      desktopMaxWidth={420}
      testID="quote-replies-dialog"
    >
      <QuoteRepliesPreview replies={replies} />
    </AdaptiveModalSheet>
  );
}

const styles = StyleSheet.create((theme) => ({
  preview: { gap: theme.spacing[3] },
  group: { gap: theme.spacing[2] },
  quote: {
    borderLeftWidth: 2,
    borderLeftColor: theme.colors.border,
    paddingLeft: theme.spacing[2],
  },
  quoteText: { color: theme.colors.foregroundMuted, fontSize: theme.fontSize.sm },
  reply: { color: theme.colors.foreground, fontSize: theme.fontSize.base },
  card: { width: 360, maxWidth: "100%", padding: theme.spacing[3] },
}));
