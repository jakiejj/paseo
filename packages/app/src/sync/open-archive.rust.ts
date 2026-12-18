import {
  ARCHIVE_HEAD_LIMIT,
  ArchivedAgentHead,
  ArchivedWorkspaceHead,
  type CollectionState,
  type SyncSnapshot,
} from "@getpaseo/client";
import type {
  ArchiveHeadMeta,
  ArchivedAgentHeadItem,
  ArchivedWorkspaceHeadItem,
} from "@getpaseo/protocol/messages";
import equal from "fast-deep-equal";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { subscriptions, type TopicState } from "@/subscriptions/store";
import { agentsTopic, projectsTopic, workspacesTopic } from "@/subscriptions/topics";
import type { WireAgent, WireProject, WireWorkspace } from "@/subscriptions/wire";
import type { SyncPartition } from "./host-store";

const NO_PARAMS = {};
const AGENTS_PER_WORKSPACE = 50;

type Head<T> = CollectionState<T, ArchiveHeadMeta>;

function head<T>(
  items: T[],
  meta: ArchiveHeadMeta,
  itemId: (row: T) => string,
  previous: Head<T> | null,
): Head<T> {
  // Directory changes include every active agent. Keep untouched archive rows stable.
  const byId = new Map<string, T>();
  let changed = !previous || previous.items.length !== items.length || !equal(previous.meta, meta);
  items.forEach((row, index) => {
    const key = itemId(row);
    const old = previous?.byId.get(key);
    if (old && equal(old, row)) items[index] = old;
    byId.set(key, items[index]);
    if (previous?.items[index] !== items[index]) changed = true;
  });
  return previous && !changed ? previous : { items, byId, meta };
}

function agentHead(
  agents: ReadonlyMap<string, WireAgent>,
  workspaceId: string,
  previous: Head<ArchivedAgentHeadItem> | null,
) {
  const rows = Array.from(agents.values())
    .filter((a) => a.workspace_id === workspaceId && a.archived && !a.parent)
    .sort((a, b) => b.updated_at - a.updated_at || a.id.localeCompare(b.id));
  const hasOlder = rows.length > ARCHIVE_HEAD_LIMIT;
  return head(
    rows.slice(0, ARCHIVE_HEAD_LIMIT).map((a) => ({
      id: a.id,
      title: a.title || null,
      provider: a.provider,
      archivedAt: new Date(a.updated_at).toISOString(),
    })),
    { hasOlder, complete: !hasOlder },
    ArchivedAgentHead.itemId,
    previous,
  );
}

function archiveTime(workspace: WireWorkspace) {
  return workspace.archived_at ?? workspace.created_at;
}

function workspaceHead(
  agents: ReadonlyMap<string, WireAgent>,
  workspaces: ReadonlyMap<string, WireWorkspace>,
  projects: ReadonlyMap<string, WireProject>,
  previous: Head<ArchivedWorkspaceHeadItem> | null,
) {
  // The cut must agree with workspace.archive.list's exclusive (time, id) cursor.
  const candidates = Array.from(workspaces.values())
    .filter((w) => w.archived && projects.has(w.project_id))
    .sort((a, b) => {
      const byTime = archiveTime(b) - archiveTime(a);
      if (byTime !== 0 || a.id === b.id) return byTime;
      return a.id < b.id ? -1 : 1;
    });
  const hasOlder = candidates.length > ARCHIVE_HEAD_LIMIT;
  const latest = candidates.slice(0, ARCHIVE_HEAD_LIMIT);
  const groups = new Map<string, WireAgent[]>();
  for (const w of latest) groups.set(w.id, []);
  for (const agent of agents.values()) groups.get(agent.workspace_id)?.push(agent);
  let complete = !hasOlder;
  const items = latest.map((w) => {
    const rows = groups.get(w.id)!;
    const lastUse = (agent: WireAgent) => agent.last_user_message_at ?? agent.created_at;
    rows.sort((a, b) => lastUse(b) - lastUse(a));
    const visible = rows.filter((a, index) => index === 0 || a.title.trim());
    if (visible.length > AGENTS_PER_WORKSPACE) complete = false;
    return {
      workspaceId: w.id,
      projectId: w.project_id,
      projectName: projects.get(w.project_id)!.name,
      name: w.title,
      branch: w.bookmark ?? null,
      background: false,
      archivedAt: new Date(archiveTime(w)).toISOString(),
      agents: visible
        .slice(0, AGENTS_PER_WORKSPACE)
        .map(({ id, title, provider }) => ({ id, title: title.trim() ? title : null, provider })),
    };
  });
  return head(items, { hasOlder, complete }, ArchivedWorkspaceHead.itemId, previous);
}

