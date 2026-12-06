import { DaemonRpcError } from "@getpaseo/client/internal/daemon-client";
import { describe, expect, it } from "vitest";
import {
  isLimitExceededError,
  limitRetryDelayMs,
  ROUTED_PROBES_PER_ORIGIN,
  routedProbeSlots,
} from "./host-probe-limits";

const rpcError = (code: string | undefined) =>
  new DaemonRpcError({ requestId: "7", error: "over the limit", code });

describe("isLimitExceededError", () => {
  it("recognises the daemon's per-connection limit, the one a probe can retry", () => {
    expect(isLimitExceededError(rpcError("limit_exceeded"))).toBe(true);
  });

  it("does not treat other refusals or failures as the limit", () => {
    expect(isLimitExceededError(rpcError("unavailable"))).toBe(false);
    expect(isLimitExceededError(rpcError(undefined))).toBe(false);
    expect(isLimitExceededError(new Error("socket closed"))).toBe(false);
    expect(isLimitExceededError(null)).toBe(false);
  });
});

describe("limitRetryDelayMs", () => {
  it("starts short and doubles, capped, so a refused member is retried soon", () => {
    expect(limitRetryDelayMs(0)).toBe(2_000);
    expect(limitRetryDelayMs(1)).toBe(4_000);
    expect(limitRetryDelayMs(2)).toBe(8_000);
    expect(limitRetryDelayMs(10)).toBe(30_000);
  });
});

describe("routedProbeSlots", () => {
  it("keeps the routed probes through one origin under the daemon's calls-in-flight limit", async () => {
    expect(ROUTED_PROBES_PER_ORIGIN).toBeLessThan(64);
    const origin = "origin-under-test";
    const releases: Array<() => void> = [];
    for (let i = 0; i < ROUTED_PROBES_PER_ORIGIN; i += 1) {
      releases.push(await routedProbeSlots.acquire(origin));
    }
    let extra = false;
    const pending = routedProbeSlots.acquire(origin).then((release) => {
      extra = true;
      release();
      return true;
    });
    await Promise.resolve();
    expect(extra).toBe(false);
    releases[0]!();
    await pending;
    expect(extra).toBe(true);
    for (const release of releases.slice(1)) release();
  });

  it("gives each origin its own slots", async () => {
    const a = await routedProbeSlots.acquire("origin-a");
    const b = await routedProbeSlots.acquire("origin-b");
    a();
    b();
  });
});
