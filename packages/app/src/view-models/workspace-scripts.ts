// A workspace's scripts as the workspace row lists them, from the Rust daemon's `workspace.scripts` and
// its `terminals` topic: a script run is a terminal with `script` set. The TypeScript daemon sends
// the same shape in `script_status_update`. Scripts have no ports, health or proxy URLs.

import type { ScriptStatusUpdateMessage } from "@getpaseo/protocol/messages";
import type { Collection } from "@/subscriptions/collection";
import type { WireTerminal } from "@/subscriptions/wire";

export type WorkspaceScripts = ScriptStatusUpdateMessage["payload"]["scripts"];

/** A stopped script's exit code is its newest run's. */
export function toWorkspaceScripts(
  workspaceId: string,
  scripts: readonly string[],
  terminals: Iterable<WireTerminal>,
): WorkspaceScripts {
  const lastRun = new Map<string, WireTerminal>();
  for (const terminal of terminals) {
    if (terminal.workspace_id !== workspaceId || !terminal.script) continue;
    const last = lastRun.get(terminal.script);
    if (
      !last ||
      (terminal.running && !last.running) ||
      (terminal.running === last.running && terminal.created_at > last.created_at)
    )
      lastRun.set(terminal.script, terminal);
  }
  return scripts.map((script) => {
    const run = lastRun.get(script);
    const terminalId = run?.running ? run.id : null;
    return {
      scriptName: script,
      type: "script",
      hostname: "",
      port: null,
      proxyUrl: null,
      lifecycle: terminalId ? "running" : "stopped",
      health: null,
      exitCode: terminalId ? null : (run?.exit_code ?? null),
      terminalId,
    };
  });
}

/**
 * The workspaces whose script terminals started, exited, appeared or went away between two
 * `terminals` values.
 */
export function changedScriptWorkspaces(
  previous: Collection<WireTerminal>,
  next: Collection<WireTerminal>,
): Set<string> {
  const changed = new Set<string>();
  for (const [id, terminal] of next) {
    if (!terminal.script) continue;
    if (previous.get(id)?.running !== terminal.running) changed.add(terminal.workspace_id);
  }
  for (const [id, terminal] of previous) {
    if (terminal.script && !next.has(id)) changed.add(terminal.workspace_id);
  }
  return changed;
}
