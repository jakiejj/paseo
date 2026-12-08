import { LoadingSpinner } from "@/components/ui/loading-spinner";
import { useCallback, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Portal } from "@gorhom/portal";
import { KeyboardTranslateView, useKeyboardAnchor } from "@/keyboard/shift";
import {
  measureFloatingPanelPortalHost,
  useFloatingPanelPortalHostName,
} from "@/components/ui/floating-panel-portal";
import { Platform, View, Text, Pressable, useWindowDimensions, type ViewStyle } from "react-native";
import { StyleSheet, useUnistyles, withUnistyles } from "react-native-unistyles";
import X from "lucide-react-native/icons/x";
import ArrowUp from "lucide-react-native/icons/arrow-up";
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
  onAcceptAndSend: () => void;
  onRetry?: () => void;
  onDiscard?: () => void;
  errorText?: string;
  compact?: boolean;
  above?: boolean;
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
 * Recording controls float above the existing editor.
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
  onAcceptAndSend,
  onRetry,
  onDiscard,
  compact = false,
  above = true,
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
    <RecordingOverlayFrame above={above}>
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
        {status === "paused" || isFailed ? (
          <Text accessibilityRole="alert" style={overlayStyles.statusText}>
            {dictationStatusText(status, errorText, t)}
          </Text>
        ) : null}
      </View>
    </RecordingOverlayFrame>
  );
}

function RecordingOverlayFrame({ above, children }: { above: boolean; children: ReactNode }) {
  if (above && Platform.OS === "android") {
    return <AndroidRecordingOverlay>{children}</AndroidRecordingOverlay>;
  }
  return (
    <View style={[overlayStyles.frame, above && overlayStyles.above]} pointerEvents="box-none">
      {children}
    </View>
  );
}

// Android needs a portal for touches above the anchor's bounds.
function AndroidRecordingOverlay({ children }: { children: ReactNode }) {
  const anchorRef = useRef<View>(null);
  const hostName = useFloatingPanelPortalHostName();
  const { measureAtRest, translation } = useKeyboardAnchor();
  const { width, height } = useWindowDimensions();
  const [frame, setFrame] = useState<ViewStyle>();
  const measure = useCallback(async () => {
    const anchor = anchorRef.current;
    if (!anchor) return;
    const [rect, host] = await Promise.all([
      measureAtRest(anchor),
      measureFloatingPanelPortalHost(hostName),
    ]);
    if (anchorRef.current !== anchor || !rect || !host) return;
    setFrame({
      position: "absolute",
      left: rect.x - host.x,
      bottom: host.height + host.y - rect.y,
      width: rect.width,
    });
  }, [hostName, measureAtRest]);
  useLayoutEffect(() => {
    const request = requestAnimationFrame(() => void measure());
    return () => cancelAnimationFrame(request);
  }, [width, height, measure]);

  return (
    <>
      <View
        ref={anchorRef}
        collapsable={false}
        pointerEvents="none"
        onLayout={measure}
        style={[overlayStyles.frame, overlayStyles.above]}
      />
      {frame ? (
        <Portal hostName={hostName}>
          <KeyboardTranslateView
            {...translation}
            style={overlayStyles.portal}
            pointerEvents="box-none"
          >
            <View style={frame}>{children}</View>
          </KeyboardTranslateView>
        </Portal>
      ) : null}
    </>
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
  frame: { position: "absolute", left: 0, right: 0, bottom: 0, zIndex: 1 },
  above: { bottom: "100%" },
  portal: { position: "absolute", top: 0, bottom: 0, left: 0, right: 0 },
  container: {
    width: "100%",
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
