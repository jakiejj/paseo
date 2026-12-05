// Rust builds: the daemon has no diff stream. Diff once with `jj.diff`, then again whenever the
// workspace's `jj.status` topic moves (every operation that touches the repo). The topics are the subscription store's, shared with the
// workspace feed and checkout status, so this opens no subscription of its own.

import type { DiffState } from "@getpaseo/client";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { getTopicSource } from "@/subscriptions/source";
import { subscriptions, type TopicState } from "@/subscriptions/store";
import { jjStatusTopic } from "@/rust-v2/topics";
import { jjDiffSchema, type WorkspaceJj } from "@/rust-v2/wire";
import { workspacesTopic } from "@/subscriptions/topics";
import type { WireWorkspace } from "@/subscriptions/wire";
import { jjDiffParams, toParsedDiffFile } from "@/view-models/git-diff";
import type {
  CheckoutDiffClient,
  CheckoutDiffCompare,
  CheckoutDiffObserver,
} from "./checkout-diff-observation";

export type {
  CheckoutDiffClient,
  CheckoutDiffCompare,
  CheckoutDiffObserver,
} from "./checkout-diff-observation";

const NO_PARAMS = {};
/** The old client reports "" for a sha it does not know. */
const NO_SHAS = { baseSha: "", headSha: "", mergeBaseSha: "" };

function trimSlash(path: string): string {
  return path.length > 1 ? path.replace(/[\\/]+$/, "") : path;
}

function valueOf<T>(state: TopicState<T>): T | undefined {
  return state.status === "loading" ? undefined : state.value;
}

export function observeCheckoutDiff(
  client: CheckoutDiffClient,
  serverId: string,
  compare: CheckoutDiffCompare,
  observer: CheckoutDiffObserver,
): () => void {
  const source = getTopicSource(client);
  if (!source) {
    observer.error(new Error("Not connected to the host"));
    return () => {};
  }
  const host = subscriptionHostKey(serverId);
  const want = trimSlash(compare.cwd);
  const releaseWorkspaces = subscriptions.acquire(host, workspacesTopic, NO_PARAMS);
  let status: { params: { workspace_id: string }; release: () => void } | null = null;
  let lastStatus: unknown;
  /** The newest status; a diff that runs again after one in flight reads it. */
  let latest: WorkspaceJj | null = null;
  let stopped = false;
  let revision = 0;
  let inFlight = false;
  let again = false;

  const stop = () => {
    if (stopped) return;
    stopped = true;
    unsubscribe();
    status?.release();
    releaseWorkspaces();
  };
  const fail = (error: unknown) => {
    if (stopped) return;
    stop();
    observer.error(error);
  };

  const refresh = async (workspaceId: string, jj: WorkspaceJj) => {
    latest = jj;
    if (inFlight) {
      again = true;
      return;
    }
    inFlight = true;
    try {
      do {
        again = false;
        const params = jjDiffParams(compare, latest);
        const answer = await source.call("jj.diff", { workspace_id: workspaceId, ...params });
        if (stopped) return;
        const parsed = jjDiffSchema.safeParse(answer);
        if (!parsed.success) throw new Error(`jj.diff: ${parsed.error.message}`);
        revision += 1;
        const state: DiffState = {
          phase: "ready",
          revision,
          resolved: NO_SHAS,
          diffTooLarge: false,
          files: parsed.data.files.map(toParsedDiffFile),
        };
        observer.diff(state);
        // The observer may stop the observation from its callback.
        if (stopped) return;
      } while (again);
    } catch (error) {
      fail(error);
    } finally {
      inFlight = false;
    }
  };

  const project = () => {
    if (stopped) return;
    const workspaces = valueOf(subscriptions.read(host, workspacesTopic, NO_PARAMS));
    if (!workspaces) return;
    let workspace: WireWorkspace | undefined;
    for (const ws of workspaces.values()) {
      if (!ws.archived && trimSlash(ws.path) === want) workspace = ws;
    }
    if (!workspace) {
      fail(new Error(`No workspace at ${compare.cwd}`));
      return;
    }
    if (status?.params.workspace_id !== workspace.id) {
      status?.release();
      const statusParams = { workspace_id: workspace.id };
      status = {
        params: statusParams,
        release: subscriptions.acquire(host, jjStatusTopic, statusParams),
      };
      lastStatus = undefined;
    }
    const state = subscriptions.read(host, jjStatusTopic, status.params);
    if (state.status !== "live") {
      // `bad_request` / `not_found`: not a jj repo, so there is no diff.
      const code = state.error ? Reflect.get(state.error, "code") : undefined;
      if (code === "bad_request" || code === "not_found") fail(state.error);
      return;
    }
    if (state.value === lastStatus) return;
    lastStatus = state.value;
    void refresh(workspace.id, state.value);
  };

  const unsubscribe = subscriptions.subscribe(project);
  project();
  return stop;
}
