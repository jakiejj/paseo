import CornerDownRight from "lucide-react-native/icons/corner-down-right";
import { useCallback, useMemo, type ReactNode } from "react";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useTranslation } from "react-i18next";
import {
  newestFirst,
  useJumpToQuoteReply,
  type QuoteReply,
} from "@/assistant-selection-copy/quote-replies";
import { PressHighlight } from "@/components/ui/press-highlight";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { HoverCard, HoverCardContent, HoverCardTrigger } from "@/components/ui/hover-card";
import { ICON_SIZE } from "@/styles/theme";
import { formatMessageTimestamp } from "@/utils/time";

/**
 * The quote, then your replies to it, newest first: a short preview each, when it was sent, and
 * "Jump to answer". Pressing one jumps to the agent's answer to it; a reply still waiting for the
 * agent says so and does not jump.
 */
export function QuoteRepliesPreview({
  replies,
  jumpToReply,
  onJump,
  title,
}: {
  replies: readonly QuoteReply[];
  /**
   * Read by the caller outside any portal: a portalled card or sheet does not see the chat's
   * context.
   */
  jumpToReply: ((reply: QuoteReply) => void) | undefined;
  /** Called before the jump, e.g. to close the sheet the list is in. */
  onJump?: () => void;
  /** A heading above the quote; the sheet has its own header instead. */
  title?: string;
}) {
  const { t } = useTranslation();
  const ordered = useMemo(() => newestFirst(replies), [replies]);
  const quote = ordered[0]?.quote ?? "";
  return (
    <View style={styles.preview} testID="quote-replies-preview">
      {title ? (
        <View style={styles.head}>
          <Text style={styles.title}>{title}</Text>
          <Text style={styles.count}>{ordered.length}</Text>
        </View>
      ) : null}
      <View style={styles.quote}>
        <Text numberOfLines={2} style={styles.quoteText}>
          {quote}
        </Text>
      </View>
      {ordered.map((reply) => (
        <QuoteReplyRow
          key={reply.id}
          reply={reply}
          label={t("message.actions.jumpToQuotedReply")}
          pendingLabel={t("message.actions.quotedReplyPending")}
          jumpToReply={jumpToReply}
          onJump={onJump}
        />
      ))}
    </View>
  );
}

function QuoteReplyRow({
  reply,
  label,
  pendingLabel,
  jumpToReply,
  onJump,
}: {
  reply: QuoteReply;
  label: string;
  pendingLabel: string;
  jumpToReply: ((reply: QuoteReply) => void) | undefined;
  onJump?: () => void;
}) {
  const press = useCallback(() => {
    onJump?.();
    jumpToReply?.(reply);
  }, [jumpToReply, onJump, reply]);
  const waiting = reply.pending === true || reply.responseId === undefined;
  const sentAt = useMemo(
    () => (reply.sentAt ? formatMessageTimestamp(reply.sentAt) : ""),
    [reply.sentAt],
  );
  return (
    <PressHighlight
      accessibilityRole="button"
      accessibilityLabel={waiting ? `${reply.text}, ${pendingLabel}` : `${label}: ${reply.text}`}
      style={styles.row}
      highlightStyle={styles.rowPressed}
      onPress={press}
      disabled={!jumpToReply || waiting}
      testID="quote-reply-row"
    >
      <Text numberOfLines={2} style={styles.reply} testID="quote-reply-text">
        {reply.text}
      </Text>
      <View style={styles.meta}>
        <Text style={styles.metaText} testID="quote-reply-time">
          {sentAt}
        </Text>
        {waiting ? (
          <Text style={styles.metaText} testID="quote-reply-pending">
            {pendingLabel}
          </Text>
        ) : (
          <View style={styles.jump}>
            <CornerDownRight size={ICON_SIZE.sm} color={styles.metaText.color} />
            <Text style={styles.metaText} testID="quote-reply-jump">
              {label}
            </Text>
          </View>
        )}
      </View>
    </PressHighlight>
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
  const { t } = useTranslation();
  const jumpToReply = useJumpToQuoteReply();
  if (replies.length === 0) return children;
  return (
    <HoverCard>
      <HoverCardTrigger>{children}</HoverCardTrigger>
      <HoverCardContent placement="top" style={styles.card} testID="quote-replies-hover">
        <QuoteRepliesPreview
          replies={replies}
          jumpToReply={jumpToReply}
          title={t("message.actions.quoteRepliesTitle")}
        />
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
  const jumpToReply = useJumpToQuoteReply();
  const header = useMemo(() => ({ title: t("message.actions.quoteRepliesTitle") }), [t]);
  return (
    <AdaptiveModalSheet
      header={header}
      visible={visible}
      onClose={onClose}
      desktopMaxWidth={420}
      testID="quote-replies-dialog"
    >
      <QuoteRepliesPreview replies={replies} jumpToReply={jumpToReply} onJump={onClose} />
    </AdaptiveModalSheet>
  );
}

const styles = StyleSheet.create((theme) => ({
  preview: { gap: theme.spacing[1] },
  quote: {
    borderLeftWidth: 2,
    borderLeftColor: theme.colors.border,
    paddingLeft: theme.spacing[2],
    marginBottom: theme.spacing[1],
  },
  quoteText: { color: theme.colors.foregroundMuted, fontSize: theme.fontSize.sm },
  row: {
    paddingVertical: theme.spacing[1],
    paddingHorizontal: theme.spacing[2],
    borderRadius: theme.borderRadius.md,
  },
  rowPressed: { backgroundColor: theme.colors.surface2 },
  reply: { color: theme.colors.foreground, fontSize: theme.fontSize.base },
  head: {
    flexDirection: "row",
    justifyContent: "space-between",
    alignItems: "baseline",
    paddingHorizontal: theme.spacing[2],
    paddingTop: theme.spacing[0.5],
  },
  title: { color: theme.colors.foreground, fontSize: theme.fontSize.sm, fontWeight: "600" },
  count: { color: theme.colors.foregroundMuted, fontSize: theme.fontSize.sm },
  meta: {
    flexDirection: "row",
    justifyContent: "space-between",
    alignItems: "center",
    gap: theme.spacing[2],
    marginTop: theme.spacing[0.5],
  },
  metaText: { color: theme.colors.foregroundMuted, fontSize: theme.fontSize.sm },
  jump: { flexDirection: "row", alignItems: "center", gap: theme.spacing[1] },
  card: { width: 320, maxWidth: "100%", padding: theme.spacing[2] },
}));
