import { LoadingSpinner } from "@/components/ui/loading-spinner";
import { View, Text, Pressable } from "react-native";
import { StyleSheet, useUnistyles, withUnistyles } from "react-native-unistyles";
import X from "lucide-react-native/icons/x";
import RefreshCcw from "lucide-react-native/icons/refresh-ccw";
import Mic from "lucide-react-native/icons/mic";
import Pencil from "lucide-react-native/icons/pencil";
import { useTranslation } from "react-i18next";
import { VolumeMeter } from "./volume-meter";
import type { DictationStatus } from "@/hooks/use-dictation";

interface DictationOverlayProps {
  volume: number;
  duration: number;
  isRecording: boolean;
  isProcessing: boolean;
  status: DictationStatus;
  onCancel: () => void;
  onAccept: () => void;
  onRetry?: () => void;
  onDiscard?: () => void;
  errorText?: string;
}

function formatDuration(seconds: number): string {
  const mins = Math.floor(seconds / 60);
  const secs = seconds % 60;
  return `${mins.toString().padStart(2, "0")}:${secs.toString().padStart(2, "0")}`;
}

const DictationMicIcon = withUnistyles(Mic, (theme) => ({
  size: theme.iconSize.md,
  color: theme.colors.foreground,
}));

export function DictationMicButton({
  onPress,
  disabled,
}: {
  onPress: () => void;
  disabled: boolean;
}) {
  const { t } = useTranslation();
  return (
    <Pressable
      onPress={onPress}
      disabled={disabled}
      accessibilityRole="button"
      accessibilityLabel={t("message.dictation.start")}
      focusable={false}
      style={[styles.micButton, disabled && styles.buttonDisabled]}
    >
      <DictationMicIcon />
    </Pressable>
  );
}

/**
 * Recording controls overlay the existing input line.
 */
export function DictationOverlay({
  volume,
  duration,
  isRecording,
  isProcessing,
  status,
  errorText,
  onCancel,
  onAccept,
  onRetry,
  onDiscard,
}: DictationOverlayProps) {
  const { theme } = useUnistyles();
  const { t } = useTranslation();
  const isFailed = status === "failed";
  const showActiveState = isRecording || isProcessing || isFailed;
  const actionsDisabled = isProcessing;
  const canAccept = !actionsDisabled && !isFailed;
  const handleCancel = isFailed && onDiscard ? onDiscard : onCancel;
  if (!showActiveState) {
    return null;
  }

  return (
    <View style={overlayStyles.frame} pointerEvents="box-none">
      <View
        style={overlayStyles.container}
        pointerEvents="box-none"
        testID="dictation-editor-overlay"
      >
        <View style={overlayStyles.toolbar} pointerEvents="box-none">
          <View pointerEvents="none" style={overlayStyles.recordingTint} />
          <Pressable
            onPress={handleCancel}
            disabled={actionsDisabled && !isFailed}
            accessibilityRole="button"
            accessibilityLabel={t("message.dictation.cancel")}
            style={[
              overlayStyles.actionButton,
              overlayStyles.cancelButton,
              actionsDisabled && overlayStyles.buttonDisabled,
            ]}
          >
            <X
              size={theme.iconSize.lg}
              color={theme.colors.destructiveForeground}
              strokeWidth={2.5}
            />
          </Pressable>

          <View style={overlayStyles.meterRow} pointerEvents="none">
            <VolumeMeter
              volume={volume}
              isMuted={false}
              isSpeaking={false}
              orientation="horizontal"
              variant="compact"
              color={theme.colors.foreground}
            />
            <Text style={overlayStyles.timerText}>{formatDuration(duration)}</Text>
          </View>

          {actionsDisabled ? (
            <View style={[overlayStyles.loadingContainer]}>
              <LoadingSpinner size="small" color={theme.colors.foreground} />
            </View>
          ) : null}
          {!actionsDisabled && isFailed ? (
            <Pressable
              onPress={onRetry}
              accessibilityRole="button"
              accessibilityLabel={t("message.dictation.retry")}
              style={[overlayStyles.actionButton, overlayStyles.actionButtonPrimary]}
            >
              <RefreshCcw
                size={theme.iconSize.lg}
                color={theme.colors.accentForeground}
                strokeWidth={2.5}
              />
            </Pressable>
          ) : null}
          {canAccept ? (
            <Pressable
              onPress={onAccept}
              accessibilityRole="button"
              accessibilityLabel={t("message.dictation.insert")}
              style={[overlayStyles.actionButton, OVERLAY_ACCEPT_BUTTON_BG]}
            >
              <Pencil size={theme.iconSize.lg} color={theme.colors.foreground} strokeWidth={2.5} />
            </Pressable>
          ) : null}
        </View>
        {status === "paused" || isFailed ? (
          <Text accessibilityRole="alert" style={overlayStyles.statusText}>
            {dictationStatusText(status, errorText, t)}
          </Text>
        ) : null}
      </View>
    </View>
  );
}

function dictationStatusText(
  status: DictationStatus,
  errorText: string | undefined,
  t: ReturnType<typeof useTranslation>["t"],
): string {
  if (status === "paused") return t("message.dictation.paused");
  return errorText
    ? t("message.dictation.failed", { error: errorText })
    : t("message.dictation.failedRetry");
}

const BUTTON_SIZE = 32;

const styles = StyleSheet.create((theme) => ({
  micButton: {
    width: BUTTON_SIZE,
    height: BUTTON_SIZE,
    borderRadius: theme.borderRadius.full,
    alignItems: "center",
    justifyContent: "center",
    borderWidth: theme.borderWidth[1],
    borderColor: theme.colors.border,
    backgroundColor: theme.colors.surface0,
  },
  buttonDisabled: {
    opacity: 0.4,
  },
}));

const OVERLAY_BUTTON_SIZE = 36;

const overlayStyles = StyleSheet.create((theme) => ({
  frame: { position: "absolute", left: 0, right: 0, top: 0, zIndex: 1 },
  container: {
    width: "100%",
    borderRadius: theme.borderRadius["2xl"],
    overflow: "hidden",
  },
  toolbar: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: theme.spacing[2],
    paddingVertical: theme.spacing[1],
  },
  recordingTint: {
    position: "absolute",
    top: 0,
    bottom: 0,
    left: 0,
    right: 0,
    backgroundColor: theme.colors.accent,
    opacity: 0.16,
  },
  cancelButton: { backgroundColor: theme.colors.destructive },
  statusText: {
    color: theme.colors.foreground,
    backgroundColor: theme.colors.surface0,
    paddingHorizontal: theme.spacing[2],
    paddingVertical: theme.spacing[1],
    fontSize: theme.fontSize.sm,
  },
  meterRow: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "center",
    gap: theme.spacing[4],
  },
  timerText: {
    fontSize: theme.fontSize.sm,
    color: theme.colors.foreground,
    fontWeight: theme.fontWeight.semibold,
    fontVariant: ["tabular-nums"],
  },
  actionButton: {
    width: OVERLAY_BUTTON_SIZE,
    height: OVERLAY_BUTTON_SIZE,
    borderRadius: theme.borderRadius.full,
    alignItems: "center",
    justifyContent: "center",
  },
  actionButtonPrimary: { backgroundColor: theme.colors.accent },
  buttonDisabled: {
    opacity: 0.5,
  },
  loadingContainer: {
    width: OVERLAY_BUTTON_SIZE,
    height: OVERLAY_BUTTON_SIZE,
    alignItems: "center",
    justifyContent: "center",
  },
}));

const OVERLAY_ACCEPT_BUTTON_BG = { backgroundColor: "rgba(127, 127, 127, 0.12)" };
