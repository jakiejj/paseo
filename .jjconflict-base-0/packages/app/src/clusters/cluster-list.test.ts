import { describe, expect, it } from "vitest";
import { ClusterList } from "./cluster-list";
import { parseEntryAddress, parseEntryAddressLines } from "./model";
import {
  CLUSTER_LIST_STORAGE_KEY,
  type ClusterStorage,
  clusterTokenStorageKey,
  loadClusters,
} from "./persistence";
import { moveOnRead } from "./secret-storage";

class MemoryStorage implements ClusterStorage {
  readonly items = new Map<string, string>();

  async getItem(key: string): Promise<string | null> {
    return this.items.get(key) ?? null;
  }

  async setItem(key: string, value: string): Promise<void> {
    this.items.set(key, value);
  }

  async removeItem(key: string): Promise<void> {
    this.items.delete(key);
  }
}

function createList(storage: { list: MemoryStorage; tokens: MemoryStorage }) {
  let next = 0;
  return new ClusterList({
    backends: storage,
    createId: () => `c_${++next}`,
    now: () => "2026-11-30T00:00:00.000Z",
  });
}

const laptop = { endpoint: "laptop.lan:7767", useTls: false };
const server = { endpoint: "server.example:443", useTls: true };

describe("ClusterList persistence", () => {
  it("survives a restart with addresses in order and the token kept apart", async () => {
    const storage = { list: new MemoryStorage(), tokens: new MemoryStorage() };
    const first = createList(storage);
    await first.hydrate();
    const added = await first.add({ name: "Home", addresses: [laptop, server], token: "psk_a" });

    expect(storage.list.items.get(CLUSTER_LIST_STORAGE_KEY)).not.toContain("psk_a");
    expect(storage.tokens.items.get(clusterTokenStorageKey(added.id))).toBe("psk_a");

    const second = createList(storage);
    await second.hydrate();
    expect(second.getState()).toEqual({
      status: "ready",
      clusters: [
        {
          id: added.id,
          name: "Home",
          addresses: [laptop, server],
          entryHostId: null,
          createdAt: "2026-11-30T00:00:00.000Z",
          updatedAt: "2026-11-30T00:00:00.000Z",
        },
      ],
    });
    expect(await second.getToken(added.id)).toBe("psk_a");
  });

  it("keeps the stored token when an edit passes none, and replaces it when one is given", async () => {
    const storage = { list: new MemoryStorage(), tokens: new MemoryStorage() };
    const list = createList(storage);
    const added = await list.add({ name: "Home", addresses: [laptop], token: "psk_a" });

    await list.update({ id: added.id, name: "House", addresses: [server, laptop], token: null });
    expect(await list.getToken(added.id)).toBe("psk_a");
    expect(list.getCluster(added.id)?.addresses).toEqual([server, laptop]);

    await list.update({ id: added.id, name: "House", addresses: [server], token: "psk_b" });
    expect(await list.getToken(added.id)).toBe("psk_b");

    const reloaded = createList(storage);
    await reloaded.hydrate();
    expect(reloaded.getCluster(added.id)?.name).toBe("House");
  });

  it("removes the cluster and its token", async () => {
    const storage = { list: new MemoryStorage(), tokens: new MemoryStorage() };
    const list = createList(storage);
    const home = await list.add({ name: "Home", addresses: [laptop], token: "psk_a" });
    const work = await list.add({ name: "Work", addresses: [server], token: "psk_b" });

    await list.remove(home.id);

    expect(storage.tokens.items.has(clusterTokenStorageKey(home.id))).toBe(false);
    expect(await loadClusters(storage.list)).toEqual([work]);
  });

  it("records the entry host it answered on", async () => {
    const storage = { list: new MemoryStorage(), tokens: new MemoryStorage() };
    const list = createList(storage);
    const home = await list.add({ name: "Home", addresses: [laptop], token: "psk_a" });

    await list.recordEntryHost({ id: home.id, hostId: "h_laptop" });

    expect((await loadClusters(storage.list))[0]?.entryHostId).toBe("h_laptop");
  });

  it("drops unreadable entries and keeps the rest", async () => {
    const storage = new MemoryStorage();
    await storage.setItem(
      CLUSTER_LIST_STORAGE_KEY,
      JSON.stringify({
        version: 1,
        clusters: [
          { id: "c_bad", name: "", addresses: [] },
          {
            id: "c_ok",
            name: "Ok",
            addresses: [laptop],
            entryHostId: null,
            createdAt: "x",
            updatedAt: "x",
          },
        ],
      }),
    );

    expect((await loadClusters(storage)).map((cluster) => cluster.id)).toEqual(["c_ok"]);
  });

  it("clears a list that is not JSON", async () => {
    const storage = new MemoryStorage();
    await storage.setItem(CLUSTER_LIST_STORAGE_KEY, "{not json");

    expect(await loadClusters(storage)).toEqual([]);
    expect(storage.items.has(CLUSTER_LIST_STORAGE_KEY)).toBe(false);
  });
});

describe("entry addresses", () => {
  it("reads host:port and ws URLs", () => {
    expect(parseEntryAddress("laptop.lan:7767")).toEqual(laptop);
    expect(parseEntryAddress("ws://laptop.lan:7767/ws")).toEqual(laptop);
    expect(parseEntryAddress("wss://server.example:443")).toEqual(server);
    expect(parseEntryAddress("http://server.example:443")).toBeNull();
    expect(parseEntryAddress("ws://server.example:443/other/path")).toBeNull();
  });

  it("keeps line order, drops duplicates and names the lines it can't read", () => {
    expect(
      parseEntryAddressLines("laptop.lan:7767\nwss://server.example:443\nlaptop.lan:7767\n"),
    ).toEqual({ ok: true, addresses: [laptop, server] });
    expect(parseEntryAddressLines("laptop.lan:7767\nftp://x:1")).toEqual({
      ok: false,
      invalid: ["ftp://x:1"],
    });
  });
});

describe("moveOnRead", () => {
  it("moves a token from the plain store to the secure store on first read", async () => {
    const secure = new MemoryStorage();
    const legacy = new MemoryStorage();
    legacy.items.set("@paseo:cluster-token:c_1", "psk_old");
    const storage = moveOnRead({ secure, legacy });

    expect(await storage.getItem("@paseo:cluster-token:c_1")).toBe("psk_old");
    expect(secure.items.get("@paseo:cluster-token:c_1")).toBe("psk_old");
    expect(legacy.items.size).toBe(0);
    expect(await storage.getItem("@paseo:cluster-token:c_2")).toBeNull();
  });

  it("writes only to the secure store and removes from both", async () => {
    const secure = new MemoryStorage();
    const legacy = new MemoryStorage();
    legacy.items.set("k", "stale");
    const storage = moveOnRead({ secure, legacy });

    await storage.setItem("k", "fresh");
    expect(secure.items.get("k")).toBe("fresh");
    expect(legacy.items.has("k")).toBe(false);

    legacy.items.set("k", "stale");
    await storage.removeItem("k");
    expect(secure.items.size).toBe(0);
    expect(legacy.items.size).toBe(0);
  });
});
