/**
 * Saved sidebar state (fold, order, filters) is keyed by a group's aliases, not only its current
 * key, so the state survives the key changing (docs/project-identity.md, "Group key").
 */
export interface AliasCandidate {
  key: string;
  /** Every alias the group could be stored under; `key` is one of them. */
  aliases: readonly string[];
}

/** The current key first, then the other aliases, each once, in sorted order. */
export function groupAliases(input: {
  key: string;
  memberKeys: readonly string[];
  placementKeys: readonly string[];
}): string[] {
  const others = new Set([...input.memberKeys, ...input.placementKeys]);
  others.delete(input.key);
  return [input.key, ...Array.from(others).sort()];
}

/**
 * Each alias belongs to one group: the group whose current key equals it, else the group with the
 * smallest current key among those listing it. Returns each group's owned aliases, current first.
 */
export function claimGroupAliases(groups: readonly AliasCandidate[]): Map<string, string[]> {
  const candidatesByAlias = new Map<string, AliasCandidate[]>();
  for (const group of groups) {
    for (const alias of group.aliases) {
      candidatesByAlias.set(alias, [...(candidatesByAlias.get(alias) ?? []), group]);
    }
  }

  const owned = new Map<string, string[]>(groups.map((group) => [group.key, []]));
  for (const [alias, candidates] of candidatesByAlias) {
    const owner =
      candidates.find((candidate) => candidate.key === alias) ?? smallestKey(candidates);
    owned.get(owner.key)?.push(alias);
  }
  for (const [groupKey, aliases] of owned) {
    owned.set(groupKey, orderCurrentFirst(groupKey, aliases));
  }
  return owned;
}

/** True when any of the group's aliases is stored; the alias the value sits under is irrelevant. */
export function isGroupMarked(stored: ReadonlySet<string>, aliases: readonly string[]): boolean {
  return aliases.some((alias) => stored.has(alias));
}

export function setGroupMarked(
  stored: ReadonlySet<string>,
  aliases: readonly string[],
  marked: boolean,
): Set<string> {
  const next = new Set(stored);
  for (const alias of aliases) {
    if (marked) {
      next.add(alias);
    } else {
      next.delete(alias);
    }
  }
  return next;
}

function smallestKey(candidates: readonly AliasCandidate[]): AliasCandidate {
  const sorted = [...candidates].sort((left, right) => (left.key < right.key ? -1 : 1));
  return sorted[0] ?? candidates[0];
}

function orderCurrentFirst(groupKey: string, aliases: readonly string[]): string[] {
  const rest = aliases.filter((alias) => alias !== groupKey).sort();
  return aliases.includes(groupKey) ? [groupKey, ...rest] : rest;
}
