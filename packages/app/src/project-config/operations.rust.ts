// Rust builds: the project's settings live in `.paseo/config.toml` in the workspace at `repoRoot`,
// read and written with `file.read`/`file.write`. The revision is the file's mtime and size; a write
// sends the mtime as `if_mtime`, so a file changed since the read is `stale_project_config`. The
// TypeScript daemon's version is `operations.ts`.

import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";
import type { ProjectConfigRpcError } from "@getpaseo/protocol/paseo-config-schema";
import { z } from "zod";
import { resolveRustFileTarget, type RustFileTarget } from "@/host-files/rust-target";
import { getTopicSource, type TopicSource } from "@/subscriptions/source";
import { wireFileContent } from "@/subscriptions/wire";
import type { ProjectConfigRead, ProjectConfigWrite, ProjectConfigWriteInput } from "./operations";
import { PROJECT_CONFIG_PATH, paseoConfigToToml, tomlToPaseoConfig } from "./toml";

const conflictData = z.object({ mtime: z.number(), size: z.number().optional() }).partial();

let nextRequestId = 0;

function requestId(): string {
  nextRequestId += 1;
  return `project-config-${nextRequestId}`;
}

function errorCode(error: unknown): string | null {
  if (typeof error !== "object" || error === null) return null;
  const code = Reflect.get(error, "code");
  return typeof code === "string" ? code : null;
}

interface ConfigFile {
  source: TopicSource;
  target: RustFileTarget;
}

/** The config file's place on the host; null when no workspace holds `repoRoot`. */
async function locate(client: object, repoRoot: string): Promise<ConfigFile | null> {
  const source = getTopicSource(client);
  if (!source) return null;
  try {
    const target = await resolveRustFileTarget(source, {
      cwd: repoRoot,
      path: PROJECT_CONFIG_PATH,
    });
    return { source, target };
  } catch {
    return null;
  }
}

/** The file's text and revision, or null when there is none. */
async function readFile(file: ConfigFile) {
  try {
    const content = wireFileContent.parse(
      await file.source.call("file.read", {
        workspace_id: file.target.workspaceId,
        path: file.target.rel,
      }),
    );
    return { text: content.text ?? "", mtime: content.mtime, size: content.size };
  } catch (error) {
    if (errorCode(error) === "not_found") return null;
    throw error;
  }
}

export async function readHostProjectConfig(
  client: Pick<DaemonClient, "readProjectConfig">,
  repoRoot: string,
): Promise<ProjectConfigRead> {
  const rid = requestId();
  const file = await locate(client, repoRoot);
  if (!file) {
    return { requestId: rid, repoRoot, ok: false, error: { code: "project_not_found" } };
  }
  const read = await readFile(file);
  if (!read) return { requestId: rid, repoRoot, ok: true, config: null, revision: null };
  try {
    return {
      requestId: rid,
      repoRoot,
      ok: true,
      config: tomlToPaseoConfig(read.text),
      revision: { mtimeMs: read.mtime, size: read.size },
    };
  } catch {
    return { requestId: rid, repoRoot, ok: false, error: { code: "invalid_project_config" } };
  }
}

export async function writeHostProjectConfig(
  client: Pick<DaemonClient, "writeProjectConfig">,
  input: ProjectConfigWriteInput,
): Promise<ProjectConfigWrite> {
  const { repoRoot } = input;
  const rid = requestId();
  const fail = (error: ProjectConfigRpcError): ProjectConfigWrite => ({
    requestId: rid,
    repoRoot,
    ok: false,
    error,
  });
  const file = await locate(client, repoRoot);
  if (!file) return fail({ code: "project_not_found" });
  const current = await readFile(file);
  let text: string;
  try {
    text = paseoConfigToToml(input.config, current?.text ?? "");
  } catch {
    return fail({ code: "invalid_project_config" });
  }
  try {
    await file.source.call("file.write", {
      workspace_id: file.target.workspaceId,
      path: file.target.rel,
      text,
      ...(input.expectedRevision
        ? { if_mtime: input.expectedRevision.mtimeMs }
        : { overwrite: false }),
    });
  } catch (error) {
    if (errorCode(error) !== "conflict") return fail({ code: "write_failed" });
    const data = conflictData.safeParse(
      typeof error === "object" && error !== null ? Reflect.get(error, "data") : undefined,
    );
    const mtime = data.success ? data.data.mtime : undefined;
    return fail({
      code: "stale_project_config",
      currentRevision: mtime !== undefined ? { mtimeMs: mtime, size: data.data?.size ?? 0 } : null,
    });
  }
  const written = await readFile(file);
  return {
    requestId: rid,
    repoRoot,
    ok: true,
    config: tomlToPaseoConfig(written?.text ?? text),
    revision: { mtimeMs: written?.mtime ?? 0, size: written?.size ?? 0 },
  };
}
