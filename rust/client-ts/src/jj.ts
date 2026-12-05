// The jj API (docs/jj.md, "API changes") the daemon does not serve yet, written by hand. Names
// and shapes follow what `paseo-codegen ts` emits. Status, log, diff, changes and bookmarks are
// generated now (./generated); delete each type here once the daemon registers it.
//
// Times are ms since the epoch, as everywhere else in the API.

/** `manual`: a user or `jj.op.label` call. `turn`: the end of an agent turn. */
export type OperationKind = "manual" | "turn";

/** One entry in the repo's op log, with Paseo's label when it has one. */
export interface Operation {
  id: string;
  short_id: string;
  parents: string[];
  /** jj's own description, e.g. `commit 48e88d12...`, `snapshot working copy`. */
  description: string;
  /** The jj workspace the operation ran in; absent for repo-level ones (`add workspace`). */
  workspace_name?: string;
  /** An agent id, `paseo`, or the user's name. */
  username: string;
  agent_id?: string;
  at: number;
  is_snapshot: boolean;
  /**
   * The command line jj recorded (`attributes.args`), e.g. `jj commit -m 'Fix flaky test'`.
   * Not in docs/jj.md's table yet: the History sheet's "Commit · Fix flaky test" needs it,
   * because jj's description names the commit id, not the message.
   */
  args?: string;
  label?: string;
  kind?: OperationKind;
}

/** The jj side of a `Workspace`. */
export interface WorkspaceJjInfo {
  /** jj workspace name: `default` for the Main workspace, else `paseo-<slug>`. */
  name: string;
  colocated: boolean;
}

export type PopulateMethod = "clonefile" | "ficlone" | "refs" | "checkout";

export interface Populate {
  method: PopulateMethod;
  ms: number;
}

/** Fields `Workspace` gains (docs/jj.md, "Types"); `branch` and `base` go. */
export interface WorkspaceJjFields {
  jj?: WorkspaceJjInfo;
  bookmark?: string;
  populate?: Populate;
}

/** `Project.git` becomes `Project.jj`. */
export interface ProjectJjFields {
  jj?: { colocated: boolean };
}

// ---------------------------------------------------------------- params and results

export type JjOpScope = "workspace" | "repo";

export interface JjOpLogParams {
  workspace_id: string;
  scope?: JjOpScope;
  /** Default 100. */
  limit?: number;
  /** An operation id: list the ones before it. */
  before?: string;
}

export interface JjOpsParams {
  project_id: string;
}

export interface JjOpLabelParams {
  workspace_id: string;
  label?: string;
}

export interface JjOpIdParams {
  op_id: string;
}

export interface JjOpRestoreParams {
  workspace_id: string;
  op_id: string;
  /** Default `workspace`. */
  scope?: JjOpScope;
  force?: boolean;
}

export interface JjOpRestored {
  op: Operation;
  /** The operation right before the restore; restoring it undoes the restore. */
  before: Operation;
}

/** The `conflict` error data of `jj.op.restore {scope: "repo"}`: what would rewind. */
export interface JjRestoreConflict {
  workspaces: string[];
  bookmarks: string[];
}

export interface JjOpRevertParams {
  workspace_id: string;
  op_id: string;
}

export interface JjOpReverted {
  op: Operation;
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

/** `jj.ops` delta: upsert one operation, as the other collection topics do. */
export type OperationChange = { op: "upsert"; item: Operation } | { op: "remove"; id: string };

// ---------------------------------------------------------------- method and topic maps

/** The jj calls the daemon doesn't serve yet, shaped like the generated `Methods`. */
export interface JjMethods {
  "jj.op.log": { params: JjOpLogParams; result: Operation[] };
  "jj.op.label": { params: JjOpLabelParams; result: Operation };
  "jj.op.unlabel": { params: JjOpIdParams; result: unknown };
  "jj.op.restore": { params: JjOpRestoreParams; result: JjOpRestored };
  "jj.op.revert": { params: JjOpRevertParams; result: JjOpReverted };
  "jj.doctor": { params: Record<string, never>; result: JjDoctor };
}

export interface JjTopics {
  "jj.ops": { params: JjOpsParams; snapshot: Operation[]; delta: OperationChange };
}
