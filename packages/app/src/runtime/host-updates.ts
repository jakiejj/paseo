import { i18n } from "@/i18n/i18next";
import { createStore } from "zustand/vanilla";
import type { DaemonStatus, CheckResult, ApplyResult } from "@paseo-rs/client";
import { isNightlyVersion } from "@getpaseo/protocol/release-track";
import { z } from "zod";
import { parses } from "@/subscriptions/wire";
import type { TopicSource } from "@/subscriptions/source";

const build = z.object({ label: z.string().optional(), sha256: z.string().min(1) });
export const statusSchema = parses<DaemonStatus>()(
  z.object({
    host_id: z.string(),
    pid: z.number(),
    instance: z.string().optional(),
    version: z.string(),
    version_label: z.string().optional(),
    revision: z.string().optional(),
    build: build.optional(),
    last_upgrade: z
      .object({
        attempt: z.string(),
        started_at: z.number(),
        outcome: z.string(),
        from: build,
        to: build,
        reason: z.string().optional(),
        holder_replaced: z.boolean().optional(),
        holder_bump: z.object({ from: z.number(), to: z.number() }).optional(),
        holder_refresh: z.object({ from: z.string().nullable(), to: z.string() }).optional(),
      })
      .optional(),
  }),
);
const checkSchema = parses<CheckResult>()(
  z.object({
    available: z.boolean(),
    current: z.string(),
    latest: z.string().optional(),
    can_apply: z.boolean().optional(),
    countdown_active: z.boolean().optional(),
  }),
);
const applySchema = parses<ApplyResult>()(z.object({ to: z.string(), restarting: z.boolean() }));
type Status = z.infer<typeof statusSchema>;
const checkpoint = z.object({
  attempt: z.string(),
  started: z.number(),
  finished: z.boolean(),
  announced: z.boolean(),
  seedOnly: z.boolean().optional(),
  offered: z.string().optional(),
});
type Cursor = z.infer<typeof checkpoint>;
export type UpdateState =
  | { status: "idle" }
  | { status: "complete"; workerVersion: string }
  | { status: "updating"; phase: string }
  | { status: "failed"; title: string; message: string };
export interface HostUpdate {
  state: UpdateState;
  from?: string;
  target?: string;
  offer?: string;
  external?: boolean;
  detail?: string;
}
interface Storage {
  getItem: (key: string) => Promise<string | null>;
  setItem: (key: string, value: string) => Promise<unknown>;
}
const label = (b: z.infer<typeof build>) => b.label || b.sha256.slice(0, 12);
type RecordStatus = NonNullable<Status["last_upgrade"]>;
function holderDecision(r: RecordStatus) {
  if (r.holder_replaced === false) return i18n.t("settings.host.daemon.update.notice.reused");
  if (r.holder_replaced || r.holder_bump || r.holder_refresh)
    return i18n.t("settings.host.daemon.update.notice.replaced");
  return r.reason;
}
function failedTitle(r: RecordStatus, running?: string) {
  switch (r.outcome) {
    case "aborted":
      return i18n.t("settings.host.daemon.update.notice.aborted");
    case "preflight_failed":
      return i18n.t("settings.host.daemon.update.notice.preflight");
    case "fail":
      return running === r.from.sha256 && r.to.sha256 !== running
        ? i18n.t("settings.host.daemon.update.notice.rollback")
        : i18n.t("settings.host.daemon.update.notice.trial");
    default:
      return i18n.t("settings.host.daemon.update.notice.unconfirmed");
  }
}
function outcome(s: Status, r: RecordStatus): HostUpdate {
  const running = s.build?.label || s.version_label || s.revision || s.version;
  const info = { from: label(r.from), target: label(r.to), external: true };
  if (["preflight", "draining", "trial"].includes(r.outcome))
    return {
      ...info,
      state: { status: "updating", phase: i18n.t("settings.host.daemon.update.notice.updating") },
    };
  if (r.outcome === "pass" && s.build?.sha256 === r.to.sha256) {
    return {
      ...info,
      state: { status: "complete", workerVersion: running },
      detail: holderDecision(r),
    };
  }
  const title = failedTitle(r, s.build?.sha256);
  return {
    ...info,
    state: {
      status: "failed",
      title,
      message: [
        r.reason,
        i18n.t("settings.host.daemon.update.notice.running", { version: running }),
      ]
        .filter(Boolean)
        .join(". "),
    },
  };
}

// A first contact during a trial seeds the progress notice but still reports its verdict.
// A finished build awaiting its startup hash must stay silent once that hash arrives.
function advance(prev: Cursor | undefined, r: RecordStatus, next: HostUpdate) {
  const pending = next.state.status === "updating";
  const unconfirmed =
    !pending &&
    next.state.status !== "complete" &&
    !["aborted", "preflight_failed", "fail"].includes(r.outcome);
  const same = prev?.attempt === r.attempt;
  const finished = !pending && !unconfirmed;
  const announced = Boolean(same && prev.announced);
  const seedOnly = same ? prev.seedOnly : !prev && unconfirmed;
  const cursor = {
    ...prev,
    attempt: r.attempt,
    started: r.started_at,
    finished,
    announced: announced || pending,
    seedOnly,
  };
  return { cursor, notify: !!prev && !seedOnly && !unconfirmed && (finished || !announced) };
}

