/** The folder a placement shows: the checkout's basename, or the workspace name for a secondary one. */
export function placementFolder(path: string, workspaceName?: string | null): string {
  if (workspaceName) return workspaceName;
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

/** `host · folder`: a placement's label in the `+` menu of a group that spans placements. */
export function placementRowLabel(input: { serverName: string; folder: string }): string {
  return `${input.serverName} · ${input.folder}`;
}

/**
 * The row title: the workspace's own title. The host is the row's tag, so a spanning group's row
 * does not repeat it here.
 */
export function resolveRowTitle(input: { primary: string }): string {
  return input.primary;
}
