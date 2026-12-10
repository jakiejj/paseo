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
  /**
   * A box the bar must not cover: iOS's edit menu (Copy, Look Up, Share). The bar then takes the
   * side of the selection the menu is not on, or goes past the menu, whichever fits first.
   */
  avoid?: SelectionBox;
}

/** The bar's top and the x of its centre, in host coordinates. */
export interface SelectionBarPlacement {
  top: number;
  center: number;
}

// Room kept between the bar and the edit menu it avoids.
const MENU_GAP = 8;

function overlaps(a: SelectionBox, b: SelectionBox): boolean {
  return a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom;
}

/**
 * Where the selection bar goes: centred on the selection, on the preferred side when it fits in the
 * host. With a box to avoid, the bar takes the first of: the preferred side, the other side, below
 * the box, above the box, that fits in the host without covering it. A selection taller than the
 * host keeps the bar inside the host.
 */
export function placeSelectionBar(input: SelectionBarPlacementInput): SelectionBarPlacement {
  const { selection, host, halfWidth, barHeight, avoid } = input;
  const aboveTop = selection.top - input.above;
  const belowTop = selection.bottom + input.below;
  const maxTop = Math.max(host.height - barHeight, 0);
  const centerX = (selection.left + selection.right) / 2;
  const center = Math.min(
    Math.max(centerX, halfWidth),
    Math.max(host.width - halfWidth, halfWidth),
  );
  const fits = (top: number) => top >= 0 && top + barHeight <= host.height;
  const sides = input.prefer === "above" ? [aboveTop, belowTop] : [belowTop, aboveTop];
  let top = sides.find(fits) ?? sides[1]!;
  if (avoid) {
    const clear = (candidate: number) =>
      fits(candidate) &&
      !overlaps(
        {
          top: candidate,
          bottom: candidate + barHeight,
          left: center - halfWidth,
          right: center + halfWidth,
        },
        avoid,
      );
    const candidates = [...sides, avoid.bottom + MENU_GAP, avoid.top - MENU_GAP - barHeight];
    top = candidates.find(clear) ?? top;
  }
  return { top: Math.min(Math.max(top, 0), maxTop), center };
}

interface WindowRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface EditMenuToAvoidInput extends EditMenuPredictionInput {
  /** The host's origin in window coordinates. */
  origin: { x: number; y: number };
  /**
   * The menu as the text view reported it (`NativeReplySelection.editMenu`): its frame in window
   * coordinates, null when it is hidden or could not be found, undefined from a binary that does
   * not report it.
   */
  reported: { rect: WindowRect | null } | null | undefined;
}

/**
 * The edit menu box the selection bar keeps clear of, in host coordinates: the menu's frame when
 * the text view found it, otherwise where iOS would put it. A hidden menu is still predicted: the
 * bar shows as the selection settles, about when the menu appears.
 */
export function editMenuToAvoid(input: EditMenuToAvoidInput): SelectionBox {
  const rect = input.reported?.rect;
  if (!rect) return predictEditMenu(input);
  const left = rect.x - input.origin.x;
  const top = rect.y - input.origin.y;
  return { top, bottom: top + rect.height, left, right: left + rect.width };
}

// iOS's edit menu: its height, and the room it keeps from the selection (the grabbers sit there).
export const EDIT_MENU_HEIGHT = 44;
export const EDIT_MENU_GAP = 12;

export interface EditMenuPredictionInput {
  /** The selection, in host coordinates. */
  selection: SelectionBox;
  host: { width: number; height: number };
  /** The band the menu stays in (the window's safe area), in host coordinates. */
  bounds: { top: number; bottom: number };
}

/**
 * Where iOS shows its edit menu for a selection, for when the text view cannot say: above the
 * visible part of the selection when there is room in the safe area, otherwise below it, otherwise
 * just inside its top. Taken as the full width of the host: the menu is about as wide as a phone.
 */
export function predictEditMenu(input: EditMenuPredictionInput): SelectionBox {
  const { selection, host, bounds } = input;
  const visibleTop = Math.max(selection.top, 0);
  const visibleBottom = Math.min(selection.bottom, host.height);
  const box = (top: number): SelectionBox => ({
    top,
    bottom: top + EDIT_MENU_HEIGHT,
    left: 0,
    right: host.width,
  });
  const above = visibleTop - EDIT_MENU_GAP - EDIT_MENU_HEIGHT;
  if (selection.top >= 0 && above >= bounds.top) return box(above);
  const below = visibleBottom + EDIT_MENU_GAP;
  if (below + EDIT_MENU_HEIGHT <= bounds.bottom) return box(below);
  return box(Math.max(visibleTop, bounds.top) + EDIT_MENU_GAP);
}
