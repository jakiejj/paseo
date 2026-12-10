// Rust builds: the agent fields the `agents` topic does not carry (view-models/agent.ts
// `AgentExtras`), read with calls on the host as the agents change. The agent feed
// (agent-feed.rust.ts) owns one per connection.

import type { AgentPermissionRequest } from "@getpaseo/protocol/agent-types";
import type { Collection } from "@/subscriptions/collection";
import type { TopicSource } from "@/subscriptions/source";
import {
  wireOptionsList,
  wirePendingPermission,
  wireProviderModes,
  wireTimelinePage,
  type WireAgent,
  type WireAgentOption,
  type WireAttention,
  type WireChoice,
  type WirePendingPermission,
} from "@/subscriptions/wire";
import type { AgentExtras } from "@/view-models/agent";
import { toPermissionRequest } from "@/view-models/permission";
import { isLimitExceededError, limitRetryDelayMs } from "../host-probe-limits";

const NO_PERMISSIONS: AgentPermissionRequest[] = [];
const OPTION_CHANGES = new Set(["agent.set_option", "agent.set_model", "agent.set_mode"]);

function isTurnOpen(agent: WireAgent): boolean {
  return agent.status === "running" || agent.status === "blocked";
}

interface PermissionCard {
  row: WirePendingPermission;
  request: AgentPermissionRequest;
}

function permissionAttentionChanged(
  before: Collection<WireAttention> | undefined,
  after: Collection<WireAttention> | undefined,
): boolean {
  if (before === after) return false;
  const pending = (item: WireAttention) => item.kind === "permission_pending";
  return (
    Array.from(after?.values() ?? []).some(
      (item) => pending(item) && before?.get(item.id) !== item,
    ) ||
    Array.from(before?.values() ?? []).some(
      (item) => pending(item) && after?.get(item.id)?.kind !== "permission_pending",
    )
  );
}

export class RustAgentExtras {
  private agents: Collection<WireAgent> | null = null;
  private attention?: Collection<WireAttention>;
  /** Pending permission cards by agent id, then request id, from `agent.permissions`. */
  private permissions = new Map<string, Map<string, AgentPermissionRequest>>();
  /** The `agent.permissions` refetch in flight, and whether another is wanted after it. */
  private permissionsLoad: Promise<void> | null = null;
  private permissionsDirty = false;
  /** `agent.options.list` per agent with the `set_option` capability. */
  private readonly options = new Map<string, WireAgentOption[]>();
  /** The latest `agent.options.list` per agent; an older answer arriving after it is dropped. */
  private readonly optionsFetch = new Map<string, object>();
  /** Each provider's modes from `provider.list`; null until loaded. */
  private providerModes: Map<string, WireChoice[]> | null = null;
  private providersLoading = false;
  /**
   * When each agent's turn in progress began: its status turning `running` (the daemon sets it
   * with the prompt's user item). The feed prefers the prompt's time from a held timeline.
   */
  private readonly turnStarts = new Map<string, number>();
  /** One stable extras object per agent until something in it changes. */
  private readonly cache = new Map<string, AgentExtras>();
  private disposed = false;
  private readonly stopCalls: (() => void) | null;

  constructor(
    private readonly source: TopicSource,
    /** Called after extras change outside `sync`, from a call's answer. */
    private readonly onChange: () => void,
  ) {
    // Setting an option or the model changes the session's options without an `agents` upsert.
    this.stopCalls =
      source.onCalled?.((method, params) => {
        if (!OPTION_CHANGES.has(method)) return;
        const id = (params as { id?: unknown } | null)?.id;
        if (typeof id === "string" && (this.options.has(id) || this.optionsFetch.has(id))) {
          void this.fetchOptions(id);
        }
      }) ?? null;
  }

  /**
   * Times turns and refetches cards when agents or permission attention change.
   */
  sync(agents: Collection<WireAgent>, attention?: Collection<WireAttention>): void {
    if (this.disposed) return;
    const attentionChanged = permissionAttentionChanged(this.attention, attention);
    this.attention = attention;
    const agentsChanged = this.syncAgents(agents);
    if (attentionChanged || agentsChanged) void this.refreshPermissions();
  }

  private syncAgents(agents: Collection<WireAgent>): boolean {
    const prev = this.agents;
    if (agents === prev) return false;
    this.agents = agents;
    if (!this.providerModes) this.loadProviders();
    let refetch = prev === null;
    for (const agent of agents.values()) {
      const before = prev?.get(agent.id);
      if (before === agent) continue;
      this.cache.delete(agent.id);
      if (!isTurnOpen(agent)) this.turnStarts.delete(agent.id);
      else if (before && !isTurnOpen(before)) this.turnStarts.set(agent.id, agent.updated_at);
      // Raising or answering a permission upserts the agent.
      if (
        agent.status === "blocked" ||
        before?.status === "blocked" ||
        this.permissions.has(agent.id)
      ) {
        refetch = true;
      }
    }
    for (const id of prev?.keys() ?? []) {
      if (agents.has(id)) continue;
      if (this.permissions.has(id)) refetch = true;
      this.options.delete(id);
      this.optionsFetch.delete(id);
      this.turnStarts.delete(id);
      this.cache.delete(id);
    }
    return refetch;
  }

