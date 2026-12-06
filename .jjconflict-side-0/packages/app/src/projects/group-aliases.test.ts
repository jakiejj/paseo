import { describe, expect, test } from "vitest";
import { claimGroupAliases, groupAliases, isGroupMarked, setGroupMarked } from "./group-aliases";

describe("groupAliases", () => {
  test("lists the current key first, then every member key and placement key, once each", () => {
    expect(
      groupAliases({
        key: "root:r1",
        memberKeys: ["remote:b/app", "remote:a/app", "remote:a/app"],
        placementKeys: ['["h1","p1"]', '["h2","p2"]'],
      }),
    ).toEqual(["root:r1", '["h1","p1"]', '["h2","p2"]', "remote:a/app", "remote:b/app"]);
  });
});

describe("claimGroupAliases", () => {
  test("gives a shared alias to the group whose current key equals it", () => {
    const claims = claimGroupAliases([
      { key: "remote:a/app", aliases: ["remote:a/app", "root:new"] },
      { key: "root:new", aliases: ["root:new", "remote:a/app"] },
    ]);
    expect(claims.get("root:new")).toEqual(["root:new"]);
    expect(claims.get("remote:a/app")).toEqual(["remote:a/app"]);
  });

  test("otherwise gives a shared alias to the group with the smallest current key", () => {
    const claims = claimGroupAliases([
      { key: "root:z", aliases: ["root:z", "remote:shared"] },
      { key: "root:a", aliases: ["root:a", "remote:shared"] },
    ]);
    expect(claims.get("root:a")).toEqual(["root:a", "remote:shared"]);
    expect(claims.get("root:z")).toEqual(["root:z"]);
  });
});

describe("isGroupMarked and setGroupMarked", () => {
  test("a group is marked when any of its owned aliases is stored", () => {
    expect(isGroupMarked(new Set(["remote:a/app"]), ["root:r1", "remote:a/app"])).toBe(true);
    expect(isGroupMarked(new Set(["other"]), ["root:r1", "remote:a/app"])).toBe(false);
  });

  test("setting writes every owned alias and clearing removes them all", () => {
    const marked = setGroupMarked(new Set(["unrelated"]), ["root:r1", "remote:a/app"], true);
    expect(Array.from(marked).sort()).toEqual(["remote:a/app", "root:r1", "unrelated"]);
    const cleared = setGroupMarked(marked, ["root:r1", "remote:a/app"], false);
    expect(Array.from(cleared)).toEqual(["unrelated"]);
  });
});
