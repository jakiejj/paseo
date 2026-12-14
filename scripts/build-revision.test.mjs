import assert from "node:assert/strict";
import { test } from "node:test";
import { buildRevision, buildStamp, commitSeconds, pacificStamp } from "./build-revision.mjs";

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

test("the build stamp is Pacific YYMMDDHHMM whatever the machine's zone", () => {
  const at = (iso) => pacificStamp(new Date(iso));
  assert.equal(at("2026-12-14T15:48:59Z"), "2612140748"); // PST
  assert.equal(at("2026-07-01T12:00:00Z"), "2607010500"); // PDT
  assert.equal(at("2026-03-08T09:59:00Z"), "2603080159");
  assert.equal(at("2026-03-08T10:00:00Z"), "2603080300");
  assert.equal(at("2026-11-01T08:59:00Z"), "2611010159");
  assert.equal(at("2026-11-01T09:00:00Z"), "2611010100");
  assert.equal(at("2026-12-15T07:30:00Z"), "2612142330"); // the Pacific day, not the UTC one
});

test("an explicit PASEO_BUILD_STAMP wins", () => {
  assert.equal(buildStamp({ env: { PASEO_BUILD_STAMP: " 2601020304 " } }), "2601020304");
});

test("the build stamp is the revision's commit time, the same on every build", () => {
  const revision = buildRevision({ cwd: process.cwd(), env: {} });
  if (!revision) return;
  const secs = commitSeconds({ cwd: process.cwd(), revision });
  assert.ok(Number.isInteger(secs));
  const stamp = buildStamp({ cwd: process.cwd(), env: {}, revision });
  assert.equal(stamp, pacificStamp(new Date(secs * 1000)));
  assert.equal(buildStamp({ cwd: process.cwd(), env: {}, revision }), stamp);
});

test("an unknown revision has no stamp", () => {
  assert.equal(buildStamp({ cwd: process.cwd(), env: {}, revision: "" }), "");
  assert.equal(buildStamp({ cwd: process.cwd(), env: {}, revision: "no-such-revision" }), "");
});
