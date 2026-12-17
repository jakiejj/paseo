// Path suggestions on a host: files and directories inside a workspace (autocomplete, file search,
// link resolution), or directories anywhere for adding a project.

import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";

export type DirectorySuggestionsQuery = Parameters<DaemonClient["getDirectorySuggestions"]>[0];
export type DirectorySuggestions = Awaited<ReturnType<DaemonClient["getDirectorySuggestions"]>>;

/** With `cwd`, entries under it, relative to it; without, directories for adding a project. */
export function getHostDirectorySuggestions(
  client: Pick<DaemonClient, "getDirectorySuggestions">,
  query: DirectorySuggestionsQuery,
): Promise<DirectorySuggestions> {
  return client.getDirectorySuggestions(query);
}
