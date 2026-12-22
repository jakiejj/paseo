// Rust builds: a checkout's status from the subscription store. The `jj.status` topic of the
// workspace at `cwd` maps through view-models/git-status.ts; the `workspaces` and `projects`
// topics it needs are the ones the workspace feed holds (workspace-feed.rust.ts), so this shares
// their subscriptions. Each new status is pushed, so nothing polls.

import { subscriptionHostKey } from "@/subscriptions/host-key";
import { subscriptions, type TopicState } from "@/subscriptions/store";
import { jjStatusTopic } from "@/rust-v2/topics";
import type { WorkspaceJj } from "@/rust-v2/wire";
import { projectsTopic, workspacesTopic } from "@/subscriptions/topics";
import type { WireWorkspace } from "@/subscriptions/wire";
import { type CheckoutStatus, toCheckoutStatus } from "@/view-models/git-status";
import { isVcsProject } from "@/view-models/workspace-vcs";

const NO_PARAMS = {};
const MISSING = Symbol("missing");

function trimSlash(path: string): string {
  return path.length > 1 ? path.replace(/[\\/]+$/, "") : path;
}

function valueOf<T>(state: TopicState<T>): T | null {
  return state.status === "loading" ? null : state.value;
}

/**
 * The daemon refuses `jj.status` with `failed_precondition` for a directory that is not a jj
 * workspace, including one `jj workspace forget` removed. Waiting would never get a status.
 */
function isNotRepo(state: TopicState<WorkspaceJj>): boolean {
  if (state.status === "live" || !state.error) return false;
  const code = Reflect.get(state.error, "code");
  return code === "failed_precondition" || code === "bad_request" || code === "not_found";
}

export interface CheckoutStatusWatch {
  status(status: CheckoutStatus): void;
  /** No workspace on the host is at `cwd`. */
  missing(): void;
}

/** Calls `watch` with each new status of the checkout at `cwd`; returns the stop. */
export function watchCheckoutStatus(
  serverId: string,
  cwd: string,
  watch: CheckoutStatusWatch,
): () => void {
  const host = subscriptionHostKey(serverId);
  const want = trimSlash(cwd);
  const releaseDirectory = [
    subscriptions.acquire(host, workspacesTopic, NO_PARAMS),
    subscriptions.acquire(host, projectsTopic, NO_PARAMS),
  ];
  let held: { workspaceId: string; params: { workspace_id: string }; release: () => void } | null =
    null;
  let last: readonly unknown[] = [];

  const holdStatus = (workspace: WireWorkspace) => {
    if (held?.workspaceId === workspace.id) return held.params;
    held?.release();
    const params = { workspace_id: workspace.id };
    held = {
      workspaceId: workspace.id,
      params,
      release: subscriptions.acquire(host, jjStatusTopic, params),
    };
    return params;
  };

  const project = () => {
    const workspaces = valueOf(subscriptions.read(host, workspacesTopic, NO_PARAMS));
    const projects = valueOf(subscriptions.read(host, projectsTopic, NO_PARAMS));
    if (!workspaces || !projects) return;
    let workspace: WireWorkspace | undefined;
    for (const ws of workspaces.values()) {
      if (!ws.archived && trimSlash(ws.path) === want) workspace = ws;
    }
    if (!workspace) {
      if (last[0] === MISSING) return;
      last = [MISSING];
      held?.release();
      held = null;
      watch.missing();
      return;
    }
    const owner = projects.get(workspace.project_id);
    let status: WorkspaceJj | null = null;
    if (!workspace.project_id && !workspace.jj) {
      held?.release();
      held = null;
    } else if (isVcsProject(owner)) {
      const state = subscriptions.read(host, jjStatusTopic, holdStatus(workspace));
      if (!isNotRepo(state)) {
        status = valueOf(state);
        if (!status) return;
      }
    }
    const next = [workspace, owner, status];
    if (next.every((value, i) => value === last[i])) return;
    last = next;
    watch.status(toCheckoutStatus(cwd, status, workspace, owner));
  };

  const unsubscribe = subscriptions.subscribe(project);
  project();
  return () => {
    unsubscribe();
    held?.release();
    for (const release of releaseDirectory) release();
  };
}
