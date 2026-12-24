// Smoke test against a running Rust daemon. Skipped unless PASEO_RS_SMOKE_URL,
// PASEO_RS_SMOKE_TOKEN and PASEO_RS_SMOKE_REPO (a git repo the daemon can open) are set.
// See README.md "Smoke test" for how to start a throwaway daemon. Never point it at port 6767.
import { randomUUID } from "node:crypto";
import { listHostDirectory, readHostFile } from "../../../packages/app/src/host-files/operations";
import {
  readHostProjectConfig,
  writeHostProjectConfig,
} from "../../../packages/app/src/project-config/operations";
import { describe, expect, it, vi } from "vitest";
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

  // The isolated daemon rewrites this fixture URL to the smoke repo via
  // git url.<file-url>.insteadOf. Keep the checkout under a disposable parent.
  it.skipIf(!process.env.PASEO_RS_SMOKE_CLONE_DIR)(
    "clones a local fixture and drives a real terminal session",
    async () => {
      const c = new DaemonClient({ url: url!, clientId: "smoke-session", password: token! });
      const targetDirectory = process.env.PASEO_RS_SMOKE_CLONE_DIR!;
      const input = { repo: "https://smoke.invalid/team/sample.git", targetDirectory };
      const checkoutPath = targetDirectory + "/sample";
      const requestId = "clone-" + randomUUID();
      try {
        await c.connect();
        const source = c.rustTopicSource();
        const progress: unknown[] = [];
        const onProgress = (value: unknown) => {
          progress.push(value);
        };
        const subscription = source.subscribe(
          "clone",
          { clone_id: requestId },
          {
            snapshot: onProgress,
            delta: onProgress,
            closed: () => {},
          },
        );
        const calls: string[] = [];
        const stop = source.onCalled((method) => {
          calls.push(method);
        });
        try {
          await vi.waitFor(() => expect(progress[0]).toMatchObject({ state: "pending" }));
          const cloned = await c.cloneGithubProject(input, requestId);
          expect(cloned).toMatchObject({
            requestId,
            checkoutPath,
            error: null,
            project: { projectRootPath: checkoutPath },
          });
          await vi.waitFor(() => expect(progress.at(-1)).toMatchObject({ state: "done" }));
          expect(calls).toEqual(["project.clone.github"]);
        } finally {
          subscription.close();
          stop();
        }
        const occupied = await c.cloneGithubProject(input, "occupied");
        expect(occupied).toMatchObject({
          requestId: "occupied",
          checkoutPath,
          project: null,
          error: expect.any(String),
        });
        const file = await c.readFile(checkoutPath, "README.md");
        expect(new TextDecoder().decode(file.bytes)).toBe("hi\n");
        const created = await c.createTerminal(checkoutPath, "smoke", "launch", {
          command: "sh",
          args: ["-c", 'printf "cwd=%s palette=%s\\n" "$PWD" "$COLORFGBG"; cat'],
          size: { rows: 21, cols: 140 },
          defaultColors: { foreground: "#000", background: "#fff" },
        });
        expect(created).toMatchObject({
          requestId: "launch",
          error: null,
          terminal: { cwd: checkoutPath, name: "smoke" },
        });
        const id = created.terminal!.id;
        const cap = () => source.call("terminal.capture", { id });
        try {
          await vi.waitFor(async () =>
            expect(await cap()).toMatchObject({
              rows: 21,
              cols: 140,
              text: expect.stringContaining("cwd=" + checkoutPath + " palette=0;15"),
            }),
          );
          expect(
            await c.renameTerminal({ terminalId: id, title: "  Shell  ", requestId: "name" }),
          ).toEqual({ success: true, error: null, requestId: "name" });
          c.sendTerminalInput(id, { type: "resize", intent: "claim", rows: 25, cols: 122 });
          c.sendTerminalInput(id, { type: "input", data: "hello 世界\r" });
          await vi.waitFor(async () =>
            expect(await cap()).toMatchObject({
              rows: 25,
              cols: 122,
              text: expect.stringContaining("hello 世界"),
            }),
          );
          expect(await source.call("terminal.list", {})).toEqual(
            expect.arrayContaining([expect.objectContaining({ id, title: "Shell" })]),
          );
        } finally {
          expect(await c.killTerminal(id, "close")).toEqual({
            requestId: "close",
            terminalId: id,
            success: true,
          });
        }
        expect(await source.call("terminal.list", {})).not.toEqual(
          expect.arrayContaining([expect.objectContaining({ id })]),
        );
        expect(await c.killTerminal(id, "again")).toMatchObject({
          success: true,
          requestId: "again",
        });
      } finally {
        await c.close();
      }
    },
    30000,
  );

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

  // Codex must be a fake (README.md "Smoke test"): this adds and removes an account of it.
  it.skipIf(!process.env.PASEO_RS_SMOKE_ACCOUNTS)(
    "duplicates a provider, configures its sign-in and removes it",
    async () => {
      const c = new DaemonClient({ url: url!, clientId: "smoke-accounts", password: token! });
      const id = "codex-smoke";
      const entry = async () =>
        (await c.getProvidersSnapshot()).entries.find((e) => e.provider === id);
      try {
        await c.connect();
        await vi.waitFor(() =>
          expect(c.getLastServerInfoMessage()?.features?.providerInstances).toBe(true),
        );
        const made = await c.patchDaemonConfig({
          providers: { [id]: { extends: "codex", label: "Smoke" } },
        });
        expect(made.config.providers?.[id]).toMatchObject({ extends: "codex", enabled: true });
        await c.refreshProvidersSnapshot({ providers: [id] });
        expect(await entry()).toMatchObject({ label: "Smoke", extends: "codex", source: "custom" });

        const instanceSettings = { codexHome: { mode: "managed" }, credentialSource: "api_key" };
        await c.patchDaemonConfig({ providers: { [id]: { instanceSettings } } });
        expect(await entry()).toMatchObject({
          status: "error",
          instanceSettings: { values: instanceSettings, secretStatus: { apiKey: false } },
        });
        const set = await c.setProviderInstanceSecrets(id, { apiKey: "sk-smoke-secret" });
        expect(set).toMatchObject({ error: null, secretStatus: { apiKey: true } });
        expect((await entry())?.status).toBe("ready");
        expect(JSON.stringify([await entry(), await c.getDaemonConfig()])).not.toContain(
          "sk-smoke-secret",
        );
        expect(await c.setProviderInstanceSecrets(id, { nope: "x" })).toMatchObject({
          error: expect.stringContaining("nope"),
          secretStatus: null,
        });

        await c.patchDaemonConfig({ removeProviders: [id] });
        expect(await entry()).toBeUndefined();
      } finally {
        await c.close();
      }
    },
    60_000,
  );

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
