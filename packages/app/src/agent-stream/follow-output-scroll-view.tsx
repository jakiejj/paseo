import { useCallback, useRef, type ReactNode } from "react";
import {
  ScrollView,
  type NativeScrollEvent,
  type NativeSyntheticEvent,
  type ScrollViewProps,
} from "react-native";
import { resolveOutputScroll, OUTPUT_SCROLL_EPSILON } from "./output-follow";

interface FollowOutputScrollViewProps extends Pick<
  ScrollViewProps,
  "style" | "contentContainerStyle" | "testID"
> {
  children: ReactNode;
}

/** The regular ScrollView adapter for the same follow policy as the virtualized chat. */
export function FollowOutputScrollView(props: FollowOutputScrollViewProps) {
  const scrollRef = useRef<ScrollView>(null);
  const followingRef = useRef(true);
  const lastOffsetRef = useRef(0);

  const followLayout = useCallback(() => {
    if (followingRef.current) scrollRef.current?.scrollToEnd({ animated: false });
  }, []);

  const handleScroll = useCallback(({ nativeEvent }: NativeSyntheticEvent<NativeScrollEvent>) => {
    const offset = Math.max(0, nativeEvent.contentOffset.y);
    const delta = offset - lastOffsetRef.current;
    const atEnd =
      nativeEvent.contentSize.height - nativeEvent.layoutMeasurement.height - offset <=
      OUTPUT_SCROLL_EPSILON;
    followingRef.current = resolveOutputScroll({
      following: followingRef.current,
      delta,
      userIntent: !atEnd,
      canResume: atEnd,
    }).following;
    lastOffsetRef.current = offset;
  }, []);

  return (
    <ScrollView
      {...props}
      ref={scrollRef}
      onLayout={followLayout}
      onContentSizeChange={followLayout}
      onScroll={handleScroll}
      scrollEventThrottle={16}
    />
  );
}
