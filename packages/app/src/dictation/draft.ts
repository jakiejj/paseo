export function appendDictationTranscript(draft: string, text: string): string {
  if (!text) return draft;
  const shouldPad = draft.length > 0 && !/\s$/.test(draft);
  return `${draft}${shouldPad ? " " : ""}${text}`;
}
