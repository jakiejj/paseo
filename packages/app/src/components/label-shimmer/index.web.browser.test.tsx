import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { View } from "react-native";
import { afterEach, expect, it } from "vitest";
import { LabelShimmer } from "./index.web";

const ROW = { position: "relative", width: 600, height: 20 } as const;
const MEASUREMENTS = {
  rowSize: { width: 0, height: 0 },
  labelSpan: { x: 24, width: 300 },
  secondarySpan: { x: 0, width: 0 },
};

let root: Root | null = null;

afterEach(() => {
  act(() => root?.unmount());
  root = null;
  document.body.innerHTML = "";
});

function mountShimmer(): HTMLElement {
  const container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
  act(() =>
    root!.render(
      <View style={ROW}>
        <LabelShimmer
          label="Ran 3 commands"
          labelStyle={undefined}
          secondaryLabelStyle={undefined}
          qualifierStyle={undefined}
          qualifierTextStyle={undefined}
          measurements={MEASUREMENTS}
        />
      </View>,
    ),
  );
  const shimmer = container.querySelector<HTMLElement>('[data-testid="label-shimmer"]');
  if (!shimmer) throw new Error("The shimmer did not mount");
  return shimmer;
}

function translateX(animation: Animation, keyframe: number): number {
  const effect = animation.effect as KeyframeEffect;
  return new DOMMatrixReadOnly(String(effect.getKeyframes()[keyframe].transform)).e;
}

// A mask on a moving layer is what made a running tool call cost the GPU process twice as much.
it("draws the band without a mask", () => {
  const shimmer = mountShimmer();
  for (const element of [shimmer, ...shimmer.querySelectorAll<HTMLElement>("*")]) {
    expect(getComputedStyle(element).maskImage).toBe("none");
  }
});

it("keeps the text of every window where the label is", () => {
  const shimmer = mountShimmer();
  const windows = [...shimmer.children] as HTMLElement[];
  expect(windows.length).toBeGreaterThan(1);
  for (const part of windows) {
    const text = part.firstElementChild as HTMLElement;
    expect(text.getBoundingClientRect().width).toBe(600);
    const [slide] = part.getAnimations();
    const [back] = text.getAnimations();
    expect(translateX(back, 0)).toBe(-translateX(slide, 0));
    expect(translateX(back, 1)).toBe(-translateX(slide, 1));
    expect(back.startTime).toBe(slide.startTime);
  }
  // Every window starts in the same step, so the band moves as one.
  expect(new Set(windows.map((part) => part.getAnimations()[0].startTime)).size).toBe(1);
});
