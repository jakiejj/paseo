// Small scroll movements can come from rounding during layout.
export const OUTPUT_SCROLL_EPSILON = 1;

export function resolveOutputScroll(input: {
  following: boolean;
  delta: number;
  userIntent: boolean;
  canResume: boolean;
}) {
  const movedUp = input.delta < -OUTPUT_SCROLL_EPSILON;
  const movedDown = input.delta > OUTPUT_SCROLL_EPSILON;
  const userScrolledUp = movedUp && input.userIntent;
  return {
    moved: movedUp || movedDown,
    userScrolledUp,
    following: !userScrolledUp && (input.following || (movedDown && input.canResume)),
  };
}
