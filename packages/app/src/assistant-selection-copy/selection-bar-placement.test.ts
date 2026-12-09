import { describe, expect, it } from "vitest";
import { placeSelectionBar, type SelectionBarPlacementInput } from "./selection-bar-placement";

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