  get(agentId: string): AgentExtras {
    const cached = this.cache.get(agentId);
    if (cached) return cached;
    const agent = this.agents?.get(agentId);
    const pending = this.permissions.get(agentId);
    const turnStart = agent && isTurnOpen(agent) ? this.turnStarts.get(agentId) : undefined;
    const providerModes = agent ? this.providerModes?.get(agent.provider) : undefined;
    const options = this.options.get(agentId);
    const extras: AgentExtras = {
      pendingPermissions: pending ? Array.from(pending.values()) : NO_PERMISSIONS,
      ...(turnStart !== undefined ? { lastUserMessageAt: turnStart } : {}),
      ...(providerModes ? { providerModes } : {}),
      ...(options ? { options } : {}),
    };
    this.cache.set(agentId, extras);
    return extras;
  }

  dispose(): void {
    this.disposed = true;
    this.stopCalls?.();
  }

  private changed(agentIds: Iterable<string> | null): void {
    if (this.disposed) return;
    if (agentIds === null) this.cache.clear();
    else for (const id of agentIds) this.cache.delete(id);
    this.onChange();
  }

  private loadProviders(): void {
    if (this.providersLoading) return;
    this.providersLoading = true;
    this.source
      .call("provider.list", { probe: false })
      .then((value) => {
        const parsed = wireProviderModes.safeParse(value);
        if (parsed.success) {
          this.providerModes = new Map(parsed.data.map((p) => [p.id, p.modes]));
          this.changed(null);
        }
        return null;
      })
      .catch(() => {})
      .finally(() => {
        this.providersLoading = false;
      });
  }

  loadOptions(agent: WireAgent): void {
    if (this.disposed || !agent.capabilities.includes("set_option")) return;
    if (this.options.has(agent.id) || this.optionsFetch.has(agent.id)) return;
    void this.fetchOptions(agent.id);
  }

  private async fetchOptions(agentId: string): Promise<void> {
    const fetch = {};
    this.optionsFetch.set(agentId, fetch);
    const latest = () => this.optionsFetch.get(agentId) === fetch;
    const canApply = () => latest() && !this.disposed && this.agents?.has(agentId);
    const call = () => this.source.call("agent.options.list", { id: agentId });
    try {
      const result = await call().catch(async (error: unknown) => {
        if (!isLimitExceededError(error) || !canApply()) throw error;
        await new Promise((resolve) => setTimeout(resolve, limitRetryDelayMs(0)));
        if (!canApply()) throw error;
        return call();
      });
      const parsed = wireOptionsList.safeParse(result);
      if (!canApply() || !parsed.success) return;
      this.options.set(agentId, parsed.data.options);
      this.changed([agentId]);
    } catch {
      // An upsert or reopening the chat can try again.
    } finally {
      if (latest()) this.optionsFetch.delete(agentId);
    }
  }

  /**
   * Refetches `agent.permissions` (every agent in scope). Calls while one is in flight coalesce
   * into one more fetch after it.
   */
  private refreshPermissions(): Promise<void> {
    if (this.permissionsLoad) {
      this.permissionsDirty = true;
      return this.permissionsLoad;
    }
    const load = async () => {
      do {
        this.permissionsDirty = false;
        const parsed = wirePendingPermission
          .array()
          .safeParse(await this.source.call("agent.permissions", {}));
        if (!parsed.success || this.disposed) return;
        this.applyPermissions(parsed.data);
      } while (this.permissionsDirty && !this.disposed);
    };
    this.permissionsLoad = load()
      .catch(() => {})
      .finally(() => {
        this.permissionsLoad = null;
      });
    return this.permissionsLoad;
  }

  /** Show the approval from its row first. Timeline details can arrive independently. */
  private applyPermissions(rows: WirePendingPermission[]): void {
    const next = new Map<string, Map<string, AgentPermissionRequest>>();
    const fresh = new Map<string, PermissionCard[]>();
    for (const row of rows) {
      const known = this.permissions.get(row.agent_id)?.get(row.request_id);
      const provider = this.agents?.get(row.agent_id)?.provider ?? "unknown";
      const request = known ?? toPermissionRequest(row, provider);
      let byId = next.get(row.agent_id);
      if (!byId) next.set(row.agent_id, (byId = new Map()));
      byId.set(row.request_id, request);
      if (!known) {
        let cards = fresh.get(row.agent_id);
        if (!cards) fresh.set(row.agent_id, (cards = []));
        cards.push({ row, request });
      }
    }
    const touched = new Set<string>();
    for (const id of new Set([...next.keys(), ...this.permissions.keys()])) {
      const before = this.permissions.get(id);
      const after = next.get(id);
      if (
        before?.size !== after?.size ||
        Array.from(after?.keys() ?? []).some((requestId) => !before?.has(requestId))
      ) {
        touched.add(id);
      }
    }
    this.permissions = next;
    if (touched.size > 0) this.changed(touched);
    for (const [id, cards] of fresh) void this.enrichPermissions(id, cards).catch(() => {});
  }

  private async enrichPermissions(id: string, cards: PermissionCard[]): Promise<void> {
    const result = wireTimelinePage.safeParse(
      await this.source.call("agent.timeline.page", { id }),
    );
    const pending = this.permissions.get(id);
    if (!result.success || this.disposed || !pending) return;
    let changed = false;
    for (const { row, request } of cards) {
      if (pending.get(row.request_id) !== request) continue;
      const item = result.data.items.find((entry) => entry.id === row.item_id);
      const tool = row.tool_call_id
        ? result.data.items.find(
            (entry) => entry.kind === "tool_call" && entry.data.tool_call_id === row.tool_call_id,
          )
        : undefined;
      if (!item && !tool) continue;
      pending.set(row.request_id, toPermissionRequest(row, request.provider, item, tool));
      changed = true;
    }
    if (changed) this.changed([id]);
  }
}
