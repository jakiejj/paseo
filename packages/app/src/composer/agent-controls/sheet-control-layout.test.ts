import { describe, expect, it } from "vitest";
import Brain from "lucide-react-native/icons/brain";
import type { ComposerControlChoice, ComposerControlItem } from "./composer-control";
import {
  classifySheetControl,
  isOrderedThinkingRange,
  layoutSheetHome,
} from "./sheet-control-layout";

function noop() {}

function choices(...labels: string[]): ComposerControlChoice[] {
  return labels.map((label) => ({ value: label.toLowerCase(), label }));
}

function select(
  id: string,
  options: {
    choices: ComposerControlChoice[];
    searchable?: boolean;
    remoteSearch?: boolean;
  },
): ComposerControlItem {
  return {
    id,
    type: "select",
    title: id,
    icon: Brain,
    value: options.choices[0]?.value ?? null,
    onChange: noop,
    ...options,
  };
}

function toggle(id: string): ComposerControlItem {
  return { id, type: "toggle", title: id, icon: Brain, value: false, onChange: noop };
}

function action(id: string): ComposerControlItem {
  return { id, type: "action", title: id, icon: Brain, onPress: noop };
}

const claudeThinking = select("thinking", {
  choices: choices("Off", "Low", "Medium", "High", "Extra High", "Max"),
});

describe("isOrderedThinkingRange", () => {
  it("recognizes standard effort scales across providers (including 8-stop OMP)", () => {
    expect(isOrderedThinkingRange(choices("Low", "Medium", "High", "Extra high", "Max"))).toBe(
      true,
    );
    expect(
      isOrderedThinkingRange(choices("None", "Minimal", "Low", "Medium", "High", "XHigh")),
    ).toBe(true);
    expect(
      isOrderedThinkingRange(
        choices("Auto", "Off", "Minimal", "Low", "Medium", "High", "XHigh", "Max"),
      ),
    ).toBe(true);
  });

  it("recognizes numeric thinking budgets", () => {
    expect(isOrderedThinkingRange(choices("Off", "1k", "4k", "16k", "32k"))).toBe(true);
    expect(isOrderedThinkingRange(choices("0", "1024", "4096", "16384"))).toBe(true);
  });

  it("rejects binary, unordered, or custom non-range thinking options", () => {
    expect(isOrderedThinkingRange(choices("Off", "On"))).toBe(false);
    expect(isOrderedThinkingRange(choices("High", "Low", "Medium"))).toBe(false);
    expect(isOrderedThinkingRange(choices("Bespoke", "Fast CoT", "Tree Search"))).toBe(false);
  });
});

describe("classifySheetControl", () => {
  it("draws a toggle as a switch row", () => {
    expect(classifySheetControl(toggle("fast"))).toBe("switch");
  });

  it("draws an action as a row", () => {
    expect(classifySheetControl(action("open"))).toBe("action");
  });

  it("draws an ordered thinking range as a slider, even with eight stops", () => {
    expect(classifySheetControl(claudeThinking)).toBe("slider");
    expect(
      classifySheetControl(
        select("thinking", {
          choices: choices("Auto", "Off", "Minimal", "Low", "Medium", "High", "XHigh", "Max"),
        }),
      ),
    ).toBe("slider");
  });

  it("falls back to pills for binary or non-range thinking choices and short selects", () => {
    expect(classifySheetControl(select("thinking", { choices: choices("Off", "On") }))).toBe(
      "pills",
    );
    expect(
      classifySheetControl(select("thinking", { choices: choices("Bespoke", "Fast", "Deep") })),
    ).toBe("pills");
    expect(
      classifySheetControl(select("speed", { choices: choices("Low", "Medium", "High") })),
    ).toBe("pills");
  });

  it("draws a select as a radio list once a label is too long for a pill", () => {
    expect(
      classifySheetControl(select("mode", { choices: choices("Default", "Accept file edits") })),
    ).toBe("radioList");
  });

  it("draws a select as a radio list when any choice has a description", () => {
    expect(
      classifySheetControl(
        select("speed", {
          choices: [
            { value: "normal", label: "Normal" },
            { value: "fast", label: "Fast", description: "Costs more" },
          ],
        }),
      ),
    ).toBe("radioList");
  });

  it("keeps seven choices inline and moves an eighth to its own page", () => {
    const seven = choices("A", "B", "C", "D", "E", "F", "G");
    expect(classifySheetControl(select("seven", { choices: seven }))).toBe("pills");
    expect(classifySheetControl(select("eight", { choices: [...seven, ...choices("H")] }))).toBe(
      "subpage",
    );
  });

  it("moves a searchable select to its own page whatever its size", () => {
    expect(
      classifySheetControl(select("branch", { choices: choices("main"), searchable: true })),
    ).toBe("subpage");
    expect(
      classifySheetControl(select("issue", { choices: choices("one"), remoteSearch: true })),
    ).toBe("subpage");
  });
});

describe("layoutSheetHome", () => {
  it("orders thinking slider, then mode, then inline selects, then one card of rows", () => {
    const speed = select("speed", { choices: choices("Normal", "Flex", "Fast", "Ultrafast") });
    const blocks = layoutSheetHome({
      thinkingItems: [claudeThinking],
      featureItems: [toggle("plan"), speed, action("review")],
      modeChoiceCount: 3,
    });
    expect(blocks.map((block) => block.kind)).toEqual(["slider", "mode", "pills", "rows"]);
    expect(blocks[1]).toEqual({ kind: "mode", layout: "radioList" });
    expect(blocks[3]).toMatchObject({
      kind: "rows",
      rows: [
        { layout: "switch", item: { id: "plan" } },
        { layout: "action", item: { id: "review" } },
      ],
    });
  });

  // The toolbar, the narrow-pane dialog and the Command Center all put mode before the feature
  // controls; the phone sheet keeps the same order whether Fast arrives as a select or a toggle.
  it("puts mode before Fast however the provider describes Fast", () => {
    const fastSelect = select("fast", { choices: choices("Off", "On") });
    for (const fast of [fastSelect, toggle("fast_mode")]) {
      const kinds = layoutSheetHome({
        thinkingItems: [],
        featureItems: [fast],
        modeChoiceCount: 5,
      }).map((block) => block.kind);
      expect(kinds.indexOf("mode")).toBe(0);
      expect(kinds.slice(1)).toHaveLength(1);
    }
  });

  it("keeps a thinking list that needs its own page above mode", () => {
    const thinking = select("thinking", { choices: choices("Low"), searchable: true });
    const blocks = layoutSheetHome({
      thinkingItems: [thinking],
      featureItems: [toggle("fast_mode")],
      modeChoiceCount: 3,
    });
    expect(blocks).toMatchObject([
      { kind: "rows", rows: [{ item: { id: "thinking" } }] },
      { kind: "mode" },
      { kind: "rows", rows: [{ item: { id: "fast_mode" } }] },
    ]);
  });

  it("puts a select that needs its own page in the card of rows", () => {
    const branch = select("branch", { choices: choices("main"), searchable: true });
    expect(
      layoutSheetHome({ thinkingItems: [], featureItems: [branch], modeChoiceCount: 0 }),
    ).toEqual([{ kind: "rows", rows: [{ layout: "subpage", item: branch }] }]);
  });

  it("moves a long mode list to its own page", () => {
    expect(layoutSheetHome({ thinkingItems: [], featureItems: [], modeChoiceCount: 8 })).toEqual([
      { kind: "mode", layout: "subpage" },
    ]);
  });
});
