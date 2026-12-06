import { describe, expect, it } from "vitest";
import { DaemonRpcError } from "@getpaseo/client/internal/daemon-client";
import { limitRetryDelayMs, retryWhileLimited } from "./host-probe-limits";

const refused = () =>
  new DaemonRpcError({ requestId: "7", error: "calls in flight", code: "limit_exceeded" });

describe("retryWhileLimited", () => {
  it("retries a routed connect the origin refused for its limit, then keeps the connection", async () => {
    const waits: number[] = [];
    let calls = 0;
    const connected = await retryWhileLimited(
      async () => {
        calls += 1;
        if (calls < 3) throw refused();
        return "client";
      },
      { maxAttempts: 6, wait: async (ms) => void waits.push(ms) },
    );
    expect(connected).toBe("client");
    expect(calls).toBe(3);
    expect(waits).toEqual([limitRetryDelayMs(0), limitRetryDelayMs(1)]);
  });

  it("does not retry other errors", async () => {
    let calls = 0;
    await expect(
      retryWhileLimited(
        async () => {
          calls += 1;
          throw new Error("unreachable");
        },
        { maxAttempts: 6, wait: async () => undefined },
      ),
    ).rejects.toThrow("unreachable");
    expect(calls).toBe(1);
  });

  it("gives up after the last attempt", async () => {
    let calls = 0;
    await expect(
      retryWhileLimited(
        async () => {
          calls += 1;
          throw refused();
        },
        { maxAttempts: 3, wait: async () => undefined },
      ),
    ).rejects.toMatchObject({ code: "limit_exceeded" });
    expect(calls).toBe(3);
  });
});
