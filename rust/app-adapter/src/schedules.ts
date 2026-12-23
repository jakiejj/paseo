// Schedules on the Rust daemon, answered in the TS daemon's payload shapes.
//
// The Rust daemon keeps less than the TS one. It has no status or timestamps
// on a schedule, no run outcomes, no workspace cwd (only an id), and no
// new-agent config beyond the provider, isolation and archive on finish. So:
// - created/updated times are the epoch: the Rust daemon does not store them;
// - a `sent` run reads as `succeeded`: the prompt was dispatched, not judged;
// - a write that would need config the Rust daemon cannot store is refused, so the
//   app never shows a change that did not happen. The app's edit form sends the
//   stored provider, cwd and empty model/mode/thinking on every save; those match and pass.

import type { Workspace } from "./wire";
import type {
  ScheduleCreateResponse,
  ScheduleDeleteResponse,
  ScheduleInspectResponse,
  ScheduleListResponse,
  ScheduleLogsResponse,
  SchedulePauseResponse,
  ScheduleResumeResponse,
  ScheduleRunOnceResponse,
  ScheduleUpdateResponse,
} from "@getpaseo/protocol/messages";
import type {
  ScheduleCadence,
  ScheduleRun,
  ScheduleSummary,
  ScheduleTarget,
  StoredSchedule,
} from "@getpaseo/protocol/schedule/types";
import type { CreateScheduleOptions, UpdateScheduleOptions } from "./old-client";

export type Call = <T>(method: string, params: unknown) => Promise<T>;

type Payload<R> = R extends { payload: infer P } ? P : never;

// The Rust daemon's wire shapes (rust/crates/extras/src/schedule.rs).
type RsCadence =
  | { type: "every"; every_ms: number }
  | { type: "cron"; expression: string; timezone: string | null };
// The Rust daemon calls TS's `worktree` isolation `jj`: each run gets a new jj workspace.
type RsIsolation = "local" | "jj";
type RsTarget =
  | { kind: "agent"; agent_id: string }
  | {
      kind: "workspace";
      workspace_id: string;
      provider: string;
      isolation?: RsIsolation;
      archive_on_finish?: boolean;
      /** Absent: the run is unattended. From daemons with `schedule_mode`. */
      mode?: string;
    };
interface RsSchedule {
  id: string;
  definition: {
    name: string;
    prompt: string;
    cadence: RsCadence;
    target: RsTarget;
    max_runs: number | null;
    expires_at: number | null;
  };
  heartbeat: boolean;
  next_at: number | null;
  paused: boolean;
  runs: number;
}
interface RsRun {
  id: string;
  started_at: number;
  status: string;
  detail: string | null;
  workspace_id?: string;
  agent_id?: string;
}

/** The new-agent config fields a TS client may send; only some the Rust daemon can store. */
export interface NewAgentConfigInput {
  provider?: string;
  cwd?: string;
  model?: string | null;
  modeId?: string | null;
  thinkingOptionId?: string | null;
  archiveOnFinish?: boolean;
  isolation?: "local" | "worktree";
  providerOptions?: unknown;
  systemPrompt?: string;
  mcpServers?: unknown;
}

const UNKNOWN_TIME = new Date(0).toISOString();

let nextId = 0;
function rid(requestId?: string): string {
  return requestId ?? `adapter-schedule-${++nextId}`;
}

