// The `project_untrusted` items of one host's `attention` topic, held in the subscription store
// (the agent and workspace feeds hold the same entry; the store shares it).

import { useEffect, useState } from "react";
import type { Collection } from "@/subscriptions/collection";
import { subscriptionHostKey } from "@/subscriptions/host-key";
import { subscriptions } from "@/subscriptions/store";
import { attentionTopic } from "@/subscriptions/topics";
import type { WireAttention } from "@/subscriptions/wire";
import { type UntrustedProject, untrustedProjects } from "./project-trust-model";

const NO_PARAMS = {};
const NONE: UntrustedProject[] = [];

export function useUntrustedProjects(serverId: string, enabled: boolean): UntrustedProject[] {
  const [projects, setProjects] = useState<UntrustedProject[]>(NONE);
  useEffect(() => {
    setProjects(NONE);
    if (!serverId || !enabled) return;
    const host = subscriptionHostKey(serverId);
    const release = subscriptions.acquire(host, attentionTopic, NO_PARAMS);
    let read: Collection<WireAttention> | null = null;
    let shown = "[]";
    const project = () => {
      const state = subscriptions.read(host, attentionTopic, NO_PARAMS);
      if (state.status === "loading" || state.value === read) return;
      read = state.value;
      const next = untrustedProjects(state.value.values());
      const json = JSON.stringify(next);
      if (json === shown) return;
      shown = json;
      setProjects(next);
    };
    const unsubscribe = subscriptions.subscribe(project);
    project();
    return () => {
      unsubscribe();
      release();
    };
  }, [enabled, serverId]);
  return projects;
}
