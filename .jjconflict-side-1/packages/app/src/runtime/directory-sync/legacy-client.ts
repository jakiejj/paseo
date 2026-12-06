import type { DaemonClient } from "@getpaseo/client/internal/daemon-client";

/** TypeScript-daemon directory calls. Rust builds resolve `legacy-client.rust.ts`. */
export function fetchAgents(
  client: DaemonClient,
  query: Parameters<DaemonClient["fetchAgents"]>[0],
) {
  return client.fetchAgents(query);
}

export function observeAgents(
  client: DaemonClient,
  query: Parameters<DaemonClient["observeAgents"]>[0],
) {
  return client.observeAgents(query);
}

export function fetchWorkspaces(
  client: DaemonClient,
  query: Parameters<DaemonClient["fetchWorkspaces"]>[0],
) {
  return client.fetchWorkspaces(query);
}

export function observeWorkspaces(
  client: DaemonClient,
  query: Parameters<DaemonClient["observeWorkspaces"]>[0],
) {
  return client.observeWorkspaces(query);
}

export function listProjects(
  client: DaemonClient,
  query?: Parameters<DaemonClient["listProjects"]>[0],
) {
  return client.listProjects(query);
}

export function observeProjectUpdates(client: DaemonClient) {
  return client.observeEvents(["project.update"]);
}
