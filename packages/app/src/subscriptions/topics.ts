// The Rust daemon's collection topics the app holds in the subscription store.

import { collectionTopic } from "./collection";
import { valueTopic } from "./value";
import {
  wireAgent,
  wireAttention,
  wireFileContent,
  wireProject,
  wireSetupSummary,
  wireTerminal,
  wireWorkspace,
} from "./wire";

export const agentsTopic = collectionTopic("agents", wireAgent);
export const attentionTopic = collectionTopic("attention", wireAttention);
export const workspacesTopic = collectionTopic("workspaces", wireWorkspace);
export const projectsTopic = collectionTopic("projects", wireProject);
/** The cluster's hosts as the subscribed host sees them; refused outside a cluster. */
export const hostsTopic = collectionTopic("hosts", wireHostStatus);
export const terminalsTopic = collectionTopic("terminals", wireTerminal);
export const workspaceSetupsTopic = collectionTopic("workspace.setups", wireSetupSummary);
/** One file's content, `{workspace_id, path}`; closes `not_found` when the file is deleted. */
export const fileTopic = valueTopic("fs.file", wireFileContent);
