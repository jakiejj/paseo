// The neutral driver a parity scenario is written against. Each daemon gets one adapter:
// TS through the in-process daemon and DaemonClient, RS through its CLI and wire.
// Keep it small: add an operation only when a scenario needs it.

export type SendBehavior = "queue" | "steer" | "interrupt";
export type PermissionDecision = "allow" | "allow_always" | "deny";
export interface AgentInfo {
  status: string;
  title: string | null;
  mode: string | null;
  archived: boolean;
}

/** Why the daemon refused to start voice mode: the app's message and the readiness reason code. */
export interface VoiceRefusal {
  message: string;
  reasonCode: string | null;
}

export interface TimelineItem {
  /** Stable within the daemon, to distinguish rows with identical content across pages. */
  position: number;
  kind: string;
  text: string | null;
}

export interface IdleSettings {
  enabled: boolean;
  force: boolean;
  hook: string;
}

export interface ParityDriver {
  idleSettings(): Promise<IdleSettings>;
  patchIdleSettings(patch: Partial<IdleSettings>): Promise<void>;
  readonly daemon: "ts" | "rs";
  /** Creates the one agent a scenario talks to. Its turns are held until `releaseTurn`. */
  createAgent(): Promise<string>;
  /** Use the caller agent's MCP connection for both operations. */
  workspaceTools(agentId: string): Promise<{
    create(): Promise<{ id: string; path: string }>;
    archive(id: string): Promise<void>;
    close(): Promise<void>;
  }>;
  /** Sends a prompt with the given behaviour when a turn is already running. */
  send(agentId: string, text: string, behavior: SendBehavior): Promise<void>;
  /** Prompts the provider has started a turn for, in start order. */
  startedPrompts(agentId: string): Promise<string[]>;
  /** Lets the oldest held turn finish. */
  releaseTurn(agentId: string): Promise<void>;
  /** Permission requests the agent is waiting on. */
  pendingPermissions(agentId: string): Promise<Array<{ id: string; actions: string[] }>>;
  /** Schedules `prompt` for the agent with no cadence of its own; `fireSchedule` runs it. */
  scheduleFor(agentId: string, prompt: string): Promise<string>;
  /** Runs the schedule now, or lets its cadence fire it once. Returns after the run exists. */
  fireSchedule(scheduleId: string): Promise<void>;
  /** The schedule's runs, newest last, with their status and error. */
  scheduleRuns(scheduleId: string): Promise<Array<{ status: string; error: string | null }>>;
  deleteSchedule(scheduleId: string): Promise<void>;
  /**
   * The agent's timeline, oldest first, as `kind` (TS names: user_message, assistant_message,
   * turn_completed, ...) and `text` (null when the item has none). The RS adapter renames its
   * turn_end to turn_completed.
   */
  timeline(agentId: string): Promise<TimelineItem[]>;
  /** Start at the tail and page backwards. Each page is oldest first. */
  timelinePages(agentId: string, limit: number): AsyncIterable<TimelineItem[]>;
  /** Answer by ID, even when another client or cancellation already resolved the request. */
  answerPermission(
    agentId: string,
    requestId: string,
    decision: PermissionDecision,
  ): Promise<"accepted" | "expired">;
  /** Drops the driver's connection to the daemon and opens a new one. The agent is unaffected. */
  reconnect(whileDisconnected?: () => Promise<void>): Promise<void>;
  /** Stops the running turn and whatever it waits on. */
  cancel(agentId: string): Promise<void>;
  /** The agent's status as the daemon reports it, e.g. "idle" or "running". */
  status(agentId: string): Promise<string>;
  /** The agent as the daemon reports it: status, title, current mode and whether it is archived. */
  info(agentId: string): Promise<AgentInfo>;
  /** Archives the agent: its processes stop and it leaves the active list. */
  archive(agentId: string): Promise<void>;
  /** Sets the agent's title. */
  rename(agentId: string, title: string): Promise<void>;
  /** Switches the agent to the adapter's second mode and returns that mode's id. */
  switchMode(agentId: string): Promise<string>;
  /** `features.voiceMode.enabled` as the speech settings report it. */
  voiceModeEnabled(): Promise<boolean>;
  /** Turns voice mode on or off in the speech settings. */
  setVoiceModeEnabled(enabled: boolean): Promise<void>;
  /**
   * Tries to start voice mode with the agent. Returns the refusal, or null when voice mode would
   * start (the driver then leaves it off).
   */
  startVoiceMode(agentId: string): Promise<VoiceRefusal | null>;
  close(): Promise<void>;
}
