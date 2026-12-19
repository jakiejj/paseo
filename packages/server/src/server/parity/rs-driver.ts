import { z } from "zod";
import { workspaceTools } from "./workspace-mcp.js";
import { execFile, type ChildProcess } from "node:child_process";
import { createWriteStream } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { connect, createServer } from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { promisify } from "node:util";
import { startDaemon, stopDaemon, sweepStaleDaemons } from "./daemon-process.js";
import type {
  IdleSettings,
  ParityDriver,
  PermissionDecision,
  SendBehavior,
  VoiceRefusal,
} from "./driver.js";

const run = promisify(execFile);

interface TimelineRow {
  index: number;
  kind: string;
  data: Record<string, unknown>;
}

function timelineItems(items: TimelineRow[]) {
  return items.map((item) => ({
    position: item.index,
    kind: item.kind === "turn_end" ? "turn_completed" : item.kind,
    text: typeof item.data.text === "string" ? item.data.text : null,
  }));
}

/** The RS daemon: an isolated home, a free port, the scripted fake ACP agent, and the CLI. */
export async function createRsDriver(): Promise<ParityDriver> {
  const rsBin = process.env.PASEO_PARITY_RS_BIN ?? "paseo-rs";
  const fakeAcp = process.env.PASEO_PARITY_FAKE_ACP;
  if (!fakeAcp) throw new Error("PASEO_PARITY_FAKE_ACP must name the scripted fake ACP binary");

  // Daemons a killed earlier run left behind would hold ports and homes this run may reuse.
  await sweepStaleDaemons();
  const root = await mkdtemp(path.join(tmpdir(), "parity-rs-"));
  const home = path.join(root, "home");
  const repo = path.join(root, "repo");
  await mkdir(home, { recursive: true });
  await mkdir(repo, { recursive: true });
  await run("git", ["init", "-q"], { cwd: repo });
  await writeFile(path.join(repo, "README.md"), "hi\n");
  await run("git", ["add", "."], { cwd: repo });
  await run(
    "git",
    ["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "init"],
    {
      cwd: repo,
    },
  );
  await run("jj", ["git", "init", "--colocate"], { cwd: repo });

  const port = await freePort();
  const listen = `127.0.0.1:${port}`;
  const acpLog = path.join(home, "acp.log");
  await writeFile(
    path.join(home, "config.toml"),
    [
      "[server]",
      `listen = "${listen}"`,
      'et_listen = "off"',
      "",
      "[agents.providers.fake]",
      `command = ${JSON.stringify(fakeAcp)}`,
      'name = "Fake"',
      `env = { PASEO_E2E_FAKE_ACP = "1", FAKE_ACP_LOG = ${JSON.stringify(acpLog)}, FAKE_ACP_STEERING = "1" }`,
      "",
      "[terminals]",
      "idle_ms = 60000",
      "",
    ].join("\n"),
  );

  const env = { ...isolatedEnv(process.env), PASEO_RS_HOME: home };
  const daemonLog = createWriteStream(path.join(root, "daemon.log"));
  const daemon: ChildProcess = await startDaemon(
    rsBin,
    ["daemon", "run", "--listen", listen],
    env,
    home,
    { out: daemonLog },
  );
  await waitForPort(port);
  if (daemon.exitCode !== null) {
    const log = await readFile(path.join(root, "daemon.log"), "utf8").catch(() => "");
    throw new Error(`RS daemon exited at startup (code ${daemon.exitCode}): ${log.slice(-800)}`);
  }
  const token = (await cli(rsBin, env, listen, ["token", "issue", "--name", "parity", "--json"]))
    .token as string;

  const opened = await call(rsBin, env, listen, token, "project.open", { path: repo });
  const mainWorkspace = (opened as { workspace: { id: string } }).workspace.id;
  let agentId: string | null = null;
  const runsOf = async (scheduleId: string) => {
    // `schedule.logs` answers with the run list itself.
    const runs = (await call(rsBin, env, listen, token, "schedule.logs", { id: scheduleId })) as
      | Array<{ status: string; error: string | null }>
      | { runs?: Array<{ status: string; error: string | null }> };
    const list = Array.isArray(runs) ? runs : (runs.runs ?? []);
    // RS keeps a failed run's message in `detail`; TS calls it `error`.
    return list.map((entry) => ({
      status: entry.status,
      error: (entry as { detail?: string | null }).detail ?? entry.error ?? null,
    }));
  };

  const requireAgent = (): string => {
    if (!agentId) throw new Error("createAgent was not called");
    return agentId;
  };

  return {
    daemon: "rs",
    async createAgent() {
      const agent = (await call(rsBin, env, listen, token, "agent.create", {
        workspace_id: mainWorkspace,
        provider: "fake",
      })) as { id: string };
      agentId = agent.id;
      return agent.id;
    },
    async workspaceTools(callerId) {
      // Use the same scoped credential as the fake provider, never the CLI owner token.
      await call(rsBin, env, listen, token, "agent.prompt", {
        id: callerId,
        text: "workspace cleanup hang",
      });
      await waitFor("provider prompt", async () => (await readStartedPrompts(acpLog)).length > 0);
      // Model discovery also opens sessions, with an empty MCP list.
      const endpointSchema = z.object({
        name: z.literal("paseo"),
        url: z.string(),
        headers: z.array(z.object({ name: z.string(), value: z.string() })),
      });
      const endpoint = (await readFile(acpLog, "utf8"))
        .split("\n")
        .filter(Boolean)
        .map((line) => JSON.parse(line) as { method?: string; params?: { mcpServers?: unknown[] } })
        .filter((message) => message.method === "session/new")
        .flatMap((message) => message.params?.mcpServers ?? [])
        .map((server) => endpointSchema.safeParse(server).data)
        .find((server) => server !== undefined);
      if (!endpoint) throw new Error("Missing agent MCP endpoint");
      const tools = await workspaceTools(new URL(endpoint.url), {
        headers: Object.fromEntries(endpoint.headers.map(({ name, value }) => [name, value])),
      });
      const project = z.object({ project: z.object({ id: z.string() }) }).parse(opened).project;
      return {
        async create() {
          const w = await tools.call("workspace_create", {
            project_id: project.id,
            bookmark: "parity-cleanup",
          });
          return { id: z.string().parse(w.id), path: z.string().parse(w.path) };
        },
        async archive(id) {
          const w = await tools.call("workspace_archive", { id });
          z.literal(true).parse(w.archived);
        },
        close: tools.close,
      };
    },
    async send(id, text, behavior: SendBehavior) {
      // The app's Send now: queue the prompt, then promote it. `steer` promotes with the
      // default behaviour; `interrupt` cancels the running turn and runs the prompt next.
      const queued = (await call(rsBin, env, listen, token, "agent.prompt", { id, text })) as {
        prompt: string;
        queued: boolean;
      };
      if (!queued.queued || behavior === "queue") return;
      await call(rsBin, env, listen, token, "agent.queue.promote", {
        id,
        prompt: queued.prompt,
        ...(behavior === "interrupt" ? { behavior: "interrupt" } : {}),
      });
    },
    async startedPrompts() {
      return await readStartedPrompts(acpLog);
    },
    async releaseTurn(id) {
      await call(rsBin, env, listen, token, "agent.steer", { id, text: "finish" });
    },
    async pendingPermissions(id) {
      const list = (await call(rsBin, env, listen, token, "agent.permissions", {
        id,
      })) as Array<{ request_id: string; options: Array<{ id: string }> }>;
      return list.map((request) => ({
        id: request.request_id,
        actions: request.options.map((option) => option.id),
      }));
    },
    async cancel(id) {
      await call(rsBin, env, listen, token, "agent.cancel", { id });
    },
    async timeline(id) {
      const items = (await call(rsBin, env, listen, token, "agent.timeline.get", {
        id,
        limit: 1000,
      })) as TimelineRow[];
      return timelineItems(items);
    },
    async *timelinePages(id, limit) {
      let before: number | undefined;
      while (true) {
        const page = (await call(rsBin, env, listen, token, "agent.timeline.page", {
          id,
          limit,
          before,
        })) as { items: TimelineRow[]; has_more: boolean };
        yield timelineItems(page.items);
        if (!page.has_more) return;
        before = page.items[0]?.index;
        if (before === undefined) throw new Error("older timeline rows without a first index");
      }
    },
    async answerPermission(id, requestId, decision: PermissionDecision) {
      try {
        await call(rsBin, env, listen, token, "agent.permission.respond", {
          id,
          request_id: requestId,
          option_id: decision === "deny" ? "reject" : decision,
        });
        return "accepted";
      } catch (error) {
        if (error instanceof Error && error.message.includes(`no pending permission ${requestId}`))
          return "expired";
        throw error;
      }
    },
    async reconnect(whileDisconnected) {
      await whileDisconnected?.();
      // Each RS operation opens its own connection, so there is no session to drop.
    },
    async status(id) {
      const agent = (await call(rsBin, env, listen, token, "agent.get", { id })) as {
        status: string;
      };
      return agent.status;
    },
    async info(id) {
      const a = (await call(rsBin, env, listen, token, "agent.get", { id })) as {
        status: string;
        title?: string | null;
        mode?: string | null;
      };
      // RS keeps the archived state in its store: an agent is archived when the archived list has it.
      const archived = (await call(rsBin, env, listen, token, "agent.list", {
        archived: true,
      })) as Array<{
        id: string;
      }>;
      return {
        status: a.status,
        title: a.title ?? null,
        mode: a.mode ?? null,
        archived: archived.some((item) => item.id === id),
      };
    },
    async archive(id) {
      await call(rsBin, env, listen, token, "agent.archive", { id });
    },
    async rename(id, title) {
      await call(rsBin, env, listen, token, "agent.rename", { id, title });
    },
    async switchMode(id) {
      // The fake's second mode; TS's is "always-ask" in ts-driver.ts.
      await call(rsBin, env, listen, token, "agent.set_mode", { id, mode: "plan" });
      return "plan";
    },
    async scheduleFor(id, prompt) {
      // A cadence the tests fire through; RS has no run-now call.
      const schedule = (await call(rsBin, env, listen, token, "schedule.create", {
        name: "parity",
        prompt,
        cadence: { type: "every", every_ms: 1000 },
        target: { kind: "agent", agent_id: id },
      })) as { id?: string; schedule?: { id: string } };
      return schedule.id ?? schedule.schedule?.id ?? "";
    },
    async fireSchedule(scheduleId) {
      await waitFor("a schedule run", async () => (await runsOf(scheduleId)).length > 0);
    },
    async scheduleRuns(scheduleId) {
      return await runsOf(scheduleId);
    },
    async deleteSchedule(scheduleId) {
      await call(rsBin, env, listen, token, "schedule.delete", { id: scheduleId });
    },
    async idleSettings() {
      return (await call(rsBin, env, listen, token, "agent.idle_cleanup.get", {})) as IdleSettings;
    },
    async patchIdleSettings(patch) {
      await call(rsBin, env, listen, token, "agent.idle_cleanup.patch", patch);
    },
    async voiceModeEnabled() {
      const read = (await call(rsBin, env, listen, token, "speech.settings.get", {})) as {
        features: { voiceMode: { enabled: boolean } };
      };
      return read.features.voiceMode.enabled === true;
    },
    async setVoiceModeEnabled(enabled: boolean) {
      await call(rsBin, env, listen, token, "speech.settings.patch", {
        patch: { voiceMode: { enabled } },
      });
    },
    async startVoiceMode(id): Promise<VoiceRefusal | null> {
      // A voice.start that is accepted lasts until stopped, so check readiness first.
      const readiness = (await call(rsBin, env, listen, token, "speech.readiness", {})) as {
        realtimeVoice: { available: boolean; reasonCode: string };
      };
      if (readiness.realtimeVoice.available) return null;
      try {
        await call(rsBin, env, listen, token, "voice.start", { agent: id });
      } catch (error) {
        // The CLI prints "error: <code>: <message>".
        const stderr = String((error as { stderr?: unknown }).stderr ?? error);
        const match = /error: [a-z_]+: (.*)/.exec(stderr);
        return {
          message: (match?.[1] ?? stderr).trim(),
          reasonCode: readiness.realtimeVoice.reasonCode,
        };
      }
      throw new Error("voice.start answered while readiness said voice mode cannot start");
    },
    async close() {
      if (agentId) {
        await call(rsBin, env, listen, token, "agent.archive", { id: requireAgent() }).catch(
          () => undefined,
        );
      }
      // Wait for the daemon to exit before removing its files, or the removal races its writes.
      await stopDaemon(daemon, home);
      daemonLog.end();
      await rm(root, { recursive: true, force: true, maxRetries: 5 });
    },
  };
}

async function cli(
  bin: string,
  env: NodeJS.ProcessEnv,
  listen: string,
  args: string[],
): Promise<Record<string, unknown>> {
  const { stdout } = await run(bin, ["--url", `ws://${listen}/ws`, ...args], { env });
  return JSON.parse(stdout) as Record<string, unknown>;
}

async function call(
  bin: string,
  env: NodeJS.ProcessEnv,
  listen: string,
  token: string,
  method: string,
  params: unknown,
): Promise<unknown> {
  const { stdout } = await run(
    bin,
    [
      "--url",
      `ws://${listen}/ws`,
      "--token",
      token,
      "--json",
      "call",
      method,
      JSON.stringify(params),
    ],
    { env },
  );
  try {
    return JSON.parse(stdout) as unknown;
  } catch {
    throw new Error(`${method} did not answer with JSON: ${stdout.slice(0, 300)}`);
  }
}

/**
 * RS prefixes a prompt with the workspace's agent instructions in a `<paseo-system>` block. The
 * scenario compares what the user sent, so the block is removed here.
 */
function stripInjectedInstructions(text: string): string {
  return text.replace(/^<paseo-system[\s\S]*?<\/paseo-system>\s*/, "");
}

async function waitFor(what: string, check: () => Promise<boolean>, timeoutMs = 10_000) {
  const deadline = Date.now() + timeoutMs;
  while (!(await check())) {
    if (Date.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

/** The prompts the fake provider received as `session/prompt`, in order. */
async function readStartedPrompts(logPath: string): Promise<string[]> {
  const log = await readFile(logPath, "utf8").catch(() => "");
  const prompts: string[] = [];
  for (const line of log.split("\n")) {
    if (!line.trim()) continue;
    let message: { method?: string; params?: { prompt?: Array<{ text?: string }> } };
    try {
      message = JSON.parse(line);
    } catch {
      // The fake may still be writing its newest line; the next poll reads it whole.
      continue;
    }
    if (message.method === "session/prompt") {
      const text = (message.params?.prompt ?? []).map((block) => block.text ?? "").join("");
      prompts.push(stripInjectedInstructions(text));
    }
  }
  return prompts;
}

// The binary refuses to run with an agent identity, which stops agents from managing the
// user's daemon. This daemon lives in a temporary home, so the identity is dropped for it.
const AGENT_IDENTITY_KEYS = ["PASEO_AGENT_ID", "PASEO_JJ_AGENT"];

export function isolatedEnv(source: NodeJS.ProcessEnv): NodeJS.ProcessEnv {
  const env = { ...source };
  for (const key of AGENT_IDENTITY_KEYS) delete env[key];
  return env;
}

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

async function waitForPort(port: number): Promise<void> {
  const deadline = Date.now() + 15_000;
  while (Date.now() < deadline) {
    const up = await new Promise<boolean>((resolve) => {
      const socket = connect(port, "127.0.0.1");
      socket.once("connect", () => {
        socket.end();
        resolve(true);
      });
      socket.once("error", () => resolve(false));
    });
    if (up) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`RS daemon did not listen on ${port}`);
}
