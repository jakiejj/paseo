import { useEffect } from "react";
import { traverseNavigationHistoryNow } from "./runtime";

// MouseEvent.button numbers for the side buttons.
const MOUSE_BACK = 3;
const MOUSE_FORWARD = 4;

function isOwnedByEmbeddedPage(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return false;
  // A browser pane's page handles its own side buttons.
  return target.closest("webview, iframe") !== null;
}

function isSideButton(event: MouseEvent): boolean {
  return event.button === MOUSE_BACK || event.button === MOUSE_FORWARD;
}

/**
 * Mouse buttons 4 and 5 go Back and Forward. The browser's own history navigation
 * is cancelled so it does not move the page under the app.
 */
export function useMouseNavigationButtons(enabled: boolean): void {
  useEffect(() => {
    if (!enabled) return;
    const handleMouseDown = (event: MouseEvent) => {
      if (!isSideButton(event) || isOwnedByEmbeddedPage(event.target)) return;
      event.preventDefault();
    };
    const handleMouseUp = (event: MouseEvent) => {
      if (!isSideButton(event) || isOwnedByEmbeddedPage(event.target)) return;
      event.preventDefault();
      traverseNavigationHistoryNow(event.button === MOUSE_BACK ? "back" : "forward");
    };
    window.addEventListener("mousedown", handleMouseDown);
    window.addEventListener("mouseup", handleMouseUp);
    return () => {
      window.removeEventListener("mousedown", handleMouseDown);
      window.removeEventListener("mouseup", handleMouseUp);
    };
  }, [enabled]);
}
