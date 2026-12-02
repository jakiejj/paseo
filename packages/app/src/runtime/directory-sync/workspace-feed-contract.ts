import type { WorkspaceDirectoryView } from "@/view-models/workspace";

/**
 * The workspace directory from a source other than the TypeScript daemon's `fetch_workspaces`
 * feed. Rust builds resolve `workspace-feed.rust.ts` (the subscription store); every other build
 * gets none.
 */
export interface WorkspaceFeed {
  /** The host's connection; the feed keeps what it holds across reconnects of the same client. */
  connect(client: object | null): void;
  /** Holds the directory's topics and resolves once they are all live and committed. */
  refresh(): Promise<void>;
  /** Stops holding the directory's topics. */
  release(): void;
  dispose(): void;
}

/** Called with every workspace that is not archived and every project, each time any changes. */
export type WorkspaceFeedCommit = (directory: WorkspaceDirectoryView) => void;

export type CreateWorkspaceFeed = (
  serverId: string,
  commit: WorkspaceFeedCommit,
) => WorkspaceFeed | null;