export class HostUpdates {
  readonly store = createStore<HostUpdate>(() => ({ state: { status: "idle" } }));
  visible = false;
  private cursor?: Cursor;
  private writes = Promise.resolve();
  private refresh?: () => void;
  private readonly key: string;
  constructor(readonly id: string) {
    this.key = "host-update:" + id;
  }
  async load(storage: Storage) {
    if (this.cursor) return;
    const raw = await storage.getItem(this.key).catch(() => null);
    if (this.cursor) return;
    try {
      this.cursor = checkpoint.parse(JSON.parse(raw ?? "null"));
    } catch {
      /* First contact seeds history without notifying. */
    }
  }
  private save(storage: Storage, cursor: Cursor) {
    this.cursor = cursor;
    this.writes = this.writes
      .then(async () => {
        await storage.setItem(this.key, JSON.stringify(cursor));
        return undefined;
      })
      .catch(() => {});
  }
  private restore(next: HostUpdate, s: Status) {
    if (next.state.status === "updating") return;
    const current = this.store.getState();
    if (
      current.state.status === "idle" ||
      (current.external && current.state.status === "failed" && s.build)
    )
      this.store.setState(next, true);
  }
  reconcile(storage: Storage, s: Status) {
    if (s.host_id !== this.id) return false;
    const r = s.last_upgrade,
      prev = this.cursor;
    if (!r) {
      if (!prev) this.save(storage, { attempt: "", started: 0, finished: true, announced: false });
      return false;
    }
    if (this.busy()) return false;
    const next = outcome(s, r);
    const same = prev?.attempt === r.attempt;
    if (prev && r.started_at < prev.started) return false;
    if (same && prev.finished) {
      this.restore(next, s);
      return false;
    }
    const { cursor, notify } = advance(prev, r, next);
    this.save(storage, cursor);
    this.store.setState(next, true);
    return notify;
  }
  offer(storage: Storage, current: string, target?: string) {
    const update = this.store.getState();
    if (this.busy() || update.state.status === "updating") return false;
    this.store.setState({ offer: target, ...(target ? { from: current, target } : {}) });
    if (!target || this.cursor?.offered === target) return false;
    this.save(storage, {
      ...(this.cursor ?? { attempt: "", started: 0, finished: true, announced: false }),
      offered: target,
    });
    return true;
  }
  busy() {
    const current = this.store.getState();
    return !current.external && current.state.status === "updating";
  }
  set = (state: UpdateState) => {
    const old = this.store.getState();
    this.store.setState({
      state,
      external: false,
      detail: undefined,
      offer: state.status === "complete" ? undefined : old.offer,
    });
  };
  watch(refresh: () => void) {
    this.refresh = refresh;
    return () => {
      if (this.refresh === refresh) this.refresh = undefined;
    };
  }
  invalidate() {
    this.refresh?.();
  }
}
const updates = new Map<string, HostUpdates>();
export function hostUpdates(id: string) {
  let value = updates.get(id);
  if (!value) {
    value = new HostUpdates(id);
    updates.set(id, value);
  }
  return value;
}

export async function applyRelease(source: TopicSource, target: string) {
  const result = applySchema.parse(
    await source.call("daemon.update.apply", { version: target }, { timeoutMs: 600000 }),
  );
  return {
    success: result.restarting && result.to === target,
    error: "Release restart not confirmed",
    newVersion: target,
  };
}
export async function checkRelease(source: TopicSource, current: string, local = false) {
  const result = checkSchema.parse(await source.call("daemon.update.check", {}));
  return result.current === current &&
    result.available &&
    result.can_apply &&
    !(local && result.countdown_active)
    ? result.latest
    : undefined;
}

export function newerRelease(current: string, latest: string) {
  const parts = (v: string) =>
    /^v?(\d+)\.(\d+)\.(\d+)(?:-nightly\.(\d{8})\.(\d+))?$/
      .exec(v)
      ?.slice(1)
      .map((n) => Number(n ?? 0));
  const a = parts(current),
    b = parts(latest);
  if (!a || !b || isNightlyVersion(current) !== isNightlyVersion(latest)) return false;
  const i = a.findIndex((n, index) => b[index] !== n);
  return i >= 0 && b[i] > a[i];
}
export async function npmRelease(current: string) {
  const tag = isNightlyVersion(current) ? "nightly" : "latest";
  const response = await fetch("https://registry.npmjs.org/@getpaseo%2fcli/" + tag);
  if (!response.ok) return;
  const { version } = z.object({ version: z.string() }).parse(await response.json());
  return newerRelease(current, version) ? version : undefined;
}
