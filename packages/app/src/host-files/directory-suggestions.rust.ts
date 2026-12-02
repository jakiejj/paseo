// Rust builds: path suggestions from `file.search` (files in a workspace, best first) and
// `fs.suggest` (directories for adding a project) over the host's source. The TypeScript daemon's
// version is `directory-suggestions.ts`.

import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import { z } from "zod";
import { getTopicSource } from "@/subscriptions/source";
import type { DirectorySuggestions, DirectorySuggestionsQuery } from "./directory-suggestions";
import { resolveRustFileTarget } from "./rust-target";

/** `file.search` returns at most this many paths. */
const SEARCH_MAX = 1000;
/** `fs.suggest` returns at most this many directories. */
const SUGGEST_MAX = 100;

const searchPaths = z.array(z.string());
const suggestedDirectories = z.array(z.object({ path: z.string() }));

let nextRequestId = 0;

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** `file.search` paths are workspace-relative; the app wants them relative to `cwd` (`rel`). */
function underCwd(paths: string[], rel: string): string[] {
  if (!rel) return paths;
  const prefix = `${rel}/`;
  return paths.flatMap((path) => (path.startsWith(prefix) ? [path.slice(prefix.length)] : []));
}

/** `suffix` asks for paths that end with the query (a link's path), not fuzzy matches. */
function matching(paths: string[], query: DirectorySuggestionsQuery): string[] {
  if (query.matchMode !== "suffix") return paths;
  const wanted = query.query.replace(/^\.?\//, "");
  return paths.filter((path) => path === wanted || path.endsWith(`/${wanted}`));
}

/** `file.search` finds files only, so `includeDirectories` adds nothing inside a workspace. */
export async function getHostDirectorySuggestions(
  client: Pick<DaemonClient, "getDirectorySuggestions">,
  query: DirectorySuggestionsQuery,
): Promise<DirectorySuggestions> {
  nextRequestId += 1;
  const requestId = `directory-suggestions-${nextRequestId}`;
  const none = { directories: [], entries: [], error: null, requestId };
  try {
    const source = getTopicSource(client);
    if (!source) throw new Error("The host connection has no Rust source.");
    if (query.cwd) {
      if (query.includeFiles === false) return none;
      const target = await resolveRustFileTarget(source, { cwd: query.cwd, path: "" });
      // Narrowing after the search needs the whole list, not the first `limit` matches.
      const narrowed = target.rel !== "" || query.matchMode === "suffix";
      const searchLimit = narrowed ? SEARCH_MAX : query.limit;
      const found = searchPaths.parse(
        await source.call("file.search", {
          workspace_id: target.workspaceId,
          query: query.query,
          ...(searchLimit ? { limit: searchLimit } : {}),
        }),
      );
      const paths = matching(underCwd(found, target.rel), query).slice(0, query.limit);
      return { ...none, entries: paths.map((path) => ({ path, kind: "file" as const })) };
    }
    if (query.includeDirectories === false) return none;
    const directories = suggestedDirectories
      .parse(
        await source.call("fs.suggest", {
          query: query.query,
          ...(query.limit ? { limit: Math.min(query.limit, SUGGEST_MAX) } : {}),
        }),
      )
      .map((directory) => directory.path);
    return {
      ...none,
      directories,
      entries: directories.map((path) => ({ path, kind: "directory" as const })),
    };
  } catch (error) {
    return { ...none, error: errorMessage(error) };
  }
}
