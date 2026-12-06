// Rust builds: a host's terminal list from the subscription store (DESIGN.md D10 stage 3). The
// `terminals`, `workspaces` and `attention` topics map through view-models/terminal.ts, replacing
// the adapter's `observeTerminals` / `listTerminals` emulation. The host's source is set by its
// agent feed (runtime/directory-sync/agent-feed.rust.ts), which every connected host runs.

import type { Collection } from "@/subscriptions/collection";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { subscriptions, type TopicDefinition } from "@/subscriptions/store";
import { attentionTopic, terminalsTopic, workspacesTopic } from "@/subscriptions/topics";
import type { WireAttention, WireTerminal, WireWorkspace } from "@/subscriptions/wire";
import { toTerminalList, type TerminalListScope } from "@/view-models/terminal";
import type {
  TerminalDirectoryClient,
  TerminalDirectoryObserver,
  TerminalDirectoryPayload,
  TerminalDirectoryScope,
  TerminalListClient,
  TerminalListPayload,
} from "./directory";

const NO_PARAMS = {};
const TOPICS: TopicDefinition<Collection<unknown>>[] = [
  terminalsTopic,
  workspacesTopic,
  attentionTopic,
];

interface DirectoryTopics {
  terminals: Collection<WireTerminal>;
  workspaces: Collection<WireWorkspace>;
  attention: Collection<WireAttention>;
}

let nextRequestId = 0;

function readTopics(hostKey: string): DirectoryTopics | null {
  const read = <T>(topic: TopicDefinition<Collection<T>>): Collection<T> | null => {
    const state = subscriptions.read(hostKey, topic, NO_PARAMS);
    return state.status === "loading" ? null : state.value;
  };
  const terminals = read(terminalsTopic);
  const workspaces = read(workspacesTopic);
  const attention = read(attentionTopic);
  if (!terminals || !workspaces || !attention) return null;
  return { terminals, workspaces, attention };
}

/** A directory scope names its workspace by id or by path; a path no workspace has lists nothing. */
function listScope(
  scope: TerminalDirectoryScope,
  workspaces: Collection<WireWorkspace>,
): TerminalListScope | null {
  if (scope.workspaceId) return { workspaceId: scope.workspaceId };
  if (!scope.cwd) return { workspaceId: null };
  for (const workspace of workspaces.values()) {
    if (workspace.path === scope.cwd) return { workspaceId: workspace.id };
  }
  return null;
}

function list(scope: TerminalDirectoryScope, topics: DirectoryTopics) {
  const resolved = listScope(scope, topics.workspaces);
  return resolved ? toTerminalList(resolved, topics) : [];
}

function hold(hostKey: string): () => void {
  const releases = TOPICS.map((topic) => subscriptions.acquire(hostKey, topic, NO_PARAMS));
  return () => {
    for (const release of releases) release();
  };
}

export function observeTerminalDirectory(
  _client: TerminalDirectoryClient,
  scope: TerminalDirectoryScope,
  observer: TerminalDirectoryObserver,
): () => void {
  const hostKey = subscriptionHostKey(scope.serverId);
  const release = hold(hostKey);
  let projected: DirectoryTopics | null = null;
  const project = () => {
    const topics = readTopics(hostKey);
    if (!topics) return;
    if (
      projected &&
      projected.terminals === topics.terminals &&
      projected.workspaces === topics.workspaces &&
      projected.attention === topics.attention
    ) {
      return;
    }
    projected = topics;
    const payload: TerminalDirectoryPayload = {
      ...(scope.cwd ? { cwd: scope.cwd } : {}),
      ...(scope.workspaceId ? { workspaceId: scope.workspaceId } : {}),
      terminals: list(scope, topics),
    };
    observer.terminals(payload);
  };
  // The store reopens a failed subscription itself and keeps the last list meanwhile, so the
  // observation never ends with an error.
  const stopWatching = subscriptions.subscribe(project);
  project();
  return () => {
    stopWatching();
    release();
  };
}

export async function listTerminalDirectory(
  _client: TerminalListClient,
  scope: TerminalDirectoryScope,
): Promise<TerminalListPayload> {
  const hostKey = subscriptionHostKey(scope.serverId);
  const release = hold(hostKey);
  try {
    await Promise.all(TOPICS.map((topic) => subscriptions.whenLive(hostKey, topic, NO_PARAMS)));
    const topics = readTopics(hostKey);
    nextRequestId += 1;
    return {
      ...(scope.cwd ? { cwd: scope.cwd } : {}),
      terminals: topics ? list(scope, topics) : [],
      requestId: `terminal-directory-${nextRequestId}`,
    };
  } finally {
    release();
  }
}
