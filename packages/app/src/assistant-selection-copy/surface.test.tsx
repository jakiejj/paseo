// @vitest-environment jsdom
import React, { useCallback, useContext } from "react";
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { AssistantSelectionReportContext, type NativeReplySelection } from "./actions";
// Vitest otherwise resolves the web surface ahead of the native one.
const { AssistantSelectionCopySurface } =
  await vi.importActual<typeof import("./surface")>("./surface.tsx");

vi.mock("react-native", async (importOriginal) => {
  const actual = await importOriginal<typeof import("react-native")>();
  const { createElement, useImperativeHandle } = await import("react");
  return {
    ...actual,
    useWindowDimensions: () => ({ width: 390, height: 800 }),
    View: ({ children, ref }: React.PropsWithChildren<{ ref?: React.Ref<unknown> }>) => {
      useImperativeHandle(ref, () => ({
        measureInWindow: (
          callback: (x: number, y: number, width: number, height: number) => void,
        ) => callback(0, 0, 390, 800),
      }));
      return createElement("div", null, children);
    },
  };
});
vi.mock("react-native-safe-area-context", () => ({
  useSafeAreaInsets: () => ({ top: 0, bottom: 0, left: 0, right: 0 }),
}));
vi.mock("react-native-unistyles", async () => import("../../test-stubs/react-native-unistyles"));
vi.mock("./selection-bar", () => ({
  DICTATE_BUTTON_HALF_WIDTH: 17,
  QUOTE_BAR_HALF_WIDTH: 44,
  REACT_BAR_HALF_WIDTH: 145,
  SELECTION_BAR_HEIGHT: 32,
  SelectionActionBar: function MockSelectionActionBar({
    onReact,
  }: {
    onReact: (emoji: string) => void;
  }) {
    const react = useCallback(() => onReact("👍"), [onReact]);
    return (
      <button type="button" onClick={react}>
        React
      </button>
    );
  },
}));

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const selected: NativeReplySelection = {
  messageId: "m1",
  markdown: "text",
  occurrence: 0,
  range: { start: 0, end: 4 },
  rect: { x: 10, y: 300, width: 100, height: 30 },
};

function SelectionReports() {
  const report = useContext(AssistantSelectionReportContext);
  const select = useCallback(() => report?.("m1", selected), [report]);
  const reportLayout = useCallback(
    () =>
      report?.("m1", {
        ...selected,
        rect: { ...selected.rect, y: 320 },
        editMenu: { rect: null },
      }),
    [report],
  );
  const clear = useCallback(() => report?.("m1", null), [report]);
  return (
    <>
      <button type="button" onClick={select}>
        Select
      </button>
      <button type="button" onClick={reportLayout}>
        Report layout
      </button>
      <button type="button" onClick={clear}>
        Clear
      </button>
    </>
  );
}

it("dismisses the reaction bar until the native selection changes", () => {
  vi.useFakeTimers();
  const onReact = vi.fn();
  const screen = render(
    <AssistantSelectionCopySurface serverId="host" onReact={onReact}>
      <SelectionReports />
    </AssistantSelectionCopySurface>,
  );
  const press = (name: string) => fireEvent.click(screen.getByRole("button", { name }));
  const settle = () =>
    act(() => {
      vi.runOnlyPendingTimers();
    });

  press("Select");
  settle();
  press("React");
  expect(onReact).toHaveBeenCalledExactlyOnceWith("m1", "👍", "text", 0);

  press("Report layout");
  settle();
  expect(screen.queryByRole("button", { name: "React" })).toBeNull();

  press("Clear");
  press("Select");
  settle();
  expect(screen.getByRole("button", { name: "React" }).textContent).toBe("React");
});
