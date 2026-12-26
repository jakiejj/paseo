import type { WireTerminal } from "@/subscriptions/wire";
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
  /** The id the app chose for the terminal; the host picks one without it. */
  terminalId?: string;
  name?: string;
  command?: string;
  args?: string[];
  size?: { rows: number; cols: number };
  /** The app theme's terminal colors, for programs that ask for them. */
  defaultColors?: TerminalDefaultColors;
}

/**
 * Puts a created terminal in the host's held `terminals` topic before the create resolves. The
 * caller refetches the list right away; a list without the terminal closes the tab just opened
 * for it, and the topic's own delta brings it back unfocused.
 */
async function listCreatedTerminal(serverId: string, terminal: WireTerminal): Promise<void> {
  const [{ subscriptionHostKey }, { subscriptions }, { terminalsTopic }] = await Promise.all([
    import("@/subscriptions/host-key"),
    import("@/subscriptions/store"),
    import("@/subscriptions/topics"),
  ]);
  subscriptions.update(subscriptionHostKey(serverId), terminalsTopic, {}, (current) =>
    current.has(terminal.id) ? current : new Map(current).set(terminal.id, terminal),
  );
}

/** A failed spawn comes back as `error` with a null `terminal`, not as a rejection. */
export async function createHostTerminal(
  client: Pick<DaemonClient, "createTerminal">,
  input: CreateHostTerminalInput,
): Promise<CreatedHostTerminal> {
  const result = await client.createTerminal(input.cwd, input.name, undefined, {
    ...(input.command !== undefined ? { command: input.command } : {}),
    ...(input.args !== undefined ? { args: input.args } : {}),
    ...(input.workspaceId !== undefined ? { workspaceId: input.workspaceId } : {}),
    ...(input.terminalId !== undefined ? { terminalId: input.terminalId } : {}),
    ...(input.size !== undefined ? { size: input.size } : {}),
    ...(input.defaultColors !== undefined ? { defaultColors: input.defaultColors } : {}),
  });
  if ("createdTerminal" in result && result.createdTerminal) {
    const { wireTerminal } = await import("@/subscriptions/wire");
    const parsed = wireTerminal.safeParse(result.createdTerminal);
    if (!parsed.success)
      return { requestId: result.requestId, terminal: null, error: parsed.error.message };
    if (input.serverId) await listCreatedTerminal(input.serverId, parsed.data);
  }
  return result;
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
