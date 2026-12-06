import type { WireAttention } from "@/subscriptions/wire";
import type { ProjectTrust } from "./client";

/** A `project_untrusted` attention item: its target is the project path. */
export interface UntrustedProject {
  path: string;
  workspaceId: string;
}

/** The `project_untrusted` items of the `attention` topic, ordered by path then workspace. */
export function untrustedProjects(attention: Iterable<WireAttention>): UntrustedProject[] {
  const projects: UntrustedProject[] = [];
  for (const item of attention) {
    if (item.kind === "project_untrusted")
      projects.push({ path: item.target, workspaceId: item.workspace_id });
  }
  return projects.sort(
    (a, b) => a.path.localeCompare(b.path) || a.workspaceId.localeCompare(b.workspaceId),
  );
}

/**
 * The untrusted project path for the active workspace: a `project_untrusted` attention item raised
 * for this workspace, or for its project root.
 */
export function selectUntrustedProjectPath(
  projects: readonly UntrustedProject[],
  workspace: { workspaceId: string; projectRootPath: string },
): string | null {
  const root = workspace.projectRootPath.trim();
  const match =
    projects.find((project) => project.workspaceId === workspace.workspaceId) ??
    (root ? projects.find((project) => project.path === root) : undefined);
  return match?.path ?? null;
}

export type TrustSectionKey = "setup" | "teardown" | "scripts" | "mcp";

const TRUST_SECTION_KEYS: Record<string, TrustSectionKey> = {
  "worktree.setup": "setup",
  setup: "setup",
  "worktree.teardown": "teardown",
  teardown: "teardown",
  scripts: "scripts",
  mcp: "mcp",
};

/** What to ask before trusting: nothing when there is nothing gated left to trust. */
export type TrustPlan =
  | { kind: "nothing" }
  | { kind: "confirm"; hash: string; sections: (TrustSectionKey | string)[] };

/**
 * Sections come back as the daemon names them (`worktree.setup`, `scripts`, …); known ones map to a
 * label key and unknown ones pass through by name.
 */
export function planProjectTrust(status: ProjectTrust): TrustPlan {
  if (status.trusted || status.hash === null) {
    return { kind: "nothing" };
  }
  const sections = Array.from(
    new Set(status.sections.map((section) => TRUST_SECTION_KEYS[section] ?? section)),
  );
  return { kind: "confirm", hash: status.hash, sections };
}

export function isTrustSectionKey(section: string): section is TrustSectionKey {
  return (
    section === "setup" || section === "teardown" || section === "scripts" || section === "mcp"
  );
}

/** The last path segment, for the confirmation title. */
export function projectNameFromPath(path: string): string {
  const parts = path.split(/[\\/]+/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

/** `conflict`: the project's trust hash changed since the review, so the daemon refused the trust. */
export function isTrustConflict(error: unknown): boolean {
  return error instanceof Error && Reflect.get(error, "code") === "conflict";
}

/**
 * The trust flow for one project path. Async results carry the path they were started for, and the
 * reducer drops any that no longer match, so a slow review can't open the sheet for another project.
 */
export type TrustFlow =
  | { kind: "idle"; path: string | null; notice: "failed" | "nothing" | null }
  | { kind: "reviewing"; path: string; changed: boolean }
  | { kind: "confirming" | "trusting"; path: string; review: TrustReview; changed: boolean };

export interface TrustReview {
  /** The status hash the sections were read at; the daemon refuses the trust if it changed. */
  hash: string;
  sections: (TrustSectionKey | string)[];
}

export type TrustFlowAction =
  /** `changed`: the review runs again because the trust hit a conflict. */
  | { type: "review"; path: string; changed: boolean }
  | { type: "reviewed"; path: string; plan: TrustPlan }
  | { type: "trust" }
  | { type: "trusted"; path: string }
  | { type: "failed"; path: string }
  | { type: "cancel" };

export const IDLE_TRUST_FLOW: TrustFlow = { kind: "idle", path: null, notice: null };

export function reduceTrustFlow(state: TrustFlow, action: TrustFlowAction): TrustFlow {
  switch (action.type) {
    case "review":
      return { kind: "reviewing", path: action.path, changed: action.changed };
    case "reviewed":
      if (state.kind !== "reviewing" || state.path !== action.path) return state;
      if (action.plan.kind === "nothing") {
        return { kind: "idle", path: action.path, notice: "nothing" };
      }
      return {
        kind: "confirming",
        path: action.path,
        review: { hash: action.plan.hash, sections: action.plan.sections },
        changed: state.changed,
      };
    case "trust":
      return state.kind === "confirming" ? { ...state, kind: "trusting" } : state;
    case "trusted":
      if (state.kind !== "trusting" || state.path !== action.path) return state;
      return { kind: "idle", path: action.path, notice: null };
    case "failed":
      if (state.kind === "idle" || state.path !== action.path) return state;
      return { kind: "idle", path: action.path, notice: "failed" };
    case "cancel":
      return { kind: "idle", path: state.path, notice: null };
  }
}

/** The flow as seen from `path`: a flow started for another project reads as idle. */
export function trustFlowForPath(state: TrustFlow, path: string | null): TrustFlow {
  return state.path === path ? state : IDLE_TRUST_FLOW;
}
