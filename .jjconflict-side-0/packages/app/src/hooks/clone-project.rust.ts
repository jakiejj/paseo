// Rust builds: `project.clone`, with its progress from the `clone` topic in the subscription store.
// The topic is held before the call so no phase is missed; it reports `pending` until git starts.

import { subscriptionHostKey } from "@/subscriptions/host-key";
import { getTopicSource } from "@/subscriptions/source";
import { subscriptions } from "@/subscriptions/store";
import { cloneTopic } from "@/subscriptions/topics";
import type { WireCloneProgress, WireProject } from "@/subscriptions/wire";
import { projectGroupKey } from "@/view-models/workspace";
import { isVcsProject } from "@/view-models/workspace-vcs";
import type { CloneProjectInput, CloneProjectResult } from "./clone-project";

export type { CloneProjectInput, CloneProjectProgress, CloneProjectResult } from "./clone-project";

/** A clone of a large repository outlives the connection's default call timeout. */
const CLONE_TIMEOUT_MS = 5 * 60 * 1000;
/** How long the call waits for the progress subscription before starting anyway. */
const PROGRESS_SUBSCRIBE_WAIT_MS = 2_000;

/** `owner/repo` becomes a GitHub URL; a URL or scp-style address passes through. */
export function cloneUrl(repo: string, protocol: "https" | "ssh" | undefined): string {
  if (/^[\w.-]+\/[\w.-]+$/.test(repo)) {
    const path = repo.replace(/\.git$/, "");
    return protocol === "ssh" ? `git@github.com:${path}.git` : `https://github.com/${path}.git`;
  }
  return repo;
}

export function repoName(repo: string): string {
  return (
    repo
      .replace(/[\\/]+$/, "")
      .split(/[/:]/)
      .pop()
      ?.replace(/\.git$/, "") ?? repo
  );
}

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

function errorMessage(error: unknown): string {
  return error instanceof Error && error.message ? error.message : String(error);
}

export async function cloneProject(input: CloneProjectInput): Promise<CloneProjectResult> {
  const source = getTopicSource(input.client);
  if (!source) return { project: null, error: "Not connected to the host" };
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
    const repo = input.repo.trim();
    // The daemon expands a leading `~` in `dir`.
    const parent = input.targetDirectory.trim().replace(/[\\/]+$/, "");
    const cloned = (await source.call(
      "project.clone",
      {
        url: cloneUrl(repo, input.cloneProtocol),
        ...(parent ? { dir: `${parent}/${repoName(repo)}` } : {}),
        clone_id: params.clone_id,
      },
      { timeoutMs: CLONE_TIMEOUT_MS },
    )) as { project: WireProject };
    const project = cloned.project;
    return {
      project: {
        projectId: project.id,
        projectKey: projectGroupKey(project),
        projectDisplayName: project.name || repoName(project.path),
        projectRootPath: project.path,
        projectKind: isVcsProject(project) ? "git" : "directory",
      },
      error: null,
    };
  } catch (error) {
    return { project: null, error: errorMessage(error) };
  } finally {
    unsubscribe();
    release();
  }
}
