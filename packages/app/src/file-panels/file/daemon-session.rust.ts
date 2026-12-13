// A file session on the Rust daemon: the open file is the `fs.file` topic held in the subscription
// store, so every panel on one file shares one subscription, and a closed one reopens with backoff
// (a deleted file shows as missing and comes back when it is recreated).

import { readHostFile, writeHostFile } from "@/host-files/operations";
import { resolveRustFileTarget } from "@/host-files/rust-target";
import { base64Encode } from "@/rust-host/et/bytes";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { getTopicSource } from "@/subscriptions/source";
import { subscriptions, type TopicState } from "@/subscriptions/store";
import { fileTopic } from "@/subscriptions/topics";
import type { WireFileContent } from "@/subscriptions/wire";
import { toFileStat } from "@/view-models/file";
import type {
  DaemonFileClient,
  DaemonFileFeatures,
  DaemonFileSessionOptions,
} from "./daemon-session";
import type { FileObservation, FileSession, FileTarget } from "./handle";
import { createFilePreviewUrl } from "./preview-url";

function errorCode(error: Error | null): string | null {
  if (!error) return null;
  const code = Reflect.get(error, "code");
  return typeof code === "string" ? code : null;
}

/**
 * What the panel shows for the topic's state; null while it first loads. A stale value without a
 * `not_found` keeps showing: the subscription is reopening, or the host is offline.
 */
export function fileObservation(
  target: FileTarget,
  state: TopicState<WireFileContent>,
): FileObservation | null {
  const error = state.status === "live" ? null : state.error;
  if (errorCode(error) === "not_found") return { status: "missing", ...target };
  if (state.status === "loading") {
    return error ? { status: "error", ...target, error: error.message } : null;
  }
  return toFileStat(target.path, state.value);
}

function sameObservation(a: FileObservation, b: FileObservation): boolean {
  if (a.status !== b.status) return false;
  if (a.status === "ready" && b.status === "ready") {
    return a.modifiedAt === b.modifiedAt && a.size === b.size && a.kind === b.kind;
  }
  if (a.status === "error" && b.status === "error") return a.error === b.error;
  return true;
}

/** `features` are the TypeScript daemon's; the Rust daemon edits text and bytes. */
export function createDaemonFileSession(
  client: DaemonFileClient,
  _features: DaemonFileFeatures,
  options?: Pick<DaemonFileSessionOptions, "serverId">,
): FileSession {
  const serverId = options?.serverId;
  if (!serverId) throw new Error("The Rust file session needs the host's server ID.");
  return {
    async observe(target, onObservation) {
      const source = getTopicSource(client);
      if (!source) throw new Error("The host connection has no Rust source.");
      const located = await resolveRustFileTarget(source, target);
      const host = subscriptionHostKey(serverId);
      const params = { workspace_id: located.workspaceId, path: located.rel };
      const release = subscriptions.acquire(host, fileTopic, params);
      const current = () => fileObservation(target, subscriptions.read(host, fileTopic, params));
      let last: FileObservation | null = null;
      let initialized = false;
      let resolveInitial: (observation: FileObservation) => void = () => {};
      const initial = new Promise<FileObservation>((resolve) => {
        resolveInitial = resolve;
      });
      const onChange = () => {
        const next = current();
        if (!next || (last && sameObservation(last, next))) return;
        last = next;
        if (initialized) {
          onObservation(next);
          return;
        }
        initialized = true;
        resolveInitial(next);
      };
      const unsubscribe = subscriptions.subscribe(onChange);
      onChange();
      return {
        initial: await initial,
        unsubscribe() {
          unsubscribe();
          release();
        },
      };
    },
    async read(target) {
      return readHostFile(client, target);
    },
    async write({ target, content, ...expected }) {
      return writeHostFile(client, {
        ...target,
        ...expected,
        ...(typeof content === "string"
          ? { content }
          : { content: base64Encode(content), contentEncoding: "base64" }),
      });
    },
    createUrl: createFilePreviewUrl,
  };
}
