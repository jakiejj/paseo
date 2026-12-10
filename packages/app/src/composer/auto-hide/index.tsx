import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  useSyncExternalStore,
  type ReactNode,
} from "react";
import { StyleSheet, View, type LayoutChangeEvent } from "react-native";
import Animated, {
  Easing,
  runOnJS,
  useAnimatedStyle,
  useSharedValue,
  withTiming,
  type SharedValue,
} from "react-native-reanimated";
import type { ComposerTextSource } from "@/composer/text-source";
import type { ComposerPin, ComposerVisibility, TimelineScrollSample } from "./model";
import {
  createComposerAutoHideStore,
  type ComposerAutoHideSnapshot,
  type ComposerAutoHideStore,
  type ComposerAutoHideTarget,
} from "./store";

export type { ComposerPin, TimelineScrollSample } from "./model";

const SLIDE_TIMING = { duration: 220, easing: Easing.out(Easing.cubic) } as const;

interface ComposerAutoHideContextValue {
  store: ComposerAutoHideStore;
  enabled: boolean;
  /** 0 with the composer in place, 1 with it out of view. */
  progress: SharedValue<number>;
  composerHeight: SharedValue<number>;
  /** The track bar rides above the composer and leaves with it. */
  trackClearance: number;
  /** How see-through the pill's fills are at rest, 0–1. */
  pillTransparency: number;
}

const ComposerAutoHideContext = createContext<ComposerAutoHideContextValue | null>(null);

/**
 * Hides one chat's composer while the reader scrolls back through the conversation on a compact
 * layout. A chat outside this provider keeps its composer in place; `enabled` turns the behaviour
 * on and off without changing which views are mounted, so the composer keeps its input.
 */
export function ComposerAutoHideProvider({
  enabled,
  needsInput,
  trackClearance,
  pillTransparency,
  children,
}: {
  enabled: boolean;
  /** A permission or question is waiting for the user. */
  needsInput: boolean;
  trackClearance: number;
  pillTransparency: number;
  children: ReactNode;
}) {
  const [store] = useState(createComposerAutoHideStore);
  const progress = useSharedValue(0);
  const composerHeight = useSharedValue(0);

  useEffect(() => {
    store.setPin("needs-input", needsInput);
  }, [needsInput, store]);
  useEffect(() => {
    if (!enabled) store.reset();
  }, [enabled, store]);

  const value = useMemo(
    () => ({ store, enabled, progress, composerHeight, trackClearance, pillTransparency }),
    [store, enabled, progress, composerHeight, trackClearance, pillTransparency],
  );
  return (
    <ComposerAutoHideContext.Provider value={value}>
      <SlideDriver store={store} progress={progress} />
      {children}
    </ComposerAutoHideContext.Provider>
  );
}

/** Starts each slide after the commit that floats the composer, so layout never moves mid-slide. */
function SlideDriver({
  store,
  progress,
}: {
  store: ComposerAutoHideStore;
  progress: SharedValue<number>;
}) {
  const visibility = useSyncExternalStore(store.subscribe, () => store.getSnapshot().visibility);
  useEffect(() => {
    if (visibility === "hidden") {
      progress.value = withTiming(1, SLIDE_TIMING);
      return;
    }
    if (visibility === "revealing") {
      const finishReveal = store.finishReveal;
      progress.value = withTiming(0, SLIDE_TIMING, (finished) => {
        if (finished) runOnJS(finishReveal)();
      });
      return;
    }
    progress.value = 0;
  }, [progress, store, visibility]);
  return null;
}

function useAutoHideSnapshot<T>(
  context: ComposerAutoHideContextValue | null,
  select: (snapshot: ComposerAutoHideSnapshot) => T,
  fallback: T,
): T {
  const subscribe = context?.store.subscribe ?? subscribeNever;
  const read = () => (context ? select(context.store.getSnapshot()) : fallback);
  return useSyncExternalStore(subscribe, read, read);
}

