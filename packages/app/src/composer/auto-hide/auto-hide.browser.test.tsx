import React, { act, useCallback, useMemo, useRef } from "react";
import { createRoot, type Root } from "react-dom/client";
import {
  ScrollView,
  Text,
  View,
  type NativeScrollEvent,
  type NativeSyntheticEvent,
} from "react-native";
import { SafeAreaProvider } from "react-native-safe-area-context";
import { afterEach, beforeEach, describe, expect, it, vi, type Mock } from "vitest";
import { page } from "vitest/browser";
import { CoreRegistriesProvider } from "@/core-actions/testing";
import { ComposerDock } from "@/composer/dock";
import {
  ComposerAutoHideProvider,
  ComposerAutoHideReporter,
  ComposerAutoHideTail,
  useComposerAutoHideJumpToLatest,
  useComposerAutoHideScrollObserver,
} from "./index";
import { ComposerAutoHidePill } from "./pill";

// App sources compile against the classic JSX runtime, which expects React on the global.
beforeEach(() => vi.stubGlobal("React", React));

const ROW_HEIGHT = 80;
const ROW_COUNT = 60;
const COMPOSER_HEIGHT = 120;
const ROWS = Array.from({ length: ROW_COUNT }, (_, index) => index);

/** The timeline's return to the latest messages: record the request, then scroll to the end. */
function Timeline({ onJumpToLatest }: { onJumpToLatest: () => void }) {
  const observe = useComposerAutoHideScrollObserver();
  const scrollRef = useRef<ScrollView>(null);
  const jumpToLatest = useCallback(() => {
    onJumpToLatest();
    scrollRef.current?.scrollToEnd({ animated: false });
  }, [onJumpToLatest]);
  useComposerAutoHideJumpToLatest(jumpToLatest);
  const report = useCallback(
    (event: NativeSyntheticEvent<NativeScrollEvent>) => {
      const { contentOffset, contentSize, layoutMeasurement } = event.nativeEvent;
      observe?.({
        offsetY: contentOffset.y,
        contentHeight: contentSize.height,
        viewportHeight: layoutMeasurement.height,
      });
    },
    [observe],
  );
  return (
    <ScrollView ref={scrollRef} testID="timeline" scrollEventThrottle={0} onScroll={report}>
      {ROWS.map((row) => (
        <View key={row} testID={`row-${row}`} style={rowStyle}>
          <Text>Message {row}</Text>
        </View>
      ))}
      <ComposerAutoHideTail />
    </ScrollView>
  );
}

const rowStyle = { height: ROW_HEIGHT };
const composerStyle = { height: COMPOSER_HEIGHT };
const screenStyle = { height: 844, width: 390, display: "flex" as const };

interface Harness {
  focus: Mock<() => void>;
  startDictation: Mock<() => void>;
  jumpToLatest: Mock<() => void>;
  /** Moves the mounted chat to another conversation, as a phone does on a workspace switch. */
  showConversation: (key: string) => void;
}

function Chat({
  conversationKey,
  draft,
  attachmentCount,
  ...harness
}: Omit<Harness, "showConversation"> & {
  conversationKey: string;
  draft: string;
  attachmentCount: number;
}) {
  const target = useMemo(
    () => ({ focus: harness.focus, startDictation: harness.startDictation }),
    [harness.focus, harness.startDictation],
  );
  return (
    <ComposerAutoHideProvider
      conversationKey={conversationKey}
      enabled
      needsInput={false}
      trackClearance={0}
      pillTransparency={0.75}
    >
      <View style={screenStyle}>
        <ComposerDock>
          <Timeline key={conversationKey} onJumpToLatest={harness.jumpToLatest} />
          <View testID="composer" style={composerStyle}>
            <input aria-label="Draft" data-testid="draft" defaultValue={draft} />
            <ComposerAutoHideReporter
              attachmentCount={attachmentCount}
              isDictating={false}
              target={target}
            />
          </View>
          <ComposerAutoHidePill />
        </ComposerDock>
      </View>
    </ComposerAutoHideProvider>
  );
}

const mounted: Array<{ root: Root; container: HTMLElement }> = [];

function mount(draft = "", attachmentCount = 0): Harness {
  const harness = {
    focus: vi.fn<() => void>(),
    startDictation: vi.fn<() => void>(),
    jumpToLatest: vi.fn<() => void>(),
  };
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  const showConversation = (conversationKey: string) =>
    act(() =>
      root.render(
        <CoreRegistriesProvider>
          <SafeAreaProvider>
            <Chat
              conversationKey={conversationKey}
              draft={draft}
              attachmentCount={attachmentCount}
              focus={harness.focus}
              startDictation={harness.startDictation}
              jumpToLatest={harness.jumpToLatest}
            />
          </SafeAreaProvider>
        </CoreRegistriesProvider>,
      ),
    );
  showConversation("first");
  mounted.push({ root, container });
  return { ...harness, showConversation };
}

