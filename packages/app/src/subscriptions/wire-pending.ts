// Rust daemon wire shapes added while wire.ts and topics.ts move to the generated
// `@paseo-rs/client` types. Merge these into wire.ts (schemas) and topics.ts (`hostsTopic`) once
// that lands.

import { z } from "zod";
import { collectionTopic } from "./collection";

/** One `hosts` topic item (`host.list`): a cluster member as this host sees it. */
export const wireHostStatus = z.object({
  id: z.string(),
  name: z.string(),
  address: z.string().nullish(),
  reachable: z.boolean(),
  hops: z.number().nullish(),
  /** Why a direct link is down (e.g. versions differ). */
  error: z.string().nullish(),
});
export type WireHostStatus = z.infer<typeof wireHostStatus>;

/** The cluster's hosts as the subscribed host sees them; refused outside a cluster. */
export const hostsTopic = collectionTopic("hosts", wireHostStatus);

/** One `script.list` entry: a project config script and its running terminal, if any. */
export const wireScriptInfo = z.object({
  name: z.string(),
  command: z.string(),
  terminal_id: z.string().nullish(),
});
export type WireScriptInfo = z.infer<typeof wireScriptInfo>;