function subscribeNever() {
  return () => {};
}

/** The chat's auto-hide, or null for a composer that always stays in place. */
export function useComposerAutoHide(): ComposerAutoHideStore | null {
  const context = useContext(ComposerAutoHideContext);
  return context?.enabled ? context.store : null;
}

function useVisibility(context: ComposerAutoHideContextValue | null): ComposerVisibility {
  return useAutoHideSnapshot(context, (snapshot) => snapshot.visibility, "shown");
}

/** True while the composer floats over the timeline instead of sitting below it. */
export function useIsComposerFloating(): boolean {
  return useVisibility(useContext(ComposerAutoHideContext)) !== "shown";
}

/** The chat's auto-hide whether or not it is on, for the composer to report what pins it. */
export function useComposerAutoHideReporting(): ComposerAutoHideStore | null {
  return useContext(ComposerAutoHideContext)?.store ?? null;
}

function useComposerPin(store: ComposerAutoHideStore, pin: ComposerPin, active: boolean) {
  useEffect(() => {
    store.setPin(pin, active);
    return () => store.setPin(pin, false);
  }, [active, pin, store]);
}

/**
 * Tells the chat's auto-hide what keeps the composer on screen (written text, dictation) and how
 * many attachments fold away with it, and lets the pill focus the composer or start dictation in it. Focus is reported by the input's
 * focus callback through `useComposerAutoHideReporting`.
 */
export function ComposerAutoHideReporter({
  text,
  attachmentCount,
  isDictating,
  target,
}: {
  text: ComposerTextSource;
  attachmentCount: number;
  isDictating: boolean;
  target: ComposerAutoHideTarget;
}) {
  const store = useComposerAutoHideReporting();
  return store ? (
    <Reporter
      store={store}
      text={text}
      attachmentCount={attachmentCount}
      isDictating={isDictating}
      target={target}
    />
  ) : null;
}

function Reporter({
  store,
  text,
  attachmentCount,
  isDictating,
  target,
}: {
  store: ComposerAutoHideStore;
  text: ComposerTextSource;
  attachmentCount: number;
  isDictating: boolean;
  target: ComposerAutoHideTarget;
}) {
  const readHasText = () => text.getSnapshot().length > 0;
  const hasText = useSyncExternalStore(text.subscribe, readHasText, readHasText);
  // Written text keeps the composer on screen. Attachments fold away with it and the pill counts
  // them, so a photo waiting to be sent does not hold the composer over the conversation.
  useComposerPin(store, "draft", hasText);
  useEffect(() => store.setAttachmentCount(attachmentCount), [attachmentCount, store]);
  useEffect(() => () => store.setAttachmentCount(0), [store]);
  useComposerPin(store, "dictation", isDictating);
  useEffect(() => store.attachComposer(target), [store, target]);
  useEffect(() => () => store.setPin("focus", false), [store]);
  return null;
}

const slideStyles = StyleSheet.create({
  slot: { width: "100%", flexShrink: 1 },
  fill: { width: "100%", flex: 1 },
  trackLayer: { position: "absolute", top: 0, left: 0, right: 0, bottom: 0 },
});

/**
 * The composer's slot in the dock. It slides out of view and reports its height. `fill` lets a
 * fullscreen composer take the whole slot; the view stays the same so the composer keeps its input.
 */
export function ComposerAutoHideSlot({ fill, children }: { fill: boolean; children: ReactNode }) {
  const context = useContext(ComposerAutoHideContext);
  if (!context) return children;
  return (
    <ComposerSlide context={context} fill={fill}>
      {children}
    </ComposerSlide>
  );
}

