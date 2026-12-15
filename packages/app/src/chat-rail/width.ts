import type { JsonValue } from "@getpaseo/protocol/agent-types";
import { DEFAULT_CONTENT_MAX_WIDTH } from "@/styles/theme";

function tabState(state: JsonValue | undefined) {
  return state && typeof state === "object" && !Array.isArray(state) ? state : {};
}

export function chatWidth(state: JsonValue | undefined, preferred: number | undefined) {
  const mode = tabState(state).chatWidth;
  if (mode === "full") return undefined;
  if (mode === "reading") return preferred ?? DEFAULT_CONTENT_MAX_WIDTH;
  return preferred;
}

export function toggleChatWidth(state: JsonValue | undefined, preferred: number | undefined) {
  const next = { ...tabState(state) };
  const fill = chatWidth(state, preferred) !== undefined;
  if (fill === (preferred === undefined)) delete next.chatWidth;
  else next.chatWidth = fill ? "full" : "reading";
  return Object.keys(next).length ? next : undefined;
}
