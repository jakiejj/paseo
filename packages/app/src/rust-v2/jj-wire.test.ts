import { describe, expect, it } from "vitest";
import bookmarks from "./fixtures/jj/bookmarks.json";
import diff from "./fixtures/jj/diff.json";
import doctor from "./fixtures/jj/doctor.json";
import log from "./fixtures/jj/log.json";
import ops from "./fixtures/jj/ops.json";
import opRestored from "./fixtures/jj/op-restored.json";
import status from "./fixtures/jj/status.json";
import statusClean from "./fixtures/jj/status-clean.json";
import {
  bookmarksSchema,
  changeSchema,
  changesSchema,
  jjDiffSchema,
  jjDoctorSchema,
  jjOpRestoredSchema,
  operationSchema,
  operationsSchema,
  workspaceJjSchema,
} from "./wire";

describe("jj wire schemas parse the jj 0.48 fixtures", () => {
  it("workspaceJjSchema parses status.json", () => {
    expect(workspaceJjSchema.parse(status)).toEqual(status);
  });

  it("workspaceJjSchema parses status-clean.json", () => {
    expect(workspaceJjSchema.parse(statusClean)).toEqual(statusClean);
  });

  it("changesSchema parses log.json", () => {
    expect(changesSchema.parse(log)).toEqual(log);
  });

  it("bookmarksSchema parses bookmarks.json", () => {
    expect(bookmarksSchema.parse(bookmarks)).toEqual(bookmarks);
  });

  it("operationsSchema parses ops.json", () => {
    expect(operationsSchema.parse(ops)).toEqual(ops);
  });

  it("jjDiffSchema parses diff.json", () => {
    expect(jjDiffSchema.parse(diff)).toEqual(diff);
  });

  it("jjOpRestoredSchema parses op-restored.json", () => {
    expect(jjOpRestoredSchema.parse(opRestored)).toEqual(opRestored);
  });

  it("jjDoctorSchema parses doctor.json", () => {
    expect(jjDoctorSchema.parse(doctor)).toEqual(doctor);
  });
});

describe("jj wire schema details", () => {
  it("status.json has two or more conflicted changes in the stack", () => {
    expect(status.stack.filter((change) => change.conflict).length).toBeGreaterThanOrEqual(2);
  });

  it("rejects a Change without change_id", () => {
    const broken = { ...log[0], change_id: undefined };
    expect(changeSchema.safeParse(broken).success).toBe(false);
  });

  it("keeps an Operation whose kind is not known yet", () => {
    const future = { ...ops[0], kind: "future-kind" };
    expect(operationSchema.parse(future).kind).toBe("future-kind");
  });
});
