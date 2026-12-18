import type { SyncPartition } from "./host-store";

// TS hosts use the client's sync registry for every resource, including archives.
export function openArchive(
  _serverId: string | undefined,
  _resource: unknown,
  _args: unknown,
): SyncPartition | null {
  return null;
}
