// A project's `paseo.json` settings, read and written by the project settings screen and the
// worktree setup callout. This file serves the TypeScript daemon through its client;
// `operations.rust.ts` serves the Rust daemon, which keeps them in `.paseo/config.toml`.

import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";

export type ProjectConfigRead = Awaited<ReturnType<DaemonClient["readProjectConfig"]>>;
export type ProjectConfigWrite = Awaited<ReturnType<DaemonClient["writeProjectConfig"]>>;
export type ProjectConfigWriteInput = Parameters<DaemonClient["writeProjectConfig"]>[0];

/** `config` is null when the project has no config file yet. */
export function readHostProjectConfig(
  client: Pick<DaemonClient, "readProjectConfig">,
  repoRoot: string,
): Promise<ProjectConfigRead> {
  return client.readProjectConfig(repoRoot);
}

/** A file changed since `expectedRevision` is `stale_project_config`, not a write. */
export function writeHostProjectConfig(
  client: Pick<DaemonClient, "writeProjectConfig">,
  input: ProjectConfigWriteInput,
): Promise<ProjectConfigWrite> {
  return client.writeProjectConfig(input);
}
