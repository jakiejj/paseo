import { memo, useMemo, type ReactNode } from "react";
import { Text, View, type DimensionValue, type TextStyle, type ViewStyle } from "react-native";
import { useIndicatorMotion } from "@/components/indicator-motion";
import { type IndicatorLoop, useIndicatorLoop } from "@/components/indicator-motion/loop.web";
import {
  type LabelShimmerProps,
  type ShimmerCycle,
  type ShimmerSweep,
  getShimmerCycle,
  getTextSweep,
} from "./sweep";

export { useLabelMeasurements } from "./measurements";

// The highlight's profile across the band, as windows onto the white text. Each shows the text at
// its own opacity and they lie on top of one another, widest first, so the highlight rises to full
// white in the middle and fades at both edges. `from` and `to` are fractions of the band's width.
//
// One window with a gradient `mask-image` draws the same band, and that is how this was built
// first. A mask on a layer that moves costs the GPU process far more than the layer's size
// suggests: on a running tool call the app used 17.2% of a core with the mask and 10.9% with these
// windows, the whole difference in the GPU process. Clipping and opacity do not have that cost.
const BAND_WINDOWS = [
  { from: 0.08, to: 0.92, opacity: 0.22 },
  { from: 0.24, to: 0.76, opacity: 0.45 },
  { from: 0.38, to: 0.62, opacity: 1 },
] as const;

// Solid white text. Filling the glyphs through a clipped background instead of colouring them keeps
// the rasteriser on the path the highlight has always been drawn with; plain white text is drawn
// measurably heavier.
const WHITE_TEXT = {
  opacity: 1,
  color: "transparent",
  WebkitTextFillColor: "transparent",
  backgroundColor: "#ffffff",
  backgroundClip: "text",
  WebkitBackgroundClip: "text",
} as TextStyle;

const FILL: ViewStyle = { position: "absolute", top: 0, right: 0, bottom: 0, left: 0 };

// React Native's style types do not know container queries. The overlay is a size container so
// the text inside a window can be as wide as the row (`100cqw`) while the window itself is narrow.
const overlayStyle = { ...FILL, overflow: "hidden", containerType: "inline-size" } as ViewStyle;
// The white text seen through a window, laid out exactly over the label.
const textStyle: ViewStyle = {
  position: "absolute",
  top: 0,
  bottom: 0,
  left: 0,
  width: "100cqw" as DimensionValue,
  flexDirection: "row",
  alignItems: "center",
};
const whiteIconMapping = () => ({ color: "#ffffff" });
const spacerStyle: ViewStyle = { flex: 1 };

// `steps(n)` holds each of the pass's positions for a step; the compositor draws a frame when the
// step changes and none in between. The loop starts on the indicators' step grid, so its steps turn
// over with the status rings'.
function slide(fromX: number, toX: number, cycle: ShimmerCycle): IndicatorLoop {
  return {
    keyframes: [
      { transform: `translateX(${fromX}px)`, easing: `steps(${cycle.steps})` },
      { transform: `translateX(${toX}px)` },
    ],
    durationMs: cycle.durationMs,
    phase: "own",
  };
}

interface BandWindowProps {
  part: (typeof BAND_WINDOWS)[number];
  sweep: ShimmerSweep;
  cycle: ShimmerCycle;
  children: ReactNode;
}

/**
 * One window of the band. It slides across the row while the text seen through it slides back by
 * the same amount, and so stays where it is.
 */
function BandWindow({ part, sweep, cycle, children }: BandWindowProps) {
  const { durationMs, steps } = cycle;
  const fromX = sweep.fromX + part.from * sweep.peakWidth;
  const toX = sweep.toX + part.from * sweep.peakWidth;
  // Both loops change together, so they restart together and stay exactly opposed.
  const windowLoop = useMemo(
    () => slide(fromX, toX, { durationMs, steps }),
    [durationMs, fromX, steps, toX],
  );
  const textLoop = useMemo(
    () => slide(-fromX, -toX, { durationMs, steps }),
    [durationMs, fromX, steps, toX],
  );
  const windowRef = useIndicatorLoop(windowLoop);
  const textRef = useIndicatorLoop(textLoop);
  const windowStyle = useMemo<ViewStyle>(
    () => ({
      position: "absolute",
      top: 0,
      bottom: 0,
      left: 0,
      width: (part.to - part.from) * sweep.peakWidth,
      overflow: "hidden",
      opacity: part.opacity,
    }),
    [part, sweep.peakWidth],
  );
  return (
    <View ref={windowRef} style={windowStyle}>
      <View ref={textRef} style={textStyle}>
        {children}
      </View>
    </View>
  );
}

/**
 * Web label shimmer. A band of windows slides across the row, showing the label in white. Every
 * window and its text are `transform` loops, so the browser's compositor moves layers it has
 * already painted; see `loop.web.ts`. Animating the highlight as a text-clipped background instead
 * repaints the text on the main thread every frame.
 */
export const LabelShimmer = memo(function LabelShimmer({
  label,
  secondaryLabel,
  labelStyle,
  secondaryLabelStyle,
  renderQualifier,
  qualifierStyle,
  qualifierTextStyle,
  measurements,
}: LabelShimmerProps) {
  const { labelSpan, secondarySpan } = measurements;
  const moving = useIndicatorMotion() === "moving";
  const cycle = getShimmerCycle(label, secondaryLabel);
  const { durationMs, steps } = cycle;
  const stableCycle = useMemo(() => ({ durationMs, steps }), [durationMs, steps]);
  const rawSweep = getTextSweep({
    labelSpan,
    secondarySpan: secondaryLabel ? secondarySpan : null,
  });
  const { fromX, toX, peakWidth } = rawSweep;
  const sweep = useMemo(() => ({ fromX, toX, peakWidth }), [fromX, peakWidth, toX]);

  const qualifierPaint = useMemo(
    () => ({
      textStyle: [qualifierTextStyle, WHITE_TEXT],
      iconColorMapping: whiteIconMapping,
    }),
    [qualifierTextStyle],
  );
  const labelTextStyle = useMemo(() => [labelStyle, WHITE_TEXT], [labelStyle]);
  const secondaryTextStyle = useMemo(
    () => [secondaryLabelStyle, WHITE_TEXT],
    [secondaryLabelStyle],
  );

  if (!moving) {
    return null;
  }

  const text = (
    <>
      <Text style={labelTextStyle} numberOfLines={1}>
        {label}
      </Text>
      {renderQualifier ? (
        // The row already announces what this copy repeats.
        <View style={qualifierStyle} aria-hidden>
          {renderQualifier(qualifierPaint)}
        </View>
      ) : null}
      {secondaryLabel ? (
        <Text style={secondaryTextStyle} numberOfLines={1}>
          {secondaryLabel}
        </Text>
      ) : (
        <View style={spacerStyle} />
      )}
    </>
  );

  return (
    <View style={overlayStyle} pointerEvents="none" testID="label-shimmer">
      {BAND_WINDOWS.map((part) => (
        <BandWindow key={part.from} part={part} sweep={sweep} cycle={stableCycle}>
          {text}
        </BandWindow>
      ))}
    </View>
  );
});
