// Records what the runtime receives from the TypeScript Claude worker, for the native Rust
// transport to match (rust/crates/agents/src/claude_native/parity_tests.rs replays each case).
// The worker and the Claude Agent SDK are real; only the CLI is scripted. Its header,
// rust/crates/agents/tests/fixtures/claude-native-cli.cjs, documents the case format.
// After changing a case or the worker, refresh the recordings with `npx vitest run <file> -u`.
import { spawnSync } from "node:child_process";
import { mkdir, readdir, readFile, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, onTestFinished, test, vi } from "vitest";
import { createTempDir } from "../../../../test-utils/temp-dir.js";
import { createTestLogger } from "../../../../test-utils/test-logger.js";
import { ClaudeAgentClient } from "./agent.js";
import { ClaudeWorker } from "./rs-worker.js";
import { ClaudeWorkerCatalog, defaultClaudeCatalogFile } from "./rs-worker-catalog.js";

const FIXTURES = fileURLToPath(
  new URL("../../../../../../../rust/crates/agents/tests/fixtures/", import.meta.url),
);
const CASES = join(FIXTURES, "claude-native");
const CLI = join(FIXTURES, "claude-native-cli.cjs");
const { contains } = createRequire(import.meta.url)(CLI) as {
  contains(value: unknown, pattern: unknown): boolean;
};
const WAIT_MS = 15_000;
// The last frames follow the response, such as the inventory once the runtime may stop.
const SETTLE_MS = 300;

type Frame = Record<string, unknown>;
interface Step {
  rs?: "cold" | "file" | "send" | "notify" | "wait" | "reply" | "sleep";
  id?: string;
  method?: string;
  params?: Frame;
  for?: Frame;
  result?: unknown;
  path?: string;
  lines?: unknown[];
  ms?: number;
}

const names = (await readdir(CASES))
  .filter((name) => name.endsWith(".case.jsonl"))
  .map((name) => name.slice(0, -".case.jsonl".length))
  .sort();

// The scripted CLI is a script with a shebang.
test.skipIf(process.platform === "win32").for(names)(
  "records %s for RS parity",
  { timeout: 60_000 },
  async (name) => {
    const dir = await createTempDir("claude-native-parity-");
    const [cwd, config] = [join(dir, "work"), join(dir, "config")];
    await Promise.all([mkdir(cwd), mkdir(config)]);
    const script = await readFile(join(CASES, `${name}.case.jsonl`), "utf8");
    await writeFile(join(dir, "case.jsonl"), script);
    await writeFile(join(dir, "paths.json"), JSON.stringify({ cwd, config }));
    const claude = join(dir, "claude");
    await writeFile(
      claude,
      `#!${process.execPath}\nrequire(${JSON.stringify(CLI)}).play(${JSON.stringify(dir)});\n`,
      { mode: 0o755 },
    );
    for (const key of Object.keys(process.env)) {
      if (/^(CLAUDE|ANTHROPIC)/.test(key)) vi.stubEnv(key, undefined);
    }
    vi.stubEnv("HOME", dir);
    vi.stubEnv("CLAUDE_CONFIG_DIR", config);
    vi.stubEnv("XDG_CACHE_HOME", join(dir, "cache"));
    onTestFinished(() => {
      vi.unstubAllEnvs();
    });

    const start = (write: (frame: Frame) => void) => {
      const catalog = new ClaudeWorkerCatalog({
        file: defaultClaudeCatalogFile(),
        createClient: (discoverModels) =>
          new ClaudeAgentClient({
            logger: createTestLogger(),
            discoverModels,
            resolveBinary: async () => claude,
          }),
      });
      const worker = new ClaudeWorker(write, catalog);
      const send = (frame: Frame) => worker.receive(JSON.stringify({ jsonrpc: "2.0", ...frame }));
      return { worker, send };
    };

    const steps = script
      .split("\n")
      .filter(Boolean)
      .map((line) => JSON.parse(line) as Step)
      .filter((step) => step.rs);
    // The daemon probes the catalog before it opens a session.
    if (!steps.some((step) => step.rs === "cold")) {
      const probe = start(() => {});
      await probe.send({ id: "probe", method: "session/new", params: { cwd, mcpServers: [] } });
      await probe.worker.close();
    }

    const frames: Frame[] = [];
    let session = "";
    const { worker, send } = start((frame) => {
      // As on the wire, where a later change to the object cannot reach the reader.
      const sent = JSON.parse(JSON.stringify(frame)) as Frame;
      frames.push(sent);
      const opened = (sent.result as { sessionId?: string } | undefined)?.sessionId;
      if (opened) session = opened;
    });
    onTestFinished(() => worker.close());

    let seen = 0;
    let found: Frame = {};
    const fill = (step: Step) =>
      JSON.parse(
        JSON.stringify(step)
          .replaceAll("$SESSION", session)
          .replaceAll("$CWD", cwd)
          .replaceAll("$CONFIG", config)
          .replaceAll("$PROJECT", cwd.replace(/[^a-zA-Z0-9]/g, "-"))
          .replace(/\$REPEAT\((\d+),([^)]*)\)/g, (_, n: string, text: string) =>
            text.repeat(Number(n)),
          ),
      ) as Step;
    const wait = async (pattern: Frame) => {
      // A response can come before the frame an earlier step waited for.
      if (pattern.id !== undefined) seen = 0;
      const deadline = Date.now() + WAIT_MS;
      for (;;) {
        for (; seen < frames.length; seen += 1) {
          if (!contains(frames[seen], pattern)) continue;
          found = frames[seen++]!;
          return;
        }
        if (Date.now() > deadline) {
          const log = frames.map((frame) => JSON.stringify(frame)).join("\n");
          throw new Error(`No frame like ${JSON.stringify(pattern)} in\n${log}`);
        }
        await new Promise((resolve) => setTimeout(resolve, 5));
      }
    };
    for (const raw of steps) {
      const step = fill(raw);
      switch (step.rs) {
        case "file":
          await mkdir(dirname(step.path!), { recursive: true });
          await writeFile(
            step.path!,
            step.lines!.map((line) => `${JSON.stringify(line)}\n`).join(""),
          );
          break;
        case "send":
          void send({ id: step.id, method: step.method, params: step.params });
          break;
        case "notify":
          void send({ method: step.method, params: step.params });
          break;
        case "wait":
          await wait(step.for!);
          break;
        case "reply":
          void send({ id: found.id, result: step.result });
          break;
        case "sleep":
          await new Promise((resolve) => setTimeout(resolve, step.ms));
          break;
      }
    }
    await new Promise((resolve) => setTimeout(resolve, SETTLE_MS));
    await writeFile(
      join(dir, "frames.jsonl"),
      frames.map((frame) => `${JSON.stringify(frame)}\n`).join(""),
    );
    await worker.close();

    const { status, stdout, stderr } = spawnSync(process.execPath, [CLI, "--normalize", dir], {
      encoding: "utf8",
    });
    expect(status, stderr).toBe(0);
    await expect(stdout).toMatchFileSnapshot(join(CASES, `${name}.jsonl`));
  },
);
