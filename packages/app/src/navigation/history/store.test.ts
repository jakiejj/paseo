import { describe, expect, it } from "vitest";
import type { NavigationPlace } from "./model";
import {
  createNavigationHistoryStore,
  NAVIGATION_SETTLE_MS,
  NAVIGATION_TRAVERSAL_LANDING_MS,
} from "./store";

class ManualClock {
  now = 0;
  private pending = new Map<number, { at: number; callback: () => void }>();
  private nextId = 1;

  readonly timers = {
    now: () => this.now,
    setTimeout: (callback: () => void, ms: number) => {
      const id = this.nextId++;
      this.pending.set(id, { at: this.now + ms, callback });
      return id;
    },
    clearTimeout: (handle: unknown) => {
      this.pending.delete(handle as number);
    },
  };

  advance(ms: number) {
    this.now += ms;
    for (const [id, timer] of this.pending) {
      if (timer.at <= this.now) {
        this.pending.delete(id);
        timer.callback();
      }
    }
  }
}

function workspace(workspaceId: string, tabId: string | null = null): NavigationPlace {
  return { kind: "workspace", serverId: "srv", workspaceId, tabId };
}

function setup() {
  const clock = new ManualClock();
  const history = createNavigationHistoryStore(clock.timers);
  const entries = () => history.store.getState().history.entries;
  const index = () => history.store.getState().history.index;
  return { clock, history, entries, index };
}

const always = () => true;

describe("navigation history store", () => {
  it("records a place only after it settles", () => {
    const { clock, history, entries } = setup();
    history.observe(workspace("redirect-hop"));
    clock.advance(10);
    history.observe(workspace("a", "t1"));
    clock.advance(NAVIGATION_SETTLE_MS);
    expect(entries()).toEqual([workspace("a", "t1")]);
  });

  it("drops a pending place when the route stops being a place", () => {
    const { clock, history, entries } = setup();
    history.observe(workspace("a"));
    history.observe(null);
    clock.advance(NAVIGATION_SETTLE_MS);
    expect(entries()).toEqual([]);
  });

  it("commits an unsettled place before going back", () => {
    const { clock, history, entries } = setup();
    history.observe(workspace("a"));
    clock.advance(NAVIGATION_SETTLE_MS);
    history.observe(workspace("b"));
    expect(history.traverse("back", always)).toEqual(workspace("a"));
    expect(entries()).toEqual([workspace("a"), workspace("b")]);
  });

  it("does not record the move made by Back or Forward", () => {
    const { clock, history, entries, index } = setup();
    for (const place of [workspace("a"), workspace("b"), workspace("c")]) {
      history.observe(place);
      clock.advance(NAVIGATION_SETTLE_MS);
    }
    expect(history.traverse("back", always)).toEqual(workspace("b"));
    history.observe(workspace("b"));
    clock.advance(NAVIGATION_SETTLE_MS);
    expect(entries()).toHaveLength(3);
    expect(index()).toBe(1);

    expect(history.traverse("forward", always)).toEqual(workspace("c"));
    history.observe(workspace("c"));
    clock.advance(NAVIGATION_SETTLE_MS);
    expect(index()).toBe(2);
  });

  it("keeps forward entries when Back lands somewhere slightly different", () => {
    const { clock, history, entries, index } = setup();
    for (const place of [workspace("a", "t1"), workspace("b")]) {
      history.observe(place);
      clock.advance(NAVIGATION_SETTLE_MS);
    }
    history.traverse("back", always);
    history.observe(workspace("a", "t2"));
    clock.advance(NAVIGATION_SETTLE_MS);
    expect(entries()).toEqual([workspace("a", "t2"), workspace("b")]);
    expect(index()).toBe(0);
  });

  it("records a new move once the landing window has passed", () => {
    const { clock, history, entries } = setup();
    for (const place of [workspace("a"), workspace("b")]) {
      history.observe(place);
      clock.advance(NAVIGATION_SETTLE_MS);
    }
    history.traverse("back", always);
    clock.advance(NAVIGATION_TRAVERSAL_LANDING_MS + 1);
    history.observe(workspace("c"));
    clock.advance(NAVIGATION_SETTLE_MS);
    expect(entries()).toEqual([workspace("a"), workspace("c")]);
  });
});

describe("exit from Settings", () => {
  function screen(pathname: string): NavigationPlace {
    return { kind: "screen", pathname, serverId: null };
  }

  it("moves to the place before Settings and keeps Settings ahead for Forward", () => {
    const { clock, history, entries, index } = setup();
    history.observe(workspace("a"));
    clock.advance(NAVIGATION_SETTLE_MS);
    history.observe(screen("/settings/general"));
    clock.advance(NAVIGATION_SETTLE_MS);

    expect(history.exitSettings(always)).toEqual(workspace("a"));
    expect(index()).toBe(0);
    expect(entries()).toEqual([workspace("a"), screen("/settings/general")]);
  });

  it("returns null and leaves the history alone when nothing earlier is available", () => {
    const { clock, history, entries, index } = setup();
    history.observe(screen("/settings/general"));
    clock.advance(NAVIGATION_SETTLE_MS);

    expect(history.exitSettings(always)).toBeNull();
    expect(index()).toBe(0);
    expect(entries()).toEqual([screen("/settings/general")]);
  });
});
