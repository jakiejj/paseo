import { PressHighlight } from "@/components/ui/press-highlight";
import { useCallback, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import QrCode from "lucide-react-native/icons/qr-code";
import Link2 from "lucide-react-native/icons/link-2";
import ClipboardPaste from "lucide-react-native/icons/clipboard-paste";
import Terminal from "lucide-react-native/icons/terminal";
import Cable from "lucide-react-native/icons/cable";
import { AdaptiveModalSheet, type SheetHeader } from "@/components/adaptive-modal-sheet";
import { isFdroidBuild } from "@/constants/build-profile";
import { getIsElectron, getSupportsDesktopEt, isNative } from "@/constants/platform";
import { isEtTunnelSupported } from "@/rust-host/et/native";
import type { Theme } from "@/styles/theme";
import { isNativeEtAvailable } from "@/hosts/native-et";

const ThemedQrCode = withUnistyles(QrCode);
const ThemedLink2 = withUnistyles(Link2);
const ThemedClipboardPaste = withUnistyles(ClipboardPaste);
const ThemedTerminal = withUnistyles(Terminal);
const ThemedCable = withUnistyles(Cable);
const foregroundIconMapping = (theme: Theme) => ({ color: theme.colors.foreground });

const styles = StyleSheet.create((theme) => ({
  option: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[4],
    padding: theme.spacing[4],
    borderRadius: theme.borderRadius.xl,
    backgroundColor: theme.colors.surface2,
    borderWidth: 1,
    borderColor: theme.colors.border,
  },
  optionText: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
    fontWeight: theme.fontWeight.normal,
  },
  optionSubtext: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.base,
    marginTop: theme.spacing[1],
  },
  optionBody: {
    flex: 1,
  },
}));

export interface AddHostMethodModalProps {
  forExistingHost?: boolean;
  visible: boolean;
  onClose: () => void;
  onDirectConnection: () => void;
  onRemoteSsh: () => void;
  onRemoteEt: () => void;
  /** The Rust daemon over the native ET tunnel; shown only in builds that have it. */
  onEtTunnel?: () => void;
  onScanQr: () => void;
  onPasteLink: () => void;
  onSaveClusterAccess?: () => void;
}

