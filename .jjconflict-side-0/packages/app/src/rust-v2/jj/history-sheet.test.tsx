import { describe, expect, it, vi } from "vitest";
import opsFixture from "../fixtures/jj/ops.json";
import { groupOperations } from "../model";
import { operationsSchema, type Operation } from "../wire";
import { operationTitle } from "./history-sheet";

// operationTitle is pure; the sheet's data layer stays out of the test.
vi.mock("../hooks", () => ({}));
vi.mock("../use-topic", () => ({}));
vi.mock("../source", () => ({ toRustCallError: (error: unknown) => error }));
vi.mock("@/contexts/toast-context", () => ({ useToast: () => ({}) }));
vi.mock("@/utils/confirm-dialog", () => ({ confirmDialog: vi.fn() }));
vi.mock("@/subscriptions/topics", () => ({ agentsTopic: {} }));

const ops = operationsSchema.parse(opsFixture);

/** A t that shows the key and its options, so the test reads which words the row asks for. */
const t = ((key: string, options?: Record<string, unknown>) => {
  const values = Object.entries(options ?? {})
    .filter(([, value]) => value !== undefined)
    .map(([name, value]) => `${name}=${String(value)}`);
  return values.length ? `${key}(${values.join(",")})` : key;
}) as Parameters<typeof operationTitle>[1];

function op(shortId: string): Operation {
  const found = ops.find((candidate) => candidate.short_id === shortId);
  if (!found) throw new Error(`no op ${shortId} in the fixture`);
  return found;
}

describe("operationTitle", () => {
  it("names a commit by its message, not its commit id", () => {
    expect(operationTitle(op("334c4c5caf2e"), t)).toBe(
      "rustV2.jj.history.ops.commit · Fix flaky test",
    );
  });

  it("names bookmarks, pushes and fetches", () => {
    expect(operationTitle(op("8a2bc0ae93c1"), t)).toBe(
      "rustV2.jj.history.ops.push(name=feature-x)",
    );
    expect(operationTitle(op("69f053adb688"), t)).toBe("rustV2.jj.history.ops.fetch(name=origin)");
    expect(operationTitle(op("3f7f21620c93"), t)).toBe(
      "rustV2.jj.history.ops.bookmarkSet(name=main)",
    );
  });

  it("shows a checkpoint's label", () => {
    expect(operationTitle(op("939ccf079cb1"), t)).toBe("Before refactor");
  });

  it("calls an unlabelled turn checkpoint a turn checkpoint", () => {
    expect(operationTitle(op("1cd5ba43cbc9"), t)).toBe("rustV2.jj.history.turn");
  });

  it("counts a rebase of several changes", () => {
    const rebase = { ...op("92cfff1c2260"), description: "rebase 3 commits onto main" };
    expect(operationTitle(rebase, t)).toBe("rustV2.jj.history.ops.rebaseCount(count=3)");
  });

  it("falls back to jj's own words for an operation it doesn't know", () => {
    const unknown = { ...op("92cfff1c2260"), description: "sparse set" };
    expect(operationTitle(unknown, t)).toBe("sparse set");
  });
});

describe("History rows from the fixture", () => {
  it("keeps checkpoints as rows and folds plain snapshot runs", () => {
    const rows = groupOperations(ops);
    const labels = rows.map((row) =>
      row.kind === "op" ? row.op.short_id : `snapshots:${row.ops.length}`,
    );
    // The labelled and turn snapshots stay rows of their own.
    expect(labels).toContain("939ccf079cb1");
    expect(labels).toContain("1cd5ba43cbc9");
    expect(rows.length).toBeLessThanOrEqual(ops.length);
  });
});
