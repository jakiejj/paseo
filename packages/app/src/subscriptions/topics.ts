// The Rust daemon's topics the app holds in the subscription store.

import { collectionTopic } from "./collection";
import { valueTopic } from "./value";
import {
  wireAgent,
  wireAttention,
  wireCloneProgress,
  wireFileContent,
  wireGitStatus,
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
/** The cluster's hosts as the subscribed host sees them; refused outside a cluster. */
export const hostsTopic = collectionTopic("hosts", wireHostStatus);
export const terminalsTopic = collectionTopic("terminals", wireTerminal);
export const workspaceSetupsTopic = collectionTopic("workspace.setups", wireSetupSummary);
/** One workspace's setup run, `{workspace_id}`; null before any run. */
export const workspaceSetupTopic = valueTopic("workspace.setup", wireWorkspaceSetup.nullable());
/** One `project.clone`'s progress, `{clone_id}`; subscribe before the call. Ends after done/failed. */
export const cloneTopic = valueTopic("clone", wireCloneProgress);
/** One workspace's git status, `{workspace_id}`; closes `bad_request` outside a git checkout. */
export const gitStatusTopic = valueTopic("git.status", wireGitStatus);
/** One file's content, `{workspace_id, path}`; closes `not_found` when the file is deleted. */
export const fileTopic = valueTopic("fs.file", wireFileContent);
/** One agent's timeline, `{id}`; resumes with `since_rev` (see ./timeline.ts). */
export { agentTimelineTopic } from "./timeline";
