import { describe, expect, it } from "vitest";
import {
  CLUSTER_RETRY_MS,
  ClusterConnector,
  type ClusterConnectorDeps,
  ClusterTokenMissingError,
  ClusterUnreachableError,
  dialInOrder,
  type EntryHostState,
} from "./connector";
import type { Cluster, EntryAddress } from "./model";

const a = { endpoint: "a.lan:7767", useTls: false };
const b = { endpoint: "b.lan:7767", useTls: false };
const c = { endpoint: "c.example:443", useTls: true };

function cluster(overrides: Partial<Cluster> = {}): Cluster {
  return {
    id: "c_1",
    name: "Home",
    addresses: [a, b, c],
    entryHostId: null,
    createdAt: "t",
    updatedAt: "t",
    ...overrides,
  };
}

/** Hosts by endpoint; an endpoint missing from the map does not answer. */
function harness(input: { up: Record<string, string>; states?: Record<string, EntryHostState> }) {
  const dialed: string[] = [];
  const forgotten: string[] = [];
  const recorded: string[] = [];
  let now = 1_000_000;
  const deps: ClusterConnectorDeps = {
    probe: async (probeInput) => {
      const { address, token } = probeInput;
      // No label: the entry host keeps its own name, like the members routed through it.
      expect(Object.keys(probeInput).sort()).toEqual(["address", "token"]);
      dialed.push(address.endpoint);
      expect(token).toBe("psk_x");
      const hostId = input.up[address.endpoint];
      if (!hostId) throw new Error(`connect ${address.endpoint} refused`);
      return { hostId };
    },
    forgetHost: async (hostId) => {
      forgotten.push(hostId);
    },
    recordEntryHost: ({ hostId }) => {
      recorded.push(hostId);
    },
    getToken: async () => "psk_x",
    entryHostState: (hostId) => input.states?.[hostId] ?? "missing",
    now: () => now,
  };
  return {
    connector: new ClusterConnector(deps),
    deps,
    dialed,
    forgotten,
    recorded,
    advance: (ms: number) => {
      now += ms;
    },
  };
}

describe("dialInOrder", () => {
  it("returns the first address that answers and does not dial the rest", async () => {
    const dialed: EntryAddress[] = [];
    const result = await dialInOrder({
      addresses: [a, b, c],
      dial: async (address) => {
        dialed.push(address);
        if (address === a) throw new Error("down");
        return address.endpoint;
      },
    });
    expect(result).toEqual({ address: b, result: "b.lan:7767" });
    expect(dialed).toEqual([a, b]);
  });

  it("reports every failed attempt when none answers", async () => {
    const error = await dialInOrder({
      addresses: [a, b],
      dial: async (address) => {
        throw new Error(`down ${address.endpoint}`);
      },
    }).catch((caught: unknown) => caught);
    expect(error).toBeInstanceOf(ClusterUnreachableError);
    if (!(error instanceof ClusterUnreachableError)) return;
    expect(error.attempts.map((attempt) => attempt.address)).toEqual([a, b]);
  });
});

describe("ClusterConnector", () => {
  it("fails over to the next address and moves the entry host", async () => {
    const h = harness({ up: { "b.lan:7767": "h_b" } });
    const hostId = await h.connector.connect(cluster({ entryHostId: "h_a" }));
    expect(hostId).toBe("h_b");
    expect(h.dialed).toEqual(["a.lan:7767", "b.lan:7767"]);
    expect(h.forgotten).toEqual(["h_a"]);
    expect(h.recorded).toEqual(["h_b"]);
  });

  it("keeps the entry host when the first address answers as the same host", async () => {
    const h = harness({ up: { "a.lan:7767": "h_a" } });
    await h.connector.connect(cluster({ entryHostId: "h_a" }));
    expect(h.forgotten).toEqual([]);
    expect(h.dialed).toEqual(["a.lan:7767"]);
  });

  it("rejects when no address answers and leaves the entry host alone", async () => {
    const h = harness({ up: {} });
    await expect(h.connector.connect(cluster({ entryHostId: "h_a" }))).rejects.toBeInstanceOf(
      ClusterUnreachableError,
    );
    expect(h.dialed).toEqual(["a.lan:7767", "b.lan:7767", "c.example:443"]);
    expect(h.forgotten).toEqual([]);
    expect(h.recorded).toEqual([]);
  });

  it("rejects without dialing when the cluster has no token", async () => {
    const h = harness({ up: { "a.lan:7767": "h_a" } });
    h.deps.getToken = async () => null;
    await expect(h.connector.connect(cluster())).rejects.toBeInstanceOf(ClusterTokenMissingError);
    expect(h.dialed).toEqual([]);
  });

  it("shares one walk between concurrent connects", async () => {
    const h = harness({ up: { "a.lan:7767": "h_a" } });
    const target = cluster();
    await Promise.all([h.connector.connect(target), h.connector.connect(target)]);
    expect(h.dialed).toEqual(["a.lan:7767"]);
  });

  it("walks only clusters whose entry host is down or unknown, at most once per retry window", async () => {
    const h = harness({
      up: { "a.lan:7767": "h_a" },
      states: { h_online: "online", h_pending: "pending", h_down: "down" },
    });
    const clusters = [
      cluster({ id: "c_online", entryHostId: "h_online" }),
      cluster({ id: "c_pending", entryHostId: "h_pending" }),
      cluster({ id: "c_down", entryHostId: "h_down", addresses: [b, a] }),
    ];

    h.connector.reconcile(clusters);
    await Promise.resolve();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(h.dialed).toEqual(["b.lan:7767", "a.lan:7767"]);

    h.connector.reconcile(clusters);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(h.dialed).toHaveLength(2);

    h.advance(CLUSTER_RETRY_MS);
    h.connector.reconcile(clusters);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(h.dialed).toEqual(["b.lan:7767", "a.lan:7767", "b.lan:7767", "a.lan:7767"]);
  });
});
