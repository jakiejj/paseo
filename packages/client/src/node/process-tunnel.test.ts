import { createConnection } from "node:net";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, test } from "vitest";
import { createProcessTunnel } from "./process-tunnel.js";

const supportsSignals = process.platform !== "win32";

test.skipIf(!supportsSignals)(
  "force-stops a tunnel child that ignores SIGTERM",
  async () => {
    const directory = await mkdtemp(join(tmpdir(), "paseo-process-tunnel-"));
    const executable = join(directory, "et");
    const pidFile = join(directory, "pid");
    let tunnel: Awaited<ReturnType<typeof createProcessTunnel>> | undefined;
    let socket: ReturnType<typeof createConnection> | undefined;
    let childPid: number | undefined;

    try {
      await writeFile(
        executable,
        `#!/bin/sh\nexec "$PASEO_TEST_NODE" -e 'process.on("SIGTERM", () => {}); require("node:fs").writeFileSync(process.env.PASEO_TEST_PID_FILE, String(process.pid)); setInterval(() => {}, 1000)'\n`,
        { mode: 0o700 },
      );
      tunnel = await createProcessTunnel({
        executable: "et",
        args: [],
        options: {
          env: {
            ...process.env,
            PATH: directory,
            PASEO_TEST_NODE: process.execPath,
            PASEO_TEST_PID_FILE: pidFile,
          },
        },
        describeStderr: () => null,
      });
      const [host, port] = tunnel.endpoint.split(":");
      socket = createConnection({ host, port: Number(port) });
      await new Promise<void>((resolve, reject) => {
        socket!.once("connect", resolve);
        socket!.once("error", reject);
      });
      await expect
        .poll(async () => Number(await readFile(pidFile, "utf8").catch(() => "0")), {
          timeout: 2_000,
        })
        .toBeGreaterThan(0);
      childPid = Number(await readFile(pidFile, "utf8"));

      tunnel.close();

      await expect
        .poll(
          () => {
            try {
              process.kill(childPid!, 0);
              return true;
            } catch {
              return false;
            }
          },
          { timeout: 5_000 },
        )
        .toBe(false);
      childPid = undefined;
    } finally {
      socket?.destroy();
      tunnel?.close();
      if (childPid) {
        try {
          process.kill(childPid, "SIGKILL");
        } catch {
          // The child has already exited.
        }
      }
      await rm(directory, { recursive: true, force: true });
    }
  },
  10_000,
);
