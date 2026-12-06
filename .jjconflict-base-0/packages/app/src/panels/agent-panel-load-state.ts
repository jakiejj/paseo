import type { AgentScreenMissingState } from "@/hooks/use-agent-screen-state-machine";

/**
 * The agent record is present and its history applied: nothing is missing. A lookup that failed
 * earlier, such as one cut off by a dropped socket ("Connection closed"), no longer applies.
 */
export function reconcileMissingAgentStateWithPresentAgent(
  state: AgentScreenMissingState,
): AgentScreenMissingState {
  return state.kind === "idle" ? state : { kind: "idle" };
}

/**
 * The connection came back: a failed lookup is retried rather than left on screen. The lookup
 * effect skips an `error` state, so without this the error stays until the user switches agents.
 */
export function clearMissingAgentErrorOnReconnect(
  state: AgentScreenMissingState,
): AgentScreenMissingState {
  return state.kind === "error" ? { kind: "idle" } : state;
}
