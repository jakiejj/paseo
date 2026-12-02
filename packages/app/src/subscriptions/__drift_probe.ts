import type { Agent } from "@paseo-rs/client";
import { z } from "zod";
import { parses } from "./wire";
export const a = parses<Agent>()(z.object({ capabilities: z.array(z.string()) }));
export const b = parses<Agent>()(z.object({ missing_field: z.string() }));
export const c = parses<Agent>()(z.object({ title: z.number() }));
export const d = parses<Agent>()(z.object({ model: z.string().optional() }));
export const ok = parses<Agent>()(z.object({ status: z.string(), model: z.string().nullish() }));