function failure(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function iso(ms: number | null): string | null {
  return ms == null ? null : new Date(ms).toISOString();
}

function toCadence(c: RsCadence): ScheduleCadence {
  if (c.type === "every") return { type: "every", everyMs: c.every_ms };
  return {
    type: "cron",
    expression: c.expression,
    ...(c.timezone ? { timezone: c.timezone } : {}),
  };
}

function fromCadence(c: ScheduleCadence): RsCadence {
  if (c.type === "every") return { type: "every", every_ms: c.everyMs };
  return { type: "cron", expression: c.expression, timezone: c.timezone ?? null };
}

// `interrupted` (a daemon restart cut the run short) is failed, as TS records it.
function runStatus(status: string): ScheduleRun["status"] {
  if (status === "running") return "running";
  // Runs recorded before RS watched agent-target turns to the end say `sent`.
  if (status === "succeeded" || status === "sent") return "succeeded";
  return "failed";
}

function scheduleStatus(rs: RsSchedule): ScheduleSummary["status"] {
  if (rs.paused) return "paused";
  if (rs.next_at == null) return "completed";
  return "active";
}

function toRun(run: RsRun): ScheduleRun {
  const started = iso(run.started_at) ?? UNKNOWN_TIME;
  const status = runStatus(run.status);
  return {
    id: run.id,
    scheduledFor: started,
    startedAt: started,
    endedAt: null,
    status,
    agentId: run.agent_id ?? null,
    workspaceId: run.workspace_id ?? null,
    output: null,
    error: status === "failed" ? run.detail : null,
  };
}

function toSummary(rs: RsSchedule, workspaces: Map<string, Workspace>): ScheduleSummary {
  const d = rs.definition;
  const target: ScheduleTarget =
    d.target.kind === "agent"
      ? { type: "agent", agentId: d.target.agent_id }
      : {
          type: "new-agent",
          config: {
            provider: d.target.provider,
            cwd: workspaces.get(d.target.workspace_id)?.path ?? "",
            ...(d.target.isolation === "jj" ? { isolation: "worktree" as const } : {}),
            ...(d.target.archive_on_finish === undefined
              ? {}
              : { archiveOnFinish: d.target.archive_on_finish }),
            ...(d.target.mode ? { modeId: d.target.mode } : {}),
          },
        };
  return {
    id: rs.id,
    name: d.name,
    prompt: d.prompt,
    cadence: toCadence(d.cadence),
    target,
    status: scheduleStatus(rs),
    createdAt: UNKNOWN_TIME,
    updatedAt: UNKNOWN_TIME,
    nextRunAt: rs.paused ? null : iso(rs.next_at),
    lastRunAt: null,
    pausedAt: null,
    expiresAt: iso(d.expires_at),
    maxRuns: d.max_runs,
  };
}

/** The provider a workspace-target schedule runs; null for an agent target. */
function providerOf(rs: RsSchedule): string | null {
  return rs.definition.target.kind === "workspace" ? rs.definition.target.provider : null;
}

function withRuns(summary: ScheduleSummary, runs: RsRun[]): StoredSchedule {
  const mapped = runs.map(toRun);
  const last = runs.find((run) => run.status !== "running");
  return {
    ...summary,
    lastRunAt: last ? iso(last.started_at) : null,
    runs: mapped,
  };
}

/** Throws when a new-agent config asks for something the Rust daemon cannot store. */
function refuseUnstorable(config: NewAgentConfigInput, storesMode: boolean): void {
  const refused: string[] = [];
  if (config.model) refused.push("model");
  if (config.modeId && !storesMode) refused.push("modeId");
  if (config.thinkingOptionId) refused.push("thinkingOptionId");
  if (config.providerOptions != null) refused.push("providerOptions");
  if (config.systemPrompt) refused.push("systemPrompt");
  if (config.mcpServers != null) refused.push("mcpServers");
  if (refused.length > 0) {
    throw new Error(`not supported by this host: schedule ${refused.join(", ")}`);
  }
}

/** The run settings a new-agent config sets, in the Rust daemon's names. */
function runSettings(
  config: NewAgentConfigInput,
  storesMode: boolean,
): {
  isolation?: RsIsolation;
  archive_on_finish?: boolean;
  mode?: string | null;
} {
  return {
    ...(storesMode && config.modeId !== undefined ? { mode: config.modeId || null } : {}),
    ...(config.isolation ? { isolation: config.isolation === "worktree" ? "jj" : "local" } : {}),
    ...(config.archiveOnFinish === undefined ? {} : { archive_on_finish: config.archiveOnFinish }),
  };
}

export function createScheduleApi(
  call: Call,
  normalizePath: (path: string) => string,
  /** The daemon stores a schedule's mode (`schedule_mode`). */
  storesMode: () => boolean,
) {
  const workspaces = async (): Promise<Map<string, Workspace>> => {
    const list = await call<Workspace[]>("workspace.list", {});
    return new Map(list.map((ws) => [ws.id, ws]));
  };
  const listRaw = async (): Promise<RsSchedule[]> =>
    (await call<{ schedules: RsSchedule[] }>("schedule.list", {})).schedules.filter(
      (rs) => !rs.heartbeat,
    );
  const logsOf = async (id: string): Promise<RsRun[]> =>
    (await call<{ runs: RsRun[] }>("schedule.logs", { id })).runs;
  const findRaw = async (id: string): Promise<RsSchedule> => {
    const found = (await listRaw()).find((rs) => rs.id === id);
    if (!found) throw new Error("schedule not found");
    return found;
  };
  const storedOf = async (rs: RsSchedule, ws?: Map<string, Workspace>): Promise<StoredSchedule> =>
    withRuns(toSummary(rs, ws ?? (await workspaces())), await logsOf(rs.id));

  /** The workspace a new-agent config points at, by cwd. */
  const workspaceAt = (ws: Map<string, Workspace>, cwd: string): Workspace => {
    const want = normalizePath(cwd);
    for (const candidate of ws.values()) {
      if (normalizePath(candidate.path) === want && !candidate.archived) return candidate;
    }
    throw new Error(`No workspace at ${cwd}`);
  };

  return {
    async list(requestId?: string): Promise<Payload<ScheduleListResponse>> {
      const id = rid(requestId);
      try {
        const ws = await workspaces();
        const rows = await listRaw();
        return { requestId: id, schedules: rows.map((rs) => toSummary(rs, ws)), error: null };
      } catch (error) {
        return { requestId: id, schedules: [], error: failure(error) };
      }
    },

    async inspect(options: {
      id: string;
      requestId?: string;
    }): Promise<Payload<ScheduleInspectResponse>> {
      const id = rid(options.requestId);
      try {
        return { requestId: id, schedule: await storedOf(await findRaw(options.id)), error: null };
      } catch (error) {
        return { requestId: id, schedule: null, error: failure(error) };
      }
    },

    async logs(options: {
      id: string;
      requestId?: string;
    }): Promise<Payload<ScheduleLogsResponse>> {
      const id = rid(options.requestId);
      try {
        await findRaw(options.id);
        return { requestId: id, runs: (await logsOf(options.id)).map(toRun), error: null };
      } catch (error) {
        return { requestId: id, runs: [], error: failure(error) };
      }
    },

    async create(options: CreateScheduleOptions): Promise<Payload<ScheduleCreateResponse>> {
      const id = rid(options.requestId);
      try {
        let target: RsTarget;
        if (options.target.type === "new-agent") {
          const config = options.target.config;
          refuseUnstorable(config, storesMode());
          const ws = workspaceAt(await workspaces(), config.cwd);
          const { mode, ...settings } = runSettings(config, storesMode());
          target = {
            kind: "workspace",
            workspace_id: ws.id,
            provider: config.provider,
            ...settings,
            ...(mode ? { mode } : {}),
          };
        } else {
          target = { kind: "agent", agent_id: options.target.agentId };
        }
        const name =
          options.name?.trim() || `schedule-${globalThis.crypto.randomUUID().slice(0, 8)}`;
        const created = await call<RsSchedule>("schedule.create", {
          name,
          prompt: options.prompt,
          cadence: fromCadence(options.cadence),
          target,
          max_runs: options.maxRuns ?? null,
          expires_at: options.expiresAt ? Date.parse(options.expiresAt) : null,
        });
        const current = options.runOnCreate
          ? await call<RsSchedule>("schedule.run_once", { id: created.id })
          : created;
        return { requestId: id, schedule: toSummary(current, await workspaces()), error: null };
      } catch (error) {
        return { requestId: id, schedule: null, error: failure(error) };
      }
    },

    async update(options: UpdateScheduleOptions): Promise<Payload<ScheduleUpdateResponse>> {
      const id = rid(options.requestId);
      try {
        const current = await findRaw(options.id);
        const ws = await workspaces();
        const config = options.newAgentConfig;
        if (config) {
          if (current.definition.target.kind !== "workspace") {
            throw new Error("not supported by this host: newAgentConfig on an agent schedule");
          }
          refuseUnstorable(config, storesMode());
          const stored = ws.get(current.definition.target.workspace_id);
          const sameProvider =
            config.provider === undefined || config.provider === providerOf(current);
          const sameCwd =
            config.cwd === undefined ||
            normalizePath(config.cwd) === normalizePath(stored?.path ?? "");
          if (!sameProvider || !sameCwd) {
            throw new Error("not supported by this host: schedule provider or cwd");
          }
        }
        const rs = await call<RsSchedule>("schedule.update", {
          id: options.id,
          // A cleared name keeps the current one: the Rust daemon needs a name.
          ...(options.name ? { name: options.name } : {}),
          ...(options.prompt !== undefined ? { prompt: options.prompt } : {}),
          ...(options.cadence !== undefined ? { cadence: fromCadence(options.cadence) } : {}),
          ...(options.maxRuns !== undefined ? { max_runs: options.maxRuns } : {}),
          ...(config ? runSettings(config, storesMode()) : {}),
          ...(options.expiresAt !== undefined
            ? { expires_at: options.expiresAt ? Date.parse(options.expiresAt) : null }
            : {}),
        });
        return { requestId: id, schedule: await storedOf(rs, ws), error: null };
      } catch (error) {
        return { requestId: id, schedule: null, error: failure(error) };
      }
    },

    async pause(
      options: { id: string; requestId?: string },
      paused: boolean,
    ): Promise<Payload<SchedulePauseResponse>> {
      const id = rid(options.requestId);
      try {
        await call("schedule.pause", { id: options.id, paused });
        return {
          requestId: id,
          schedule: toSummary(await findRaw(options.id), await workspaces()),
          error: null,
        };
      } catch (error) {
        return { requestId: id, schedule: null, error: failure(error) };
      }
    },

    async resume(options: {
      id: string;
      requestId?: string;
    }): Promise<Payload<ScheduleResumeResponse>> {
      const id = rid(options.requestId);
      try {
        await call("schedule.pause", { id: options.id, paused: false });
        return {
          requestId: id,
          schedule: toSummary(await findRaw(options.id), await workspaces()),
          error: null,
        };
      } catch (error) {
        return { requestId: id, schedule: null, error: failure(error) };
      }
    },

    async delete(options: {
      id: string;
      requestId?: string;
    }): Promise<Payload<ScheduleDeleteResponse>> {
      const id = rid(options.requestId);
      try {
        await call("schedule.delete", { id: options.id });
        return { requestId: id, scheduleId: options.id, error: null };
      } catch (error) {
        return { requestId: id, scheduleId: options.id, error: failure(error) };
      }
    },

    async runOnce(options: {
      id: string;
      requestId?: string;
    }): Promise<Payload<ScheduleRunOnceResponse>> {
      const id = rid(options.requestId);
      try {
        const rs = await call<RsSchedule>("schedule.run_once", { id: options.id });
        return { requestId: id, schedule: await storedOf(rs), error: null };
      } catch (error) {
        return { requestId: id, schedule: null, error: failure(error) };
      }
    },
  };
}
