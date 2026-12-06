// The TypeScript daemon's builds read the workspace directory from `fetch_workspaces` (see
// index.ts). Rust builds resolve workspace-feed.rust.ts instead.

import type { CreateWorkspaceFeed } from "./workspace-feed-contract";

export const createWorkspaceFeed: CreateWorkspaceFeed = () => null;
