/**
 * Groups host-local projects into one sidebar project per repository (docs/project-identity.md).
 * Pure: no store, no wire parsing, so the result does not depend on input order.
 */
export interface ProjectGroupInput {
  serverId: string;
  projectId: string;
  /** False for a plain folder, which never joins a group. */
  isRepo: boolean;
  /** Present only for a repository whose root commit the daemon has learned. */
  rootCommit: string | null;
  /** `remote:<owner/repo>` form; absent for local-path remotes. */
  key: string | null;
  /** Every remote in key form (see {@link projectRemotes}). */
  remotes: readonly string[];
}

export interface ProjectGroup {
  key: string;
  rootCommit: string | null;
  members: readonly ProjectGroupInput[];
}

/** The remotes a project matches on. Daemons before `remotes` send none, so their `key` stands in. */
export function projectRemotes(input: {
  key: string | null;
  remotes: readonly string[] | undefined;
}): string[] {
  if (input.remotes) return [...input.remotes];
  return input.key ? [input.key] : [];
}

export function placementKey(input: { serverId: string; projectId: string }): string {
  return JSON.stringify([input.serverId, input.projectId]);
}

export function groupProjects(inputs: readonly ProjectGroupInput[]): ProjectGroup[] {
  const rooted = new Map<string, ProjectGroupInput[]>();
  const rootless: ProjectGroupInput[] = [];
  const plain: ProjectGroupInput[] = [];
  for (const project of inputs) {
    if (!project.isRepo) {
      plain.push(project);
    } else if (project.rootCommit) {
      addToList(rooted, project.rootCommit, project);
    } else {
      rootless.push(project);
    }
  }

  const rootsByRemote = new Map<string, Set<string>>();
  for (const [root, members] of rooted) {
    for (const member of members) {
      for (const remote of member.remotes) addToSet(rootsByRemote, remote, root);
    }
  }

  const groupMembers = new Map<string, ProjectGroupInput[]>(rooted);
  const standalone: ProjectGroupInput[][] = plain.map((project) => [project]);
  for (const component of rootlessComponents(rootless)) {
    const matchedRoot = soleMatchedRoot(component, rootsByRemote);
    if (matchedRoot) {
      groupMembers.get(matchedRoot)?.push(...component);
    } else {
      standalone.push(component);
    }
  }

  const rootGroups = Array.from(groupMembers, ([root, members]) => rootedGroup(root, members));
  return [...rootGroups, ...standalone.map(rootlessGroup)];
}

function rootedGroup(root: string, members: readonly ProjectGroupInput[]): ProjectGroup {
  return { key: `root:${root}`, rootCommit: root, members: sortedMembers(members) };
}

function rootlessGroup(members: readonly ProjectGroupInput[]): ProjectGroup {
  const keys = members.flatMap((member) => (member.key ? [member.key] : [])).sort();
  const sorted = sortedMembers(members);
  const key = keys[0] ?? placementKey(sorted[0]);
  return { key, rootCommit: null, members: sorted };
}

/** Union-find over rootless projects, linked by any shared remote. */
function rootlessComponents(rootless: readonly ProjectGroupInput[]): ProjectGroupInput[][] {
  const parent = rootless.map((_, index) => index);
  const find = (index: number): number => {
    const up = parent[index] ?? index;
    if (up === index) return index;
    const root = find(up);
    parent[index] = root;
    return root;
  };
  const firstByRemote = new Map<string, number>();
  rootless.forEach((project, index) => {
    for (const remote of project.remotes) {
      const first = firstByRemote.get(remote);
      if (first === undefined) {
        firstByRemote.set(remote, index);
      } else {
        parent[find(index)] = find(first);
      }
    }
  });
  const components = new Map<number, ProjectGroupInput[]>();
  rootless.forEach((project, index) => addToList(components, find(index), project));
  return Array.from(components.values());
}

/** The one root group whose base set shares a remote with the component, else null. */
function soleMatchedRoot(
  component: readonly ProjectGroupInput[],
  rootsByRemote: ReadonlyMap<string, ReadonlySet<string>>,
): string | null {
  const matched = new Set<string>();
  for (const member of component) {
    for (const remote of member.remotes) {
      for (const root of rootsByRemote.get(remote) ?? []) matched.add(root);
    }
  }
  if (matched.size !== 1) return null;
  return Array.from(matched)[0] ?? null;
}

function sortedMembers(members: readonly ProjectGroupInput[]): ProjectGroupInput[] {
  return [...members].sort((left, right) => placementKey(left).localeCompare(placementKey(right)));
}

function addToList<K, V>(map: Map<K, V[]>, key: K, value: V): void {
  const list = map.get(key);
  if (list) {
    list.push(value);
  } else {
    map.set(key, [value]);
  }
}

function addToSet<K, V>(map: Map<K, Set<V>>, key: K, value: V): void {
  const set = map.get(key);
  if (set) {
    set.add(value);
  } else {
    map.set(key, new Set([value]));
  }
}
