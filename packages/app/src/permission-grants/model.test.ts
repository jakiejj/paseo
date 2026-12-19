import { describe, expect, it } from "vitest";
import {
  agentRef,
  buildGrantCandidates,
  grantTargetTitles,
  parseAgentRef,
  type GrantCandidateSource,
} from "./model";

function agent(id: string, activity: number, extra: Partial<GrantCandidateSource> = {}) {
  return { id, title: `Agent ${id}`, lastActivityAt: new Date(activity), ...extra };
}

const workspaceName = (id: string) => (id === "w1" ? "main" : null);

describe("agent refs", () => {
  it("round-trips host and agent id", () => {
    expect(agentRef("hst_a", "agt_1")).toBe("hst_a/agt_1");
    expect(parseAgentRef("hst_a/agt_1")).toEqual({ serverId: "hst_a", agentId: "agt_1" });
    expect(parseAgentRef("agt_1")).toBeNull();
  });
});

describe("buildGrantCandidates", () => {
  it("lists other open foreground agents per host, newest first, marking granted ones", () => {
    const sections = buildGrantCandidates({
      granted: "hst_a/agt_self",
      untitled: "Untitled",
      grants: [{ id: "pgr_1", agent: "hst_a/agt_self", targets: ["hst_b/agt_3"], created_at: 1 }],
      hosts: [
        {
          serverId: "hst_a",
          hostName: "Laptop",
          workspaceName,
          agents: [
            agent("agt_self", 9),
            agent("agt_1", 1, { workspaceId: "w1" }),
            agent("agt_2", 5, { title: "  " }),
            agent("agt_old", 7, { archivedAt: new Date(8) }),
            agent("agt_bg", 6, { background: true }),
          ],
        },
        { serverId: "hst_b", hostName: "Server", workspaceName, agents: [agent("agt_3", 2)] },
        { serverId: "hst_c", hostName: "Empty", workspaceName, agents: [] },
      ],
    });

    expect(sections).toEqual([
      {
        serverId: "hst_a",
        hostName: "Laptop",
        candidates: [
          { ref: "hst_a/agt_2", title: "Untitled", workspaceName: null, granted: false },
          { ref: "hst_a/agt_1", title: "Agent agt_1", workspaceName: "main", granted: false },
        ],
      },
      {
        serverId: "hst_b",
        hostName: "Server",
        candidates: [
          { ref: "hst_b/agt_3", title: "Agent agt_3", workspaceName: null, granted: true },
        ],
      },
    ]);
  });
});

describe("grantTargetTitles", () => {
  it("names targets by title and falls back to the agent id", () => {
    const grant = {
      id: "pgr_1",
      agent: "hst_a/agt_self",
      targets: ["hst_a/agt_1", "hst_b/agt_gone"],
      created_at: 1,
    };
    expect(grantTargetTitles(grant, (ref) => (ref === "hst_a/agt_1" ? "Fix tests" : null))).toEqual(
      ["Fix tests", "agt_gone"],
    );
  });
});
