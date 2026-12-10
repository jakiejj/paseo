import { useWindowDimensions } from "react-native";
import { useIsCompactFormFactor } from "@/constants/layout";
import { usePointerCapabilities } from "@/hooks/pointer-capabilities";

/** The compact breakpoint: a phone's short side is below it, a tablet's is not. */
const PHONE_SHORT_SIDE_LIMIT = 600;

/**
 * Whether the composer may hide while the reader scrolls back: on a phone in either orientation.
 *
 * A phone held sideways is wider than the compact breakpoint, so the layout alone would turn
 * auto-hide off as the phone turns. A touch screen whose short side is phone-sized is a phone
 * whichever way it is held. A tablet's short side is wider than that, and a desktop has a mouse.
 */
export function resolveComposerAutoHideSurface(input: {
  isCompact: boolean;
  finePointer: boolean;
  windowWidth: number;
  windowHeight: number;
}): boolean {
  if (input.isCompact) return true;
  if (input.finePointer) return false;
  return Math.min(input.windowWidth, input.windowHeight) < PHONE_SHORT_SIDE_LIMIT;
}

export function useIsComposerAutoHideSurface(): boolean {
  const isCompact = useIsCompactFormFactor();
  const { finePointer } = usePointerCapabilities();
  const { width, height } = useWindowDimensions();
  return resolveComposerAutoHideSurface({
    isCompact,
    finePointer,
    windowWidth: width,
    windowHeight: height,
  });
}
