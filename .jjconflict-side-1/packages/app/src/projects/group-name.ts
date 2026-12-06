export interface GroupNameCandidate {
  displayName: string;
  customName: string | null;
}

/** A custom name wins; otherwise the most common display name, ties to the alphabetically first. */
export function pickGroupName(members: readonly GroupNameCandidate[]): string {
  const custom = members.find((member) => member.customName);
  if (custom?.customName) return custom.customName;
  const counts = new Map<string, number>();
  for (const member of members) {
    counts.set(member.displayName, (counts.get(member.displayName) ?? 0) + 1);
  }
  const ranked = Array.from(counts).sort(
    ([nameA, countA], [nameB, countB]) => countB - countA || (nameA < nameB ? -1 : 1),
  );
  return ranked[0]?.[0] ?? "";
}
