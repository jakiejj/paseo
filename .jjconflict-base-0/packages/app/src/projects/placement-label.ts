/** The folder a placement shows: the checkout's basename, or the workspace name for a secondary one. */
export function placementFolder(path: string, workspaceName?: string | null): string {
  if (workspaceName) return workspaceName;
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

/** `host · folder`, shown on rows of a group that spans more than one placement. */
export function placementRowLabel(input: { serverName: string; folder: string }): string {
  return `${input.serverName} · ${input.folder}`;
}
