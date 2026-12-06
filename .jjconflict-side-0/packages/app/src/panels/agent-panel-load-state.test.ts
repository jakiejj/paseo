import { describe, expect, it } from "vitest";
import type { AgentScreenMissingState } from "@/hooks/use-agent-screen-state-machine";
import {
  clearMissingAgentErrorOnReconnect,
  reconcileMissingAgentStateWithPresentAgent,
} from "./agent-panel-load-state";

describe("reconcileMissingAgentStateWithPresentAgent", () => {
  it("clears lookup-only states once the agent record is present", () => {
    expect(reconcileMissingAgentStateWithPresentAgent({ kind: "resolving" })).toEqual({
      kind: "idle",
    });
    expect(
      reconcileMissingAgentStateWithPresentAgent({
        kind: "not_found",
        message: "Agent not found: agent-1",
      }),
    ).toEqual({ kind: "idle" });
  });

  it("clears a failed lookup once the agent record and its history are present", () => {
    // A lookup that failed when the socket dropped mid-call stood as the panel's sync error
    // ("Couldn't refresh agent history.") after the connection came back.
    expect(
      reconcileMissingAgentStateWithPresentAgent({ kind: "error", message: "Connection closed" }),
    ).toEqual({ kind: "idle" });
  });
});

describe("clearMissingAgentErrorOnReconnect", () => {
  it("clears a failed lookup so the reconnected panel looks the agent up again", () => {
    expect(
      clearMissingAgentErrorOnReconnect({ kind: "error", message: "Connection closed" }),
    ).toEqual({ kind: "idle" });
  });

  it("leaves non-error states alone", () => {
    const state: AgentScreenMissingState = { kind: "resolving" };

    expect(clearMissingAgentErrorOnReconnect(state)).toBe(state);
  });
});