export function AddHostMethodModal({
  forExistingHost,
  visible,
  onClose,
  onDirectConnection,
  onRemoteSsh,
  onRemoteEt,
  onEtTunnel,
  onScanQr,
  onPasteLink,
  onSaveClusterAccess,
}: AddHostMethodModalProps) {
  const { t } = useTranslation();
  const supportsEtTunnel = !!onEtTunnel && isEtTunnelSupported();
  const [manual, setManual] = useState(false);
  const backToMethods = useCallback(() => setManual(false), []);
  const showManual = useCallback(() => setManual(true), []);
  let titleKey:
    | "pairing.connectionMethods.title"
    | "pairing.connectionMethods.manual"
    | "settings.clientHosts.addRoute" = "pairing.connectionMethods.title";
  if (manual) titleKey = "pairing.connectionMethods.manual";
  else if (forExistingHost) titleKey = "settings.clientHosts.addRoute";
  const header = useMemo<SheetHeader>(
    () => ({
      title: t(titleKey),
      ...(manual ? { back: { onPress: backToMethods } } : {}),
    }),
    [backToMethods, manual, t, titleKey],
  );

  const handleDirect = useCallback(() => {
    onDirectConnection();
  }, [onDirectConnection]);

  const handleScan = useCallback(() => {
    onScanQr();
  }, [onScanQr]);

  const handleEtTunnel = useCallback(() => {
    onEtTunnel?.();
  }, [onEtTunnel]);

  const handlePaste = useCallback(() => {
    onPasteLink();
  }, [onPasteLink]);

  return (
    <AdaptiveModalSheet
      header={header}
      visible={visible}
      onClose={onClose}
      testID="add-host-method-modal"
    >
      {manual ? (
        <>
          <PressHighlight
            style={styles.option}
            onPress={handleDirect}
            accessibilityRole="button"
            accessibilityLabel={t("pairing.connectionMethods.direct.title")}
            testID="add-host-method-direct"
          >
            <ThemedLink2 size={18} uniProps={foregroundIconMapping} />
            <View style={styles.optionBody}>
              <Text style={styles.optionText}>{t("pairing.connectionMethods.direct.title")}</Text>
              <Text style={styles.optionSubtext}>
                {t("pairing.connectionMethods.direct.description")}
              </Text>
            </View>
          </PressHighlight>

          {getIsElectron() ? <RemoteHostMethodRow method="ssh" onPress={onRemoteSsh} /> : null}
          {!supportsEtTunnel && (getSupportsDesktopEt() || isNativeEtAvailable()) ? (
            <RemoteHostMethodRow method="et" onPress={onRemoteEt} />
          ) : null}

          {supportsEtTunnel ? (
            <PressHighlight
              style={styles.option}
              onPress={handleEtTunnel}
              accessibilityRole="button"
              accessibilityLabel={t("pairing.connectionMethods.et.title")}
              testID="add-host-method-et"
            >
              <ThemedCable size={18} uniProps={foregroundIconMapping} />
              <View style={styles.optionBody}>
                <Text style={styles.optionText}>{t("pairing.connectionMethods.et.title")}</Text>
                <Text style={styles.optionSubtext}>
                  {t("pairing.connectionMethods.et.description")}
                </Text>
              </View>
            </PressHighlight>
          ) : null}

          {onSaveClusterAccess ? (
            <PressHighlight
              style={styles.option}
              onPress={onSaveClusterAccess}
              accessibilityRole="button"
              testID="add-host-method-save-cluster"
            >
              <ThemedLink2 size={18} uniProps={foregroundIconMapping} />
              <View style={styles.optionBody}>
                <Text style={styles.optionText}>{t("rustHost.clusters.addCluster")}</Text>
              </View>
            </PressHighlight>
          ) : null}
        </>
      ) : (
        <>
          {isNative && !isFdroidBuild ? (
            <PressHighlight
              style={styles.option}
              onPress={handleScan}
              accessibilityRole="button"
              accessibilityLabel={t("pairing.connectionMethods.scanQr.title")}
            >
              <ThemedQrCode size={18} uniProps={foregroundIconMapping} />
              <View style={styles.optionBody}>
                <Text style={styles.optionText}>{t("pairing.connectionMethods.scanQr.title")}</Text>
                <Text style={styles.optionSubtext}>
                  {t("pairing.connectionMethods.scanQr.description")}
                </Text>
              </View>
            </PressHighlight>
          ) : null}

          <PressHighlight
            style={styles.option}
            onPress={handlePaste}
            accessibilityRole="button"
            accessibilityLabel={t("pairing.connectionMethods.pasteLink.title")}
            testID="add-host-method-pair-link"
          >
            <ThemedClipboardPaste size={18} uniProps={foregroundIconMapping} />
            <View style={styles.optionBody}>
              <Text style={styles.optionText}>
                {t("pairing.connectionMethods.pasteLink.title")}
              </Text>
              <Text style={styles.optionSubtext}>
                {t("pairing.connectionMethods.pasteLink.description")}
              </Text>
            </View>
          </PressHighlight>
          <PressHighlight
            style={styles.option}
            onPress={showManual}
            accessibilityRole="button"
            testID="add-host-method-manual"
          >
            <ThemedLink2 size={18} uniProps={foregroundIconMapping} />
            <Text style={styles.optionText}>{t("pairing.connectionMethods.manual")}</Text>
          </PressHighlight>
        </>
      )}
    </AdaptiveModalSheet>
  );
}

function RemoteHostMethodRow({ method, onPress }: { method: "ssh" | "et"; onPress: () => void }) {
  const { t } = useTranslation();
  const translation =
    method === "et" ? "pairing.connectionMethods.remoteEt" : "pairing.connectionMethods.remoteSsh";
  const title = t(`${translation}.title`);
  return (
    <PressHighlight
      style={styles.option}
      onPress={onPress}
      accessibilityRole="button"
      accessibilityLabel={title}
      testID={`add-host-method-remote-${method}`}
    >
      <ThemedTerminal size={18} uniProps={foregroundIconMapping} />
      <View style={styles.optionBody}>
        <Text style={styles.optionText}>{title}</Text>
        <Text style={styles.optionSubtext}>
          {method === "et" && isNativeEtAvailable()
            ? t("pairing.remoteEt.native.description")
            : t(`${translation}.description`)}
        </Text>
      </View>
    </PressHighlight>
  );
}
