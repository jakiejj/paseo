import { isFdroidBuild } from "@/constants/build-profile";
import { getSupportsDesktopEt, isNative } from "@/constants/platform";
import { isElectronRuntime } from "@/desktop/host";
import { isNativeEtAvailable } from "@/hosts/native-et";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { isEtTunnelSupported } from "@/rust-host/et/native";
import type { AddHostCapabilities } from "./model";

/** What this build of the app can add a host with. F-Droid builds ship without the QR scanner. */
export function getAddHostCapabilities(): AddHostCapabilities {
  const etTunnel = isEtTunnelSupported();
  return {
    scan: isNative && !isFdroidBuild,
    ssh: isElectronRuntime(),
    // FORK(host-routes)
    et: !etTunnel && (getSupportsDesktopEt() || isNativeEtAvailable()),
    etTunnel,
    cluster: isRustDaemonAdapterBuild,
  };
}
