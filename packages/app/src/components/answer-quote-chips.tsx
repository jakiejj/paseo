import { useCallback, useContext, useMemo, useState } from "react";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useTranslation } from "react-i18next";
import Reply from "lucide-react-native/icons/reply";
import ArrowUp from "lucide-react-native/icons/arrow-up";
import { QuoteRepliesContext, type AnswerQuote } from "@/assistant-selection-copy/quote-replies";
import { usePointerCapabilities } from "@/hooks/pointer-capabilities";
import { ICON_SIZE } from "@/styles/theme";
import { themeColorWithAlpha } from "@/utils/color";
import { AdaptiveModalSheet } from "./adaptive-modal-sheet";
import { Button } from "./ui/button";
import { HoverCard, HoverCardContent, HoverCardTrigger } from "./ui/hover-card";
import { PressHighlight } from "./ui/press-highlight";

export function AnswerQuoteChips({ answerId }: { answerId: string }) {
  const context = useContext(QuoteRepliesContext);
  const quotes = context?.answers?.get(answerId);
  const jump = context?.jumpToOriginal;
  if (!quotes?.length || !jump) return null;
  return (
    <View style={styles.list}>
      {quotes.map((entry) => (
        <AnswerChip key={entry.reply.id} entry={entry} jump={jump} />
      ))}
    </View>
  );
}

function AnswerChip({ entry, jump }: { entry: AnswerQuote; jump: (entry: AnswerQuote) => void }) {
  const { t } = useTranslation();
  const { finePointer } = usePointerCapabilities();
  const [open, setOpen] = useState(false);
  const close = useCallback(() => setOpen(false), []);
  const go = useCallback(() => {
    close();
    jump(entry);
  }, [close, jump, entry]);
  const press = useCallback(() => {
    if (finePointer) go();
    else setOpen(true);
  }, [finePointer, go]);
  const header = useMemo(() => ({ title: t("message.actions.quotedReplyTitle") }), [t]);
  const { text, quote } = entry.reply;
  const jumpLabel = t("message.actions.jumpToOriginal");
  const footer = useMemo(
    () => (
      <Button leftIcon={ArrowUp} onPress={go} style={styles.jump}>
        {jumpLabel}
      </Button>
    ),
    [go, jumpLabel],
  );
  const preview = (
    <View style={styles.preview}>
      <Text style={styles.label}>{t("message.actions.originalMessage")}</Text>
      <View style={styles.quote}>
        <Text selectable numberOfLines={finePointer ? 5 : undefined} style={styles.body}>
          {quote}
        </Text>
      </View>
      <Text style={styles.label}>{t("message.actions.yourReply")}</Text>
      <Text selectable numberOfLines={finePointer ? 4 : undefined} style={styles.body}>
        {text}
      </Text>
    </View>
  );
  return (
    <View style={styles.wrap}>
      <HoverCard>
        <HoverCardTrigger>
          <PressHighlight
            testID="answer-quote-chip"
            accessibilityRole="button"
            accessibilityLabel={`${finePointer ? jumpLabel : t("message.actions.viewQuotedReply")}: ${text}`}
            onPress={press}
            style={styles.chip}
            highlightStyle={styles.pressed}
            hitSlop={5}
          >
            <Reply size={ICON_SIZE.sm} color={styles.text.color} />
            <Text style={styles.text} numberOfLines={1}>
              {text.replace(/\s+/g, " ")}
            </Text>
          </PressHighlight>
        </HoverCardTrigger>
        <HoverCardContent placement="top" style={styles.card} testID="answer-quote-preview">
          {preview}
        </HoverCardContent>
      </HoverCard>
      <AdaptiveModalSheet
        visible={open}
        header={header}
        onClose={close}
        testID="answer-quote-sheet"
        footer={footer}
      >
        {preview}
      </AdaptiveModalSheet>
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  list: {
    alignItems: "flex-start",
    gap: theme.spacing[2],
    paddingTop: theme.spacing[3],
    paddingBottom: theme.spacing[1],
  },
  wrap: { maxWidth: "100%" },
  chip: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[1.5],
    paddingHorizontal: theme.spacing[2],
    paddingVertical: theme.spacing[1.5],
    backgroundColor: themeColorWithAlpha(theme.colors.accent, 0.07),
    borderColor: themeColorWithAlpha(theme.colors.accent, 0.18),
    borderWidth: 1,
    borderRadius: theme.borderRadius.md,
  },
  pressed: { backgroundColor: themeColorWithAlpha(theme.colors.accent, 0.14) },
  text: {
    color: theme.colors.accent,
    fontSize: theme.fontSize.sm,
    fontWeight: "500",
    flexShrink: 1,
  },
  card: { width: 340, maxWidth: "100%", padding: theme.spacing[3] },
  preview: { gap: theme.spacing[1.5] },
  label: { color: theme.colors.foregroundMuted, fontSize: theme.fontSize.sm, fontWeight: "500" },
  body: { color: theme.colors.foreground, fontSize: theme.fontSize.base },
  quote: {
    borderLeftWidth: 2,
    borderLeftColor: theme.colors.accent,
    paddingLeft: theme.spacing[2],
    marginBottom: theme.spacing[2],
  },
  jump: { flex: 1 },
}));
