// @paseo-rs/client: the typed client for the Rust daemon. `src/generated` is
// written by `paseo-codegen ts` (see rust/README.md); this file and client.ts
// are hand-written.

import type { Methods, Topics } from "./generated/api";

export * from "./client";
export { METHODS, TOPICS } from "./generated/api";
export type { MethodMeta, Methods, Perm, Topics } from "./generated/api";
export type * from "./generated/types";
// Keep the original public name for consumers of the agents topic.
export type { AgentDirectoryRowChange as AgentChange } from "./generated/types";
// Hand-written until the daemon registers jj.*; see ./jj.ts.
export type * from "./jj";

export type MethodName = keyof Methods;
export type Params<M extends MethodName> = Methods[M]["params"];
export type Result<M extends MethodName> = Methods[M]["result"];
export type TopicName = keyof Topics;
export type TopicParams<K extends TopicName> = Topics[K]["params"];
export type Snapshot<K extends TopicName> = Topics[K]["snapshot"];
export type Delta<K extends TopicName> = Topics[K]["delta"];
