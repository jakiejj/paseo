import type { PermissionGrant } from "@/rust-host/client";

/**
 * An agent across hosts, as the daemon names it in grants: `<host id>/<agent id>`. The app's
 * serverId for a Rust host is its `host.info` id (rust/app-adapter refreshServerInfo).
 */
export function agentRef(serverId: string, agentId: string): string {
  return `${serverId}/${agentId}`;
}

export function parseAgentRef(ref: string): { serverId: string; agentId: string } | null {
  const slash = ref.indexOf("/");
  if (slash <= 0 || slash === ref.length - 1) return null;
  return { serverId: ref.slice(0, slash), agentId: ref.slice(slash + 1) };
}

/** What the picker reads of an agent. */
export interface GrantCandidateSource {
  id: string;
  title: string | null;
  workspaceId?: string;
  archivedAt?: Date | null;
  background?: boolean;
  lastActivityAt: Date;
}

export interface GrantCandidateHost {
  serverId: string;
  hostName: string;
  agents: Iterable<GrantCandidateSource>;
  workspaceName: (workspaceId: string) => string | null;
}

export interface GrantCandidate {
  ref: string;
  title: string;
  workspaceName: string | null;
  /** A live grant of this agent already names it. */
  granted: boolean;
}

export interface GrantCandidateSection {
  serverId: string;
  hostName: string;
  candidates: GrantCandidate[];
}

/**
 * The agents the user may let `granted` answer for: open, foreground agents on hosts that serve
 * grants, other than `granted` itself, most recently active first. Hosts without candidates are
 * left out.
 */
export function buildGrantCandidates(input: {
  granted: string;
  hosts: readonly GrantCandidateHost[];
  grants: readonly PermissionGrant[];
  untitled: string;
}): GrantCandidateSection[] {
  const covered = new Set(input.grants.flatMap((grant) => grant.targets));
  const sections: GrantCandidateSection[] = [];
  for (const host of input.hosts) {
    const agents = [...host.agents]
      .filter((agent) => !agent.archivedAt && !agent.background)
      .filter((agent) => agentRef(host.serverId, agent.id) !== input.granted)
      .sort((a, b) => b.lastActivityAt.getTime() - a.lastActivityAt.getTime());
    if (agents.length === 0) continue;
    sections.push({
      serverId: host.serverId,
      hostName: host.hostName,
      candidates: agents.map((agent) => {
        const ref = agentRef(host.serverId, agent.id);
        return {
          ref,
          title: agent.title?.trim() || input.untitled,
          workspaceName: agent.workspaceId ? host.workspaceName(agent.workspaceId) : null,
          granted: covered.has(ref),
        };
      }),
    });
  }
  return sections;
}

/** The targets of a grant as titles, in the grant's order; unknown agents show their id. */
export function grantTargetTitles(
  grant: PermissionGrant,
  titleOf: (ref: string) => string | null,
): string[] {
  return grant.targets.map((ref) => titleOf(ref) ?? parseAgentRef(ref)?.agentId ?? ref);
}
