import { describe, expect, it } from "vitest";
import {
  EDIT_MENU_GAP,
  EDIT_MENU_HEIGHT,
  editMenuToAvoid,
  placeSelectionBar,
  predictEditMenu,
  type SelectionBarPlacementInput,
  type SelectionBox,
} from "./selection-bar-placement";

const base: SelectionBarPlacementInput = {
  selection: { top: 200, bottom: 240, left: 100, right: 200 },
  host: { width: 390, height: 700 },
  halfWidth: 150,
  barHeight: 32,
  above: 36,
  below: 14,
  prefer: "above",
};

describe("placeSelectionBar", () => {
  it("sits above the selection when it prefers above and fits (web)", () => {
    expect(placeSelectionBar(base)).toEqual({ top: 164, center: 150 });
  });

  it("flips below a selection too near the top for the bar", () => {
    const placement = placeSelectionBar({
      ...base,
      selection: { ...base.selection, top: 20, bottom: 40 },
    });
    expect(placement.top).toBe(54);
  });

  it("sits below the selection when it prefers below and fits (iOS, under its edit menu)", () => {
    expect(placeSelectionBar({ ...base, prefer: "below", above: 92 }).top).toBe(254);
  });

  it("goes above, clear of the edit menu, when a selection near the bottom leaves no room below", () => {
    const placement = placeSelectionBar({
      ...base,
      prefer: "below",
      above: 92,
      selection: { ...base.selection, top: 640, bottom: 680 },
    });
    expect(placement.top).toBe(548);
  });

  it("keeps the bar inside the host for a selection taller than it", () => {
    const placement = placeSelectionBar({
      ...base,
      prefer: "below",
      selection: { ...base.selection, top: -400, bottom: 900 },
    });
    expect(placement.top).toBe(0);
  });

  it("keeps the centre half a bar from each edge", () => {
    const right = placeSelectionBar({
      ...base,
      selection: { ...base.selection, left: 340, right: 380 },
    });
    expect(right.center).toBe(240);
    const narrow = placeSelectionBar({ ...base, host: { width: 200, height: 700 } });
    expect(narrow.center).toBe(150);
  });
});

// iOS: the bar prefers below the selection and keeps clear of the system edit menu.
const ios: SelectionBarPlacementInput = { ...base, prefer: "below", above: 46 };
const menu = (top: number): SelectionBox => ({ top, bottom: top + 44, left: 40, right: 350 });
const overlapsBar = (top: number, box: SelectionBox) => top < box.bottom && box.top < top + 32;

describe("placeSelectionBar clear of the edit menu", () => {
  it("stays below the selection when the menu is above it", () => {
    const placement = placeSelectionBar({ ...ios, avoid: menu(144) });
    expect(placement.top).toBe(254);
  });

  it("goes above the selection when the menu flips below it", () => {
    // Menu under a selection near the top of the screen, so ours takes the side the menu left.
    const avoid = menu(252);
    const placement = placeSelectionBar({ ...ios, avoid });
    expect(placement.top).toBe(154);
    expect(overlapsBar(placement.top, avoid)).toBe(false);
  });

  it("goes past the menu when the menu is below and there is no room above", () => {
    const selection = { top: 30, bottom: 60, left: 100, right: 200 };
    const avoid = menu(72);
    const placement = placeSelectionBar({ ...ios, selection, avoid });
    expect(placement.top).toBe(avoid.bottom + 8);
    expect(overlapsBar(placement.top, avoid)).toBe(false);
  });

  it("goes past a menu shown inside a selection taller than the screen", () => {
    const selection = { top: -300, bottom: 1000, left: 0, right: 390 };
    const avoid = menu(12);
    const placement = placeSelectionBar({ ...ios, selection, avoid });
    expect(placement.top).toBe(64);
    expect(overlapsBar(placement.top, avoid)).toBe(false);
  });

  it("goes above the menu when a menu below a low selection leaves no room under it", () => {
    const selection = { top: 600, bottom: 640, left: 100, right: 200 };
    const avoid = menu(652);
    const placement = placeSelectionBar({ ...ios, selection, avoid });
    expect(placement.top).toBe(554);
    expect(overlapsBar(placement.top, avoid)).toBe(false);
  });

  it("ignores a menu that is beside the bar, not under it", () => {
    const avoid = { top: 250, bottom: 294, left: 0, right: 10 };
    const placement = placeSelectionBar({ ...ios, halfWidth: 40, avoid });
    expect(placement.top).toBe(254);
  });
});

describe("predictEditMenu", () => {
  const host = { width: 390, height: 700 };
  const bounds = { top: -40, bottom: 760 };

  it("puts the menu above a selection with room above it", () => {
    const box = predictEditMenu({ selection: base.selection, host, bounds });
    expect(box).toEqual({
      top: 200 - EDIT_MENU_GAP - EDIT_MENU_HEIGHT,
      bottom: 200 - EDIT_MENU_GAP,
      left: 0,
      right: 390,
    });
    // And the bar then stays below the selection.
    expect(placeSelectionBar({ ...ios, avoid: box }).top).toBe(254);
  });

  it("puts the menu below a selection too near the top of the safe area", () => {
    const selection = { top: 10, bottom: 40, left: 100, right: 200 };
    const box = predictEditMenu({ selection, host, bounds });
    expect(box.top).toBe(40 + EDIT_MENU_GAP);
    const bar = placeSelectionBar({ ...ios, selection, avoid: box }).top;
    expect(overlapsBar(bar, box)).toBe(false);
  });

  it("puts the menu below the visible part of a selection whose top is scrolled away", () => {
    const selection = { top: -200, bottom: 300, left: 100, right: 200 };
    expect(predictEditMenu({ selection, host, bounds }).top).toBe(300 + EDIT_MENU_GAP);
  });

  it("puts the menu inside a selection that fills the screen", () => {
    const selection = { top: -200, bottom: 900, left: 0, right: 390 };
    // No room above or below the visible part, within the safe area.
    const tight = { top: -40, bottom: 720 };
    expect(predictEditMenu({ selection, host, bounds: tight }).top).toBe(EDIT_MENU_GAP);
  });
});

describe("editMenuToAvoid", () => {
  const host = { width: 390, height: 700 };
  const bounds = { top: -40, bottom: 760 };
  const input = { selection: base.selection, host, bounds, origin: { x: 0, y: 100 } };

  it("uses the menu's frame, moved into host coordinates, when the view found it", () => {
    const reported = { rect: { x: 20, y: 380, width: 300, height: 40 } };
    expect(editMenuToAvoid({ ...input, reported })).toEqual({
      top: 280,
      bottom: 320,
      left: 20,
      right: 320,
    });
  });

  it("predicts the menu when the view could not find it, it has not shown yet, or the binary cannot say", () => {
    const predicted = predictEditMenu(input);
    expect(editMenuToAvoid({ ...input, reported: { rect: null } })).toEqual(predicted);
    expect(editMenuToAvoid({ ...input, reported: null })).toEqual(predicted);
    expect(editMenuToAvoid({ ...input, reported: undefined })).toEqual(predicted);
  });
});
