import { getTopicSource } from "@/subscriptions/source";
import type { WireCloneProgress } from "@/subscriptions/wire";
import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import type {
  ProjectGithubCloneProtocol,
  WorkspaceProjectDescriptorPayload,
} from "@getpaseo/protocol/messages";

export interface CloneProjectProgress {
  /** Git's current phase (`Receiving objects`), or null before git reports one. */
  phase: string | null;
  /** 0..1 when the phase reports progress, else null. */
  fraction: number | null;
}

export interface CloneProjectInput {
  serverId: string;
  client: Pick<DaemonClient, "cloneGithubProject">;
  /** `owner/repo`, a URL or an scp-style address. */
  repo: string;
  /** The parent directory; the clone goes into `<targetDirectory>/<repo name>`. */
  targetDirectory: string;
  cloneProtocol?: ProjectGithubCloneProtocol;
  /** Called as the clone advances, where the host reports progress. */
  onProgress?: (progress: CloneProjectProgress) => void;
}

export interface CloneProjectResult {
  project: WorkspaceProjectDescriptorPayload | null;
  error: string | null;
}

async function startClone(
  input: CloneProjectInput,
  requestId?: string,
): Promise<CloneProjectResult> {
  const payload = await input.client.cloneGithubProject(
    {
      repo: input.repo,
      targetDirectory: input.targetDirectory,
      ...(input.cloneProtocol ? { cloneProtocol: input.cloneProtocol } : {}),
    },
    requestId,
  );
  return { project: payload.project, error: payload.error };
}

/** How long the call waits for the progress subscription before starting anyway. */
const PROGRESS_SUBSCRIBE_WAIT_MS = 2_000;

function cloneFraction(progress: WireCloneProgress): number | null {
  if (typeof progress.percent === "number") return Math.max(0, Math.min(1, progress.percent / 100));
  if (typeof progress.current === "number" && typeof progress.total === "number") {
    if (progress.total > 0) return Math.max(0, Math.min(1, progress.current / progress.total));
  }
  return null;
}

function newCloneId(): string {
  return `clone-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

export async function cloneProject(input: CloneProjectInput): Promise<CloneProjectResult> {
  const source = getTopicSource(input.client);
  if (!source) return startClone(input);
  const [{ subscriptionHostKey }, { subscriptions }, { cloneTopic }] = await Promise.all([
    import("@/subscriptions/host-key"),
    import("@/subscriptions/store"),
    import("@/subscriptions/topics"),
  ]);
  const host = subscriptionHostKey(input.serverId);
  if (!subscriptions.getSource(host)) subscriptions.setSource(host, source);

  const params = { clone_id: newCloneId() };
  const release = subscriptions.acquire(host, cloneTopic, params);
  let last: WireCloneProgress | null = null;
  const unsubscribe = subscriptions.subscribe(() => {
    const state = subscriptions.read(host, cloneTopic, params);
    if (state.status === "loading" || state.value === last) return;
    last = state.value;
    input.onProgress?.({ phase: state.value.phase ?? null, fraction: cloneFraction(state.value) });
  });
  try {
    await Promise.race([
      subscriptions.whenLive(host, cloneTopic, params).catch(() => {}),
      new Promise((resolve) => setTimeout(resolve, PROGRESS_SUBSCRIBE_WAIT_MS)),
    ]);
    return await startClone(input, params.clone_id);
  } finally {
    unsubscribe();
    release();
  }
}
