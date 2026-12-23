import { useCallback, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { withUnistyles } from "react-native-unistyles";
import { AdaptiveModalSheet, type SheetHeader } from "@/components/adaptive-modal-sheet";
import { SettingsCard, SettingsDetailRow } from "@/components/settings";
import { mutedIconColorMapping } from "@/components/ui/icon-color";
import { isNativeEtAvailable } from "@/hosts/native-et";
import { ICON_SIZE } from "@/styles/theme";
import { getAddHostCapabilities } from "./capabilities";
import { ADD_HOST_METHOD_PRESENTATION } from "./method-presentation";
import { addHostMenuMethods, type AddHostMenu, type AddHostMethod } from "./model";

const METHOD_TEST_IDS: Record<AddHostMethod, string> = {
  direct: "add-host-method-direct",
  ssh: "add-host-method-remote-ssh",
  et: "add-host-method-remote-et",
  etTunnel: "add-host-method-et",
  scan: "add-host-method-scan-qr",
  link: "add-host-method-pair-link",
};

const METHOD_ICONS = {
  direct: withUnistyles(ADD_HOST_METHOD_PRESENTATION.direct.icon, mutedIconColorMapping),
  ssh: withUnistyles(ADD_HOST_METHOD_PRESENTATION.ssh.icon, mutedIconColorMapping),
  et: withUnistyles(ADD_HOST_METHOD_PRESENTATION.et.icon, mutedIconColorMapping),
  etTunnel: withUnistyles(ADD_HOST_METHOD_PRESENTATION.etTunnel.icon, mutedIconColorMapping),
  scan: withUnistyles(ADD_HOST_METHOD_PRESENTATION.scan.icon, mutedIconColorMapping),
  link: withUnistyles(ADD_HOST_METHOD_PRESENTATION.link.icon, mutedIconColorMapping),
};

// FORK(host-routes): the full list opens on these, with the rest behind "Enter connection details".
const PAIRING_METHODS: ReadonlySet<AddHostMethod> = new Set(["scan", "link"]);

export interface AddHostMethodModalProps {
  menu: AddHostMenu;
  /** The flow adds a route to a saved host. */
  forExistingHost?: boolean;
  visible: boolean;
  onClose: () => void;
  onChoose: (method: AddHostMethod) => void;
  /** Absent when the flow cannot save cluster access. */
  onSaveClusterAccess?: () => void;
}

function menuTitleKey(menu: AddHostMenu, details: boolean, forExistingHost: boolean): string {
  if (details) return "pairing.connectionMethods.manual.details";
  if (menu === "manual") return "pairing.connectionMethods.manual.title";
  return forExistingHost ? "settings.clientHosts.addRoute" : "pairing.connectionMethods.title";
}

export function AddHostMethodModal({
  menu,
  forExistingHost = false,
  visible,
  onClose,
  onChoose,
  onSaveClusterAccess,
}: AddHostMethodModalProps) {
  const { t } = useTranslation();
  const [details, setDetails] = useState(false);
  const showDetails = useCallback(() => setDetails(true), []);
  const hideDetails = useCallback(() => setDetails(false), []);
  const titleKey = menuTitleKey(menu, details, forExistingHost);
  const header = useMemo<SheetHeader>(
    () => ({ title: t(titleKey), ...(details ? { back: { onPress: hideDetails } } : {}) }),
    [details, hideDetails, t, titleKey],
  );
  const capabilities = getAddHostCapabilities();
  const available = addHostMenuMethods(menu, capabilities);
  const methods =
    menu === "manual"
      ? available
      : available.filter((method) => PAIRING_METHODS.has(method) !== details);
  const offersDetails = menu === "all" && !details;
  return (
    <AdaptiveModalSheet
      header={header}
      visible={visible}
      onClose={onClose}
      testID="add-host-method-modal"
    >
      <SettingsCard>
        {methods.map((method) => (
          <MethodRow key={method} method={method} onChoose={onChoose} />
        ))}
        {offersDetails ? (
          <SettingsDetailRow
            label={t("pairing.connectionMethods.manual.details")}
            leading={DETAILS_ICON}
            onPress={showDetails}
            testID="add-host-method-manual"
          />
        ) : null}
        {!offersDetails && capabilities.cluster && onSaveClusterAccess ? (
          <SettingsDetailRow
            label={t("rustHost.clusters.addCluster")}
            leading={DETAILS_ICON}
            onPress={onSaveClusterAccess}
            testID="add-host-method-save-cluster"
          />
        ) : null}
      </SettingsCard>
    </AdaptiveModalSheet>
  );
}

const DETAILS_ICON = <METHOD_ICONS.direct size={ICON_SIZE.md} />;

function methodDescriptionKey(method: AddHostMethod): string {
  if (method === "et" && isNativeEtAvailable()) return "pairing.remoteEt.native.description";
  return ADD_HOST_METHOD_PRESENTATION[method].descriptionKey;
}

function MethodRow({
  method,
  onChoose,
}: {
  method: AddHostMethod;
  onChoose: (method: AddHostMethod) => void;
}) {
  const { t } = useTranslation();
  const choose = useCallback(() => onChoose(method), [method, onChoose]);
  const { titleKey } = ADD_HOST_METHOD_PRESENTATION[method];
  const Icon = METHOD_ICONS[method];
  const leading = useMemo(() => <Icon size={ICON_SIZE.md} />, [Icon]);
  return (
    <SettingsDetailRow
      label={t(titleKey)}
      hint={t(methodDescriptionKey(method))}
      leading={leading}
      onPress={choose}
      testID={METHOD_TEST_IDS[method]}
    />
  );
}
