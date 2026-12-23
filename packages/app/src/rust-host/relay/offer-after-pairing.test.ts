import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { offerRelayAfterPairing } from "./offer-after-pairing";

const HOST = "hst_paired";
const state = vi.hoisted(() => ({
  permissions: undefined as string[] | undefined,
  features: { relay: true } as Record<string, boolean>,
  connections: [{ type: "directTcp" }] as { type: string }[],
  accept: true,
  alert: vi.fn(),
  client: null as unknown,
  addRelayRoute: vi.fn(async () => undefined),
}));
const confirmDialog = vi.hoisted(() => vi.fn());

vi.mock("react-native", () => ({ Alert: { alert: state.alert } }));
vi.mock("@/utils/confirm-dialog", () => ({ confirmDialog }));
vi.mock("@/i18n/i18next", () => ({
  i18n: { t: (key: string, values?: object) => `${key} ${JSON.stringify(values ?? {})}` },
}));
vi.mock("@/stores/session-store", () => ({
  useSessionStore: {
    getState: () => ({
      sessions: {
        [HOST]: { serverInfo: { permissions: state.permissions, features: state.features } },
      },
    }),
  },
}));
vi.mock("../client", () => ({
  getRustHostClient: (client: unknown) => client,
  hostHasRustFeature: (info: { features: Record<string, boolean> }, name: string) =>
    info.features[name] === true,
}));
vi.mock("@/runtime/host-runtime", () => ({
  getHostRuntimeStore: () => ({
    getClient: () => state.client,
    getHosts: () => [{ serverId: HOST, connections: state.connections }],
    addRelayRoute: state.addRelayRoute,
  }),
}));

function host(options: { enabled: boolean; connectsAfter?: number }) {
  let enabled = options.enabled;
  let polls = 0;
  const client = {
    getRelayStatus: vi.fn(async () => {
      polls += 1;
      const connected = enabled && polls > (options.connectsAfter ?? 0);
      return {
        enabled,
        endpoint: "relay.test:443",
        state: connected ? "connected" : "connecting",
      };
    }),
    setRelayEnabled: vi.fn(async (next: boolean) => {
      enabled = next;
    }),
    createRelayOffer: vi.fn(async () => ({ url: "paseo-rs://pair#offer=secret" })),
  };
  state.client = client;
  return client;
}

async function pair() {
  const done = offerRelayAfterPairing(HOST, "My Mac");
  await vi.runAllTimersAsync();
  await done;
}

beforeEach(() => {
  vi.useFakeTimers();
  confirmDialog.mockImplementation(async () => state.accept);
});
afterEach(() => {
  vi.useRealTimers();
  vi.clearAllMocks();
  Object.assign(state, {
    permissions: undefined,
    features: { relay: true },
    connections: [{ type: "directTcp" }],
    accept: true,
  });
});

it("turns the relay on, waits for it, then adds this phone's route", async () => {
  const client = host({ enabled: false, connectsAfter: 4 });
  await pair();
  expect(client.setRelayEnabled).toHaveBeenCalledWith(true);
  expect(state.addRelayRoute).toHaveBeenCalledWith(HOST, "paseo-rs://pair#offer=secret");
  expect(state.alert).not.toHaveBeenCalled();
});

it("changes nothing when declined", async () => {
  state.accept = false;
  const client = host({ enabled: false });
  await pair();
  expect(client.setRelayEnabled).not.toHaveBeenCalled();
  expect(client.createRelayOffer).not.toHaveBeenCalled();
});

it("adds the route without switching a relay that is already on", async () => {
  const client = host({ enabled: true });
  await pair();
  expect(client.setRelayEnabled).not.toHaveBeenCalled();
  expect(state.addRelayRoute).toHaveBeenCalledOnce();
});

it.each([
  ["may not manage access", { permissions: ["tunnel.manage"] }],
  ["may not manage tunnels", { permissions: ["access.manage"] }],
  ["pairs with a host without relay support", { features: {} }],
  ["already has a relay route", { connections: [{ type: "relay" }] }],
])("does not ask a phone that %s", async (_name, change) => {
  Object.assign(state, change);
  host({ enabled: false });
  await pair();
  expect(confirmDialog).not.toHaveBeenCalled();
});

it("says so when the host can't reach the relay, without minting an invitation", async () => {
  const client = host({ enabled: false, connectsAfter: Number.POSITIVE_INFINITY });
  await pair();
  expect(client.createRelayOffer).not.toHaveBeenCalled();
  expect(state.alert).toHaveBeenCalledOnce();
  expect(JSON.stringify(state.alert.mock.calls)).not.toContain("secret");
});
