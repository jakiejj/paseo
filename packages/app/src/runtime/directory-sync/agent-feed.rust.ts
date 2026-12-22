import { subscriptions } from "@/subscriptions/store";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { getTopicSource, type TopicSource } from "@/subscriptions/source";
import {
  agentsTopic,
  attentionTopic,
  HEARTBEAT_COUNTS,
  heartbeatsTopic,
  projectsTopic,
  workspacesTopic,
} from "@/subscriptions/topics";
import type { Collection } from "@/subscriptions/collection";
import type { TopicDefinition } from "@/subscriptions/store";
import { toAgent, type Agent } from "@/view-models/agent";
import { attentionByAgent } from "@/view-models/attention";
import { wireProviderModes, type WireChoice } from "@/subscriptions/wire";
import { toPermissionRequest } from "@/view-models/permission";
import type { AgentFeed, AgentFeedCommit, CreateAgentFeed } from "./agent-feed-contract";

const NO_PARAMS = {};
const TOPICS: TopicDefinition<Collection<unknown>>[] = [
  agentsTopic,
  attentionTopic,
  workspacesTopic,
  projectsTopic,
];

class StoreAgentFeed implements AgentFeed {
  private topics = TOPICS;
  private held: (() => void)[] = [];
  private stopWatching: (() => void) | null = null;
  private source: TopicSource | null = null;
  private modes = new Map<string, WireChoice[]>();
  private projected: readonly unknown[] = [];
  private generation = 0;
  /**
   * The store key: `<clusterId>/<hostId>` for a cluster member. Fixed per host once computed
   * (subscriptions/host-key.ts), so it never moves.
   */
  private readonly hostKey: string;

  constructor(
    private readonly serverId: string,
    private readonly commit: AgentFeedCommit,
  ) {
    this.hostKey = subscriptionHostKey(serverId);
  }

  connect(client: object | null): void {
    const source = client ? getTopicSource(client) : null;
    subscriptions.setSource(this.hostKey, source);
    if (source === this.source) return;
    this.source = source;
    this.generation++;
    this.modes.clear();
    if (this.held.length > 0) this.loadModes();
  }

  async refresh(): Promise<Map<string, Agent>> {
    // An older session holder still publishes agent identity and turn changes.
    // agent_directory_live gates inline controls and permission decisions only.
    this.hold();
    await Promise.all(
      this.topics.map((topic) => subscriptions.whenLive(this.hostKey, topic, NO_PARAMS)),
    );
    return this.project(true) ?? new Map();
  }

  release(): void {
    this.stopWatching?.();
    this.stopWatching = null;
    for (const release of this.held) release();
    this.held = [];
    this.projected = [];

    this.generation++;
    this.modes.clear();
  }

  dispose(): void {
    this.release();
    this.source = null;
    subscriptions.setSource(this.hostKey, null);
  }

  private async loadModes(): Promise<void> {
    const generation = this.generation;
    try {
      const value = await this.source?.call("provider.list", { probe: false });
      if (this.generation !== generation) return;
      const result = wireProviderModes.safeParse(value);
      if (!result.success) return;
      this.modes = new Map(result.data.map((p) => [p.id, p.modes]));
    } catch {
      // Current mode remains visible when the catalog is unavailable.
      return;
    }
    this.project(true);
  }

  private hold(): void {
    const counts = this.source?.hasCapability?.(HEARTBEAT_COUNTS) === true;
    if (this.held.length > 0) {
      if (counts === this.topics.includes(heartbeatsTopic)) return;
      this.release();
    }
    this.topics = counts ? [...TOPICS, heartbeatsTopic] : TOPICS;
    this.held = this.topics.map((topic) => subscriptions.acquire(this.hostKey, topic, NO_PARAMS));
    void this.loadModes();
    this.stopWatching = subscriptions.subscribe(() => this.project(false));
  }

  /** Commits the directory once every topic has a value; null until then. */
  private project(force: boolean): Map<string, Agent> | null {
    if (this.held.length === 0) return null;
    const read = <T>(topic: TopicDefinition<Collection<T>>): Collection<T> | null => {
      const state = subscriptions.read(this.hostKey, topic, NO_PARAMS);
      return state.status === "loading" ? null : state.value;
    };
    const agents = read(agentsTopic);
    const attention = read(attentionTopic);
    const workspaces = read(workspacesTopic);
    const projects = read(projectsTopic);
    if (!agents || !attention || !workspaces || !projects) return null;
    const heartbeats = this.topics.includes(heartbeatsTopic) ? read(heartbeatsTopic) : null;
    const values = [agents, attention, workspaces, projects, heartbeats];
    if (
      !force &&
      values.length === this.projected.length &&
      values.every((value, i) => value === this.projected[i])
    ) {
      return null;
    }
    this.projected = values;
    const attentionFor = attentionByAgent(attention.values());
    const next = new Map<string, Agent>();
    for (const agent of agents.values()) {
      if (agent.archived) continue;
      const workspace = workspaces.get(agent.workspace_id);
      next.set(
        agent.id,
        toAgent(agent, {
          serverId: this.serverId,
          workspace,
          project: workspace ? projects.get(workspace.project_id) : undefined,
          attention: attentionFor.get(agent.id),
          extras: {
            heartbeatCount: heartbeats?.get(agent.id)?.count,
            lastUserMessageAt: agent.last_user_message_at,
            providerModes: this.modes.get(agent.provider),
            options: agent.controls,
            pendingPermissions: (agent.pending_permissions ?? []).flatMap((row) => {
              if (row.agent_id !== agent.id) return [];
              const review = row.review;
              if (
                review &&
                (review.agent_id !== agent.id ||
                  review.id !== row.item_id ||
                  review.data.request_id !== row.request_id)
              )
                return [];
              return [toPermissionRequest(row, agent.provider, review)];
            }),
          },
        }),
      );
    }
    return this.commit(next);
  }
}

export const createAgentFeed: CreateAgentFeed = (serverId, commit) =>
  new StoreAgentFeed(serverId, commit);
