// Collection topics (`agents`, `attention`, `workspaces`, `projects`, `terminals`, `hosts`): the
// snapshot is the item list and each delta upserts or removes one item by id.

import { z } from "zod";
import { TopicParseError, type TopicDefinition } from "./store";

export type Collection<T> = ReadonlyMap<string, T>;

export function collectionTopic<T extends { id: string }>(
  topic: string,
  item: z.ZodType<T>,
): TopicDefinition<Collection<T>> {
  const snapshotSchema = z.array(item);
  const deltaSchema = z.discriminatedUnion("op", [
    z.object({ op: z.literal("upsert"), item }),
    z.object({ op: z.literal("remove"), id: z.string() }),
  ]);
  return {
    topic,
    snapshot(value) {
      const parsed = snapshotSchema.safeParse(value);
      if (!parsed.success) throw new TopicParseError(topic, parsed.error.message);
      return new Map(parsed.data.map((entry) => [entry.id, entry]));
    },
    delta(state, value) {
      const parsed = deltaSchema.safeParse(value);
      if (!parsed.success) throw new TopicParseError(topic, parsed.error.message);
      const delta = parsed.data;
      if (delta.op === "remove" && !state.has(delta.id)) return state;
      const next = new Map(state);
      if (delta.op === "upsert") next.set(delta.item.id, delta.item);
      else next.delete(delta.id);
      return next;
    },
  };
}
