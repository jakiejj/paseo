import type { UserMessageItem } from "@/types/stream";

export interface UnloadedPromptLookup {
  /**
   * The prompt of the turn that the rows loaded from `startSeq` begin inside. Undefined while it
   * is read, null when there is none.
   */
  get: (startSeq: number) => UserMessageItem | null | undefined;
}

interface Lookup {
  before: number;
  prompt: UserMessageItem | null | undefined;
}

/** Reads the prompt above the loaded rows once, and again only when those rows reach past it. */
export function createUnloadedPromptLookup(input: {
  find: (seq: number) => Promise<UserMessageItem | null>;
  onSettled: () => void;
}): UnloadedPromptLookup {
  let lookup: Lookup | null = null;

  const answers = (current: Lookup, startSeq: number) => {
    if (startSeq > current.before) return false;
    if (!current.prompt) return startSeq === current.before;
    return (current.prompt.timelineCursor?.seq ?? startSeq) < startSeq;
  };

  return {
    get(startSeq) {
      if (lookup && answers(lookup, startSeq)) return lookup.prompt;
      const current: Lookup = { before: startSeq, prompt: undefined };
      lookup = current;
      const settle = (prompt: UserMessageItem | null) => {
        current.prompt = prompt;
        if (lookup === current) input.onSettled();
      };
      input.find(startSeq).then(settle, (error: unknown) => {
        console.warn("[Timeline] failed to read the pinned prompt", error);
        settle(null);
      });
      return undefined;
    },
  };
}
