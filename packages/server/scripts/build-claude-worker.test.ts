import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { chmod, copyFile, mkdtemp, readdir, realpath, rm, symlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { expect, onTestFinished, test } from "vitest";

test.skipIf(process.platform === "win32")(
  "RS Claude bundle runs the real SDK outside the checkout without node_modules",
  async () => {
    const home = await mkdtemp(path.join(await realpath(tmpdir()), "paseo-worker-bundle-"));
    onTestFinished(() => rm(home, { recursive: true, force: true }));
    const bundle = path.join(home, "worker.mjs");
    await promisify(execFile)(process.execPath, [
      fileURLToPath(new URL("./build-claude-worker.mjs", import.meta.url)),
      bundle,
    ]);
    expect(await readdir(home)).toEqual(["worker.mjs"]);
    const cli = path.join(home, "claude");
    await copyFile(
      new URL("../../../rust/crates/agents/tests/fixtures/claude-sdk-cli.cjs", import.meta.url),
      cli,
    );
    await chmod(cli, 0o755);
    await symlink(process.execPath, path.join(home, "node"));

    // The provider uses ps (Linux) or pgrep (macOS) when closing its process tree.
    const link = path.join(home, "linked-worker.mjs");
    await symlink(bundle, link);
    const worker = spawn(process.execPath, ["--no-global-search-paths", link], {
      cwd: home,
      env: { HOME: home, PATH: [home, "/usr/bin", "/bin"].join(path.delimiter) },
      timeout: 15000,
    });
    const exit = once(worker, "close");
    onTestFinished(async () => {
      worker.kill("SIGKILL");
      await exit;
    });
    let stderr = "";
    worker.stderr.on("data", (data) => {
      stderr += data;
    });
    const lines = createInterface({ input: worker.stdout })[Symbol.asyncIterator]();
    const notifications: unknown[] = [];
    async function request(id: number, method: string, params: object) {
      worker.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
      for (;;) {
        const line = await lines.next();
        if (line.done) throw new Error("Worker exited before " + method + " " + stderr);
        const message = JSON.parse(line.value);
        if (message.id === id) {
          expect(message.error).toBeUndefined();
          return message.result;
        }
        notifications.push(message);
      }
    }
    expect(await request(1, "initialize", { protocolVersion: 1 })).toMatchObject({
      _meta: { paseo: { claudeSdkWorker: 1 } },
    });
    const { sessionId } = await request(2, "session/new", { cwd: home, mcpServers: [] });
    expect(
      await request(3, "session/prompt", { sessionId, prompt: [{ type: "text", text: "smoke" }] }),
    ).toMatchObject({ stopReason: "end_turn" });
    expect(notifications).toContainEqual(
      expect.objectContaining({
        method: "session/update",
        params: expect.objectContaining({
          sessionId,
          update: expect.objectContaining({
            sessionUpdate: "agent_message_chunk",
            content: { type: "text", text: "worker-smoke-reply" },
          }),
        }),
      }),
    );
    const shadow = notifications.filter(
      (message) =>
        (message as { params?: { update?: { sessionUpdate?: string } } }).params?.update
          ?.sessionUpdate === "paseo_claude_runtime_safety",
    );
    const serialized = JSON.stringify(shadow);
    expect(serialized).not.toContain("private smoke task");
    expect(serialized).not.toContain("smoke-task");
    // Claude empties the roster before delivering the final notification.
    for (const [type, pending, inventory] of [
      ["tasks", true, []],
      ["notification", false, undefined],
    ] as const) {
      expect(shadow).toContainEqual(
        expect.objectContaining({
          method: "session/update",
          params: expect.objectContaining({
            sessionId,
            update: expect.objectContaining({
              input: expect.objectContaining({ type }),
              expected: expect.objectContaining({
                canStopRuntime: !pending,
                hasPendingWakeup: pending,
                ...(inventory ? { inventory } : {}),
              }),
            }),
          }),
        }),
      );
    }
    worker.stdin.end();
    expect(await exit, stderr).toEqual([0, null]);
  },
);
