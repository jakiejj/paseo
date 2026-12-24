import type { TFunction } from "i18next";
import { z } from "zod";

export const HolderStatusSchema = z.object({
  host_id: z.string(),
  pid: z.number().int().positive(),
  busy_agents: z.array(z.object({ id: z.string(), title: z.string(), status: z.string() })),
  // Absent from older hosts, and until the daemon has compared the builds.
  update: z.object({ state: z.string(), since: z.number().optional() }).optional(),
});

export type HolderStatus = z.infer<typeof HolderStatusSchema>;

const MAX_NAMES = 5;

/** One busy agent per line, or null when none is busy. */
export function busyAgentNames(t: TFunction, busy: HolderStatus["busy_agents"]): string | null {
  const names = busy.slice(0, MAX_NAMES).map((agent) => {
    const name = agent.title || agent.id;
    return agent.status === "blocked"
      ? t("settings.host.daemon.holderRestart.needsInput", { name })
      : name;
  });
  if (busy.length > names.length) {
    names.push(t("settings.host.daemon.holderRestart.more", { count: busy.length - names.length }));
  }
  return names.length ? names.join("\n") : null;
}
