// The Rust daemon's topics the app holds in the subscription store.

import type { Topics } from "@paseo-rs/client";
import { z } from "zod";
import { collectionTopic } from "./collection";
import { valueTopic } from "./value";
import {
  wireAgent,
  wireAttention,
  wireBackgroundWork,
  wireCloneProgress,
  wireFileContent,
  wireHeartbeatCount,
  wireHostStatus,
  wireProject,
  wireSetupSummary,
  wireTerminal,
  wireWorkspace,
  wireWorkspaceSetup,
} from "./wire";

export const agentsTopic = collectionTopic("agents", wireAgent);
export const attentionTopic = collectionTopic("attention", wireAttention);
export const workspacesTopic = collectionTopic("workspaces", wireWorkspace);
export const projectsTopic = collectionTopic("projects", wireProject);
/** The cluster's hosts as the subscribed host sees them; including the standalone host. */
export const hostsTopic = collectionTopic("hosts", wireHostStatus);
export const terminalsTopic = collectionTopic("terminals", wireTerminal);
/** Active heartbeats per agent, for the sidebar's heartbeat count (capability `heartbeat_counts`). */
export const HEARTBEAT_COUNTS = "heartbeat_counts";
export const heartbeatsTopic = collectionTopic("heartbeats", wireHeartbeatCount);
export const workspaceScriptsTopic = valueTopic(
  "workspace.scripts",
  z.array(z.string()) satisfies z.ZodType<Topics["workspace.scripts"]["snapshot"]>,
);
const summaries = collectionTopic("workspace.setups", wireSetupSummary);
export const workspaceSetupsTopic: typeof summaries = {
  ...summaries,
  delta(previous, value) {
    const next = summaries.delta(previous, value);
    for (const [id, summary] of next) {
      const prior = previous.get(id);
      if (
        prior !== summary &&
        prior?.started_at != null &&
        summary.started_at != null &&
        prior.started_at > summary.started_at
      )
        return previous;
    }
    return next;
  },
};
/** One workspace's setup run, `{workspace_id}`; null before any run. */
const setup = valueTopic("workspace.setup", wireWorkspaceSetup.nullable());
export const workspaceSetupTopic: typeof setup = {
  ...setup,
  delta(previous, value) {
    const next = setup.delta(previous, value);
    return next && previous && previous.started_at > next.started_at ? previous : next;
  },
};
/** One agent's background tasks, keyed by `{id}`; snapshots and deltas are full inventories. */
export const backgroundWorkTopic = valueTopic("agent.tasks", wireBackgroundWork);
/** One `project.clone`'s progress, `{clone_id}`; subscribe before the call. Ends after done/failed. */
export const cloneTopic = valueTopic("clone", wireCloneProgress);
/** One file's content, `{cwd, path}`; closes `not_found` when the file is deleted. */
export const fileTopic = valueTopic("fs.file", wireFileContent);
/** One agent's timeline, `{id}`; resumes with `since_rev` (see ./timeline.ts). */
export { agentTimelineTopic } from "./timeline";
