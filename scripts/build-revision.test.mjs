import assert from "node:assert/strict";
import { test } from "node:test";
import { buildRevision } from "./build-revision.mjs";

test("an explicit PASEO_BUILD_REVISION wins and is shortened to nine characters", () => {
  assert.equal(
    buildRevision({ cwd: process.cwd(), env: { PASEO_BUILD_REVISION: "0123456789abcdef" } }),
    "012345678",
  );
});

test("without an explicit revision it reads a checkout, and never throws", () => {
  const revision = buildRevision({ cwd: process.cwd(), env: {} });
  assert.match(revision, /^([0-9a-f]{9,})?$/);
});
