import type { NotifySubscribeUrl } from "./client";

// ntfy topic names: letters, digits, `_` and `-`, at most 64 characters.
const NTFY_TOPIC_PATTERN = /^[A-Za-z0-9_-]{1,64}$/;

/** The trimmed topic to save, or null when the draft is not a valid ntfy topic. */
export function parseNtfyTopicDraft(draft: string): string | null {
  const topic = draft.trim();
  return NTFY_TOPIC_PATTERN.test(topic) ? topic : null;
}

/**
 * The ntfy app's subscribe deep link on Android, where the app registers it; the web URL
 * elsewhere (it opens the topic in the browser and in the iOS app's universal link).
 */
export function resolveNtfySubscribeLink(link: NotifySubscribeUrl, os: string): string {
  return os === "android" && link.app_url ? link.app_url : link.url;
}

/** Cluster hosts that kept their old ntfy settings, deduplicated, in the order given. */
export function listUnreachedHosts(unreached: readonly string[] | undefined): string[] {
  return Array.from(new Set((unreached ?? []).map((host) => host.trim()).filter(Boolean)));
}

// What `notify.config.set` accepts for `server`: an http(s) URL with a host and no whitespace,
// `?` or `#` (the daemon appends the topic as a path segment).
const NTFY_SERVER_PATTERN = /^https?:\/\/[^\s/?#]+[^\s?#]*$/i;

/**
 * The server to save, trimmed and without a trailing `/`; `""` clears the override so the host
 * uses its configured default. Null when the draft is not an http(s) URL the daemon accepts.
 */
export function parseNtfyServerDraft(draft: string): string | null {
  const server = draft.trim().replace(/\/+$/, "");
  if (server === "") {
    return "";
  }
  return NTFY_SERVER_PATTERN.test(server) ? server : null;
}