function ComposerSlide({
  context,
  fill,
  children,
}: {
  context: ComposerAutoHideContextValue;
  fill: boolean;
  children: ReactNode;
}) {
  const { progress, composerHeight, trackClearance, store } = context;
  // The dependencies let web builds without the worklets plugin subscribe to the shared values.
  const slide = useAnimatedStyle(
    () => ({
      transform: [{ translateY: progress.value * (composerHeight.value + trackClearance) }],
    }),
    [progress, composerHeight, trackClearance],
  );
  const measure = useCallback(
    (event: LayoutChangeEvent) => {
      const { height } = event.nativeEvent.layout;
      if (fill || height <= 0) return;
      composerHeight.value = height;
      store.setComposerHeight(height);
    },
    [composerHeight, fill, store],
  );
  return (
    <Animated.View
      style={[fill ? slideStyles.fill : slideStyles.slot, slide]}
      onLayout={measure}
      testID="composer-auto-hide-slot"
    >
      {children}
    </Animated.View>
  );
}

/**
 * The track bar above the composer. While the composer floats, the timeline reaches the bottom of
 * the dock, so the bar keeps its place by sitting the composer's height up, then leaves with it.
 */
export function ComposerAutoHideTrackLayer({ children }: { children: ReactNode }) {
  const context = useContext(ComposerAutoHideContext);
  if (!context) return children;
  return <TrackSlide context={context}>{children}</TrackSlide>;
}

function TrackSlide({
  context,
  children,
}: {
  context: ComposerAutoHideContextValue;
  children: ReactNode;
}) {
  const { progress, composerHeight, trackClearance } = context;
  const floatingHeight = useAutoHideSnapshot(
    context,
    (snapshot) => (snapshot.visibility === "shown" ? 0 : snapshot.composerHeight),
    0,
  );
  const placement = useMemo(() => ({ bottom: floatingHeight }), [floatingHeight]);
  // The dependencies let web builds without the worklets plugin subscribe to the shared values.
  const slide = useAnimatedStyle(
    () => ({
      transform: [{ translateY: progress.value * (composerHeight.value + trackClearance) }],
    }),
    [progress, composerHeight, trackClearance],
  );
  return (
    <Animated.View style={[slideStyles.trackLayer, placement, slide]} pointerEvents="box-none">
      {children}
    </Animated.View>
  );
}

/**
 * Space at the end of the timeline for the floating composer. The timeline grows by the
 * composer's height in the same commit, so its scroll range and position do not change, and the
 * composer slides back over this space without covering the last message.
 */
export function ComposerAutoHideTail() {
  const context = useContext(ComposerAutoHideContext);
  const height = useAutoHideSnapshot(
    context,
    (snapshot) => (snapshot.visibility === "shown" ? 0 : snapshot.composerHeight),
    0,
  );
  const style = useMemo(() => ({ height }), [height]);
  return height > 0 ? <View style={style} testID="composer-auto-hide-tail" /> : null;
}

export interface ComposerAutoHidePillState {
  progress: SharedValue<number>;
  pillTransparency: number;
  visibility: ComposerVisibility;
  attachmentCount: number;
  store: ComposerAutoHideStore;
}

/** What the pill needs to draw itself, or null outside an enabled auto-hide. */
export function useComposerAutoHidePill(): ComposerAutoHidePillState | null {
  const context = useContext(ComposerAutoHideContext);
  const visibility = useVisibility(context);
  const attachmentCount = useAutoHideSnapshot(context, (snapshot) => snapshot.attachmentCount, 0);
  if (!context?.enabled) return null;
  return {
    progress: context.progress,
    pillTransparency: context.pillTransparency,
    visibility,
    attachmentCount,
    store: context.store,
  };
}

/** Gives the pill's latest button the timeline's own return to the latest messages. */
export function useComposerAutoHideJumpToLatest(jump: () => void) {
  const store = useComposerAutoHide();
  useEffect(() => store?.attachJumpToLatest(jump), [jump, store]);
}

/** Forwards the timeline's scroll positions while auto-hide is on. */
export function useComposerAutoHideScrollObserver():
  | ((sample: TimelineScrollSample) => void)
  | undefined {
  return useComposerAutoHide()?.observeScroll;
}
