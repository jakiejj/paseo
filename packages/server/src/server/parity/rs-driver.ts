import { execFile, spawn, type ChildProcess } from "node:child_process";
import { createWriteStream } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { connect, createServer } from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { promisify } from "node:util";
import type { ParityDriver, SendBehavior } from "./driver.js";

const run = promisify(execFile);

/** The RS daemon: an isolated home, a free port, the scripted fake ACP agent, and the CLI. */
export async function createRsDriver(): Promise<ParityDriver> {
  const rsBin = process.env.PASEO_PARITY_RS_BIN ?? "paseo-rs";
  const fakeAcp = process.env.PASEO_PARITY_FAKE_ACP;
  if (!fakeAcp) throw new Error("PASEO_PARITY_FAKE_ACP must name the scripted fake ACP binary");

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

  const env = { ...process.env, PASEO_RS_HOME: home };
  const daemonLog = createWriteStream(path.join(root, "daemon.log"));
  const daemon: ChildProcess = spawn(rsBin, ["daemon", "run", "--listen", listen], {
    env,
    stdio: ["ignore", "pipe", "pipe"],
  });
  daemon.stdout?.pipe(daemonLog);
  daemon.stderr?.pipe(daemonLog);
  await waitForPort(port);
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
    async send(id, text, behavior: SendBehavior) {
      if (behavior === "interrupt") {
        // TS's send-with-interrupt cancels the running turn and starts the prompt. RS has no
        // single call for it, so cancel, wait for the turn to end, then prompt.
        await call(rsBin, env, listen, token, "agent.cancel", { id });
        await waitFor("the cancelled turn to end", async () => {
          const agent = (await call(rsBin, env, listen, token, "agent.get", { id })) as {
            status: string;
          };
          return agent.status !== "running";
        });
        await call(rsBin, env, listen, token, "agent.prompt", { id, text });
        return;
      }
      if (behavior === "steer") {
        await call(rsBin, env, listen, token, "agent.steer", { id, text });
        return;
      }
      await call(rsBin, env, listen, token, "agent.prompt", { id, text });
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
      })) as unknown[];
      return list.length;
    },
    async cancel(id) {
      await call(rsBin, env, listen, token, "agent.cancel", { id });
    },
    async status(id) {
      const agent = (await call(rsBin, env, listen, token, "agent.get", { id })) as {
        status: string;
      };
      return agent.status;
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
    async close() {
      if (agentId) {
        await call(rsBin, env, listen, token, "agent.archive", { id: requireAgent() }).catch(
          () => undefined,
        );
      }
      // Wait for the daemon to exit before removing its files, or the removal races its writes.
      const exited = new Promise<void>((resolve) => daemon.once("exit", () => resolve()));
      daemon.kill("SIGTERM");
      await exited;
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
    const message = JSON.parse(line) as {
      method?: string;
      params?: { prompt?: Array<{ text?: string }> };
    };
    if (message.method === "session/prompt") {
      const text = (message.params?.prompt ?? []).map((block) => block.text ?? "").join("");
      prompts.push(stripInjectedInstructions(text));
    }
  }
  return prompts;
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
