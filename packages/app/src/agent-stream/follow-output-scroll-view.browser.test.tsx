import { createElement } from "react";
import { flushSync } from "react-dom";
import { createRoot } from "react-dom/client";
import { afterEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { FollowOutputScrollView } from "./follow-output-scroll-view";

const viewportStyle = { maxHeight: 100 };
const host = document.createElement("div");
let root: ReturnType<typeof createRoot> | undefined;

afterEach(() => {
  root?.unmount();
  host.remove();
});

it("follows growing output until the reader scrolls up, then resumes at the end", async () => {
  document.body.append(host);
  const view = createRoot(host);
  root = view;
  const render = (height: number) =>
    flushSync(() => {
      view.render(
        <FollowOutputScrollView style={viewportStyle} testID="side-output">
          {createElement("div", { style: { height } })}
        </FollowOutputScrollView>,
      );
    });

  render(300);
  const scroller = page.getByTestId("side-output").element();
  const offset = () => scroller.scrollTop;
  await vi.waitFor(() => expect(offset()).toBe(200));

  render(400);
  await vi.waitFor(() => expect(offset()).toBe(300));

  scroller.scrollTop = 110;
  await new Promise(requestAnimationFrame);
  render(500);
  await vi.waitFor(() => expect(scroller.scrollHeight).toBe(500));
  await new Promise(requestAnimationFrame);
  expect(offset()).toBe(110);

  scroller.scrollTop = 400;
  await new Promise(requestAnimationFrame);
  render(600);
  await vi.waitFor(() => expect(offset()).toBe(500));
});
