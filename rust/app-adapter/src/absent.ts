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
const now = () => new Date().toISOString();
function legacyRequestId(legacy: unknown): string | undefined {
  if (typeof legacy === "string") return legacy;
  return (legacy as { requestId?: string } | undefined)?.requestId;
}

type AbsentTable = { [K in keyof OldDaemonClient]?: OldDaemonClient[K] };

const ABSENT: AbsentTable = {
  // Schedules and heartbeats.
  scheduleList: async (requestId) => ({ requestId: rid(requestId), schedules: [], error: null }),
  // Slash commands: the Rust daemon sends none.
  listCommands: async (
    input: string | { agentId: string; requestId?: string },
    legacy?: unknown,
  ) => ({
    agentId: typeof input === "string" ? input : input.agentId,
    commands: [],
    error: null,
    requestId: rid(typeof input === "string" ? legacyRequestId(legacy) : input.requestId),
  }),
  // Forge (PRs, checks): the Rust daemon has no forge, so a checkout reports none.
  checkoutPrStatus: async (cwd, requestId) => ({
    cwd,
    status: null,
    githubFeaturesEnabled: false,
    authState: "no_remote",
    forge: "github",
    error: null,
    requestId: rid(requestId),
  }),
  listCheckoutWorktrees: async () => [],
  stashList: async (cwd, _options, requestId) => ({
    cwd,
    entries: [],
    error: null,
    requestId: rid(requestId),
  }),
  // Provider option controls (thinking, effort, ...): none beyond model and mode.
  listProviderControls: async (draftConfig, options) => ({
    provider: draftConfig.provider,
    controls: [],
    options: {},
    error: null,
    fetchedAt: now(),
    requestId: rid(options?.requestId),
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
  // The pre-usage.list provider usage call; the app reads usage through listUsageReports.
  listProviderUsage: async (options) => ({
    requestId: rid(options?.requestId),
    fetchedAt: now(),
    providers: [],
  }),
};

export const ABSENT_MEMBERS = Object.keys(ABSENT);

/** Install the empty answers on `proto`, skipping members it already has. */
export function installAbsent(proto: object): void {
  for (const [name, value] of Object.entries(ABSENT)) {
    if (name in proto) continue;
    Object.defineProperty(proto, name, { value, writable: true, configurable: true });
  }
}
