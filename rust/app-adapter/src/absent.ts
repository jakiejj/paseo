// Old DaemonClient members for features the Rust daemon leaves out of v1 that
// the app calls without a feature gate (or reads on startup). They answer with
// an empty result, the same as a host that has nothing to show, so the screens
// that read them render instead of showing an error. Anything not listed here
// and not implemented by the adapter is installed by ./unsupported.

import type { OldDaemonClient } from "./old-client";
import { createOwned } from "./owned";

let nextId = 0;
function rid(requestId?: string): string {
  return requestId ?? `adapter-absent-${++nextId}`;
}
type AbsentTable = { [K in keyof OldDaemonClient]?: OldDaemonClient[K] };

const ABSENT: AbsentTable = {
  // The jj pane uses forge.status by workspace. Legacy Git queries have no cwd-based PR.
  checkoutPrStatus: async (cwd, requestId) => ({
    cwd,
    status: null,
    githubFeaturesEnabled: false,
    authState: "no_remote",
    forge: "github",
    error: null,
    requestId: rid(requestId),
  }),
  stashList: async (cwd, _options, requestId) => ({
    cwd,
    entries: [],
    error: null,
    requestId: rid(requestId),
  }),
  // Browser automation: the desktop app offers its browser to every host it connects to. The
  // Rust daemon has no browser tools, so the registration succeeds and no request ever comes.
  registerBrowserHost: () => {
    const owned = createOwned<{ requestId: string }>(() => undefined);
    owned.snapshot({ requestId: rid() });
    return owned.subscription as ReturnType<OldDaemonClient["registerBrowserHost"]>;
  },
  // Plugin client bundles: Rust plugins have no app UI in v1 (PLUGINS-SPEC.md).
  getPluginCatalog: async () => [],
};

/** Install the empty answers on `proto`, skipping members it already has. */
export function installAbsent(proto: object): void {
  for (const [name, value] of Object.entries(ABSENT)) {
    if (name in proto) continue;
    Object.defineProperty(proto, name, { value, writable: true, configurable: true });
  }
}
