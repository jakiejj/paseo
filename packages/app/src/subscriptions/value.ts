// Value topics (`fs.file`, `git.status`, ...): the snapshot is the value and each delta is the whole
// new value.

import type { z } from "zod";
import { TopicParseError, type TopicDefinition } from "./store";

export function valueTopic<T>(topic: string, schema: z.ZodType<T>): TopicDefinition<T> {
  function parse(value: unknown): T {
    const parsed = schema.safeParse(value);
    if (!parsed.success) throw new TopicParseError(topic, parsed.error.message);
    return parsed.data;
  }
  return {
    topic,
    snapshot: parse,
    delta: (_state, value) => parse(value),
  };
}
