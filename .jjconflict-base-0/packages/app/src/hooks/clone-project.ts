// Clones a repository into a new project. The TypeScript daemon's builds call
// `cloneGithubProject`; Rust builds resolve clone-project.rust.ts, which calls `project.clone` and
// follows its `clone` topic in the subscription store.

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

export async function cloneProject(input: CloneProjectInput): Promise<CloneProjectResult> {
  const payload = await input.client.cloneGithubProject({
    repo: input.repo,
    targetDirectory: input.targetDirectory,
    ...(input.cloneProtocol ? { cloneProtocol: input.cloneProtocol } : {}),
  });
  return { project: payload.project, error: payload.error };
}
