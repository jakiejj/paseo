import { type ReactNode, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { AdaptiveModalSheet, type SheetHeader } from "@/components/adaptive-modal-sheet";
import { Button } from "@/components/ui/button";

interface ConfirmSheetProps {
  title: string;
  message: string;
  /** Shown under the message, such as a list of what the action affects. */
  children?: ReactNode;
  confirmLabel: string;
  /** Red confirm button, for actions that lose something. */
  destructive?: boolean;
  /** While the action runs: confirm shows a spinner, cancel is disabled, the sheet stays open. */
  pending?: boolean;
  onConfirm: () => void;
  onCancel: () => void;
  testID: string;
}

/**
 * The in-app confirmation, in the shape of the remove-connection sheet in
 * screens/settings/client-hosts-page.tsx. Mount it while a confirmation is open; unmount to close.
 */
export function ConfirmSheet({
  title,
  message,
  children,
  confirmLabel,
  destructive = false,
  pending = false,
  onConfirm,
  onCancel,
  testID,
}: ConfirmSheetProps) {
  const { t } = useTranslation();
  const header = useMemo<SheetHeader>(() => ({ title }), [title]);
  const handleClose = pending ? noop : onCancel;
  return (
    <AdaptiveModalSheet header={header} visible onClose={handleClose} testID={testID}>
      <Text style={styles.message}>{message}</Text>
      {children}
      <View style={styles.actions}>
        <Button
          variant="secondary"
          style={FLEX_1_STYLE}
          onPress={onCancel}
          disabled={pending}
          testID={`${testID}-cancel`}
        >
          {t("common.actions.cancel")}
        </Button>
        <Button
          variant={destructive ? "destructive" : "default"}
          style={FLEX_1_STYLE}
          onPress={onConfirm}
          loading={pending}
          testID={`${testID}-confirm`}
        >
          {confirmLabel}
        </Button>
      </View>
    </AdaptiveModalSheet>
  );
}

function noop() {}

/** A bulleted list for the sheet's body. */
export function ConfirmSheetList({ items }: { items: readonly string[] }) {
  return (
    <View style={styles.list}>
      {items.map((item) => (
        <Text key={item} style={styles.listItem}>
          {`• ${item}`}
        </Text>
      ))}
    </View>
  );
}

const FLEX_1_STYLE = { flex: 1 };

const styles = StyleSheet.create((theme) => ({
  message: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.base,
  },
  list: {
    gap: theme.spacing[1],
    marginTop: theme.spacing[3],
  },
  listItem: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
  actions: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    marginTop: theme.spacing[4],
  },
}));
