// Rust builds: terminal commands as `terminal.*` calls over the host's source, replacing the
// adapter's emulation. The TypeScript daemon's version is `commands.ts`.

import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { resolveRustFileTarget } from "@/host-files/rust-target";
import { getTopicSource, type TopicSource } from "@/subscriptions/source";
import { wireTerminal } from "@/subscriptions/wire";
import type {
  CreatedHostTerminal,
  CreateHostTerminalInput,
  HostTerminalInput,
  KilledHostTerminal,
  RenamedHostTerminal,
} from "./commands";

/**
 * `client` for `terminal.resize`, stable for this app's life: an `update` resize applies only
 * while this client holds the last `claim`, so a layout change here never takes the size from
 * another device that claimed it.
 */
const RESIZE_CLIENT_ID = `app-${Math.random().toString(36).slice(2, 12)}`;

let nextRequestId = 0;

function requestId(): string {
  nextRequestId += 1;
  return `terminal-command-${nextRequestId}`;
}

function sourceOf(client: object): TopicSource {
  const source = getTopicSource(client);
  if (!source) throw new Error("The host connection has no Rust source.");
  return source;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

async function workspaceIdFor(source: TopicSource, input: CreateHostTerminalInput) {
  if (input.workspaceId) return input.workspaceId;
  return (await resolveRustFileTarget(source, { cwd: input.cwd, path: "" })).workspaceId;
}

export async function createHostTerminal(
  client: Pick<DaemonClient, "createTerminal">,
  input: CreateHostTerminalInput,
): Promise<CreatedHostTerminal> {
  const rid = requestId();
  try {
    const source = sourceOf(client);
    const workspaceId = await workspaceIdFor(source, input);
    const terminal = wireTerminal.parse(
      await source.call("terminal.create", {
        workspace_id: workspaceId,
        ...(input.name ? { title: input.name } : {}),
        ...(input.command ? { command: input.command } : {}),
        ...(input.args ? { args: input.args } : {}),
        ...(input.size ? { cols: input.size.cols, rows: input.size.rows } : {}),
      }),
    );
    return {
      terminal: {
        id: terminal.id,
        name: terminal.script ?? terminal.title,
        title: terminal.title,
        cwd: input.cwd,
        workspaceId: terminal.workspace_id,
        createdAt: new Date(terminal.created_at).toISOString(),
        isScript: terminal.script != null,
        activity: null,
      },
      error: null,
      requestId: rid,
    };
  } catch (error) {
    return { terminal: null, error: errorMessage(error), requestId: rid };
  }
}

/** Mouse reports have no Rust call; the app sends them to the PTY as input escapes. */
export function sendHostTerminalInput(
  client: Pick<DaemonClient, "sendTerminalInput">,
  terminalId: string,
  message: HostTerminalInput,
): void {
  const source = getTopicSource(client);
  if (!source) return;
  let sent: Promise<unknown> | null = null;
  if (message.type === "input") {
    sent = source.call("terminal.input", { id: terminalId, data: message.data });
  } else if (message.type === "resize") {
    sent = source.call("terminal.resize", {
      id: terminalId,
      cols: message.cols,
      rows: message.rows,
      intent: message.intent ?? "claim",
      client: RESIZE_CLIENT_ID,
    });
  }
  sent?.catch((error: unknown) => {
    console.warn("[terminal] input failed", { terminalId, error });
  });
}

/** `terminal.remove`: `terminal.kill` would keep the exited terminal listed. */
export async function killHostTerminal(
  client: Pick<DaemonClient, "killTerminal">,
  terminalId: string,
): Promise<KilledHostTerminal> {
  await sourceOf(client).call("terminal.remove", { id: terminalId });
  return { terminalId, success: true, requestId: requestId() };
}

export async function renameHostTerminal(
  client: Pick<DaemonClient, "renameTerminal">,
  input: { terminalId: string; title: string },
): Promise<RenamedHostTerminal> {
  const rid = requestId();
  try {
    await sourceOf(client).call("terminal.rename", {
      id: input.terminalId,
      title: input.title.trim(),
    });
    return { requestId: rid, success: true, error: null };
  } catch (error) {
    return { requestId: rid, success: false, error: errorMessage(error) };
  }
}
