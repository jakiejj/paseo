// Where an app `(cwd, path)` pair lives on the Rust daemon, which serves files only inside a
// workspace and names them by `{workspace_id, path}` with `path` workspace-relative.

import { z } from "zod";
export interface FileSource {
  call(method: string, params: unknown): Promise<unknown>;
}

export class HostFileError extends Error {
  readonly code: string;

  constructor(code: string, message: string) {
    super(message);
    this.name = "HostFileError";
    this.code = code;
  }
}

export interface RustFileTarget {
  workspaceId: string;
  /** Workspace-relative; "" is the workspace root. */
  rel: string;
}

const workspaceEntry = z.object({ id: z.string(), path: z.string(), archived: z.boolean() });
const workspaceList = z.array(workspaceEntry);
type WorkspaceEntry = z.infer<typeof workspaceEntry>;
const suggestions = z.array(z.object({ path: z.string() }));

const pendingWorkspaces = new WeakMap<FileSource, Promise<WorkspaceEntry[]>>();
const homes = new WeakMap<FileSource, string>();

/** One `workspace.list` per burst: calls made while one is in flight share it. */
function listWorkspaces(source: FileSource): Promise<WorkspaceEntry[]> {
  const pending = pendingWorkspaces.get(source);
  if (pending) return pending;
  const next = source
    .call("workspace.list", {})
    .then((value) => workspaceList.parse(value))
    .finally(() => pendingWorkspaces.delete(source));
  pendingWorkspaces.set(source, next);
  return next;
}

/** The host's home directory, from the parent of `fs.suggest "~/"`'s first entry. */
async function homeDirectory(source: FileSource): Promise<string> {
  const known = homes.get(source);
  if (known !== undefined) return known;
  const listed = suggestions.parse(await source.call("fs.suggest", { query: "~/", limit: 1 }));
  const first = listed[0]?.path;
  const home = first ? first.slice(0, first.lastIndexOf("/")) : "";
  if (home) homes.set(source, home);
  return home;
}

function isHomePath(path: string): boolean {
  return path === "~" || path.startsWith("~/");
}

export function isAbsolutePath(path: string): boolean {
  return path.startsWith("/") || /^[A-Za-z]:[\\/]/.test(path);
}

/** `path` with `\\` as `/`, `.`/`..`/empty segments folded and no trailing slash. */
export function lexicalPath(path: string): string {
  const parts = path.replace(/\\/g, "/").split("/");
  const out: string[] = [];
  for (const [index, part] of parts.entries()) {
    if (part === "..") {
      if (out.length > 1) out.pop();
    } else if (part !== "." && (part !== "" || index === 0)) out.push(part);
  }
  return out.length === 1 && out[0] === "" ? "/" : out.join("/");
}

/** The non-archived workspace with the longest root that contains `abs` (already lexical). */
export function deepestWorkspace(
  workspaces: Iterable<WorkspaceEntry>,
  abs: string,
): WorkspaceEntry | undefined {
  let best: WorkspaceEntry | undefined;
  let bestLength = -1;
  for (const workspace of workspaces) {
    if (workspace.archived) continue;
    const root = lexicalPath(workspace.path);
    const inside = abs === root || abs.startsWith(root === "/" ? "/" : `${root}/`);
    if (inside && root.length > bestLength) {
      best = workspace;
      bestLength = root.length;
    }
  }
  return best;
}

async function expandHome(source: FileSource, path: string): Promise<string> {
  if (!isHomePath(path)) return path;
  const home = await homeDirectory(source);
  if (!home) return "";
  return path === "~" ? home : `${home}${path.slice(1)}`;
}

/**
 * The app sends paths relative to `cwd` (`.` or empty for `cwd` itself), absolute ones (the file
 * preview), and `~` ones with `cwd: "~"`. The path is made absolute and looked up in the deepest
 * workspace that contains it; anything outside every workspace is `forbidden` rather than a wrong
 * relative path.
 */
export async function resolveRustFileTarget(
  source: FileSource,
  input: { cwd: string; path: string },
): Promise<RustFileTarget> {
  const trimmed = input.path.trim();
  let abs: string;
  if (isHomePath(trimmed) || isAbsolutePath(trimmed)) {
    abs = await expandHome(source, trimmed);
  } else {
    const base = await expandHome(source, input.cwd.trim());
    abs = base && isAbsolutePath(base) ? `${base}/${trimmed}` : "";
  }
  if (!abs) {
    throw new HostFileError(
      "bad_request",
      `Cannot resolve ${input.path} against ${input.cwd}: the host's home directory is unknown`,
    );
  }
  abs = lexicalPath(abs);
  const workspace = deepestWorkspace(await listWorkspaces(source), abs);
  if (!workspace) {
    throw new HostFileError("forbidden", `${input.path} is outside every workspace on this host`);
  }
  const root = lexicalPath(workspace.path);
  return {
    workspaceId: workspace.id,
    rel: abs === root ? "" : abs.slice(root === "/" ? 1 : root.length + 1),
  };
}
