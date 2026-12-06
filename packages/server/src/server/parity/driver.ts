// The neutral driver a parity scenario is written against. Each daemon gets one adapter:
// TS through the in-process daemon and DaemonClient, RS through its CLI and wire.
// Keep it small: add an operation only when a scenario needs it.

export type SendBehavior = "queue" | "steer" | "interrupt";

export interface ParityDriver {
  readonly daemon: "ts" | "rs";
  /** Creates the one agent a scenario talks to. Its turns are held until `releaseTurn`. */
  createAgent(): Promise<string>;
  /** Sends a prompt with the given behaviour when a turn is already running. */
  send(agentId: string, text: string, behavior: SendBehavior): Promise<void>;
  /** Prompts the provider has started a turn for, in start order. */
  startedPrompts(agentId: string): Promise<string[]>;
  /** Lets the oldest held turn finish. */
  releaseTurn(agentId: string): Promise<void>;
  /** Permission requests the agent is waiting on. */
  pendingPermissions(agentId: string): Promise<number>;
  /** Stops the running turn and whatever it waits on. */
  cancel(agentId: string): Promise<void>;
  /** The agent's status as the daemon reports it, e.g. "idle" or "running". */
  status(agentId: string): Promise<string>;
  close(): Promise<void>;
}
