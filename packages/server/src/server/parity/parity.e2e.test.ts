import { describe, expect, test } from "vitest";
import type { ParityDriver } from "./driver.js";
import { createTsDriver } from "./ts-driver.js";
import { SCENARIOS } from "./scenarios.js";
import { createRsDriver } from "./rs-driver.js";

// Each scenario runs against each daemon. A daemon's failure is its parity gap, not a test bug.
// The RS daemon needs the scripted fake ACP binary (PASEO_PARITY_FAKE_ACP) and optionally a built
// `paseo-rs` (PASEO_PARITY_RS_BIN). Without the fake it is skipped, and the skip is visible.
const DAEMONS: Array<{ name: "ts" | "rs"; create: () => Promise<ParityDriver>; enabled: boolean }> =
  [
    { name: "ts", create: createTsDriver, enabled: true },
    { name: "rs", create: createRsDriver, enabled: Boolean(process.env.PASEO_PARITY_FAKE_ACP) },
  ];

describe("daemon parity", () => {
  for (const scenario of SCENARIOS) {
    for (const daemon of DAEMONS) {
      const runnable =
        daemon.enabled && !scenario.pending && (!scenario.only || scenario.only === daemon.name);
      const runIt = runnable ? test : test.skip;
      runIt(
        `${daemon.name}: ${scenario.name}`,
        async () => {
          const driver = await daemon.create();
          try {
            await scenario.run(driver);
          } finally {
            await driver.close();
          }
        },
        30_000,
      );
    }
  }
  test("the schedule scenario is pending until the driver can fire schedules", () => {
    expect(SCENARIOS.filter((s) => s.pending).length).toBeGreaterThan(0);
  });
});
