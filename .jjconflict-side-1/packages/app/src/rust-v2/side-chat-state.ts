// Which side chat cards an agent shows, which one is expanded, and which hold an answer the user
// has not seen. The daemon owns the chats themselves; this is view state only.

export interface AgentSideChats {
  /** Open side chats, oldest first. */
  ids: string[];
  /** The one expanded card; the others show their header line only. */
  expanded: string | null;
  /** Cards whose answer arrived while they were collapsed. */
  unread: string[];
}

export const EMPTY_SIDE_CHATS: AgentSideChats = { ids: [], expanded: null, unread: [] };

function without(ids: string[], id: string): string[] {
  return ids.includes(id) ? ids.filter((other) => other !== id) : ids;
}

/** A new side chat: its card goes last and opens, collapsing the others. */
export function openedSideChat(state: AgentSideChats, id: string): AgentSideChats {
  return {
    ids: state.ids.includes(id) ? state.ids : [...state.ids, id],
    expanded: id,
    unread: without(state.unread, id),
  };
}

/** Tap on a card's header: expand it (collapsing the others), or collapse it when expanded. */
export function toggledSideChat(state: AgentSideChats, id: string): AgentSideChats {
  return {
    ...state,
    expanded: state.expanded === id ? null : id,
    unread: without(state.unread, id),
  };
}

/** An answer finished; unread when its card is collapsed. */
export function answeredSideChat(state: AgentSideChats, id: string): AgentSideChats {
  if (state.expanded === id || !state.ids.includes(id) || state.unread.includes(id)) return state;
  return { ...state, unread: [...state.unread, id] };
}

export function closedSideChat(state: AgentSideChats, id: string): AgentSideChats {
  return {
    ids: without(state.ids, id),
    expanded: state.expanded === id ? null : state.expanded,
    unread: without(state.unread, id),
  };
}

/**
 * The daemon's open side chats (`agent.btw.list`) after a reload or reconnect, collapsed. Cards
 * opened while the list was on its way stay; one the daemon closed drops itself when its topic
 * says so.
 */
export function syncedSideChats(state: AgentSideChats, daemonIds: string[]): AgentSideChats {
  const ids = [...daemonIds, ...state.ids.filter((id) => !daemonIds.includes(id))];
  return {
    ids,
    expanded: state.expanded && ids.includes(state.expanded) ? state.expanded : null,
    unread: state.unread.filter((id) => ids.includes(id)),
  };
}
