import { describe, expect, it } from "vitest";
import {
  answeredSideChat,
  closedSideChat,
  EMPTY_SIDE_CHATS,
  openedSideChat,
  syncedSideChats,
  toggledSideChat,
  type AgentSideChats,
} from "./side-chat-state";

function opened(...ids: string[]): AgentSideChats {
  return ids.reduce(openedSideChat, EMPTY_SIDE_CHATS);
}

describe("side chat cards", () => {
  it("adds each new side chat as its own card, expanded, collapsing the others", () => {
    const state = opened("btw_1", "btw_2");
    expect(state.ids).toEqual(["btw_1", "btw_2"]);
    expect(state.expanded).toBe("btw_2");
  });

  it("expands a tapped card and collapses the expanded one; tapping it again collapses it", () => {
    let state = toggledSideChat(opened("btw_1", "btw_2"), "btw_1");
    expect(state.expanded).toBe("btw_1");
    state = toggledSideChat(state, "btw_1");
    expect(state.expanded).toBeNull();
  });

  it("marks an answer unread only while its card is collapsed, until it is expanded", () => {
    let state = answeredSideChat(opened("btw_1", "btw_2"), "btw_2");
    expect(state.unread).toEqual([]);
    state = answeredSideChat(state, "btw_1");
    expect(state.unread).toEqual(["btw_1"]);
    state = toggledSideChat(state, "btw_1");
    expect(state.unread).toEqual([]);
  });

  it("ignores an answer for a card that is gone", () => {
    expect(answeredSideChat(opened("btw_1"), "btw_9")).toEqual(opened("btw_1"));
  });

  it("drops a closed card with its unread mark and expands none", () => {
    let state = answeredSideChat(opened("btw_1", "btw_2"), "btw_1");
    state = closedSideChat(toggledSideChat(state, "btw_2"), "btw_2");
    expect(state).toEqual({ ids: ["btw_1"], expanded: null, unread: ["btw_1"] });
    state = closedSideChat(state, "btw_1");
    expect(state).toEqual(EMPTY_SIDE_CHATS);
  });

  it("recovers the daemon's open side chats collapsed, keeping the ones opened meanwhile", () => {
    const state = syncedSideChats(opened("btw_3"), ["btw_1", "btw_2", "btw_3"]);
    expect(state.ids).toEqual(["btw_1", "btw_2", "btw_3"]);
    expect(state.expanded).toBe("btw_3");
    const fresh = syncedSideChats(EMPTY_SIDE_CHATS, ["btw_1"]);
    expect(fresh).toEqual({ ids: ["btw_1"], expanded: null, unread: [] });
  });
});
