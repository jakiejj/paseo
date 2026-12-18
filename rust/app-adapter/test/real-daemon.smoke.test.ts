// Smoke test against a running Rust daemon. Skipped unless PASEO_RS_SMOKE_URL,
// PASEO_RS_SMOKE_TOKEN and PASEO_RS_SMOKE_REPO (a git repo the daemon can open) are set.
// See README.md "Smoke test" for how to start a throwaway daemon. Never point it at port 6767.
import { randomUUID } from "node:crypto";
import { listHostDirectory, readHostFile } from "../../../packages/app/src/host-files/operations";
import {
  readHostProjectConfig,
  writeHostProjectConfig,
} from "../../../packages/app/src/project-config/operations";
import { describe, expect, it } from "vitest";
import { Connection } from "../src/connection";
import { DaemonClient } from "../src/daemon-client";
import { getDaemonAuthFailureReason } from "../src/errors";
import {
  createWebSocketTransportFactory,
  defaultWebSocketFactory,
} from "../src/websocket-transport";

const url = process.env.PASEO_RS_SMOKE_URL;
const token = process.env.PASEO_RS_SMOKE_TOKEN;
const repo = process.env.PASEO_RS_SMOKE_REPO;

describe.skipIf(!url || !token || !repo)("real Rust daemon", () => {
  it("connects and drives workspaces, providers, files, terminals, scripts and git", async () => {
    const c = new DaemonClient({ url: url!, clientId: "smoke", password: token! });
    try {
      await c.connect();
      const rtt = await c.measureLatency({ timeoutMs: 5000 });
      expect(c.getLastLivenessRttMs()).toBe(rtt);

      const created = await c.createWorkspace({
        source: { kind: "directory", path: repo! },
      } as never);
      expect(created.error ?? null).toBeNull();
      const cwd = created.workspace!.workspaceDirectory;

      const providers = await c.getProvidersSnapshot();
      expect(Array.isArray(providers.entries)).toBe(true);

      const dir = await c.listDirectory(cwd, ".");
      expect(dir.entries.some((e) => e.name === "README.md")).toBe(true);
      const file = await c.readFile(cwd, "README.md");
      expect(new TextDecoder().decode(file.bytes)).toBe("hi\n");
      const found = await c.getDirectorySuggestions({ query: "READ", cwd });
      expect(found.error).toBeNull();
      expect(found.entries.map((e) => e.path)).toContain("README.md");

      const branches = await c.getBranchSuggestions({ cwd });
      expect(branches.error).toBeNull();
      expect(branches.branches.length).toBeGreaterThan(0);

      const terminal = await c.createTerminal(cwd, "smoke");
      const terminalId = terminal.terminal!.id;
      const capture = await c.captureTerminal(terminalId);
      expect(capture.totalLines).toBeGreaterThan(0);
      await c.killTerminal(terminalId);
    } finally {
      await c.close();
    }
  }, 30_000);

  it("runs native app commands without workspace discovery or follow-up reads", async () => {
    const c = new DaemonClient({ url: url!, clientId: "smoke-commands", password: token! });
    const cwd = repo!;
    const name = "smoke-" + randomUUID();
    try {
      await c.connect();
      const opened = await c.addProject(cwd);
      if (!opened.workspaceId) throw new Error(opened.error ?? "Fixture workspace could not open");
      const created = await c.createFileEntry({ cwd, parentPath: ".", name, kind: "directory" });
      if (!created.success) throw new Error(created.error ?? "Fixture directory could not open");
      try {
        const calls: string[] = [];
        const stop = c.rustTopicSource().onCalled((method) => calls.push(method));
        const repoRoot = cwd + "/" + name;
        const input = {
          repoRoot,
          config: { scripts: { dev: { command: "echo smoke" } } },
          expectedRevision: null,
        };
        const saved = await writeHostProjectConfig(c, input);
        expect(saved.ok).toBe(true);
        if (!saved.ok) return;
        expect(await readHostProjectConfig(c, repoRoot)).toMatchObject({
          ok: true,
          config: input.config,
          revision: saved.revision,
        });
        expect(await writeHostProjectConfig(c, input)).toMatchObject({
          ok: false,
          error: { code: "stale_project_config", currentRevision: saved.revision },
        });
        const dir = await listHostDirectory(c, { cwd: repoRoot, path: ".paseo" });
        expect(dir.entries.map((entry) => entry.name)).toContain("config.toml");
        const file = await readHostFile(c, { cwd: repoRoot, path: ".paseo/config.toml" });
        expect(new TextDecoder().decode(file.bytes)).toContain("echo smoke");
        await c.clearAgentAttention([randomUUID(), randomUUID()]);
        await c.clearWorkspaceAttention(randomUUID());
        stop();
        expect(calls).toEqual([
          "project.config.write",
          "project.config.read",
          "project.config.write",
          "file.list",
          "file.read",
          "attention.mark_read",
          "attention.mark_read",
        ]);
      } finally {
        expect(await c.deleteFileEntry({ cwd, path: name })).toMatchObject({ success: true });
      }
    } finally {
      await c.close();
    }
  });

  it("reopens an archived Main workspace through the adapter", async () => {
    const c = new DaemonClient({ url: url!, clientId: "smoke-recovery", password: token! });
    try {
      await c.connect();
      expect(c.getLastServerInfoMessage()?.features?.workspaceRecovery).toBe(true);

      const created = await c.addProject(repo!);
      const workspaceId = created.workspaceId;
      if (!workspaceId) throw new Error(created.error ?? "Fixture workspace could not open");
      await c.archiveWorkspace(workspaceId);
      expect(await c.inspectWorkspaceRecovery(workspaceId)).toMatchObject({
        kind: "recoverable",
        action: "unarchive",
        workspaceId,
      });
      await c.restoreWorkspace(workspaceId);
      expect(await c.inspectWorkspaceRecovery(workspaceId)).toMatchObject({
        kind: "unavailable",
        reason: "workspace_not_archived",
        workspaceId,
      });
    } finally {
      await c.close();
    }
  }, 30_000);

  it("reports Incorrect password when the daemon closes a wrong token with 4003", async () => {
    const c = new DaemonClient({ url: url!, clientId: "smoke-wrong", password: "wrong-token" });
    try {
      const error = await c.connect().then(
        () => null,
        (e: unknown) => e,
      );
      expect(getDaemonAuthFailureReason(error)).toBe("incorrect_password");
      expect((error as Error).message).toBe("Incorrect password");
    } finally {
      await c.close();
    }
  });

  it("negotiates deflate and decodes the daemon's compressed frames", async () => {
    const conn = new Connection({
      url: url!,
      token: token!,
      transportFactory: createWebSocketTransportFactory(defaultWebSocketFactory),
    });
    try {
      await conn.connect();
      expect(conn.welcome?.codec).toBe("deflate");
      for (let i = 0; i < 20; i++) {
        const info = await conn.call<{ id: string }>("host.info", {});
        expect(info.id).toBe(conn.welcome?.host);
      }
    } finally {
      conn.close();
    }
  });
});
