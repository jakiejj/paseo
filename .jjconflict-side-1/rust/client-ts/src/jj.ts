// The jj API (docs/jj.md, "API changes") the daemon does not serve yet, written by hand. Names
// and shapes follow what `paseo-codegen ts` emits. Status, log, diff, changes, bookmarks and
// operations are generated now (./generated); delete each type here once the daemon registers it.
//
// Times are ms since the epoch, as everywhere else in the API.

import type { PopulateMethod } from "./generated/types";

// ---------------------------------------------------------------- params and results

/**
 * The `conflict` error data of `jj.op.restore {scope: "repo"}`: what would rewind. `workspaces`
 * holds Paseo workspace ids (a jj workspace Paseo doesn't know keeps its jj name).
 */
export interface JjRestoreConflict {
  workspaces: string[];
  bookmarks: string[];
}

export interface JjDoctor {
  jj: { path?: string; version?: string; supported: boolean };
  git: { path?: string; version?: string; colocated_workspaces: boolean };
  worktree_roots: JjWorktreeRoot[];
}

export interface JjWorktreeRoot {
  path: string;
  device: number;
  method: PopulateMethod;
  free_bytes: number;
}

// ---------------------------------------------------------------- method and topic maps

/** The jj calls the daemon doesn't serve yet, shaped like the generated `Methods`. */
export interface JjMethods {
  "jj.doctor": { params: Record<string, never>; result: JjDoctor };
}
