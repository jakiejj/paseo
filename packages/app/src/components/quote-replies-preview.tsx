import CornerDownRight from "lucide-react-native/icons/corner-down-right";
import { useCallback, useMemo, type ReactNode } from "react";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useTranslation } from "react-i18next";
import {
  useJumpToQuoteReply,
  type QuoteCardEntry,
  type QuoteJumpTarget,
} from "@/assistant-selection-copy/quote-replies";
import { PressHighlight } from "@/components/ui/press-highlight";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { HoverCard, HoverCardContent, HoverCardTrigger } from "@/components/ui/hover-card";
import { ICON_SIZE } from "@/styles/theme";
import { formatMessageTimestamp } from "@/utils/time";

/**
 * The quote, then everything sent on it, newest first: your replies (a short preview each) and the
 * reactions (the emoji and who sent it), each with when it was sent and where it stands. A row the
 * agent answered says "Jump to answer" and jumps there; any other row says why it cannot.
 */
export function QuoteRepliesPreview({
  quote,
  entries,
  jumpToReply,
  onJump,
  title,
}: {
  quote: string;
  /** Newest first (`quoteCardEntries`). */
  entries: readonly QuoteCardEntry[];
  /**
   * Read by the caller outside any portal: a portalled card or sheet does not see the chat's
   * context.
   */
  jumpToReply: ((target: QuoteJumpTarget) => void) | undefined;
  /** Called before the jump, e.g. to close the sheet the list is in. */
  onJump?: () => void;
  /** A heading above the quote; the sheet has its own header instead. */
  title?: string;
}) {
  const { t } = useTranslation();
  const labels = useMemo<RowLabels>(
    () => ({
      jump: t("message.actions.jumpToQuotedReply"),
      pending: t("message.actions.quotedReplyPending"),
      unanswered: t("message.actions.quotedReplyUnanswered"),
      unsent: t("message.actions.reactionNotSent"),
      you: t("message.actions.reactionByYou"),
    }),
    [t],
  );
  return (
    <View style={styles.preview} testID="quote-replies-preview">
      {title ? (
        <View style={styles.head}>
          <Text style={styles.title}>{title}</Text>
          <Text style={styles.count}>{entries.length}</Text>
        </View>
      ) : null}
      <View style={styles.quote}>
        <Text numberOfLines={2} style={styles.quoteText}>
          {quote}
        </Text>
      </View>
      {entries.map((entry) => (
        <QuoteEntryRow
          key={entry.id}
          entry={entry}
          labels={labels}
          jumpToReply={jumpToReply}
          onJump={onJump}
        />
      ))}
    </View>
  );
}

interface RowLabels {
  jump: string;
  pending: string;
  unanswered: string;
  unsent: string;
  you: string;
}

const STATE_TEST_IDS = {
  pending: "quote-reply-pending",
  unanswered: "quote-reply-unanswered",
  unsent: "quote-reply-unsent",
} as const;

function QuoteEntryRow({
  entry,
  labels,
  jumpToReply,
  onJump,
}: {
  entry: QuoteCardEntry;
  labels: RowLabels;
  jumpToReply: ((target: QuoteJumpTarget) => void) | undefined;
  onJump?: () => void;
}) {
  const press = useCallback(() => {
    onJump?.();
    jumpToReply?.(entry);
  }, [jumpToReply, onJump, entry]);
  const sentAt = useMemo(
    () => (entry.sentAt ? formatMessageTimestamp(entry.sentAt) : ""),
    [entry.sentAt],
  );
  // Why the row cannot jump; unset when the agent answered.
  const why = entry.state === "answered" ? undefined : entry.state;
  const summary =
    entry.kind === "reaction" ? `${entry.text} ${entry.by ?? labels.you}` : entry.text;
  return (
    <PressHighlight
      accessibilityRole="button"
      accessibilityLabel={why ? `${summary}, ${labels[why]}` : `${labels.jump}: ${summary}`}
      style={styles.row}
      highlightStyle={styles.rowPressed}
      onPress={press}
      disabled={!jumpToReply || why !== undefined}
      testID="quote-reply-row"
    >
      {entry.kind === "reaction" ? (
        <View style={styles.reaction}>
          <Text style={styles.emoji} testID="quote-reaction-emoji">
            {entry.text}
          </Text>
          <Text numberOfLines={1} style={styles.reply} testID="quote-reaction-by">
            {entry.by ?? labels.you}
          </Text>
        </View>
      ) : (
        <Text numberOfLines={2} style={styles.reply} testID="quote-reply-text">
          {entry.text}
        </Text>
      )}
      <View style={styles.meta}>
        <Text style={styles.metaText} testID="quote-reply-time">
          {sentAt}
        </Text>
        {why ? (
          <Text style={styles.metaText} testID={STATE_TEST_IDS[why]}>
            {labels[why]}
          </Text>
        ) : (
          <View style={styles.jump}>
            <CornerDownRight size={ICON_SIZE.sm} color={styles.metaText.color} />
            <Text style={styles.metaText} testID="quote-reply-jump">
              {labels.jump}
            </Text>
          </View>
        )}
      </View>
    </PressHighlight>
  );
}

/**
 * Shows the quote's card while a mouse-like pointer is on `children`. A touch screen renders the
 * children alone; there the chip's press opens `QuoteRepliesDialog`.
 */
export function QuoteRepliesHover({
  quote,
  entries,
  children,
}: {
  quote: string;
  entries: readonly QuoteCardEntry[];
  children: ReactNode;
}) {
  const { t } = useTranslation();
  const jumpToReply = useJumpToQuoteReply();
  if (entries.length === 0) return children;
  return (
    <HoverCard>
      <HoverCardTrigger>{children}</HoverCardTrigger>
      <HoverCardContent placement="top" style={styles.card} testID="quote-replies-hover">
        <QuoteRepliesPreview
          quote={quote}
          entries={entries}
          jumpToReply={jumpToReply}
          title={t("message.actions.quoteRepliesTitle")}
        />
      </HoverCardContent>
    </HoverCard>
  );
}

/**
 * The quote's card, pinned open by a press so the text can be selected: a sheet on a phone, a modal on
 * a wider screen. Close, the backdrop, Escape and Back dismiss it.
 */
export function QuoteRepliesDialog({
  quote,
  entries,
  visible,
  onClose,
}: {
  quote: string;
  entries: readonly QuoteCardEntry[];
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
      <QuoteRepliesPreview
        quote={quote}
        entries={entries}
        jumpToReply={jumpToReply}
        onJump={onClose}
      />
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
  reaction: { flexDirection: "row", alignItems: "center", gap: theme.spacing[2] },
  emoji: { fontSize: theme.fontSize.base },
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
