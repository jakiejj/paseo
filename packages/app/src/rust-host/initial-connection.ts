import { getDesktopHost, type DesktopHostBridge } from "@/desktop/host";
import { isRustDaemonAdapterBuild } from "./adapter-build";
import { normalizeDirectEndpoint, type HostConnection } from "@/types/host-connection";

// FORK(rs): the Rust desktop manager still publishes its TCP listen address. Main
// checks the running daemon's endpoint and supplies its current token on each dial.
export function rustDesktopClientConfig(
  connection: HostConnection,
  rustAdapter = isRustDaemonAdapterBuild,
  invoke: DesktopHostBridge["invoke"] = getDesktopHost()?.invoke,
): { localCredential?: () => Promise<string | undefined> } {
  if (!rustAdapter || !invoke || connection.type !== "directTcp") return {};
  return {
    localCredential: async () => {
      const token = await invoke("desktop_local_credential", { listen: connection.endpoint });
      return typeof token === "string" ? token : undefined;
    },
  };
}

interface PageLocation {
  protocol: string;
  hostname: string;
  port: string;
}

export function pageDaemonDialEndpoint(
  endpoint: string,
  useTls: boolean,
  page: ReturnType<typeof pageDaemonConnectionHint>,
): string {
  // Saved loopback routes use localhost as their identity. Cookies use the page's actual host.
  return page && page.useTls === useTls && normalizeDirectEndpoint(page.listen) === endpoint
    ? page.listen
    : endpoint;
}

/**
 * The daemon a Rust-adapter web bundle connects to first: the one that served the page. The Rust
 * daemon serves the bundle from `web_root` on its own port, while EXPO_PUBLIC_LOCAL_DAEMON was
 * baked in at build time. Electron and dev bundles (served by Metro) keep their own defaults.
 */
export function pageDaemonConnectionHint(input: {
  isRustAdapter: boolean;
  isWeb: boolean;
  isElectron: boolean;
  isDev: boolean;
  location: PageLocation | null;
}): { listen: string; useTls: boolean } | null {
  const { location } = input;
  if (!input.isRustAdapter || !input.isWeb || input.isElectron || input.isDev || !location) {
    return null;
  }
  const useTls = location.protocol === "https:";
  if (!useTls && location.protocol !== "http:") {
    return null;
  }
  if (!location.hostname) {
    return null;
  }
  // Loopback DNS names can resolve to the same daemon, but browser cookies are
  // scoped to the exact host used for sign-in. Keep the websocket on this page's host.
  const port = location.port || (useTls ? "443" : "80");
  return { listen: `${location.hostname}:${port}`, useTls };
}
