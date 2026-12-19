import { TOOLBAR_DISC_SIZE } from "@/components/ui/control-geometry";
import { LoadingSpinner } from "@/components/ui/loading-spinner";
import { View, Text, Pressable, type GestureResponderEvent } from "react-native";
import { useId } from "react";
import Svg, { Defs, LinearGradient, Rect, Stop } from "react-native-svg";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import X from "lucide-react-native/icons/x";
import RefreshCcw from "lucide-react-native/icons/refresh-ccw";
import Mic from "lucide-react-native/icons/mic";
import ArrowUp from "lucide-react-native/icons/arrow-up";
import Pencil from "lucide-react-native/icons/pencil";
import { useTranslation } from "react-i18next";
import { baseColors } from "@/styles/theme";
import { VolumeMeter } from "./volume-meter";
import { awaitsDictationDecision, type DictationStatus } from "@/hooks/use-dictation";
import type { DictationEmptyReason } from "@/dictation/result";

interface DictationControlsProps {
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

const EMPTY_REASON_MESSAGE_KEYS = {
  "no-audio": "message.dictation.empty.noAudio",
  "no-transcript": "message.dictation.empty.noTranscript",
} as const satisfies Record<DictationEmptyReason, string>;

function formatDuration(seconds: number): string {
  const mins = Math.floor(seconds / 60);
  const secs = seconds % 60;
  return `${mins.toString().padStart(2, "0")}:${secs.toString().padStart(2, "0")}`;
}

const DictationMicIcon = withUnistyles(Mic, (theme) => ({
  size: theme.iconSize.md,
  color: theme.colors.foreground,
}));

const DictationSendIcon = withUnistyles(ArrowUp, (theme) => ({
  size: theme.iconSize.md,
  color: theme.colors.accentForeground,
}));

const CancelIcon = withUnistyles(X, (theme) => ({
  size: theme.iconSize.lg,
  color: theme.colors.destructiveForeground,
}));
const RetryIcon = withUnistyles(RefreshCcw, (theme) => ({
  size: theme.iconSize.lg,
  color: theme.colors.accentForeground,
}));
const InsertIcon = withUnistyles(Pencil, (theme) => ({
  size: theme.iconSize.lg,
  color: baseColors.blue[950],
}));

/**
 * The mic that starts dictation. While recording it turns into the send arrow, as the composer's
 * does: insert the transcription and send.
 */
export function DictationMicButton({
  onPress,
  disabled,
  isDictating = false,
}: {
  onPress: (event: GestureResponderEvent) => void;
  disabled: boolean;
  isDictating?: boolean;
}) {
  const { t } = useTranslation();
  return (
    <Pressable
      onPress={onPress}
      disabled={disabled}
      accessibilityRole="button"
      accessibilityLabel={
        isDictating ? t("message.dictation.insertAndSend") : t("message.dictation.start")
      }
      focusable={false}
      style={[
        styles.micButton,
        isDictating && styles.sendButton,
        disabled && styles.buttonDisabled,
      ]}
    >
      {isDictating ? <DictationSendIcon strokeWidth={2.5} /> : <DictationMicIcon />}
    </Pressable>
  );
}

/** Recording controls occupy the composer toolbar's existing control rail. */
export function DictationControls({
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
}: DictationControlsProps) {
  const { t } = useTranslation();
  const isEmpty = status.kind === "empty";
  // An empty result is a finished attempt the user has to acknowledge, like a failure.
  const isFailed = awaitsDictationDecision(status);
  const canRetry = !isEmpty || status.reason !== "no-audio";
  const showActiveState = isRecording || isProcessing || isFailed;
  const actionsDisabled = isProcessing;
  const canAccept = !actionsDisabled && !isFailed;
  const handleCancel = isFailed && onDiscard ? onDiscard : onCancel;
  if (!showActiveState) {
    return null;
  }

  return (
    <View style={recordingStyles.toolbar} testID="dictation-recording-controls">
      <DictationGradientBackground />
      <Pressable
        onPress={handleCancel}
        disabled={actionsDisabled && !isFailed}
        accessibilityRole="button"
        accessibilityLabel={t("message.dictation.cancel")}
        style={[
          recordingStyles.actionButton,
          recordingStyles.cancelButton,
          actionsDisabled && recordingStyles.buttonDisabled,
        ]}
      >
        <CancelIcon strokeWidth={2.5} />
      </Pressable>

      {status.kind === "paused" || isFailed ? (
        <Text accessibilityRole="alert" numberOfLines={2} style={recordingStyles.statusText}>
          {dictationStatusText(status, errorText, t)}
        </Text>
      ) : (
        <View style={recordingStyles.meterRow} pointerEvents="none">
          <VolumeMeter
            volume={volume}
            isMuted={false}
            isSpeaking={false}
            orientation="horizontal"
            variant="compact"
            color={baseColors.blue[950]}
          />
          <Text style={recordingStyles.timerText}>{formatDuration(duration)}</Text>
        </View>
      )}

      {actionsDisabled ? (
        <View style={recordingStyles.loadingContainer}>
          <LoadingSpinner size="small" color={baseColors.blue[950]} />
        </View>
      ) : null}
      {!actionsDisabled && isFailed && canRetry ? (
        <Pressable
          onPress={onRetry}
          accessibilityRole="button"
          accessibilityLabel={t("message.dictation.retry")}
          style={[recordingStyles.actionButton, recordingStyles.actionButtonPrimary]}
        >
          <RetryIcon strokeWidth={2.5} />
        </Pressable>
      ) : null}
      {canAccept ? (
        <Pressable
          onPress={onAccept}
          accessibilityRole="button"
          accessibilityLabel={t("message.dictation.insert")}
          style={[recordingStyles.actionButton, INSERT_BUTTON_BG]}
        >
          <InsertIcon strokeWidth={2.5} />
        </Pressable>
      ) : null}
    </View>
  );
}

function DictationGradientBackground() {
  const gradientId = `dictation-gradient-${useId().replace(/[^a-zA-Z0-9_-]/g, "")}`;
  return (
    <View pointerEvents="none" style={recordingStyles.gradientBackground}>
      <Svg width="100%" height="100%" preserveAspectRatio="none">
        <Defs>
          <LinearGradient id={gradientId} x1="0%" y1="0%" x2="100%" y2="0%">
            <Stop offset="0%" stopColor={baseColors.blue[100]} />
            <Stop offset="50%" stopColor={baseColors.blue[300]} />
            <Stop offset="100%" stopColor={baseColors.blue[100]} />
          </LinearGradient>
        </Defs>
        <Rect x="0" y="0" width="100%" height="100%" fill={`url(#${gradientId})`} />
      </Svg>
    </View>
  );
}

function dictationStatusText(
  status: DictationStatus,
  errorText: string | undefined,
  t: ReturnType<typeof useTranslation>["t"],
): string {
  if (status.kind === "paused") return t("message.dictation.paused");
  if (status.kind === "empty") return t(EMPTY_REASON_MESSAGE_KEYS[status.reason]);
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
    borderColor: theme.colors.borderAccent,
    backgroundColor: theme.colors.surface0,
  },
  sendButton: {
    borderColor: theme.colors.accent,
    backgroundColor: theme.colors.accent,
  },
  buttonDisabled: {
    opacity: 0.4,
  },
}));

