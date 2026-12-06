// A workspace the user just picked, so its selection counts as an open (`workspace.open`). Only
// `navigateToWorkspace` marks one: the launch restore, `navigateToLastWorkspace` and a reconnect
// re-selection select a workspace without the user picking it, and they must not count.

const INTENT_TTL_MS = 5_000;

let pending: { serverId: string; workspaceId: string; at: number } | null = null;

export function markUserWorkspaceSelection(
  serverId: string,
  workspaceId: string,
  now = Date.now(),
) {
  pending = { serverId, workspaceId, at: now };
}

/**
 * True once for a selection the user picked (a fresh mark for this workspace), and consumes the
 * mark. Any other selection returns false and leaves the mark for its own selection to take.
 */
export function takeUserWorkspaceSelection(
  serverId: string,
  workspaceId: string,
  now = Date.now(),
): boolean {
  if (!pending) return false;
  const match =
    pending.serverId === serverId &&
    pending.workspaceId === workspaceId &&
    now - pending.at < INTENT_TTL_MS;
  if (match) pending = null;
  return match;
}
