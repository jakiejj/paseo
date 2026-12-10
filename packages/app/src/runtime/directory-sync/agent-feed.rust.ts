// Rust builds: the agent directory from the subscription store (DESIGN.md D10 stage 3). The
// `agents`, `attention`, `workspaces` and `projects` topics map through view-models/agent.ts into
// the session store, replacing the adapter's `fetch_agents` emulation. What the topics lack
// (permissions, options, modes, turn start) comes from rust-agent-extras.ts while the feed is held.

import { subscriptions } from "@/subscriptions/store";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { getTopicSource, type TopicSource } from "@/subscriptions/source";
import {
  agentsTopic,
  attentionTopic,
  projectsTopic,
  workspacesTopic,
} from "@/subscriptions/topics";
import type { Collection } from "@/subscriptions/collection";
import type { TopicDefinition } from "@/subscriptions/store";
import { toAgent, type Agent, type AgentExtras } from "@/view-models/agent";
import { attentionByAgent } from "@/view-models/attention";
import { agentTimelineTopic } from "@/subscriptions/timeline";
import { openTurnStartedAt } from "@/view-models/timeline";
import type { AgentFeed, AgentFeedCommit, CreateAgentFeed } from "./agent-feed-contract";
import { RustAgentExtras } from "./rust-agent-extras";

const NO_PARAMS = {};
const TOPICS: TopicDefinition<Collection<unknown>>[] = [
  agentsTopic,
  attentionTopic,
  workspacesTopic,
  projectsTopic,
];
const NO_EXTRAS: AgentExtras = { pendingPermissions: [] };

class StoreAgentFeed implements AgentFeed {
  private held: (() => void)[] = [];
  private stopWatching: (() => void) | null = null;
  private source: TopicSource | null = null;
  /**
   * Agent fields outside the `agents` topic (pending permissions, the prompt time, provider modes,
   * session options), read with calls while the directory is held.
   */
  private extras: RustAgentExtras | null = null;
  /** The topic values last projected; a store change that leaves them all alone is skipped. */
  private projected: readonly unknown[] = [];
  /** Each agent's last read open-turn start, kept while its timeline items are unchanged. */
  private turnStartCache = new Map<string, TurnStart>();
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
    this.stopExtras();
    if (this.held.length > 0) this.startExtras();
  }

  async refresh(): Promise<Map<string, Agent>> {
    this.hold();
    await Promise.all(
      TOPICS.map((topic) => subscriptions.whenLive(this.hostKey, topic, NO_PARAMS)),
    );
    return this.project(true) ?? new Map();
  }

  release(): void {
    this.stopWatching?.();
    this.stopWatching = null;
    for (const release of this.held) release();
    this.held = [];
    this.projected = [];
    this.turnStartCache = new Map();
    this.stopExtras();
  }

  dispose(): void {
    this.release();
    this.source = null;
    subscriptions.setSource(this.hostKey, null);
  }

  private startExtras(): void {
    if (!this.source || this.extras) return;
    this.extras = new RustAgentExtras(this.source, () => this.project(true));
  }

  private stopExtras(): void {
    this.extras?.dispose();
    this.extras = null;
    this.turnStartCache.clear();
  }

  private hold(): void {
    if (this.held.length > 0) return;
    this.held = TOPICS.map((topic) => subscriptions.acquire(this.hostKey, topic, NO_PARAMS));
    this.startExtras();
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
    this.extras?.sync(agents, attention);
    const turnStarts = this.readTurnStarts(agents);
    const values = [agents, attention, workspaces, projects, ...turnStarts];
    if (
      !force &&
      values.length === this.projected.length &&
      values.every((value, i) => value === this.projected[i])
    ) {
      return null;
    }
    this.projected = values;
    const startedAt = new Map(
      turnStarts.flatMap((entry) => (entry.at === undefined ? [] : [[entry.id, entry.at]])),
    );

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
          extras: withTurnStart(this.extras?.get(agent.id) ?? NO_EXTRAS, startedAt.get(agent.id)),
        }),
      );
    }
    return this.commit(next);
  }

  /**
   * The open turn's start, from the prompt that opened it, for each agent whose timeline the store
   * holds (a chat is showing it). Others keep the status change time (rust-agent-extras.ts).
   */
  private readTurnStarts(agents: Collection<WireAgentValue>): TurnStart[] {
    const starts: TurnStart[] = [];
    // Rebuilt on each read, so it holds only the timelines held now, not every agent ever shown.
    const cache = new Map<string, TurnStart>();
    for (const agent of agents.values()) {
      if (agent.archived) continue;
      const state = subscriptions.read(this.hostKey, agentTimelineTopic, { id: agent.id });
      if (state.status === "loading") continue;
      const previous = this.turnStartCache.get(agent.id);
      if (previous?.agent !== agent) this.extras?.loadOptions(agent);
      if (previous?.agent === agent && previous.items === state.value.items) {
        cache.set(agent.id, previous);
        starts.push(previous);
        continue;
      }
      const start: TurnStart = {
        id: agent.id,
        agent,
        items: state.value.items,
        at: openTurnStartedAt(state.value.items),
      };
      cache.set(agent.id, start);
      starts.push(start);
    }
    this.turnStartCache = cache;
    return starts;
  }
}

type WireAgentValue = Parameters<typeof toAgent>[0];

interface TurnStart {
  id: string;
  agent: WireAgentValue;
  items: readonly unknown[];
  at: number | undefined;
}

function withTurnStart(extras: AgentExtras, at: number | undefined): AgentExtras {
  return at === undefined ? extras : { ...extras, lastUserMessageAt: at };
}

export const createAgentFeed: CreateAgentFeed = (serverId, commit) =>
  new StoreAgentFeed(serverId, commit);