const recordingStyles = StyleSheet.create((theme) => ({
  toolbar: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    height: TOOLBAR_DISC_SIZE,
    marginRight: theme.spacing[1],
    borderRadius: theme.borderRadius.full,
    backgroundColor: baseColors.blue[300],
  },
  gradientBackground: {
    position: "absolute",
    top: 0,
    right: 0,
    bottom: 0,
    left: 0,
    borderRadius: theme.borderRadius.full,
    overflow: "hidden",
  },
  cancelButton: { backgroundColor: theme.colors.destructive },
  statusText: {
    flex: 1,
    color: baseColors.blue[950],
    textAlign: "center",
    paddingHorizontal: theme.spacing[2],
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
    color: baseColors.blue[950],
    fontWeight: theme.fontWeight.semibold,
    fontVariant: ["tabular-nums"],
  },
  actionButton: {
    width: TOOLBAR_DISC_SIZE,
    height: TOOLBAR_DISC_SIZE,
    borderRadius: theme.borderRadius.full,
    alignItems: "center",
    justifyContent: "center",
  },
  actionButtonPrimary: { backgroundColor: theme.colors.accent },
  buttonDisabled: {
    opacity: 0.5,
  },
  loadingContainer: {
    width: TOOLBAR_DISC_SIZE,
    height: TOOLBAR_DISC_SIZE,
    alignItems: "center",
    justifyContent: "center",
  },
}));

const INSERT_BUTTON_BG = { backgroundColor: "rgba(127, 127, 127, 0.12)" };
