import { describe, expect, it, vi } from "vitest";
import { createComposerAutoHideStore, type ComposerAutoHideStore } from "./store";

const VIEWPORT = 700;
const CONTENT = 10_000;
const END = CONTENT - VIEWPORT;

function hiddenStore(): ComposerAutoHideStore {
  const store = createComposerAutoHideStore();
  for (const offsetY of [END, END - 60, END - 120]) {
    store.observeScroll({ offsetY, contentHeight: CONTENT, viewportHeight: VIEWPORT });
  }
  expect(store.getSnapshot().visibility).toBe("hidden");
  return store;
}

function attach(store: ComposerAutoHideStore) {
  const jump = vi.fn<() => void>();
  const focus = vi.fn<() => void>();
  const startDictation = vi.fn<() => void>();
  store.attachJumpToLatest(jump);
  store.attachComposer({ focus, startDictation });
  return { jump, focus, startDictation };
}

describe("the pill's buttons", () => {
  it("latest runs the timeline's scroll-to-bottom at once and brings the composer back", () => {
    const store = hiddenStore();
    const { jump, focus, startDictation } = attach(store);

    store.jumpToLatest();

    expect(jump).toHaveBeenCalledTimes(1);
    expect(store.getSnapshot().visibility).toBe("hidden");
    expect(focus).not.toHaveBeenCalled();
    expect(startDictation).not.toHaveBeenCalled();

    store.observeScroll({ offsetY: END, contentHeight: CONTENT, viewportHeight: VIEWPORT });
    expect(jump).toHaveBeenCalledTimes(1);
    expect(store.getSnapshot().visibility).toBe("shown");
  });

  it("message focuses the composer and never scrolls the timeline", () => {
    const store = hiddenStore();
    const { jump, focus } = attach(store);

    store.revealAndFocus();
    store.finishReveal();

    expect(focus).toHaveBeenCalledTimes(1);
    expect(jump).not.toHaveBeenCalled();
    expect(store.getSnapshot().visibility).toBe("shown");
  });

  it("mic starts dictation and never scrolls the timeline", () => {
    const store = hiddenStore();
    const { jump, startDictation } = attach(store);

    store.revealAndDictate();
    store.finishReveal();

    expect(startDictation).toHaveBeenCalledTimes(1);
    expect(jump).not.toHaveBeenCalled();
  });

  it("uses the timeline that attached last and none after it detaches", () => {
    const store = hiddenStore();
    const first = vi.fn<() => void>();
    const second = vi.fn<() => void>();
    store.attachJumpToLatest(first);
    const detachSecond = store.attachJumpToLatest(second);

    store.jumpToLatest();
    detachSecond();
    store.jumpToLatest();

    expect(first).not.toHaveBeenCalled();
    expect(second).toHaveBeenCalledTimes(1);
  });
});

describe("attachments", () => {
  it("publishes the attachment count for the pill", () => {
    const store = hiddenStore();
    const listener = vi.fn<() => void>();
    store.subscribe(listener);

    store.setAttachmentCount(1);
    expect(store.getSnapshot()).toMatchObject({ visibility: "hidden", attachmentCount: 1 });
    expect(listener).toHaveBeenCalledTimes(1);

    store.setAttachmentCount(1);
    expect(listener).toHaveBeenCalledTimes(1);
  });
});
