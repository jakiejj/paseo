import { appendDictationTranscript } from "@/dictation/draft";
import { LoadingSpinner } from "@/components/ui/loading-spinner";
import { useCallback, useMemo, useRef } from "react";
import { View, Text, Pressable, ScrollView } from "react-native";
import { StyleSheet, useUnistyles, withUnistyles } from "react-native-unistyles";
import { X, ArrowUp, RefreshCcw, Mic, Pencil } from "lucide-react-native";
import { useTranslation } from "react-i18next";
import { VolumeMeter } from "./volume-meter";
import type { DictationStatus } from "@/hooks/use-dictation";

interface DictationOverlayProps {
  volume: number;
  duration: number;
  transcript?: string;
  isRecording: boolean;
  isProcessing: boolean;
  status: DictationStatus;
  onCancel: () => void;
  onAccept: () => void;
  onAcceptAndSend: () => void;
  onRetry?: () => void;
  onDiscard?: () => void;
  errorText?: string;
  draft?: string;
  compact?: boolean;
}

function formatDuration(seconds: number): string {
  const mins = Math.floor(seconds / 60);
  const secs = seconds % 60;
  return `${mins.toString().padStart(2, "0")}:${secs.toString().padStart(2, "0")}`;
}

function optionalCompactStyle<T>(compact: boolean, style: T): T | null {
  return compact ? style : null;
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
 * Replaces the editor visually while leaving its draft intact.
 */
export function DictationOverlay({
  volume,
  duration,
  transcript,
  draft = "",
  isRecording,
  isProcessing,
  status,
  errorText,
  onCancel,
  onAccept,
  onAcceptAndSend,
  onRetry,
  onDiscard,
  compact = false,
}: DictationOverlayProps) {
  const { theme } = useUnistyles();
  const { t } = useTranslation();
  const isFailed = status === "failed";
  const showActiveState = isRecording || isProcessing || isFailed;
  const actionsDisabled = isProcessing;
  const handleCancel = isFailed && onDiscard ? onDiscard : onCancel;
  const overlayCancelButtonStyle = useMemo(
    () => [
      overlayStyles.cancelButton,
      optionalCompactStyle(compact, overlayStyles.compactButton),
      actionsDisabled && !isFailed && overlayStyles.buttonDisabled,
    ],
    [actionsDisabled, compact, isFailed],
  );
  const overlayRetryButtonStyle = [overlayStyles.actionButton, overlayStyles.actionButtonPrimary];
  const overlayConfirmButtonStyle = overlayRetryButtonStyle;

  if (!showActiveState) {
    return null;
  }

  return (
    <View
      style={[overlayStyles.container, compact && overlayStyles.compactContainer]}
      testID="dictation-editor-overlay"
    >
      <View style={[overlayStyles.toolbar, compact && overlayStyles.compactToolbar]}>
        <View pointerEvents="none" style={overlayStyles.recordingTint} />
        <Pressable
          onPress={handleCancel}
          disabled={actionsDisabled && !isFailed}
          accessibilityRole="button"
          accessibilityLabel={t("message.dictation.cancel")}
          style={overlayCancelButtonStyle}
        >
          <X size={theme.iconSize.lg} color={theme.colors.foreground} strokeWidth={2.5} />
        </Pressable>

        <View style={overlayStyles.meterRow}>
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

        <View
          style={[
            overlayStyles.actionButtonsContainer,
            optionalCompactStyle(compact, overlayStyles.compactActionButtonsContainer),
          ]}
        >
          {actionsDisabled ? (
            <View
              style={[
                overlayStyles.loadingContainer,
                optionalCompactStyle(compact, overlayStyles.compactButton),
              ]}
            >
              <LoadingSpinner size="small" color={theme.colors.foreground} />
            </View>
          ) : null}
          {!actionsDisabled && isFailed ? (
            <Pressable
              onPress={onRetry}
              accessibilityRole="button"
              accessibilityLabel={t("message.dictation.retry")}
              style={[
                overlayRetryButtonStyle,
                optionalCompactStyle(compact, overlayStyles.compactButton),
              ]}
            >
              <RefreshCcw
                size={theme.iconSize.lg}
                color={theme.colors.accentForeground}
                strokeWidth={2.5}
              />
            </Pressable>
          ) : null}
          {!actionsDisabled && !isFailed ? (
            <>
              <Pressable
                onPress={onAccept}
                accessibilityRole="button"
                accessibilityLabel={t("message.dictation.insert")}
                style={[
                  overlayStyles.actionButton,
                  optionalCompactStyle(compact, overlayStyles.compactButton),
                  OVERLAY_ACCEPT_BUTTON_BG,
                ]}
              >
                <Pencil
                  size={theme.iconSize.lg}
                  color={theme.colors.foreground}
                  strokeWidth={2.5}
                />
              </Pressable>
              <Pressable
                onPress={onAcceptAndSend}
                accessibilityRole="button"
                accessibilityLabel={t("message.dictation.insertAndSend")}
                style={[
                  overlayConfirmButtonStyle,
                  optionalCompactStyle(compact, overlayStyles.compactButton),
                ]}
              >
                <ArrowUp
                  size={theme.iconSize.lg}
                  color={theme.colors.accentForeground}
                  strokeWidth={2.5}
                />
              </Pressable>
            </>
          ) : null}
        </View>
      </View>
      <DictationEditorPreview
        draft={draft}
        transcript={transcript}
        status={status}
        errorText={errorText}
        isProcessing={isProcessing}
      />
    </View>
  );
}

function DictationEditorPreview({
  draft,
  transcript,
  status,
  errorText,
  isProcessing,
}: Pick<DictationOverlayProps, "transcript" | "status" | "isProcessing"> & {
  draft: string;
  errorText?: string;
}) {
  const { t } = useTranslation();
  const previewRef = useRef<ScrollView>(null);
  const scrollPreviewToEnd = useCallback(
    () => previewRef.current?.scrollToEnd({ animated: false }),
    [],
  );
  const preview = status === "failed" || status === "paused" ? undefined : transcript;
  const editorText = appendDictationTranscript(draft, preview ?? "");
  const previewText =
    editorText ||
    (isProcessing
      ? t("common.loading")
      : t("message.dictation.listening", { defaultValue: "Listening…" }));
  return (
    <ScrollView
      ref={previewRef}
      style={overlayStyles.previewViewport}
      contentContainerStyle={overlayStyles.previewContent}
      keyboardShouldPersistTaps="handled"
      onContentSizeChange={scrollPreviewToEnd}
    >
      <Text
        testID={preview ? "dictation-transcript-preview" : undefined}
        style={[overlayStyles.previewText, !editorText && overlayStyles.placeholder]}
      >
        {dictationEditorText(status, errorText, previewText, t)}
      </Text>
    </ScrollView>
  );
}

function dictationEditorText(
  status: DictationStatus,
  errorText: string | undefined,
  preview: string,
  t: ReturnType<typeof useTranslation>["t"],
): string {
  if (status === "paused") return t("message.dictation.paused");
  if (status === "failed") {
    return errorText
      ? t("message.dictation.failed", { error: errorText })
      : t("message.dictation.failedRetry");
  }
  return preview;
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
export const DICTATION_EDITOR_MIN_HEIGHT = 112;
export const COMPACT_DICTATION_EDITOR_MIN_HEIGHT = 86;

const overlayStyles = StyleSheet.create((theme) => ({
  container: {
    width: "100%",
    height: "100%",
    backgroundColor: theme.colors.surface0,
    borderRadius: theme.borderRadius["2xl"],
    overflow: "hidden",
  },
  compactContainer: {
    borderRadius: theme.borderRadius.md,
  },
  toolbar: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: theme.spacing[2],
    paddingVertical: theme.spacing[1],
  },
  compactToolbar: {
    paddingVertical: 0,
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
  cancelButton: {
    width: OVERLAY_BUTTON_SIZE,
    height: OVERLAY_BUTTON_SIZE,
    borderRadius: theme.borderRadius.full,
    backgroundColor: "rgba(0, 0, 0, 0.15)",
    alignItems: "center",
    justifyContent: "center",
  },
  compactButton: {
    width: 30,
    height: 30,
  },
  previewViewport: { flex: 1 },
  previewContent: {
    paddingHorizontal: theme.spacing[3],
    paddingVertical: theme.spacing[2],
  },
  previewText: {
    flexShrink: 0,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.content,
    lineHeight: Math.ceil(theme.fontSize.content * 1.4),
  },
  placeholder: {
    color: theme.colors.foregroundMuted,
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
  actionButtonsContainer: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  compactActionButtonsContainer: {
    gap: theme.spacing[1],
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
