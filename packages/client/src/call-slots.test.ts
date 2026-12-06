import { describe, expect, test } from "vitest";
import { CallSlots } from "./call-slots.js";

describe("CallSlots", () => {
  test("a burst over the limit queues: none runs past the bound, and every call finishes", async () => {
    const slots = new CallSlots(48);
    let inFlight = 0;
    let peak = 0;
    const call = async () => {
      const release = await slots.acquire();
      inFlight += 1;
      peak = Math.max(peak, inFlight);
      await new Promise((done) => setTimeout(done, 1));
      inFlight -= 1;
      release();
      return "ok";
    };
    const results = await Promise.all(Array.from({ length: 150 }, () => call()));
    expect(results).toHaveLength(150);
    expect(results.every((r) => r === "ok")).toBe(true);
    expect(peak).toBe(48);
  });

  test("a release is counted once", async () => {
    const slots = new CallSlots(1);
    const release = await slots.acquire();
    release();
    release();
    await slots.acquire();
    let second = false;
    void slots.acquire().then(() => {
      second = true;
      return undefined;
    });
    await Promise.resolve();
    expect(second).toBe(false);
  });
});
