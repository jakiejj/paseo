import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import { openAddClusterSheet } from "@/clusters/cluster-form-request";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { ExpectedConnectionHostContext } from "@/runtime/host-runtime";
import { useStore } from "zustand";
import { AddHostMethodModal } from "./internal/add-host-method-modal";
import { AddHostModal } from "./internal/add-host-modal";
import { AddRemoteHostModal } from "./internal/add-remote-host-modal";
import { AddEtHostModal } from "./internal/add-et-host-modal";
import { PairLinkModal } from "./internal/pair-link-modal";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { PairScanContent } from "./internal/scan";
import { getHostRuntimeStore } from "@/runtime/host-runtime";
import { createAddHostFlow, type AddHostOptions, type AddHostSession } from "./internal/model";

const Context = createContext<ReturnType<typeof createAddHostFlow> | null>(null);

/** Owns the flow outside screen and appearance lifetimes. Callers own success navigation. */
export function AddHostProvider({ children }: { children: ReactNode }) {
  const [flow] = useState(() =>
    createAddHostFlow({
      beginLinkPairing: (expectedServerId) =>
        getHostRuntimeStore().beginLinkPairing(expectedServerId),
    }),
  );
  // A browser fragment navigation remounts the app, and an attempt must not outlive its sheet.
  useEffect(() => flow.dispose, [flow]);
  return <Context.Provider value={flow}>{children}</Context.Provider>;
}

export function AddHostFlowHost() {
  const flow = useContext(Context);
  if (!flow) throw new Error("AddHostFlowHost requires AddHostProvider");
  const session = useStore(flow.store, (state) => state.session);
  return session ? <AddHostSessionView key={session.id} session={session} /> : null;
}

export function useAddHost({
  method,
  onAdded,
  onDismiss,
}: Omit<AddHostOptions, "openedLink"> = {}) {
  const flow = useContext(Context);
  if (!flow) throw new Error("useAddHost requires AddHostProvider");
  return useCallback(
    () => flow.open({ method, onAdded, onDismiss }),
    [flow, method, onAdded, onDismiss],
  );
}

export function useOpenAddHost() {
  const flow = useContext(Context);
  if (!flow) throw new Error("useOpenAddHost requires AddHostProvider");
  return useCallback((options: AddHostOptions = {}) => flow.open(options), [flow]);
}

/** Opens Add host on the ET tunnel step with `address` filled in. */
export function useOpenEtHost() {
  const flow = useContext(Context);
  if (!flow) throw new Error("useOpenEtHost requires AddHostProvider");
  return useCallback(
    (address: string) => flow.open({ method: "etTunnel", etAddress: address }),
    [flow],
  );
}

function AddHostSessionView({ session }: { session: AddHostSession }) {
  const { t } = useTranslation();
  const step = useStore(session.step);
  const { method } = step;
  const saveClusterAccess = useCallback(() => {
    session.close();
    openAddClusterSheet();
  }, [session]);
  const direct = useCallback(() => session.choose("direct"), [session]);
  const ssh = useCallback(() => session.choose("ssh"), [session]);
  const et = useCallback(() => session.choose("et"), [session]);
  const etTunnel = useCallback(() => session.choose("etTunnel"), [session]);
  const link = useCallback(() => session.choose("link"), [session]);
  const scan = useCallback(() => session.choose("scan"), [session]);
  const scanned = useCallback((serverId: string) => session.complete({ serverId }), [session]);
  const header = useMemo(
    () => ({ title: t("pairing.scan.title"), back: { onPress: session.back } }),
    [t, session],
  );
  return (
    <ExpectedConnectionHostContext.Provider value={session.expectedServerId}>
      <AddHostMethodModal
        visible={method === null}
        forExistingHost={!!session.expectedServerId}
        onClose={session.close}
        onDirectConnection={direct}
        onRemoteSsh={ssh}
        onRemoteEt={et}
        onEtTunnel={etTunnel}
        onPasteLink={link}
        onScanQr={scan}
        onSaveClusterAccess={
          isRustDaemonAdapterBuild && !session.expectedServerId ? saveClusterAccess : undefined
        }
      />
      <AddHostModal
        visible={method === "direct"}
        onClose={session.close}
        onCancel={session.back}
        onSaved={session.complete}
        attempt={session.attempt}
      />
      {method === "ssh" || method === "et" ? (
        <AddRemoteHostModal
          key={method}
          method={method}
          onClose={session.close}
          onCancel={session.back}
          onSaved={session.complete}
        />
      ) : null}
      <AddEtHostModal
        visible={method === "etTunnel"}
        initialAddress={session.etAddress ?? undefined}
        pairing={session.etPairing ?? undefined}
        onClose={session.close}
        onCancel={session.back}
        onSaved={session.complete}
      />
      {step.method === "link" ? (
        <PairLinkModal pairLink={step.pairLink} onClose={session.close} onCancel={session.back} />
      ) : null}
      {method === "scan" ? (
        <AdaptiveModalSheet
          header={header}
          visible
          onClose={session.close}
          scrollable={false}
          snapPoints={SCAN_SNAP_POINTS}
          desktopHeight="85%"
        >
          <PairScanContent
            expectedServerId={session.expectedServerId}
            onConnected={scanned}
            onEtPairing={session.pairEt}
            onClose={session.back}
          />
        </AdaptiveModalSheet>
      ) : null}
    </ExpectedConnectionHostContext.Provider>
  );
}
const SCAN_SNAP_POINTS = ["90%"];
