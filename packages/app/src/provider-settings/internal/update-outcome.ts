import type { ProviderInstallationState } from "@/components/provider-installation-section";

/**
 * The native Update button's run, from the version it started on to the version the refreshed
 * inspection reports. The refresh starts after the update returns, so the outcome waits for one
 * refresh to be seen in flight and then to settle; the version on screen before that is stale.
 */
export type UpdatePhase =
  | { kind: "idle" }
  | { kind: "updating"; from: string | null }
  | { kind: "refreshing"; from: string | null; seen: boolean }
  | { kind: "done"; from: string | null; to: string | null };

export type UpdateOutcome =
  | { kind: "changed"; from: string; to: string }
  | { kind: "unchanged"; version: string }
  | { kind: "installed"; version: string };

export const idleUpdate: UpdatePhase = { kind: "idle" };

export function startUpdate(from: string | null): UpdatePhase {
  return { kind: "updating", from };
}

export function finishUpdate(phase: UpdatePhase): UpdatePhase {
  if (phase.kind !== "updating") return phase;
  return { kind: "refreshing", from: phase.from, seen: false };
}

export function observeRefresh(
  phase: UpdatePhase,
  facts: { refreshing: boolean; version: string | null },
): UpdatePhase {
  if (phase.kind !== "refreshing") return phase;
  if (facts.refreshing) return phase.seen ? phase : { ...phase, seen: true };
  if (!phase.seen) return phase;
  return { kind: "done", from: phase.from, to: facts.version };
}

export function readUpdateOutcome(phase: UpdatePhase): UpdateOutcome | null {
  if (phase.kind !== "done" || phase.to === null) return null;
  if (phase.from === null) return { kind: "installed", version: phase.to };
  if (phase.from === phase.to) return { kind: "unchanged", version: phase.to };
  return { kind: "changed", from: phase.from, to: phase.to };
}

export function readInstalledVersion(state: ProviderInstallationState): string | null {
  const inspection = state.status === "ready" ? state.installation?.inspection : undefined;
  return inspection?.status === "installed" ? (inspection.version ?? null) : null;
}
