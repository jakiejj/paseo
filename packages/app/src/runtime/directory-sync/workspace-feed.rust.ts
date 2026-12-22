// Rust builds: the workspace directory from the subscription store (DESIGN.md D10 stage 3). The
// `workspaces` and `projects` topics, plus the `agents`, `attention`, `terminals` and
// `workspace.setups` topics a row's status and setup tab come from, plus `heartbeats` for a host
// that serves it (capability `heartbeat_counts`), map through
// view-models/workspace.ts into the session store, replacing the adapter's `fetch_workspaces`
// emulation. The agent feed (agent-feed.rust.ts) holds the same entries; the store shares them.

import { subscriptions } from "@/subscriptions/store";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { getTopicSource, type TopicSource } from "@/subscriptions/source";
import {
  agentsTopic,
  attentionTopic,
  HEARTBEAT_COUNTS,
  heartbeatsTopic,
  projectsTopic,
  terminalsTopic,
  workspaceSetupsTopic,
  workspacesTopic,
} from "@/subscriptions/topics";
import type { Collection } from "@/subscriptions/collection";
import type { TopicDefinition } from "@/subscriptions/store";
import { toWorkspaceDirectory } from "@/view-models/workspace";
import type {
  CreateWorkspaceFeed,
  WorkspaceFeed,
  WorkspaceFeedCommit,
} from "./workspace-feed-contract";

const NO_PARAMS = {};
const TOPICS: TopicDefinition<Collection<unknown>>[] = [
  workspacesTopic,
  projectsTopic,
  agentsTopic,
  attentionTopic,
  terminalsTopic,
  workspaceSetupsTopic,
];

class StoreWorkspaceFeed implements WorkspaceFeed {
  private held: (() => void)[] = [];
  private source: TopicSource | null = null;
  private topics = TOPICS;
  private stopWatching: (() => void) | null = null;
  /** The topic values last projected; a store change that leaves them all alone is skipped. */
  private projected: readonly unknown[] = [];
  /**
   * The store key: `<clusterId>/<hostId>` for a cluster member. Fixed per host once computed
   * (subscriptions/host-key.ts), so it never moves.
   */
  private readonly hostKey: string;

  constructor(
    serverId: string,
    private readonly commit: WorkspaceFeedCommit,
  ) {
    this.hostKey = subscriptionHostKey(serverId);
  }

  connect(client: object | null): void {
    this.source = client ? getTopicSource(client) : null;
    subscriptions.setSource(this.hostKey, this.source);
  }

  async refresh(): Promise<void> {
    this.hold();
    await Promise.all(
      this.topics.map((topic) => subscriptions.whenLive(this.hostKey, topic, NO_PARAMS)),
    );
    this.project(true);
  }

  release(): void {
    this.stopWatching?.();
    this.stopWatching = null;
    for (const release of this.held) release();
    this.held = [];
    this.projected = [];
  }

  dispose(): void {
    this.release();
    subscriptions.setSource(this.hostKey, null);
  }

  private hold(): void {
    const counts = this.source?.hasCapability?.(HEARTBEAT_COUNTS) === true;
    if (this.held.length > 0) {
      if (counts === this.topics.includes(heartbeatsTopic)) return;
      this.release();
    }
    this.topics = counts ? [...TOPICS, heartbeatsTopic] : TOPICS;
    this.held = this.topics.map((topic) => subscriptions.acquire(this.hostKey, topic, NO_PARAMS));
    this.stopWatching = subscriptions.subscribe(() => this.project(false));
  }

  /** Commits the directory once every topic has a value. */
  private project(force: boolean): void {
    if (this.held.length === 0) return;
    const read = <T>(topic: TopicDefinition<Collection<T>>): Collection<T> | null => {
      const state = subscriptions.read(this.hostKey, topic, NO_PARAMS);
      return state.status === "loading" ? null : state.value;
    };
    const workspaces = read(workspacesTopic);
    const projects = read(projectsTopic);
    const agents = read(agentsTopic);
    const attention = read(attentionTopic);
    const terminals = read(terminalsTopic);
    const setups = read(workspaceSetupsTopic);
    const heartbeats = this.topics.includes(heartbeatsTopic) ? read(heartbeatsTopic) : null;
    if (!workspaces || !projects || !agents || !attention || !terminals || !setups) return;
    if (this.topics.includes(heartbeatsTopic) && !heartbeats) return;
    const values = [workspaces, projects, agents, attention, terminals, setups, heartbeats];
    if (!force && values.every((value, i) => value === this.projected[i])) return;
    this.projected = values;
    this.commit(
      toWorkspaceDirectory({
        workspaces: workspaces.values(),
        projects: projects.values(),
        agents: agents.values(),
        attention: attention.values(),
        terminals: terminals.values(),
        setups,
        ...(heartbeats ? { heartbeats: heartbeats.values() } : {}),
      }),
    );
  }
}

export const createWorkspaceFeed: CreateWorkspaceFeed = (serverId, commit) =>
  new StoreWorkspaceFeed(serverId, commit);
