import { describe, expect, it } from "vitest";
import type { SidebarStateBucket } from "@/utils/sidebar-agent-state";
import { stampLocalActivity, workspacesThatWentIdle } from "./sidebar-local-activity-store";

const DAY = 24 * 60 * 60 * 1000;

describe("stampLocalActivity", () => {
  it("keeps the later stamp and drops stamps older than eight days", () => {
    const now = 100 * DAY;
    const next = stampLocalActivity(
      { kept: now - DAY, stale: now - 9 * DAY, a: now + 5 },
      ["a", "b"],
      now,
    );
    expect(next).toEqual({ kept: now - DAY, a: now + 5, b: now });
  });
});

describe("workspacesThatWentIdle", () => {
  it("records work finishing but skips clearing an unread marker", () => {
    const previous = new Map<string, SidebarStateBucket>([
      ["ran", "running"],
      ["asked", "needs_input"],
      ["idle", "done"],
      ["still", "running"],
      ["read", "attention"],
    ]);
    const current = new Map<string, SidebarStateBucket>([
      ["ran", "attention"],
      ["asked", "done"],
      ["idle", "done"],
      ["still", "running"],
      ["new", "done"],
      ["read", "done"],
    ]);
    expect(workspacesThatWentIdle(previous, current)).toEqual(["ran", "asked"]);
  });
});
