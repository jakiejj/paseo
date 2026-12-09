/** A box in the coordinates of the view the bar is placed in. */
export interface SelectionBox {
  top: number;
  bottom: number;
  left: number;
  right: number;
}

export interface SelectionBarPlacementInput {
  selection: SelectionBox;
  host: { width: number; height: number };
  /** Half the bar's width: its centre stays this far from the host's edges. */
  halfWidth: number;
  barHeight: number;
  /** Distance from the selection's top to the bar's top when the bar sits above. */
  above: number;
  /** Distance from the selection's bottom to the bar's top when the bar sits below. */
  below: number;
  /** The side the bar takes when it fits there; otherwise it takes the other side. */
  prefer: "above" | "below";
}

/** The bar's top and the x of its centre, in host coordinates. */
export interface SelectionBarPlacement {
  top: number;
  center: number;
}

/**
 * Where the selection bar goes: centred on the selection, on the preferred side when it fits in the
 * host. A selection taller than the host keeps the bar inside the host.
 */
export function placeSelectionBar(input: SelectionBarPlacementInput): SelectionBarPlacement {
  const { selection, host, halfWidth, barHeight } = input;
  const aboveTop = selection.top - input.above;
  const belowTop = selection.bottom + input.below;
  const fitsAbove = aboveTop >= 0;
  const fitsBelow = belowTop + barHeight <= host.height;
  const preferred = input.prefer === "above" ? fitsAbove : fitsBelow;
  const useAbove = input.prefer === "above" ? preferred : !preferred;
  const top = useAbove ? aboveTop : belowTop;
  const maxTop = Math.max(host.height - barHeight, 0);
  const centerX = (selection.left + selection.right) / 2;
  return {
    top: Math.min(Math.max(top, 0), maxTop),
    center: Math.min(Math.max(centerX, halfWidth), Math.max(host.width - halfWidth, halfWidth)),
  };
}
