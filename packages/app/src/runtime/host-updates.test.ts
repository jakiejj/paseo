import { describe, it, expect, vi } from "vitest";
import { HostUpdates, applyRelease, checkRelease, newerRelease } from "./host-updates";
function storage() {
  const values = new Map<string, string>();
  return {
    getItem: async (k: string) => values.get(k) ?? null,
    setItem: async (k: string, v: string) => {
      values.set(k, v);
    },
  };
}
const from = { label: "old", sha256: "aaa" };
const to = { label: "candidate", sha256: "bbb" };
function snapshot(id: string, n: number, outcome: string, running = to) {
  return {
    host_id: id,
    pid: 101,
    version: "1",
    build: running,
    last_upgrade: { attempt: String(n), started_at: n, from, to, outcome },
  };
}
describe("host upgrades", () => {
  it("seeds silently, accepts one result per destination, and ignores stale and wrong-host events", () => {
    const db = storage();
    for (const id of ["one", "two"]) {
      const updates = new HostUpdates(id);
      expect(updates.reconcile(db, snapshot(id, 1, "pass"))).toBe(false);
      expect(updates.reconcile(db, snapshot("other", 2, "pass"))).toBe(false);
      expect(updates.reconcile(db, snapshot(id, 2, "trial"))).toBe(true);
      expect(updates.store.getState().state.status).toBe("updating");
      expect(updates.reconcile(db, snapshot(id, 2, "trial"))).toBe(false);
      expect(updates.reconcile(db, snapshot(id, 2, "pass", from))).toBe(false);
      expect(updates.reconcile(db, snapshot(id, 2, "pass"))).toBe(true);
      expect(updates.reconcile(db, snapshot(id, 2, "trial"))).toBe(false);
      expect(updates.reconcile(db, snapshot(id, 1, "pass"))).toBe(false);
      expect(updates.store.getState().state.status).toBe("complete");
    }
  });
  it("reconciles an offline update once, preserving the last result on restart", async () => {
    const db = storage();
    let updates = new HostUpdates("peer");
    updates.reconcile(db, snapshot("peer", 1, "pass"));
    await vi.waitFor(async () =>
      expect(await db.getItem("host-update:peer")).toContain('"attempt":"1"'),
    );
    updates = new HostUpdates("peer");
    await updates.load(db);
    const next = snapshot("peer", 2, "pass");
    expect(updates.reconcile(db, next)).toBe(true);
    await vi.waitFor(async () =>
      expect(await db.getItem("host-update:peer")).toContain('"attempt":"2"'),
    );
    updates = new HostUpdates("peer");
    await updates.load(db);
    expect(updates.reconcile(db, next)).toBe(false);
    expect(updates.store.getState().state.status).toBe("complete");
  });
  it("distinguishes rollback, failed trial, aborted and missing verdicts", () => {
    const db = storage();
    const updates = new HostUpdates("peer");
    expect(updates.reconcile(db, { host_id: "peer", pid: 1, version: "1" })).toBe(false);
    for (const [n, outcome, running, title] of [
      [1, "fail", to, "Trial failed"],
      [2, "aborted", from, "Update aborted"],
      [3, "fail", from, "Rolled back"],
    ] as const) {
      updates.reconcile(db, snapshot("peer", n, "trial"));
      expect(updates.reconcile(db, snapshot("peer", n, outcome, running))).toBe(true);
      expect(updates.store.getState().state).toMatchObject({ title });
    }
  });
  it("uses only the destination feed and refuses an unavailable or holder-managed release", async () => {
    const call = vi
      .fn()
      .mockResolvedValueOnce({ available: true, current: "1", latest: "2", can_apply: false })
      .mockResolvedValueOnce({ available: true, current: "1", latest: "2", can_apply: true })
      .mockResolvedValueOnce({ restarting: true, to: "2" });
    const source = { subscribe: vi.fn(), call };
    expect(await checkRelease(source, "1")).toBeUndefined();
    expect(await checkRelease(source, "1")).toBe("2");
    expect(await applyRelease(source, "2")).toMatchObject({ success: true });
    expect(call.mock.calls.map((args) => args[0])).toEqual([
      "daemon.update.check",
      "daemon.update.check",
      "daemon.update.apply",
    ]);
  });
  it("compares the TS release track and keeps a dismissed offer in settings", () => {
    expect(newerRelease("0.20.1", "0.19.1")).toBe(false);
    expect(newerRelease("0.9.1", "0.10.1")).toBe(true);
    expect(newerRelease("0.9.1-nightly.20261101.1", "0.9.1-nightly.20261101.2")).toBe(true);
    const updates = new HostUpdates("ts"),
      db = storage();
    expect(updates.offer(db, "1", "2")).toBe(true);
    expect(updates.offer(db, "1", "2")).toBe(false);
    expect(updates.store.getState().offer).toBe("2");
  });
});

it("defers a local Mac offer only while its own countdown is active", async () => {
  const source = {
    subscribe: vi.fn(),
    call: async () => ({
      current: "1",
      available: true,
      can_apply: true,
      latest: "2",
      countdown_active: true,
    }),
  };
  expect(await checkRelease(source, "1", true)).toBeUndefined();
  expect(await checkRelease(source, "1", false)).toBe("2");
});

it("keeps a cold start silent while hashing and shows the actual holder decision", () => {
  const updates = new HostUpdates("peer");
  const db = storage();
  const s = snapshot("peer", 1, "pass");
  expect(updates.reconcile(db, { ...s, build: undefined })).toBe(false);
  expect(
    updates.reconcile(db, { ...s, last_upgrade: { ...s.last_upgrade, holder_replaced: false } }),
  ).toBe(false);
  expect(updates.store.getState().detail).toBe("Agent holder reused");
  const next = snapshot("peer", 2, "pass");
  expect(
    updates.reconcile(db, {
      ...next,
      last_upgrade: { ...next.last_upgrade, holder_replaced: true },
    }),
  ).toBe(true);
  expect(updates.store.getState().detail).toBe("Agent holder replaced");
});
