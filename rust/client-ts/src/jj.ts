// The jj API (docs/jj.md, "API changes"), written by hand while the daemon side is built. Names
// and shapes follow what `paseo-codegen ts` emits for the rest of the API. Once the daemon
// registers `jj.*`, codegen writes these into ./generated and the duplicate names in index.ts
// stop compiling: delete this file then and fix what the generated types changed.
//
// Times are ms since the epoch, as everywhere else in the API.

/** A jj change (`Change` in docs/jj.md). */
export interface Change {
  /** Full change id (`kpqxywonzlrmnmooyrww...`, reverse hex). Survives rewrites. */
  change_id: string;
  /** Shortest unique prefix of `change_id`. */
  short_change_id: string;
  commit_id: string;
  /** Change ids of the parents. */
  parents: string[];
  /** Full text; "" when undescribed. */
  description: string;
  author: ChangeAuthor;
  empty: boolean;
  conflict: boolean;
  divergent: boolean;
  immutable: boolean;
  conflicted_paths: string[];
  /** Local bookmarks on this change. */
  bookmarks: string[];
  /** Paseo workspace ids whose `@` this is. */
  working_copies: string[];
  stats?: ChangeStats;
}

export interface ChangeAuthor {
  name: string;
  email: string;
  at: number;
}

export interface ChangeStats {
  files: number;
  additions: number;
  deletions: number;
}

export interface Bookmark {
  name: string;
  /** Absent when deleted locally, or conflicted. */
  change_id?: string;
  conflict: boolean;
  remotes: BookmarkRemote[];
}

export interface BookmarkRemote {
  remote: string;
  change_id?: string;
  tracked: boolean;
  /** The remote bookmark points where the local one does. */
  synced: boolean;
}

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

export type JjFileStatus = "added" | "modified" | "deleted" | "renamed" | "copied";

/** A working-copy file in `WorkspaceJj.files`. */
export interface JjFile {
  path: string;
  old_path?: string;
  status: JjFileStatus;
  conflict: boolean;
}

export interface JjConflict {
  change_id: string;
  paths: string[];
}

/** `jj.status` result and the `jj.status` topic's snapshot and delta. */
export interface WorkspaceJj {
  workspace_id: string;
  op_id: string;
  working_copy: Change;
  /** `trunk()..@-`, newest first, capped at 100. */
  stack: Change[];
  trunk: Change;
  files: JjFile[];
  conflicts: JjConflict[];
  stale: boolean;
  divergent: boolean;
  /** The workspace's own bookmark, once it exists. */
  bookmark?: Bookmark;
}

export interface ConflictSide {
  /** jj's side label, e.g. `vurzpnst 8227947c "Change b to X on trunk" (rebase destination)`. */
  label: string;
  text: string;
}

export interface JjDiffFile {
  path: string;
  old_path?: string;
  status: JjFileStatus;
  binary: boolean;
  additions: number;
  deletions: number;
  patch: string;
  /** The patch was left out: the file is too big. */
  truncated?: boolean;
  conflict?: { sides: ConflictSide[] };
}

