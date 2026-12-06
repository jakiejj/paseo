function unavailable(): never {
  throw new Error("TypeScript daemon directory requests are unavailable in Paseo RS");
}

export const fetchAgents = unavailable;
export const observeAgents = unavailable;
export const fetchWorkspaces = unavailable;
export const observeWorkspaces = unavailable;
export const listProjects = unavailable;
export const observeProjectUpdates = () => ({
  subscribe() {},
  release: async () => {},
});
