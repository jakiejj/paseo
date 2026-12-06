import { describe, expect, test } from "vitest";
import {
  groupProjects,
  placementKey,
  projectRemotes,
  type ProjectGroupInput,
} from "./project-groups";

function repo(input: {
  serverId: string;
  projectId: string;
  rootCommit?: string | null;
  key?: string | null;
  remotes?: readonly string[];
}): ProjectGroupInput {
  return {
    serverId: input.serverId,
    projectId: input.projectId,
    isRepo: true,
    rootCommit: input.rootCommit ?? null,
    key: input.key ?? null,
    remotes: input.remotes ?? [],
  };
}

function plainFolder(serverId: string, projectId: string): ProjectGroupInput {
  return {
    serverId,
    projectId,
    isRepo: false,
    rootCommit: null,
    key: null,
    remotes: [],
  };
}

function summarize(inputs: readonly ProjectGroupInput[]): string[] {
  return groupProjects(inputs)
    .map((group) => `${group.key}=${group.members.map(placementKey).sort().join(",")}`)
    .sort();
}

function permutations<T>(items: readonly T[]): T[][] {
  if (items.length <= 1) return [Array.from(items)];
  return items.flatMap((item, index) => {
    const others = items.filter((_, other) => other !== index);
    return permutations(others).map((rest) => [item].concat(rest));
  });
}

describe("projectRemotes", () => {
  test("uses the daemon's remotes when it sends them", () => {
    expect(
      projectRemotes({ key: "remote:github.com/acme/app", remotes: ["remote:a", "remote:b"] }),
    ).toEqual(["remote:a", "remote:b"]);
  });

  test("an old daemon that sends no remotes falls back to its key", () => {
    expect(projectRemotes({ key: "remote:github.com/acme/app", remotes: undefined })).toEqual([
      "remote:github.com/acme/app",
    ]);
  });

  test("a project with no key and no remotes has no remotes", () => {
    expect(projectRemotes({ key: null, remotes: undefined })).toEqual([]);
  });
});

describe("groupProjects", () => {
  test("groups full clones by root across hosts and across two checkouts on one host", () => {
    const groups = summarize([
      repo({ serverId: "bakery", projectId: "p1", rootCommit: "fee0", key: "remote:a/app" }),
      repo({ serverId: "m2", projectId: "p2", rootCommit: "fee0", key: "remote:a/app" }),
      repo({ serverId: "m2", projectId: "p3", rootCommit: "fee0", key: "remote:a/app" }),
    ]);
    expect(groups).toEqual(['root:fee0=["bakery","p1"],["m2","p2"],["m2","p3"]']);
  });

  test("a rootless clone joins the root group that shares its key", () => {
    const groups = summarize([
      repo({ serverId: "bakery", projectId: "p1", rootCommit: "fee0", remotes: ["remote:a/app"] }),
      repo({ serverId: "m1", projectId: "p2", remotes: ["remote:a/app"] }),
    ]);
    expect(groups).toEqual(['root:fee0=["bakery","p1"],["m1","p2"]']);
  });

  test("a shallow fork joins the upstream root through the fork remote a rooted member has", () => {
    const groups = summarize([
      repo({
        serverId: "bakery",
        projectId: "upstream",
        rootCommit: "fee0",
        remotes: ["remote:a/app", "remote:fork/app"],
      }),
      repo({ serverId: "laptop", projectId: "fork", remotes: ["remote:fork/app"] }),
    ]);
    expect(groups).toEqual(['root:fee0=["bakery","upstream"],["laptop","fork"]']);
  });

  test("an extra unrelated remote shared by two full clones does not merge their roots", () => {
    const groups = summarize([
      repo({
        serverId: "a",
        projectId: "p1",
        rootCommit: "r1",
        remotes: ["remote:x/app", "remote:lib/tooling"],
      }),
      repo({
        serverId: "b",
        projectId: "p2",
        rootCommit: "r2",
        remotes: ["remote:y/app", "remote:lib/tooling"],
      }),
    ]);
    expect(groups).toEqual(['root:r1=["a","p1"]', 'root:r2=["b","p2"]']);
  });

  test("a rootless component touching two root groups stays out of both, whole", () => {
    const rootX = repo({ serverId: "a", projectId: "x", rootCommit: "rx", remotes: ["remote:x"] });
    const rootY = repo({ serverId: "b", projectId: "y", rootCommit: "ry", remotes: ["remote:y"] });
    const clones = [
      repo({ serverId: "c", projectId: "a1", remotes: ["remote:x"] }),
      repo({ serverId: "c", projectId: "b1", remotes: ["remote:x", "remote:z"] }),
      repo({ serverId: "d", projectId: "c1", remotes: ["remote:z", "remote:y"] }),
    ];
    const results = permutations([rootX, rootY, ...clones]).map(summarize);
    for (const result of results) {
      expect(result).toEqual([
        '["c","a1"]=["c","a1"],["c","b1"],["d","c1"]',
        'root:rx=["a","x"]',
        'root:ry=["b","y"]',
      ]);
    }
  });

  test("two rootless clones sharing a remote form one group, transitively", () => {
    const groups = summarize([
      repo({ serverId: "a", projectId: "p1", remotes: ["remote:x", "remote:q"] }),
      repo({ serverId: "b", projectId: "p2", remotes: ["remote:q"] }),
      repo({ serverId: "c", projectId: "p3", remotes: ["remote:q", "remote:w"] }),
    ]);
    expect(groups).toEqual(['["a","p1"]=["a","p1"],["b","p2"],["c","p3"]']);
  });

  test("plain folders never merge, even with the same key", () => {
    const groups = summarize([plainFolder("a", "home"), plainFolder("b", "home")]);
    expect(groups).toEqual(['["a","home"]=["a","home"]', '["b","home"]=["b","home"]']);
  });

  test("a rootless clone with no remote match stays its own group", () => {
    const groups = summarize([repo({ serverId: "a", projectId: "p1", remotes: ["remote:x"] })]);
    expect(groups).toEqual(['["a","p1"]=["a","p1"]']);
  });

  test("a rootless group is keyed by its smallest member key", () => {
    const groups = groupProjects([
      repo({ serverId: "b", projectId: "p2", key: "remote:z/app", remotes: ["remote:q"] }),
      repo({ serverId: "a", projectId: "p1", key: "remote:m/app", remotes: ["remote:q"] }),
    ]);
    expect(groups.map((group) => group.key)).toEqual(["remote:m/app"]);
  });
});

describe("placementKey", () => {
  test("is the serverId and projectId pair", () => {
    expect(placementKey({ serverId: "m2", projectId: "p9" })).toBe('["m2","p9"]');
  });
});