export interface JjDiff {
  files: JjDiffFile[];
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

export interface JjWorkspaceParams {
  workspace_id: string;
}

export interface JjLogParams {
  workspace_id: string;
  /** Default `trunk()..@ | trunk()`. A parse error answers `bad_request` with jj's message. */
  revset?: string;
  /** Default 50. */
  limit?: number;
}

export interface JjDiffParams {
  workspace_id: string;
  /** Default `@`. */
  change_id?: string;
  /** A change id, commit id, or `op:<id>` (that operation's `@` for this workspace). */
  from?: string;
  to?: string;
  path?: string;
}

export interface JjDescribeParams {
  workspace_id: string;
  change_id?: string;
  message: string;
}

export interface JjNewParams {
  workspace_id: string;
  /** Default `[@]`. Several make a merge change. */
  parents?: string[];
  message?: string;
  insert_after?: string;
  insert_before?: string;
}

export interface JjCommitParams {
  workspace_id: string;
  message: string;
  /** Limits what goes into the committed change; the rest stays in `@`. */
  paths?: string[];
}

export interface JjCommitted {
  committed: Change;
  working_copy: Change;
}

export interface JjChangeParams {
  workspace_id: string;
  change_id: string;
}

export interface JjSquashParams {
  workspace_id: string;
  /** Default `@`. */
  from?: string;
  /** Default `@-`. */
  into?: string;
  paths?: string[];
  message?: string;
}

export interface JjSplitParams {
  workspace_id: string;
  change_id?: string;
  /** What goes into the first change. */
  paths: string[];
  message: string;
}

/** One of `source` / `branch` / `revision` (`-s` / `-b` / `-r`); default `{branch: @, onto: trunk()}`. */
export interface JjRebaseParams {
  workspace_id: string;
  source?: string;
  branch?: string;
  revision?: string;
  onto?: string;
}

export interface JjRestoreParams {
  workspace_id: string;
  change_id?: string;
  from?: string;
  paths?: string[];
}

export interface JjResolveParams {
  workspace_id: string;
  change_id: string;
  path: string;
  take: "ours" | "theirs";
}

export interface JjBookmarkSetParams {
  workspace_id: string;
  name: string;
  change_id?: string;
  allow_backwards?: boolean;
}

export interface JjBookmarkRenameParams {
  workspace_id: string;
  name: string;
  to: string;
}

export interface JjBookmarkParams {
  workspace_id: string;
  name: string;
}

export interface JjBookmarkTrackParams {
  workspace_id: string;
  name: string;
  remote: string;
}

export interface JjFetchParams {
  workspace_id: string;
  remote?: string;
}

export interface JjOutput {
  output: string;
}

export interface JjPushParams {
  workspace_id: string;
  bookmark?: string;
}

export interface JjPushed {
  bookmark: string;
  commit_id: string;
  output: string;
}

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

/** The jj calls, shaped like the generated `Methods`. Squash, split, abandon, rebase, restore,
 * resolve and the bookmark edits answer with nothing the app reads: `jj.status` carries the new
 * state. */
export interface JjMethods {
  "jj.status": { params: JjWorkspaceParams; result: WorkspaceJj };
  "jj.log": { params: JjLogParams; result: Change[] };
  "jj.diff": { params: JjDiffParams; result: JjDiff };
  "jj.change.describe": { params: JjDescribeParams; result: Change };
  "jj.change.new": { params: JjNewParams; result: Change };
  "jj.change.commit": { params: JjCommitParams; result: JjCommitted };
  "jj.change.edit": { params: JjChangeParams; result: unknown };
  "jj.change.squash": { params: JjSquashParams; result: unknown };
  "jj.change.split": { params: JjSplitParams; result: unknown };
  "jj.change.abandon": { params: JjChangeParams; result: unknown };
  "jj.change.rebase": { params: JjRebaseParams; result: unknown };
  "jj.change.restore": { params: JjRestoreParams; result: unknown };
  "jj.conflict.resolve": { params: JjResolveParams; result: unknown };
  "jj.bookmarks": { params: JjWorkspaceParams; result: Bookmark[] };
  "jj.bookmark.set": { params: JjBookmarkSetParams; result: Bookmark };
  "jj.bookmark.rename": { params: JjBookmarkRenameParams; result: unknown };
  "jj.bookmark.delete": { params: JjBookmarkParams; result: unknown };
  "jj.bookmark.track": { params: JjBookmarkTrackParams; result: unknown };
  "jj.git.fetch": { params: JjFetchParams; result: JjOutput };
  "jj.git.push": { params: JjPushParams; result: JjPushed };
  "jj.op.log": { params: JjOpLogParams; result: Operation[] };
  "jj.op.label": { params: JjOpLabelParams; result: Operation };
  "jj.op.unlabel": { params: JjOpIdParams; result: unknown };
  "jj.op.restore": { params: JjOpRestoreParams; result: JjOpRestored };
  "jj.op.revert": { params: JjOpRevertParams; result: JjOpReverted };
  "jj.doctor": { params: Record<string, never>; result: JjDoctor };
}

export interface JjTopics {
  "jj.status": { params: JjWorkspaceParams; snapshot: WorkspaceJj; delta: WorkspaceJj };
  "jj.ops": { params: JjOpsParams; snapshot: Operation[]; delta: OperationChange };
}
