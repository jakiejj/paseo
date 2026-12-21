// What a live Claude Code CLI reports when it exits between prompts with a child (a background
// shell) still running. Records `claude-recovery-live.jsonl`, whose exit frames the Rust
// recovery shadow replays. Needs a signed-in Claude Code; spends two short Haiku turns.
import { execFileSync, type ChildProcess } from "node:child_process";
import pino from "pino";
import { expect, test, vi } from "vitest";
import { createTempDir, removeTempDir } from "../../../../test-utils/temp-dir.js";
import * as spawnUtils from "../../../../utils/spawn.js";
import type { AgentStreamEvent } from "../../agent-sdk-types.js";
import { ClaudeAgentClient } from "./agent.js";
import { RecordedClaudeRecovery, type RecoveryTransition } from "./rs-recovery.js";

const FIXTURE = "../../../../../../../rust/crates/agents/tests/fixtures/claude-recovery-live.jsonl";

function running(marker: string) {
  try {
    return execFileSync("pgrep", ["-f", marker], { encoding: "utf8" }).trim().length > 0;
  } catch {
    return false;
  }
}

test("records a live CLI exiting between prompts with a background shell running", async () => {
  const rows: string[] = [];
  for (const signal of ["SIGTERM", "SIGKILL"] as const) {
    const seconds = 300 + Math.floor(Math.random() * 600);
    const marker = `sleep ${seconds}`;
    const cwd = await createTempDir("paseo-claude-recovery-live-");
    const frames: RecoveryTransition[] = [];
    const recovery = new RecordedClaudeRecovery((frame) => frames.push(frame));
    recovery.opened();
    const children: ChildProcess[] = [];
    const spawn = spawnUtils.spawnProcess;
    const spy = vi.spyOn(spawnUtils, "spawnProcess").mockImplementation((...args) => {
      const child = spawn(...args);
      children.push(child);
      return child;
    });
    const client = new ClaudeAgentClient({ logger: pino({ level: "warn" }) });
    const session = await client.createSession(
      { provider: "claude", cwd, model: "haiku", modeId: "bypassPermissions" },
      { recovery },
    );
    const events: AgentStreamEvent[] = [];
    session.subscribe((event) => events.push(event));
    try {
      await session.run(
        `Use the Bash tool once with run_in_background set to true to run exactly \`${marker}\`. ` +
          "Do not wait for it or check on it. Then reply exactly STARTED.",
      );
      await vi.waitFor(() => expect(running(marker)).toBe(true), { timeout: 30_000 });
      // The CLI is the process still running; version probes have exited.
      const cli = children.findLast((c) => c.exitCode === null && c.signalCode === null);
      if (!cli?.pid) throw new Error("No live Claude Code process");
      const shells = events.findLast((event) => event.type === "background_work");
      const exited = new Promise<{ code: number | null; signal: string | null }>((resolve) =>
        cli.once("exit", (code, exitSignal) => resolve({ code, signal: exitSignal })),
      );
      const before = events.length;
      process.kill(cli.pid, signal);
      const exit = await exited;
      await new Promise((resolve) => setTimeout(resolve, 2000));
      const after = events.slice(before).map((event) => {
        if (event.type === "turn_failed") return "turn_failed";
        if (event.type === "background_work")
          return `background_work:${event.items?.length ?? "null"}`;
        return event.type;
      });
      rows.push(
        JSON.stringify({
          kill: signal,
          cli: exit,
          shellsBefore: shells?.type === "background_work" ? (shells.items?.length ?? null) : null,
          after,
          childSurvived: running(marker),
          frame: frames.find((frame) => frame.input.type === "exit") ?? null,
        }),
      );
    } finally {
      spy.mockRestore();
      await session.close();
      try {
        execFileSync("pkill", ["-f", marker]);
      } catch {
        // Already gone.
      }
      await removeTempDir(cwd);
    }
  }
  await expect(rows.join("\n") + "\n").toMatchFileSnapshot(FIXTURE);
}, 300_000);