afterEach(() => {
  for (const entry of mounted.splice(0)) {
    act(() => entry.root.unmount());
    entry.container.remove();
  }
});

function element(testId: string): HTMLElement {
  return page.getByTestId(testId).element() as HTMLElement;
}

/** The dock view the composer lays out in: below the timeline, or floating over it. */
function composerSlot(): HTMLElement {
  const slot = element("composer").closest("[data-testid=composer-auto-hide-slot]");
  if (!(slot instanceof HTMLElement) || !slot.parentElement) {
    throw new Error("composer slot did not render");
  }
  return slot.parentElement;
}

function isComposerFloating(): boolean {
  return getComputedStyle(composerSlot()).position === "absolute";
}

async function scrollTimelineTo(offset: number) {
  const timeline = element("timeline");
  timeline.scrollTop = offset;
  await new Promise(requestAnimationFrame);
  await new Promise(requestAnimationFrame);
}

/** Scroll back from the end in small steps, as a finger would. */
async function scrollUpFromEnd(distance: number) {
  const timeline = element("timeline");
  const end = timeline.scrollHeight - timeline.clientHeight;
  await scrollTimelineTo(end);
  for (let moved = 20; moved <= distance; moved += 20) {
    await scrollTimelineTo(end - moved);
  }
}

function rowTop(row: number): number {
  return element(`row-${row}`).getBoundingClientRect().top;
}

function opacityOf(testId: string): number {
  return Number(getComputedStyle(element(testId)).opacity);
}

/** The opacity the element paints at: its own times every ancestor's. */
function paintedOpacity(node: HTMLElement): number {
  let opacity = 1;
  for (let current: HTMLElement | null = node; current; current = current.parentElement) {
    opacity *= Number(getComputedStyle(current).opacity);
  }
  return opacity;
}

/** The pill is on screen with solid content and fills the timeline shows through. */
function expectPillResting() {
  expect(opacityOf("composer-auto-hide-pill")).toBe(1);
  expect(opacityOf("composer-auto-hide-pill-fill")).toBeCloseTo(0.25, 2);
}