function hold<T>(
  host: string,
  workspaceId: string | null,
  project: (previous: Head<T> | null) => Head<T> | null,
): SyncPartition {
  const topics =
    workspaceId === null ? [agentsTopic, workspacesTopic, projectsTopic] : [agentsTopic];
  let snapshot: SyncSnapshot<Head<T>> = {
    status: "loading",
    data: null,
    hasOlder: false,
    loadingOlder: false,
    error: null,
    pending: new Set(),
  };
  let previous: TopicState<unknown>[] = [];
  const update = () => {
    const states = topics.map((topic) => subscriptions.read<unknown>(host, topic, NO_PARAMS));
    if (states.every((value, i) => value === previous[i])) return;
    previous = states;
    const failed = states.find((s) => s.status !== "live" && s.error);
    const error = failed && failed.status !== "live" ? failed.error : null;
    const ready = states.every((s) => s.status === "live");
    const data = ready ? project(snapshot.data) : snapshot.data;
    let status: SyncSnapshot<unknown>["status"] = data ? "stale" : "loading";
    if (ready) status = "ready";
    if (error) status = "error";
    if (snapshot.status === status && data === snapshot.data && snapshot.error === error) return;
    snapshot = { ...snapshot, status, data, error };
    return true;
  };
  return {
    getSnapshot: () => snapshot,
    subscribe(listener) {
      const release = topics.map((topic) => subscriptions.acquire<unknown>(host, topic, NO_PARAMS));
      const stop = subscriptions.subscribe(() => {
        if (update()) listener();
      });
      update();
      return () => {
        stop();
        for (const done of release) done();
      };
    },
    retry() {
      for (const topic of topics) subscriptions.retry<unknown>(host, topic, NO_PARAMS);
    },
    // Archive paging belongs to listArchivedWorkspaces and fetchAgentHistory.
    loadOlder: async () => {},
  };
}

export function openArchive(
  serverId: string | undefined,
  resource: unknown,
  args: unknown,
): SyncPartition | null {
  if (!serverId || (resource !== ArchivedAgentHead && resource !== ArchivedWorkspaceHead))
    return null;
  const host = subscriptionHostKey(serverId);
  if (resource === ArchivedAgentHead) {
    if (
      !args ||
      typeof args !== "object" ||
      !("workspaceId" in args) ||
      typeof args.workspaceId !== "string"
    )
      throw new Error("Archived agent head requires a workspace");
    const id = args.workspaceId;
    return hold<ArchivedAgentHeadItem>(host, id, (previous) => {
      const agents = subscriptions.read(host, agentsTopic, NO_PARAMS);
      return agents.status === "live" ? agentHead(agents.value, id, previous) : null;
    });
  }
  return hold<ArchivedWorkspaceHeadItem>(host, null, (previous) => {
    const agents = subscriptions.read(host, agentsTopic, NO_PARAMS);
    const workspaces = subscriptions.read(host, workspacesTopic, NO_PARAMS);
    const projects = subscriptions.read(host, projectsTopic, NO_PARAMS);
    return agents.status === "live" && workspaces.status === "live" && projects.status === "live"
      ? workspaceHead(agents.value, workspaces.value, projects.value, previous)
      : null;
  });
}
