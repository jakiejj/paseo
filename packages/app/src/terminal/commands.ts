// Terminal commands: create, type into, resize, kill and rename a host's terminal. This file serves
// the TypeScript daemon through its client; `commands.rust.ts` serves the Rust daemon over the
// subscription store's source (D10 stage 2). The list comes from `directory.ts`.

import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import type { TerminalDefaultColors } from "@getpaseo/protocol/messages";

type Result<Method extends keyof DaemonClient> = DaemonClient[Method] extends (
  ...args: never[]
) => Promise<infer Value>
  ? Value
  : never;

export type CreatedHostTerminal = Result<"createTerminal">;
export type KilledHostTerminal = Result<"killTerminal">;
export type RenamedHostTerminal = Result<"renameTerminal">;
export type HostTerminalInput = Parameters<DaemonClient["sendTerminalInput"]>[1];

export interface CreateHostTerminalInput {
  /** The host. Rust builds list the new terminal under it before the create resolves. */
  serverId?: string;
  /** The workspace directory the terminal starts in. */
  cwd: string;
  /** Names the workspace directly; without it the host finds it from `cwd`. */
  workspaceId?: string;
  name?: string;
  command?: string;
  args?: string[];
  size?: { rows: number; cols: number };
  /** The app theme's terminal colors, for programs that ask for them. */
  defaultColors?: TerminalDefaultColors;
}

/** A failed spawn comes back as `error` with a null `terminal`, not as a rejection. */
export function createHostTerminal(
  client: Pick<DaemonClient, "createTerminal">,
  input: CreateHostTerminalInput,
): Promise<CreatedHostTerminal> {
  return client.createTerminal(input.cwd, input.name, undefined, {
    ...(input.command !== undefined ? { command: input.command } : {}),
    ...(input.args !== undefined ? { args: input.args } : {}),
    ...(input.workspaceId !== undefined ? { workspaceId: input.workspaceId } : {}),
    ...(input.size !== undefined ? { size: input.size } : {}),
    ...(input.defaultColors !== undefined ? { defaultColors: input.defaultColors } : {}),
  });
}

/** Fire and forget: keystrokes, pastes and resizes. A resize `claim` takes the terminal's size. */
export function sendHostTerminalInput(
  client: Pick<DaemonClient, "sendTerminalInput">,
  terminalId: string,
  message: HostTerminalInput,
): void {
  client.sendTerminalInput(terminalId, message);
}

/** Kills the terminal and drops it from the list. */
export function killHostTerminal(
  client: Pick<DaemonClient, "killTerminal">,
  terminalId: string,
): Promise<KilledHostTerminal> {
  return client.killTerminal(terminalId);
}

/** The new title arrives with the terminal list. */
export function renameHostTerminal(
  client: Pick<DaemonClient, "renameTerminal">,
  input: { terminalId: string; title: string },
): Promise<RenamedHostTerminal> {
  return client.renameTerminal(input);
}