describe("composer auto-hide on a phone", () => {
  beforeEach(async () => {
    await page.viewport(390, 844);
  });

  it("scrolls the composer out with the timeline and shows controls only after it leaves", async () => {
    mount();
    const timeline = element("timeline");
    const end = timeline.scrollHeight - timeline.clientHeight;
    const composerTop = () => element("composer").getBoundingClientRect().top;
    await scrollTimelineTo(end);
    const dockedTop = composerTop();
    const slotHeight = composerSlot().getBoundingClientRect().height;
    const lastRowTop = rowTop(59);

    await scrollTimelineTo(end - 40);
    await vi.waitFor(() => expect(isComposerFloating()).toBe(true));
    expect(timeline.scrollHeight - timeline.clientHeight).toBe(end);
    expect(timeline.scrollTop).toBe(end - 40);
    expect(rowTop(59)).toBeCloseTo(lastRowTop + 40, 0);
    await vi.waitFor(() => expect(composerTop()).toBeCloseTo(dockedTop + 40, 0));
    expect(opacityOf("composer-auto-hide-pill")).toBe(0);
    expect(element("composer-auto-hide-tail").getBoundingClientRect().height).toBe(slotHeight);

    await scrollTimelineTo(end - slotHeight - 20);
    await vi.waitFor(() => {
      expect(composerTop()).toBeGreaterThanOrEqual(844);
      expectPillResting();
    });
  });

  it("brings the composer back for Message without moving the timeline, then focuses it", async () => {
    const harness = mount();
    await scrollUpFromEnd(800);
    await vi.waitFor(expectPillResting);
    const timeline = element("timeline");
    const offset = timeline.scrollTop;
    const top = rowTop(45);

    await page.getByTestId("composer-auto-hide-message").click();

    expect(harness.focus).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => expect(isComposerFloating()).toBe(false));
    expect(timeline.scrollTop).toBe(offset);
    expect(rowTop(45)).toBe(top);
    expect(harness.jumpToLatest).not.toHaveBeenCalled();
    expect(opacityOf("composer-auto-hide-pill")).toBe(0);
  });

  it("keeps the composer fully solid while it slides away, while hidden and while it slides back", async () => {
    mount();
    const opacities: number[] = [];
    const sampleUntil = async (done: () => boolean) => {
      for (let frame = 0; frame < 120 && !done(); frame += 1) {
        opacities.push(paintedOpacity(element("composer")));
        await new Promise(requestAnimationFrame);
      }
    };

    await scrollUpFromEnd(800);
    await sampleUntil(() => element("composer").getBoundingClientRect().top >= 844);
    await vi.waitFor(expectPillResting);
    opacities.push(paintedOpacity(element("composer")));

    await page.getByTestId("composer-auto-hide-message").click();
    await sampleUntil(() => !isComposerFloating());
    opacities.push(paintedOpacity(element("composer")));

    expect(opacities.length).toBeGreaterThan(4);
    expect(new Set(opacities)).toEqual(new Set([1]));
  });

  it("starts dictation from the pill without scrolling the timeline", async () => {
    const harness = mount();
    await scrollUpFromEnd(800);
    await vi.waitFor(expectPillResting);
    const offset = element("timeline").scrollTop;

    await page.getByTestId("composer-auto-hide-dictate").click();

    expect(harness.startDictation).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => expect(isComposerFloating()).toBe(false));
    expect(element("timeline").scrollTop).toBe(offset);
    expect(harness.jumpToLatest).not.toHaveBeenCalled();
  });

  it("returns to the latest messages from the latest button and stays at the end", async () => {
    const harness = mount();
    await scrollUpFromEnd(800);
    await vi.waitFor(expectPillResting);
    const timeline = element("timeline");
    const distanceFromEnd = () =>
      timeline.scrollHeight - timeline.clientHeight - timeline.scrollTop;

    await page.getByTestId("composer-auto-hide-latest").click();

    // The timeline's scroll-to-bottom runs at once, not after the composer settles.
    expect(harness.jumpToLatest).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => expect(distanceFromEnd()).toBeLessThanOrEqual(1));
    // The composer takes its place again without pulling the timeline off its end.
    await vi.waitFor(() => expect(isComposerFloating()).toBe(false));
    expect(distanceFromEnd()).toBeLessThanOrEqual(1);
    expect(harness.jumpToLatest).toHaveBeenCalledTimes(1);
  });

  it("stays out of the way until the reader scrolls back to the end", async () => {
    mount();
    await scrollUpFromEnd(800);
    await vi.waitFor(expectPillResting);
    const timeline = element("timeline");
    const end = timeline.scrollHeight - timeline.clientHeight;

    await scrollTimelineTo(timeline.scrollTop + 40);
    expectPillResting();
    expect(isComposerFloating()).toBe(true);

    await scrollTimelineTo(end - 40);
    await vi.waitFor(() => expect(opacityOf("composer-auto-hide-pill")).toBe(0));
    expect(isComposerFloating()).toBe(true);

    await scrollTimelineTo(end);
    await vi.waitFor(() => expect(isComposerFloating()).toBe(false));
    expect(timeline.scrollHeight - timeline.clientHeight - timeline.scrollTop).toBeLessThanOrEqual(
      1,
    );
  });

  it("folds attachments away with the composer and counts them on the pill", async () => {
    const harness = mount("", 2);
    await scrollUpFromEnd(800);

    await vi.waitFor(() => {
      expect(element("composer").getBoundingClientRect().top).toBeGreaterThanOrEqual(844);
      expectPillResting();
    });
    const badge = element("composer-auto-hide-attachments");
    expect(badge.textContent).toBe("2");
    // The test renders translation keys; the label names the attachments after the action.
    expect(element("composer-auto-hide-message").getAttribute("aria-label")).toBe(
      "composer.autoHide.message, composer.autoHide.attachments",
    );

    await page.getByTestId("composer-auto-hide-message").click();
    expect(harness.focus).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => expect(isComposerFloating()).toBe(false));
  });

  it("shows no attachment count when nothing is attached", async () => {
    mount();
    await scrollUpFromEnd(800);
    await vi.waitFor(expectPillResting);
    expect(document.querySelector("[data-testid=composer-auto-hide-attachments]")).toBeNull();
  });

  it("scrolls a draft offscreen and keeps it when the composer returns", async () => {
    mount("half-written reply");
    const input = element("draft") as HTMLInputElement;
    await scrollUpFromEnd(800);
    await vi.waitFor(expectPillResting);

    await page.getByTestId("composer-auto-hide-latest").click();
    await vi.waitFor(() => expect(isComposerFloating()).toBe(false));
    expect(element("draft")).toBe(input);
    expect(input.value).toBe("half-written reply");
  });

  it("shows the composer again when the mounted chat moves to another conversation", async () => {
    const { showConversation } = mount();
    await scrollUpFromEnd(800);
    await vi.waitFor(expectPillResting);

    showConversation("second");
    expect(isComposerFloating()).toBe(false);
  });
});
