/**
 * The command center's root tabs, in the order Tab walks them. All shows every kind of top-level
 * result; Workspaces, Messages, Archived, and Actions focus on one kind. Messages searches agent
 * timelines on every connected host (Rust daemons only, rust/V2-SPEC.md V12). Scoped lists like
 * Search files and Switch model open as sub-lists rather than tabs.
 */
// FORK(command-center-messages): the Messages tab. Upstream: none.
const COMMAND_CENTER_TABS = ["all", "workspaces", "messages", "archived", "actions"] as const;

export type CommandCenterTab = (typeof COMMAND_CENTER_TABS)[number];

/** The tabs on offer, in the order Tab walks them. */
export function availableCommandCenterTabs(context: {
  /** The hosts answer `agent.search`; without it there is no Messages tab. */
  hasTimelineSearch?: boolean;
}): readonly CommandCenterTab[] {
  return COMMAND_CENTER_TABS.filter(
    (tab) => tab !== "messages" || context.hasTimelineSearch === true,
  );
}

/** The tab to show for a requested one: itself when on offer, otherwise All. */
export function resolveCommandCenterTab(
  requested: CommandCenterTab,
  available: readonly CommandCenterTab[],
): CommandCenterTab {
  return available.includes(requested) ? requested : "all";
}

/** The available tab after (or before) `tab`, wrapping at either end. */
export function rotateCommandCenterTab(
  tab: CommandCenterTab,
  direction: "next" | "previous",
  available: readonly CommandCenterTab[],
): CommandCenterTab {
  const index = available.indexOf(tab);
  const delta = direction === "next" ? 1 : -1;
  const count = available.length;
  return available[(index + delta + count) % count];
}
