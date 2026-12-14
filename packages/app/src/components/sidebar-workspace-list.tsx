import {
  useSidebarSelectedWorkspace,
  useSidebarWorkspaceHighlightEnabled,
} from "@/components/sidebar/sidebar-selected-workspace";
import { getStatusDotColor } from "@/utils/status-dot-color";
import type { SidebarStateBucket } from "@/utils/sidebar-agent-state";
import { useWorkspaceRowPress } from "../../modules/paseo-press-feedback";
import {
  SIDEBAR_CONTENT_END_INSET,
  TRAILING_GLYPH_INSET,
} from "@/components/sidebar/sidebar-metrics";
import { SidebarToastStage } from "@/components/sidebar/sidebar-toast-region";
import { LoadingSpinner } from "@/components/ui/loading-spinner";
import { PressHighlight as Pressable } from "@/components/ui/press-highlight";
import {
  View,
  Text,
  type GestureResponderEvent,
  type PressableStateCallbackType,
  type StyleProp,
  type ViewStyle,
} from "react-native";
import {
  memo,
  useCallback,
  useMemo,
  useState,
  useEffect,
  useRef,
  type ReactElement,
  type ReactNode,
  type MutableRefObject,
  type Ref,
} from "react";
import { useTranslation } from "react-i18next";
import { router, usePathname, type Href } from "expo-router";
import {
  navigateToWorkspace,
  type ActiveWorkspaceSelection,
} from "@/stores/navigation-active-workspace-store";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import { density } from "@/styles/density";
import type { Theme } from "@/styles/theme";
import type { SidebarSurfaceBackdrop } from "@/styles/surface-backdrop";
import { getSidebarRowBackdrop } from "@/components/sidebar/sidebar-row-backdrop";
import { type GestureType } from "react-native-gesture-handler";
import { useSidebarWorkspaceRename } from "@/workspace-rename";
import { useWorkspaceClipboardActions } from "@/hooks/use-workspace-clipboard-actions";
import ExternalLink from "lucide-react-native/icons/external-link";
import Settings from "lucide-react-native/icons/settings";
import Trash2 from "lucide-react-native/icons/trash";
import { DraggableList, type DraggableRenderItemInfo } from "./draggable-list";
import type { DraggableListDragHandleProps } from "./draggable-list.types";
import Plus from "lucide-react-native/icons/plus";
import {
  useHosts,
  useHostRuntimeConnectionStatus,
  useHostRuntimeConnectionStatuses,
} from "@/runtime/host-runtime";
import type { PinnedSidebarGroups } from "@/hooks/use-sidebar-pins";
import {
  useSidebarWorkspacePinController,
  type ToggleSidebarWorkspacePin,
} from "@/hooks/use-sidebar-workspace-pin";
import { useSidebarCollapsedSectionsStore } from "@/stores/sidebar-collapsed-sections-store";
import { isProjectFolded } from "@/stores/sidebar-collapsed-sections-store/state";
import { useHostFeatureMap } from "@/runtime/host-features";
import { useIsCompactFormFactor } from "@/constants/layout";
import { showsSidebarServiceStatus } from "@/constants/presentation";
import { useRevealsWithoutHover } from "@/hooks/hover-reveal";
import { projectIconForViewKey, useProjectIcons } from "@/projects/icons";
import { buildNewWorkspaceRoute, buildProjectSettingsRoute } from "@/utils/host-routes";
import {
  shouldShowSidebarHostLabels,
  type SidebarProjectEntry,
  type SidebarWorkspaceEntry,
  type SidebarWorkspacePlacement,
} from "@/hooks/use-sidebar-workspaces-list";
import { useSidebarOrderStore } from "@/stores/sidebar-order-store";
import {
  hasActiveSidebarLabelFilter,
  useSidebarViewStore,
  type SidebarGroupMode,
} from "@/stores/sidebar-view-store";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import {
  flattenSectionGroups,
  originAgentId,
  unfoldedSectionWorkspaces,
  type SidebarSectionGroup,
  type SidebarSections,
} from "@/components/sidebar/sidebar-sections";
import type { FoldableSidebarSection } from "@/stores/sidebar-collapsed-sections-store/state";
import { SidebarWorkspaceFavoriteButton } from "@/components/sidebar/sidebar-workspace-favorite-button";
import { useShowShortcutBadges } from "@/hooks/use-show-shortcut-badges";
import {
  ContextMenu,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuTrigger,
  useContextMenu,
} from "@/components/ui/context-menu";
import { ProjectLeadingVisual } from "@/components/sidebar/project-leading-visual";
import { NoProjectGroupHeader } from "@/components/sidebar/no-project-group-header";
import { NO_PROJECT_GROUP_KEY } from "@/components/sidebar/sidebar-projection";
import {
  SidebarGroupChevron,
  SidebarInlineChevron,
  sidebarGroupStyles,
} from "@/components/sidebar/sidebar-group-header";
import { useToast } from "@/contexts/toast-context";
import {
  SidebarListScroll,
  useSidebarListBottomInsets,
  useSidebarGroupReveal,
} from "@/components/sidebar/sidebar-list-scroll";
import { getForgePresentation, normalizeForge } from "@/git/forge";
import { hasVisibleOrderChanged, mergeWithRemainder } from "@/utils/sidebar-reorder";
import { SidebarStatusWorkspaceList } from "@/components/sidebar/sidebar-status-list";
import type { SidebarWorkspaceGroup } from "@/components/sidebar/sidebar-labels";
import {
  SidebarWorkspaceContextMenu,
  SidebarWorkspaceMenu,
} from "@/components/sidebar/sidebar-workspace-menu";
import { useLongPressDragInteraction } from "@/components/sidebar/use-long-press-drag-interaction";
import {
  SidebarSectionBody,
  SidebarSectionHeader,
} from "@/components/sidebar/sidebar-section-header";
import { WorkspacesSectionHeader } from "@/components/sidebar/workspaces-section-header";
import { SidebarGroupLink, SidebarShowMoreLink } from "@/components/sidebar/sidebar-group-link";
import {
  SidebarFoldedHostDot,
  SidebarFoldedIdleDot,
} from "@/components/sidebar/sidebar-folded-idle-dot";
import { useProjectRemoveAction } from "@/components/sidebar/use-project-remove-action";
import { SidebarFoldMenu } from "@/components/sidebar/sidebar-fold-menu";
import {
  publishSidebarFoldTargets,
  type SidebarFoldTargets,
} from "@/components/sidebar/sidebar-fold-all";
import {
  headerIndicatorsByKey,
  headerIndicatorShownWhen,
  type FoldedHeaderIndicator,
} from "@/components/sidebar/folded-project-status";
import {
  createWorkspaceVisibilityPolicy,
  selectCollapsedRow,
  selectSidebarGroupVisibility,
  type SidebarGroupVisibilityPolicy,
} from "@/components/sidebar/sidebar-group-visibility";
import {
  registerSidebarVisibleWorkspaceKeysReader,
  useIsSidebarSelectionMode,
  useIsWorkspaceBulkSelected,
  useSidebarSelectionStore,
  useWorkspaceSelectionPress,
} from "@/sidebar-selection";
import { useLimitedSidebarGroup } from "@/components/sidebar/use-limited-sidebar-group";
import {
  SidebarWorkspaceRowFrame,
  SidebarWorkspaceRowContent,
  SidebarWorkspaceShortcutBadge,
  resolveTrailingActionVisibility,
  SidebarWorkspaceTrailingActionBase,
  SidebarWorkspaceTrailingActionOverlay,
  SidebarWorkspaceTrailingActionSlot,
} from "@/components/sidebar/sidebar-workspace-row-content";
import { useOpenKebabMenuVisibility } from "@/components/sidebar/use-open-kebab-menu-visibility";
import {
  SidebarFilterEmptyState,
  SidebarProjectEmptyState,
} from "@/components/sidebar/empty-states";
import { selectWorkspaceServiceSummary } from "@/components/sidebar/workspace-meta-row";
import {
  SidebarWorkspaceTrailingContent,
  useSidebarWorkspaceTrailing,
} from "@/components/sidebar/workspace-trailing";
import { PressHighlight } from "@/components/ui/press-highlight";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import type { ShortcutKey } from "@/utils/format-shortcut";
import { useShortcutKeys } from "@/keyboard";
import { useWorkspaceReadState } from "@/hooks/use-workspace-read-state";
import type { PrHint } from "@/git/use-pr-status-query";
import {
  buildSidebarProjectRowModel,
  listNewWorkspaceTargets,
  resolveNoProjectNewWorkspaceServerId,
  resolveSidebarProjectLocalPath,
  type SidebarProjectHostTarget,
  type SidebarProjectIconTarget,
  type SidebarNewWorkspaceBlockReason,
  type SidebarProjectTrailingAction,
} from "@/utils/sidebar-project-row-model";
import { placementFolder, placementRowLabel } from "@/projects/placement-label";
import { redirectIfArchivingActiveWorkspace } from "@/utils/sidebar-workspace-archive-redirect";
import { openExternalUrl } from "@/utils/open-external-url";
import { useWorkspaceArchive } from "@/workspace/use-workspace-archive";
import {
  isWeb as platformIsWeb,
  isNative as platformIsNative,
  getIsElectron,
} from "@/constants/platform";
import { getDesktopHost } from "@/desktop/host";
import { OpenInFileManagerMenuItem } from "@/workspace/open-in-file-manager/menu-item";
import { useLocalDaemonServerId } from "@/hooks/use-is-local-daemon";
import type { HostBadgeModel } from "@/hosts/appearance";
import { useHostBadges } from "@/hosts/use-host-badges";
import { useSidebarRowItems } from "@/components/sidebar/display-preferences/model";
import { PullRequestStateIcon } from "@/git/pull-request-state-icon";
import { useSidebarEntriesMap, type SidebarEntriesStore } from "@/components/sidebar/sidebar-model";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { bySizing, controlSizingForLayout, TOUCH_TARGET } from "@/components/ui/control-geometry";

const workspaceKeyExtractor = (workspace: SidebarWorkspacePlacement) => workspace.workspaceKey;

const projectViewKeyExtractor = (project: SidebarProjectEntry) => project.viewKey;

const WORKSPACE_STATUS_DOT_WIDTH = 14;
const ThemedExternalLink = withUnistyles(ExternalLink);
const ThemedLoadingSpinner = withUnistyles(LoadingSpinner);
const ThemedPlus = withUnistyles(Plus);
const ThemedTrash2 = withUnistyles(Trash2);
const ThemedSettings = withUnistyles(Settings);

const foregroundColorMapping = (theme: Theme) => ({
  color: theme.colors.foreground,
});
const foregroundMutedColorMapping = (theme: Theme) => ({
  color: theme.colors.foregroundMuted,
});

function isWorkspaceSelected(input: {
  selection: ActiveWorkspaceSelection | null;
  serverId: string | null;
  workspaceId: string;
  enabled: boolean;
}): boolean {
  return (
    input.enabled &&
    input.selection?.serverId === input.serverId &&
    input.selection.workspaceId === input.workspaceId
  );
}

function isProjectSelectedByRoute(input: {
  selection: ActiveWorkspaceSelection | null;
  project: SidebarProjectEntry;
  enabled: boolean;
}): boolean {
  return (
    input.enabled &&
    input.project.workspaces.some(
      (workspace) =>
        workspace.serverId === input.selection?.serverId &&
        workspace.workspaceId === input.selection.workspaceId,
    )
  );
}

function activeWorkspaceSelectionKey(selection: ActiveWorkspaceSelection | null): string {
  return selection ? `${selection.serverId}:${selection.workspaceId}` : "";
}

function selectionForSelectedWorkspace(
  selected: boolean,
  workspace: SidebarWorkspaceEntry,
): ActiveWorkspaceSelection | null {
  return selected ? { serverId: workspace.serverId, workspaceId: workspace.workspaceId } : null;
}

interface SidebarWorkspaceListProps {
  leading?: ReactNode;
  entriesStore?: SidebarEntriesStore;
  workspaceGroups: SidebarWorkspaceGroup[];
  /** What `useProjectIcons` is asked for, straight from the projection. See `SidebarProjection`. */
  projectIconTargets: SidebarProjectIconTarget[];
  pinnedGroups: PinnedSidebarGroups;
  /** Project mode's Favorites, Recent and project groups (`SidebarProjection.sections`). */
  sections: SidebarSections;
  projects: SidebarProjectEntry[];
  /** Workspaces that belong to no project, after filters, pinned ones included. */
  unownedWorkspaces: SidebarWorkspacePlacement[];
  hasProjectsBeforeFilter: boolean;
  /** Whether a project filter is actually being applied — the resolved list, not the stored one. */
  hasActiveProjectFilter: boolean;
  workspaceEntriesByKey?: ReadonlyMap<string, SidebarWorkspaceEntry>;
  collapsedProjectKeys: ReadonlySet<string>;
  onToggleProjectCollapsed: (aliases: readonly string[]) => void;
  shortcutIndexByWorkspaceKey: Map<string, number>;
  groupMode: SidebarGroupMode;
  isRefreshing?: boolean;
  onRefresh?: () => void;
  onWorkspacePress?: () => void;
  onAddProject?: () => void;
  onImportSession?: () => void;
  /** Gesture ref for coordinating with parent gestures (e.g., sidebar close) */
  parentGestureRef?: MutableRefObject<GestureType | undefined>;
  dragGestureHostActive?: boolean;
}

interface ProjectHeaderRowProps {
  project: SidebarProjectEntry;
  displayName: string;
  iconDataUri: string | null;
  /** A folded project's indicator (its latest workspace's); null while expanded. */
  foldedIndicator: FoldedHeaderIndicator | null;
  selected?: boolean;
  chevron: "expand" | "collapse" | null;
  onPress: () => void;
  worktreeTarget: SidebarProjectHostTarget | null;
  /** Why this project cannot take a new workspace: its + stays, disabled, with the reason. */
  newWorkspaceBlock?: SidebarNewWorkspaceBlockReason | null;
  onWorkspacePress?: () => void;
  onWorktreeCreated?: (workspaceId: string) => void;
  shortcutNumber?: number | null;
  showShortcutBadge?: boolean;
  drag: () => void;
  isDragging: boolean;
  isArchiving?: boolean;
  menuController: ReturnType<typeof useContextMenu> | null;
  onRemoveProject?: () => void;
  removeProjectStatus?: "idle" | "pending";
  dragHandleProps?: DraggableListDragHandleProps;
}

interface WorkspaceRowInnerProps {
  workspace: SidebarWorkspaceEntry;
  hostBadge?: HostBadgeModel | null;
  leadingProjectName?: string | null;
  leadingProjectIconDataUri?: string | null;
  selected: boolean;
  shortcutNumber: number | null;
  showShortcutBadge: boolean;
  onPress: () => void;
  drag?: () => void;
  isDragging: boolean;
  isArchiving: boolean;
  showArchiveIndicator: boolean;
  isCreating?: boolean;
  dragHandleProps?: DraggableListDragHandleProps;
  menuController: ReturnType<typeof useContextMenu> | null;
  archiveLabel?: string;
  archiveStatus?: "idle" | "pending" | "success";
  archivePendingLabel?: string;
  onSelectWorkspace?: () => void;
  onArchive?: () => void;
  onCopyBranchName?: () => void;
  onCopyPath?: () => void;
  onRename?: () => void;
  /** Present while the row is renamed in place: the row stops pressing, dragging and hovering. */
  titleEditor?: ReactNode;
  onMarkAsRead?: () => void;
  onMarkAsUnread?: () => void;
  archiveShortcutKeys?: ShortcutKey[][] | null;
  isPinned?: boolean;
  onTogglePin?: () => void;
  reserveIdleStatusIndicatorSpace?: boolean;
  /** From agents: a second line names the agent that made the workspace. */
  showOriginAgent?: boolean;
}

export function PrBadge({ hint, style }: { hint: PrHint; style?: StyleProp<ViewStyle> }) {
  const { t } = useTranslation();
  const [isHovered, setIsHovered] = useState(false);

  const handlePressIn = useCallback((event: GestureResponderEvent) => {
    event.stopPropagation();
  }, []);

  const handlePress = useCallback(
    (event: GestureResponderEvent) => {
      event.stopPropagation();
      void openExternalUrl(hint.url);
    },
    [hint.url],
  );

  const handleHoverIn = useCallback(() => setIsHovered(true), []);
  const handleHoverOut = useCallback(() => setIsHovered(false), []);

  // Callers that place the badge in a list of icon+text rows pass that row's layout in, so the
  // icon and text land on the same rails as their neighbors instead of on the badge's tighter
  // inline spacing.
  const pressableStyle = useCallback(
    ({ pressed }: PressableStateCallbackType) => [
      prBadgeStyles.badge,
      style,
      pressed && prBadgeStyles.badgePressed,
    ],
    [style],
  );

  const textStyle = isHovered
    ? [prBadgeStyles.text, prBadgeStyles.textHovered]
    : prBadgeStyles.text;
  const presentation = getForgePresentation(normalizeForge(hint.forge));

  return (
    <Pressable
      accessibilityRole="link"
      accessibilityLabel={t("workspace.git.pr.accessibility.pullRequest", {
        number: hint.number,
        context: presentation.changeRequestContext,
      })}
      hitSlop={4}
      onPressIn={handlePressIn}
      onPress={handlePress}
      onHoverIn={handleHoverIn}
      onHoverOut={handleHoverOut}
      style={pressableStyle}
    >
      {isHovered ? (
        <ThemedExternalLink size={12} uniProps={foregroundColorMapping} />
      ) : (
        <PullRequestStateIcon state={hint.state} size={12} />
      )}
      <Text style={textStyle} numberOfLines={1}>
        {hint.number}
      </Text>
    </Pressable>
  );
}

function getProjectWorkspaceRowStyle({
  isDragging,
  selected,
  isHovered,
}: {
  isDragging: boolean;
  selected: boolean;
  isHovered: boolean;
}) {
  return [
    styles.workspaceRow,
    isHovered && styles.workspaceRowHovered,
    selected && styles.sidebarRowSelected,
    isDragging && styles.workspaceRowDragging,
  ];
}

const prBadgeStyles = StyleSheet.create((theme) => ({
  badge: {
    flexDirection: "row",
    alignItems: "center",
    gap: 2,
  },
  badgePressed: {
    opacity: 0.82,
  },
  text: {
    fontSize: theme.fontSize.sm,
    fontWeight: theme.fontWeight.normal,
    lineHeight: 14,
    color: theme.colors.foregroundMuted,
  },
  textHovered: {
    color: theme.colors.foreground,
  },
}));

function ProjectRowTrailingActions({
  projectViewKey,
  displayName,
  worktreeTarget,
  newWorkspaceBlock,
  isHovered,
  isTouchSizing,
  chevron,
  onBeginWorkspaceSetup,
  workspaceTargets,
  onBeginWorkspaceSetupAt,
}: {
  projectViewKey: string;
  displayName: string;
  worktreeTarget: SidebarProjectHostTarget | null;
  newWorkspaceBlock: SidebarNewWorkspaceBlockReason | null;
  isHovered: boolean;
  isTouchSizing: boolean;
  chevron: "expand" | "collapse" | null;
  onBeginWorkspaceSetup: () => void;
  workspaceTargets: readonly SidebarProjectHostTarget[];
  onBeginWorkspaceSetupAt: (target: SidebarProjectHostTarget) => void;
}) {
  const revealsWithoutHover = useRevealsWithoutHover();
  const actionsVisible = isHovered || revealsWithoutHover;
  // FORK(multi-host-new-workspace): a host picker when the project lives on several hosts, and a
  // blocked button that says why a workspace cannot start. Upstream: none.
  const pickerVisible = workspaceTargets.length > 1;
  if (isTouchSizing && !pickerVisible && !worktreeTarget && !newWorkspaceBlock) {
    return null;
  }
  return (
    <View style={styles.projectTrailingActions}>
      {pickerVisible ? (
        <NewWorkspacePicker
          projectViewKey={projectViewKey}
          displayName={displayName}
          targets={workspaceTargets}
          onPick={onBeginWorkspaceSetupAt}
          visible={actionsVisible}
        />
      ) : null}
      {!pickerVisible && worktreeTarget ? (
        <NewWorktreeButton
          displayName={displayName}
          onPress={onBeginWorkspaceSetup}
          visible={actionsVisible}
          testID={`sidebar-project-new-worktree-${projectViewKey}`}
        />
      ) : null}
      {!pickerVisible && !worktreeTarget && newWorkspaceBlock ? (
        <BlockedNewWorkspaceButton
          reason={newWorkspaceBlock}
          visible={actionsVisible}
          testID={`sidebar-project-new-worktree-blocked-${projectViewKey}`}
        />
      ) : null}
      {/* Touch puts the fold chevron inline after the title; pointer keeps it on the right rail
          (and reserves its slot when hidden so '+' keeps its column). */}
      {!isTouchSizing ? (
        <SidebarGroupChevron collapsed={chevron === "expand"} hidden={chevron === null} />
      ) : null}
    </View>
  );
}

const trash2LeadingIcon = <ThemedTrash2 size={14} uniProps={foregroundMutedColorMapping} />;
const settingsLeadingIcon = <ThemedSettings size={14} uniProps={foregroundMutedColorMapping} />;
const openInNewWindowLeadingIcon = (
  <ThemedExternalLink size={14} uniProps={foregroundMutedColorMapping} />
);

function ProjectMenuItems({
  projectViewKey,
  settingsTarget,
  projectPath,
  onRemoveProject,
  removeProjectStatus,
}: {
  projectViewKey: string;
  settingsTarget: { serverId: string; projectId: string } | null;
  projectPath: string;
  onRemoveProject: () => void;
  removeProjectStatus: "idle" | "pending" | "success";
}) {
  const { t } = useTranslation();
  const toast = useToast();
  const localDaemonServerId = useLocalDaemonServerId();
  const handleOpenProjectSettings = useCallback(() => {
    if (!settingsTarget) return;
    router.navigate(buildProjectSettingsRoute(settingsTarget.serverId, settingsTarget.projectId));
  }, [settingsTarget]);
  const canOpenInNewWindow = getIsElectron() && projectPath.trim().length > 0;
  const handleOpenInNewWindow = useCallback(() => {
    const trimmedPath = projectPath.trim();
    if (trimmedPath.length === 0) return;
    void getDesktopHost()
      ?.window?.openNew?.({ pendingOpenProjectPath: trimmedPath })
      ?.catch((error) => {
        console.warn("[sidebar] openNew failed", error);
        toast.error(t("sidebar.project.actions.openNewWindowFailed"));
      });
  }, [projectPath, t, toast]);

  return (
    <>
      {settingsTarget ? (
        <ContextMenuItem
          testID={`sidebar-project-menu-open-settings-${projectViewKey}`}
          leading={settingsLeadingIcon}
          onSelect={handleOpenProjectSettings}
        >
          {t("sidebar.project.actions.openSettings")}
        </ContextMenuItem>
      ) : null}
      {canOpenInNewWindow ? (
        <ContextMenuItem
          testID={`sidebar-project-menu-open-new-window-${projectViewKey}`}
          leading={openInNewWindowLeadingIcon}
          onSelect={handleOpenInNewWindow}
        >
          {t("sidebar.project.actions.openNewWindow")}
        </ContextMenuItem>
      ) : null}
      <OpenInFileManagerMenuItem
        serverId={localDaemonServerId}
        surface="context"
        path={projectPath}
        testID={`sidebar-project-menu-open-folder-${projectViewKey}`}
      />
      <ContextMenuItem
        testID={`sidebar-project-menu-remove-${projectViewKey}`}
        leading={trash2LeadingIcon}
        status={removeProjectStatus}
        pendingLabel={t("sidebar.project.actions.removing")}
        onSelect={onRemoveProject}
      >
        {t("sidebar.project.actions.remove")}
      </ContextMenuItem>
    </>
  );
}

function WorkspaceRowRightGroup({
  workspace,
  backdrop,
  isHovered,
  isTouchPlatform,
  isCreating,
  showArchiveIndicator,
  isSelectionMode,
  showShortcutBadge,
  shortcutNumber,
  archiveLabel,
  archiveStatus,
  archivePendingLabel,
  archiveShortcutKeys,
  onSelectWorkspace,
  onArchive,
  onMarkAsRead,
  onMarkAsUnread,
  onCopyBranchName,
  onCopyPath,
  onRename,
  isPinned,
  onTogglePin,
}: {
  workspace: SidebarWorkspaceEntry;
  backdrop: SidebarSurfaceBackdrop;
  isHovered: boolean;
  isTouchPlatform: boolean;
  isCreating: boolean;
  showArchiveIndicator: boolean;
  isSelectionMode: boolean;
  showShortcutBadge: boolean;
  shortcutNumber: number | null;
  archiveLabel?: string;
  archiveStatus?: "idle" | "pending" | "success";
  archivePendingLabel?: string;
  archiveShortcutKeys?: ShortcutKey[][] | null;
  onSelectWorkspace?: () => void;
  onArchive?: () => void;
  onMarkAsRead?: () => void;
  onMarkAsUnread?: () => void;
  onCopyBranchName?: () => void;
  onCopyPath?: () => void;
  onRename?: () => void;
  isPinned?: boolean;
  onTogglePin?: () => void;
}) {
  const workspacePath = workspace.workspaceDirectory ?? workspace.projectRootPath;
  const { t } = useTranslation();
  const trailing = useSidebarWorkspaceTrailing();
  const showShortcut = showShortcutBadge && shortcutNumber !== null;
  const {
    trailingPresentation,
    showKebab: showKebabInSlot,
    showArchiveButton,
    showArchivingSpinner,
    showScrim,
    renderSlot,
    reserveSlotWidth,
  } = resolveTrailingActionVisibility({
    workspace,
    trailing,
    hasArchiveAction: Boolean(onArchive),
    isHovered,
    isTouchPlatform,
    showShortcut,
    isSelectionMode,
    showArchiveIndicator,
  });
  const kebab = useOpenKebabMenuVisibility(showKebabInSlot);
  // The hover actions overlay the title from the right; the star joins them so they never cover it.
  const starInActions = showArchiveButton;

  return (
    <>
      {isCreating ? (
        <Text style={styles.workspaceCreatingText}>{t("sidebar.workspace.status.creating")}</Text>
      ) : null}
      <SidebarWorkspaceFavoriteButton
        workspaceKey={workspace.workspaceKey}
        serverId={workspace.serverId}
        workspaceId={workspace.workspaceId}
        hovered={isHovered}
        concealed={starInActions}
      />
      {renderSlot ? (
        <SidebarWorkspaceTrailingActionSlot reserveWidth={reserveSlotWidth}>
          <SidebarWorkspaceTrailingActionBase presentation={trailingPresentation}>
            <SidebarWorkspaceTrailingContent
              workspace={workspace}
              trailing={trailing}
              backdrop={backdrop}
            />
          </SidebarWorkspaceTrailingActionBase>
          <SidebarWorkspaceTrailingActionOverlay
            visible={kebab.showKebab}
            scrimBackdrop={showScrim ? backdrop : undefined}
            workspaceKey={workspace.workspaceKey}
            onArchiveButtonPress={showArchiveButton ? onArchive : undefined}
            showFavoriteButton={starInActions}
            serverId={workspace.serverId}
            workspaceId={workspace.workspaceId}
            showArchiveIndicator={showArchivingSpinner}
          >
            {onArchive ? (
              <SidebarWorkspaceMenu
                {...kebab.menuProps}
                workspaceKey={workspace.workspaceKey}
                serverId={workspace.serverId}
                workspaceId={workspace.workspaceId}
                workspaceLabels={workspace.labels}
                onCopyPath={onCopyPath}
                onCopyBranchName={onCopyBranchName}
                onRename={onRename}
                onMarkAsRead={onMarkAsRead}
                onMarkAsUnread={onMarkAsUnread}
                onSelectWorkspace={onSelectWorkspace}
                onArchive={onArchive}
                archiveLabel={archiveLabel}
                archiveStatus={archiveStatus}
                archivePendingLabel={archivePendingLabel}
                archiveShortcutKeys={archiveShortcutKeys}
                isPinned={isPinned}
                onTogglePin={onTogglePin}
                openInFileManagerPath={workspacePath}
              />
            ) : null}
          </SidebarWorkspaceTrailingActionOverlay>
        </SidebarWorkspaceTrailingActionSlot>
      ) : null}
    </>
  );
}

function WorkspaceTargetItem({
  target,
  label,
  onPick,
}: {
  target: SidebarProjectHostTarget;
  label: string;
  onPick: (target: SidebarProjectHostTarget) => void;
}) {
  const handleSelect = useCallback(() => onPick(target), [onPick, target]);
  return (
    <DropdownMenuItem
      testID={`sidebar-project-new-workspace-target-${target.serverId}`}
      onSelect={handleSelect}
    >
      {label}
    </DropdownMenuItem>
  );
}

/** The host placements of a project that can take a new workspace, the active host's first. */
function useWorkspaceTargets(
  project: SidebarProjectEntry,
  activeTarget: SidebarProjectHostTarget | null,
): readonly SidebarProjectHostTarget[] {
  const hosts = useHosts();
  const serverIds = useMemo(() => hosts.map((host) => host.serverId), [hosts]);
  const supportsMultiplicity = useHostFeatureMap(serverIds, "workspaceMultiplicity");
  const preferredServerId = activeTarget?.serverId;
  return useMemo(
    () => listNewWorkspaceTargets(project, supportsMultiplicity, preferredServerId),
    [project, supportsMultiplicity, preferredServerId],
  );
}

/** The + of a group with several placements: the host and checkout to create the workspace in. */
function NewWorkspacePicker({
  projectViewKey,
  displayName,
  targets,
  onPick,
  visible,
}: {
  projectViewKey: string;
  displayName: string;
  targets: readonly SidebarProjectHostTarget[];
  onPick: (target: SidebarProjectHostTarget) => void;
  visible: boolean;
}) {
  const { t } = useTranslation();
  const hosts = useHosts();
  const hostLabelByServerId = useMemo(
    () => new Map(hosts.map((host) => [host.serverId, host.label])),
    [hosts],
  );
  const pressableStyle = useCallback(
    ({ hovered, pressed }: PressableStateCallbackType & { hovered?: boolean }) => [
      styles.projectIconActionButton,
      !visible && styles.projectIconActionButtonHidden,
      (Boolean(hovered) || pressed) && styles.projectIconActionButtonHovered,
    ],
    [visible],
  );
  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        style={pressableStyle}
        accessibilityRole={platformIsWeb ? undefined : "button"}
        accessibilityLabel={t("sidebar.workspace.actions.createWorkspaceFor", {
          projectName: displayName,
        })}
        testID={`sidebar-project-new-worktree-${projectViewKey}`}
      >
        <ThemedPlus size={15} uniProps={foregroundMutedColorMapping} />
      </DropdownMenuTrigger>
      <DropdownMenuContent
        align="end"
        width={260}
        sheetTitle={t("sidebar.workspace.actions.newWorkspace")}
      >
        {targets.map((target) => (
          <WorkspaceTargetItem
            key={`${target.serverId}:${target.projectId}`}
            target={target}
            label={placementRowLabel({
              serverName: hostLabelByServerId.get(target.serverId) ?? target.serverId,
              folder: placementFolder(target.iconWorkingDir),
            })}
            onPick={onPick}
          />
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/** The + of a project that cannot take a workspace: dimmed, its reason on hover and on press. */
function BlockedNewWorkspaceButton({
  reason,
  visible,
  testID,
}: {
  reason: SidebarNewWorkspaceBlockReason;
  visible: boolean;
  testID: string;
}) {
  const { t } = useTranslation();
  const toast = useToast();
  const reasonText = t(NEW_WORKSPACE_BLOCK_KEYS[reason]);
  // Touch screens cannot hover, so the press shows the same reason.
  const handlePress = useCallback(
    (event: GestureResponderEvent) => {
      event.stopPropagation();
      toast.show(reasonText);
    },
    [reasonText, toast],
  );
  return (
    <View style={styles.projectTrailingControlSlot} pointerEvents={visible ? "auto" : "none"}>
      <Tooltip delayDuration={0} enabledOnDesktop enabledOnMobile={false}>
        <TooltipTrigger asChild disabled={!visible}>
          <Pressable
            style={[
              styles.projectIconActionButton,
              styles.projectIconActionButtonDisabled,
              !visible && styles.projectIconActionButtonHidden,
            ]}
            onPress={handlePress}
            accessibilityRole={platformIsWeb ? undefined : "button"}
            accessibilityState={DISABLED_ACCESSIBILITY_STATE}
            accessibilityLabel={reasonText}
            testID={testID}
          >
            <ThemedPlus size={15} uniProps={foregroundMutedColorMapping} />
          </Pressable>
        </TooltipTrigger>
        <TooltipContent side="bottom" align="center" offset={8}>
          <Text style={styles.projectActionTooltipText}>{reasonText}</Text>
        </TooltipContent>
      </Tooltip>
    </View>
  );
}

const DISABLED_ACCESSIBILITY_STATE = { disabled: true } as const;

const NEW_WORKSPACE_BLOCK_KEYS = {
  needs_jj: "rustV2.workspaceList.newWorkspaceNeedsJj",
} as const satisfies Record<SidebarNewWorkspaceBlockReason, string>;

/** The block reason on a trailing action, for the header that shows it. */
function newWorkspaceBlockOf(
  action: SidebarProjectTrailingAction,
): SidebarNewWorkspaceBlockReason | null {
  return action.kind === "new_workspace_blocked" ? action.reason : null;
}

function NewWorktreeButton({
  displayName,
  onPress,
  visible,
  loading = false,
  testID,
}: {
  displayName: string;
  onPress: () => void;
  visible: boolean;
  loading?: boolean;
  testID: string;
}) {
  const { t } = useTranslation();

  const pressableStyle = useCallback(
    () => [styles.projectIconActionButton, !visible && styles.projectIconActionButtonHidden],
    [visible],
  );

  const handlePress = useCallback(
    (event: GestureResponderEvent) => {
      event.stopPropagation();
      onPress();
    },
    [onPress],
  );

  return (
    <View style={styles.projectTrailingControlSlot} pointerEvents={visible ? "auto" : "none"}>
      <Tooltip delayDuration={0} enabledOnDesktop enabledOnMobile={false}>
        <TooltipTrigger asChild disabled={!visible}>
          <Pressable
            style={pressableStyle}
            onPress={handlePress}
            disabled={loading}
            accessibilityRole={platformIsWeb ? undefined : "button"}
            accessibilityLabel={t("sidebar.workspace.actions.createWorkspaceFor", {
              projectName: displayName,
            })}
            testID={testID}
          >
            {({ hovered, pressed }) => (
              <View
                style={[
                  styles.projectIconActionVisual,
                  (Boolean(hovered) || pressed) &&
                    !loading &&
                    styles.projectIconActionButtonHovered,
                ]}
              >
                {loading ? (
                  <ThemedLoadingSpinner size={14} uniProps={foregroundMutedColorMapping} />
                ) : (
                  <ThemedPlus
                    size={15}
                    uniProps={
                      hovered || pressed ? foregroundColorMapping : foregroundMutedColorMapping
                    }
                  />
                )}
              </View>
            )}
          </Pressable>
        </TooltipTrigger>
        <TooltipContent side="bottom" align="center" offset={8}>
          <View style={styles.projectActionTooltipRow}>
            <Text style={styles.projectActionTooltipText}>
              {t("sidebar.workspace.actions.newWorkspace")}
            </Text>
          </View>
        </TooltipContent>
      </Tooltip>
    </View>
  );
}

function NewWorkspaceGhostRow({
  project,
  displayName,
  worktreeTarget,
  onWorkspacePress,
}: {
  project: SidebarProjectEntry;
  displayName: string;
  worktreeTarget: SidebarProjectHostTarget;
  onWorkspacePress?: () => void;
}) {
  const { t } = useTranslation();
  const handlePress = useCallback(() => {
    onWorkspacePress?.();
    router.navigate(
      buildNewWorkspaceRoute({
        serverId: worktreeTarget.serverId,
        sourceDirectory: worktreeTarget.iconWorkingDir,
        displayName,
        projectId: worktreeTarget.projectId,
      }) as Href,
    );
  }, [displayName, onWorkspacePress, worktreeTarget]);
  return (
    <SidebarGroupLink
      label={t("sidebar.workspace.actions.newWorkspace")}
      icon={Plus}
      accessibilityLabel={t("sidebar.workspace.actions.createWorkspaceFor", {
        projectName: displayName,
      })}
      onPress={handlePress}
      testID={`sidebar-project-new-workspace-row-${project.viewKey}`}
    />
  );
}

/** A folded project's idle dot in its Show more header; nothing for any other indicator. */
function FoldedHeaderIdleDot({
  indicator,
  projectViewKey,
}: {
  indicator: FoldedHeaderIndicator | null;
  projectViewKey: string;
}) {
  if (indicator?.kind === "host") {
    return (
      <SidebarFoldedHostDot
        status={indicator.status}
        testID={`sidebar-project-host-${projectViewKey}`}
      />
    );
  }
  // No activity and no status: nothing, not a grey dot.
  if (indicator?.kind !== "idle" || indicator.activityAt === null) return null;
  return (
    <SidebarFoldedIdleDot
      activityAt={indicator.activityAt}
      testID={`sidebar-project-idle-${projectViewKey}`}
    />
  );
}

/**
 * A folded header's active status (running, needs input, ...) as a dot in the header's right slot,
 * the same slot as the idle and host dots. Workspace rows keep their status on the left.
 */
function FoldedHeaderBadgeDot({
  bucket,
  projectViewKey,
}: {
  bucket: Exclude<SidebarStateBucket, "done">;
  projectViewKey: string;
}) {
  return (
    <View
      style={styles.headerStatusSlot}
      testID={`sidebar-project-badge-${projectViewKey}`}
      accessibilityLabel={bucket}
      accessible
    >
      <View style={styles.headerBadgeDot(bucket)} />
    </View>
  );
}

/** Every header indicator, in the right-hand slot; nothing when the header has no status. */
function FoldedHeaderStatus({
  indicator,
  projectViewKey,
}: {
  indicator: FoldedHeaderIndicator | null;
  projectViewKey: string;
}) {
  if (indicator?.kind === "badge") {
    return <FoldedHeaderBadgeDot bucket={indicator.bucket} projectViewKey={projectViewKey} />;
  }
  return <FoldedHeaderIdleDot indicator={indicator} projectViewKey={projectViewKey} />;
}

function ProjectHeaderRow({
  project,
  displayName,
  iconDataUri,
  foldedIndicator,
  selected = false,
  chevron,
  onPress,
  worktreeTarget,
  newWorkspaceBlock = null,
  onWorkspacePress,
  onWorktreeCreated: _onWorktreeCreated,
  shortcutNumber = null,
  showShortcutBadge = false,
  drag,
  isDragging,
  isArchiving = false,
  menuController,
  onRemoveProject,
  removeProjectStatus = "idle",
  dragHandleProps,
}: ProjectHeaderRowProps) {
  const [isHovered, setIsHovered] = useState(false);
  const [isHighlighted, setIsHighlighted] = useState(false);
  const [contextMenuOpen, setContextMenuOpen] = useState(false);
  const localDaemonServerId = useLocalDaemonServerId();
  const projectPath = resolveSidebarProjectLocalPath(project, localDaemonServerId);
  const settingsTarget = project.hosts[0] ?? null;
  const beginWorkspaceSetupAt = useCallback(
    (target: SidebarProjectHostTarget) => {
      onWorkspacePress?.();
      router.navigate(
        buildNewWorkspaceRoute({
          serverId: target.serverId,
          sourceDirectory: target.iconWorkingDir,
          displayName,
          projectId: target.projectId,
        }) as Href,
      );
    },
    [displayName, onWorkspacePress],
  );
  const isTouchSizing = controlSizingForLayout(useIsCompactFormFactor()) === "touch";
  const handleBeginWorkspaceSetup = useCallback(() => {
    if (!worktreeTarget) {
      return;
    }
    beginWorkspaceSetupAt(worktreeTarget);
  }, [beginWorkspaceSetupAt, worktreeTarget]);
  const workspaceTargets = useWorkspaceTargets(project, worktreeTarget);
  const interaction = useLongPressDragInteraction({
    drag,
    menuController,
  });
  const {
    role: _dragRole,
    tabIndex: _dragTabIndex,
    "aria-roledescription": _dragRoleDescription,
    ...dragAttributes
  } = dragHandleProps?.attributes ?? {};

  const handlePress = useCallback(() => {
    if (interaction.didLongPressRef.current) {
      interaction.didLongPressRef.current = false;
      return;
    }
    onPress();
  }, [interaction.didLongPressRef, onPress]);

  const handlePointerEnter = useCallback(() => {
    if (!contextMenuOpen) setIsHovered(true);
  }, [contextMenuOpen]);
  const handlePointerLeave = useCallback(() => setIsHovered(false), []);
  const handleContextMenuOpenChange = useCallback((open: boolean) => {
    setContextMenuOpen(open);
    if (open) setIsHovered(false);
  }, []);

  const projectRowStyle = useMemo(
    () => [
      sidebarGroupStyles.header,
      styles.projectRow,
      isDragging && styles.projectRowDragging,
      selected && styles.sidebarRowSelected,
      isHovered && sidebarGroupStyles.headerHovered,
    ],
    [isDragging, selected, isHovered],
  );

  // A project that opens its only workspace has no fold to report.
  const expanded = chevron === null ? undefined : chevron === "collapse";
  const rowChildren = (
    <>
      <View style={styles.projectRowLeft}>
        <ProjectLeadingVisual
          displayName={displayName}
          iconDataUri={iconDataUri}
          statusBucket={null}
          projectViewKey={project.viewKey}
          backdrop={getSidebarRowBackdrop({ isDragging, isHighlighted, selected, isHovered })}
          isArchiving={isArchiving}
        />

        <View style={styles.projectTitleGroup}>
          <Text style={sidebarGroupStyles.name} numberOfLines={1}>
            {displayName}
          </Text>
          {isTouchSizing && chevron !== null ? (
            <SidebarInlineChevron
              collapsed={chevron === "expand"}
              testID={`sidebar-project-chevron-${project.viewKey}`}
            />
          ) : null}
        </View>
      </View>
      <FoldedHeaderStatus indicator={foldedIndicator} projectViewKey={project.viewKey} />
      <ProjectRowTrailingActions
        projectViewKey={project.viewKey}
        displayName={displayName}
        worktreeTarget={worktreeTarget}
        newWorkspaceBlock={newWorkspaceBlock}
        isHovered={isHovered}
        isTouchSizing={isTouchSizing}
        chevron={chevron}
        onBeginWorkspaceSetup={handleBeginWorkspaceSetup}
        workspaceTargets={workspaceTargets}
        onBeginWorkspaceSetupAt={beginWorkspaceSetupAt}
      />
      {showShortcutBadge && shortcutNumber !== null ? (
        <View style={styles.projectShortcutBadgeOverlay} pointerEvents="none">
          <SidebarWorkspaceShortcutBadge number={shortcutNumber} />
        </View>
      ) : null}
    </>
  );

  if (!onRemoveProject) {
    return (
      <View
        {...dragAttributes}
        {...dragHandleProps?.listeners}
        ref={dragHandleProps?.setActivatorNodeRef as unknown as Ref<View>}
        onPointerEnter={handlePointerEnter}
        onPointerLeave={handlePointerLeave}
      >
        <PressHighlight
          accessibilityRole="button"
          aria-expanded={expanded}
          style={projectRowStyle}
          highlightStyle={sidebarGroupStyles.headerPressed}
          onHighlightChange={setIsHighlighted}
          onPressIn={interaction.handlePressIn}
          onTouchMove={interaction.handleTouchMove}
          onPressOut={interaction.handlePressOut}
          onPress={handlePress}
          testID={`sidebar-project-row-${project.viewKey}`}
        >
          {rowChildren}
        </PressHighlight>
      </View>
    );
  }

  return (
    <ContextMenu open={contextMenuOpen} onOpenChange={handleContextMenuOpenChange}>
      <View
        {...dragAttributes}
        {...dragHandleProps?.listeners}
        ref={dragHandleProps?.setActivatorNodeRef as unknown as Ref<View>}
        onPointerEnter={handlePointerEnter}
        onPointerLeave={handlePointerLeave}
      >
        <ContextMenuTrigger
          enabledOnMobile={false}
          accessibilityRole="button"
          aria-expanded={expanded}
          style={projectRowStyle}
          highlightStyle={sidebarGroupStyles.headerPressed}
          onHighlightChange={setIsHighlighted}
          onPressIn={interaction.handlePressIn}
          onTouchMove={interaction.handleTouchMove}
          onPressOut={interaction.handlePressOut}
          onPress={handlePress}
          testID={`sidebar-project-row-${project.viewKey}`}
        >
          {rowChildren}
        </ContextMenuTrigger>
      </View>
      <ContextMenuContent
        align="start"
        width={220}
        testID={`sidebar-project-context-menu-${project.viewKey}`}
      >
        <ProjectMenuItems
          projectViewKey={project.viewKey}
          settingsTarget={settingsTarget}
          projectPath={projectPath}
          onRemoveProject={onRemoveProject}
          removeProjectStatus={removeProjectStatus}
        />
      </ContextMenuContent>
    </ContextMenu>
  );
}

function WorkspaceRowInner({
  workspace,
  hostBadge,
  leadingProjectName,
  leadingProjectIconDataUri,
  selected,
  shortcutNumber,
  showShortcutBadge,
  onPress,
  drag,
  isDragging,
  isArchiving,
  showArchiveIndicator,
  isCreating = false,
  dragHandleProps,
  menuController,
  archiveLabel,
  archiveStatus = "idle",
  archivePendingLabel,
  onSelectWorkspace,
  onArchive,
  onCopyBranchName,
  onCopyPath,
  onRename,
  titleEditor = null,
  onMarkAsRead,
  onMarkAsUnread,
  archiveShortcutKeys,
  isPinned,
  onTogglePin,
  reserveIdleStatusIndicatorSpace = true,
  showOriginAgent = false,
}: WorkspaceRowInnerProps) {
  const [isHighlighted, setIsHighlighted] = useState(false);
  const isSelectionMode = useIsSidebarSelectionMode();
  const isBulkSelected = useIsWorkspaceBulkSelected(workspace.workspaceKey);
  const isTouchPlatform = useRevealsWithoutHover();
  // Service status is row metadata, not a hover control: it follows the layout, not the pointer.
  const isCompact = useIsCompactFormFactor();
  const showsServiceStatus = showsSidebarServiceStatus && !isCompact;
  const interaction = useLongPressDragInteraction({
    drag,
    menuController,
  });
  const {
    role: _dragRole,
    tabIndex: _dragTabIndex,
    "aria-roledescription": _dragRoleDescription,
    ...dragAttributes
  } = dragHandleProps?.attributes ?? {};

  const {
    onPress: handleNavigatePress,
    onPressIn: handleNavigatePressIn,
    delayPressIn,
    feedback,
  } = useWorkspaceRowPress({
    didLongPressRef: interaction.didLongPressRef,
    onPress,
    selected,
  });

  const { onPress: handleRowPress, onPressIn: handleRowPressIn } = useWorkspaceSelectionPress({
    workspaceKey: workspace.workspaceKey,
    onNavigate: handleNavigatePress,
    onNavigatePressIn: handleNavigatePressIn,
    onPressIn: interaction.handlePressIn,
  });

  const rowSelected = isSelectionMode ? isBulkSelected : selected;
  const accessibilityState = useMemo(
    () => (isSelectionMode ? { checked: isBulkSelected } : { selected }),
    [isSelectionMode, isBulkSelected, selected],
  );
  const isEditingTitle = titleEditor !== null;
  const disableDrag = isEditingTitle || isSelectionMode;

  return (
    <SidebarWorkspaceRowFrame
      workspace={workspace}
      isDragging={isDragging}
      isEditingTitle={isEditingTitle}
      isSelectionMode={isSelectionMode}
      showArchiveIndicator={showArchiveIndicator}
    >
      {({ isHovered, contextMenuOpen, onContextMenuOpenChange, hoverHandlers }) => {
        const serviceSummary = showsServiceStatus
          ? selectWorkspaceServiceSummary(workspace.scripts)
          : null;
        const workspaceRowStyle = getProjectWorkspaceRowStyle({
          isDragging,
          selected: rowSelected,
          isHovered,
        });
        const backdrop = getSidebarRowBackdrop({
          isDragging,
          isHighlighted,
          selected: rowSelected,
          isHovered,
        });
        return (
          <View
            {...dragAttributes}
            {...(disableDrag ? null : dragHandleProps?.listeners)}
            ref={dragHandleProps?.setActivatorNodeRef as unknown as Ref<View>}
            style={styles.workspaceRowContainer}
            {...hoverHandlers}
          >
            <SidebarWorkspaceContextMenu
              contextMenuOpen={contextMenuOpen}
              onContextMenuOpenChange={onContextMenuOpenChange}
              workspace={workspace}
              leadingProjectName={leadingProjectName}
              hostBadgeLabel={hostBadge?.label}
              workspaceKey={workspace.workspaceKey}
              onCopyPath={onCopyPath}
              onCopyBranchName={onCopyBranchName}
              onRename={onRename}
              onMarkAsRead={onMarkAsRead}
              onMarkAsUnread={onMarkAsUnread}
              onSelectWorkspace={onSelectWorkspace}
              onArchive={onArchive}
              archiveLabel={archiveLabel}
              archiveStatus={archiveStatus}
              archivePendingLabel={archivePendingLabel}
              archiveShortcutKeys={archiveShortcutKeys}
              isPinned={isPinned}
              onTogglePin={onTogglePin}
              openInFileManagerPath={workspace.workspaceDirectory}
              disabled={isArchiving}
              enabled={!isEditingTitle && !isSelectionMode}
              aria-selected={isSelectionMode ? undefined : selected}
              aria-checked={isSelectionMode ? isBulkSelected : undefined}
              accessibilityRole={isSelectionMode ? "checkbox" : "button"}
              accessibilityState={accessibilityState}
              style={workspaceRowStyle}
              highlightStyle={isEditingTitle ? undefined : styles.workspaceRowPressed}
              onHighlightChange={setIsHighlighted}
              delayPressIn={delayPressIn}
              onPressIn={isEditingTitle ? undefined : handleRowPressIn}
              onTouchMove={disableDrag ? undefined : interaction.handleTouchMove}
              onPressOut={disableDrag ? undefined : interaction.handlePressOut}
              onPress={isEditingTitle ? undefined : handleRowPress}
              testID={`sidebar-workspace-row-${workspace.workspaceKey}`}
            >
              <SidebarWorkspaceRowContent
                workspace={workspace}
                hostBadge={hostBadge}
                leadingProjectName={leadingProjectName}
                leadingProjectIconDataUri={leadingProjectIconDataUri}
                serviceSummary={serviceSummary}
                backdrop={backdrop}
                isHovered={isHovered}
                isLoading={isCreating}
                isCreating={isCreating}
                showArchiveIndicator={showArchiveIndicator}
                isSelectionMode={isSelectionMode}
                isBulkSelected={isBulkSelected}
                shortcutNumber={shortcutNumber}
                showShortcutBadge={showShortcutBadge}
                reserveIdleStatusIndicatorSpace={reserveIdleStatusIndicatorSpace}
                titleEditor={titleEditor}
                originAgentId={showOriginAgent ? originAgentId(workspace.origin) : null}
              >
                <WorkspaceRowRightGroup
                  workspace={workspace}
                  backdrop={backdrop}
                  isHovered={isHovered}
                  isTouchPlatform={isTouchPlatform}
                  isCreating={isCreating}
                  showArchiveIndicator={showArchiveIndicator}
                  isSelectionMode={isSelectionMode}
                  showShortcutBadge={showShortcutBadge}
                  shortcutNumber={shortcutNumber}
                  archiveLabel={archiveLabel}
                  archiveStatus={archiveStatus}
                  archivePendingLabel={archivePendingLabel}
                  archiveShortcutKeys={archiveShortcutKeys}
                  onSelectWorkspace={onSelectWorkspace}
                  onArchive={onArchive}
                  onCopyBranchName={onCopyBranchName}
                  onCopyPath={onCopyPath}
                  onRename={onRename}
                  onMarkAsRead={onMarkAsRead}
                  onMarkAsUnread={onMarkAsUnread}
                  isPinned={isPinned}
                  onTogglePin={onTogglePin}
                />
              </SidebarWorkspaceRowContent>
              {feedback}
            </SidebarWorkspaceContextMenu>
          </View>
        );
      }}
    </SidebarWorkspaceRowFrame>
  );
}

function WorkspaceRowWithMenu({
  workspace,
  hostBadge,
  leadingProjectName,
  leadingProjectIconDataUri,
  selected,
  shortcutNumber,
  showShortcutBadge,
  onPress,
  drag,
  isDragging,
  dragHandleProps,
  canPin,
  onToggleWorkspacePin,
  reserveIdleStatusIndicatorSpace = true,
  isCreating = false,
  showOriginAgent = false,
}: {
  workspace: SidebarWorkspaceEntry;
  hostBadge?: HostBadgeModel | null;
  leadingProjectName?: string | null;
  leadingProjectIconDataUri?: string | null;
  selected: boolean;
  shortcutNumber: number | null;
  showShortcutBadge: boolean;
  onPress: () => void;
  drag?: () => void;
  isDragging: boolean;
  dragHandleProps?: DraggableListDragHandleProps;
  canPin: boolean;
  onToggleWorkspacePin: ToggleSidebarWorkspacePin;
  reserveIdleStatusIndicatorSpace?: boolean;
  isCreating?: boolean;
  showOriginAgent?: boolean;
}) {
  const { t } = useTranslation();
  const toast = useToast();
  const [isHidingWorkspace, setIsHidingWorkspace] = useState(false);
  const rename = useSidebarWorkspaceRename(workspace);
  const redirectAfterArchive = useCallback(() => {
    redirectIfArchivingActiveWorkspace({
      serverId: workspace.serverId,
      workspaceId: workspace.workspaceId,
      activeWorkspaceSelection: selectionForSelectedWorkspace(selected, workspace),
    });
  }, [selected, workspace]);

  const archiveController = useWorkspaceArchive({
    serverId: workspace.serverId,
    workspaceId: workspace.workspaceId,
    workspaceKind: workspace.workspaceKind,
    workspaceDirectory: workspace.workspaceDirectory,
    name: workspace.name,
    diffStat: workspace.diffStat,
    onArchiveStarted: redirectAfterArchive,
    onSetHiding: setIsHidingWorkspace,
  });
  const isArchiving =
    workspace.archivingAt !== null || isHidingWorkspace || archiveController.isConfirming;
  const showArchiveIndicator =
    workspace.archivingAt !== null || archiveController.isShowingArchiveIndicator;

  const handleArchive = useCallback(() => {
    if (isArchiving) {
      return;
    }
    archiveController.archive();
  }, [archiveController, isArchiving]);

  const handleSelectWorkspace = useCallback(() => {
    useSidebarSelectionStore.getState().enter(workspace.workspaceKey);
  }, [workspace.workspaceKey]);

  const clipboard = useWorkspaceClipboardActions();
  const handleCopyPath = useCallback(() => {
    clipboard.copyPath(workspace);
  }, [clipboard, workspace]);

  const handleCopyBranchName = useCallback(() => {
    clipboard.copyBranchName(workspace);
  }, [clipboard, workspace]);

  const isPinned = workspace.pinnedAt != null;
  const handleTogglePin = useCallback(() => {
    onToggleWorkspacePin(workspace);
  }, [onToggleWorkspacePin, workspace]);
  const onTogglePin = canPin ? handleTogglePin : undefined;

  const archiveShortcutKeys = useShortcutKeys("paseo/workspace.archive");
  const { hasClearableAttention, canMarkUnread, clearAttention, markUnread } =
    useWorkspaceReadState({
      serverId: workspace.serverId,
      workspaceId: workspace.workspaceId,
      statusBucket: workspace.statusBucket,
    });
  const handleMarkAsRead = useCallback(() => {
    void clearAttention().catch((error) => {
      toast.error(error instanceof Error ? error.message : "Failed to mark workspace as read");
    });
  }, [clearAttention, toast]);
  const handleMarkAsUnread = useCallback(() => {
    void markUnread().catch((error) => {
      toast.error(error instanceof Error ? error.message : "Failed to mark workspace as unread");
    });
  }, [markUnread, toast]);

  return (
    <>
      <WorkspaceRowInner
        workspace={workspace}
        hostBadge={hostBadge}
        leadingProjectName={leadingProjectName}
        leadingProjectIconDataUri={leadingProjectIconDataUri}
        selected={selected}
        shortcutNumber={shortcutNumber}
        showShortcutBadge={showShortcutBadge}
        onPress={onPress}
        drag={drag}
        isDragging={isDragging}
        isArchiving={isArchiving}
        showArchiveIndicator={showArchiveIndicator}
        isCreating={isCreating}
        dragHandleProps={dragHandleProps}
        menuController={null}
        archiveLabel={t("sidebar.workspace.actions.archive")}
        archiveStatus={showArchiveIndicator ? "pending" : "idle"}
        archivePendingLabel={t("sidebar.workspace.actions.archiving")}
        onSelectWorkspace={handleSelectWorkspace}
        onArchive={handleArchive}
        onCopyBranchName={workspace.currentBranch ? handleCopyBranchName : undefined}
        onCopyPath={handleCopyPath}
        onRename={rename.begin}
        titleEditor={rename.titleEditor}
        onMarkAsRead={hasClearableAttention ? handleMarkAsRead : undefined}
        onMarkAsUnread={canMarkUnread ? handleMarkAsUnread : undefined}
        archiveShortcutKeys={selected ? archiveShortcutKeys : null}
        isPinned={isPinned}
        onTogglePin={onTogglePin}
        reserveIdleStatusIndicatorSpace={reserveIdleStatusIndicatorSpace}
        showOriginAgent={showOriginAgent}
      />
      {rename.modal}
    </>
  );
}

interface WorkspaceRowItemProps {
  workspace: SidebarWorkspacePlacement;
  workspaceEntry: SidebarWorkspaceEntry | null;
  hostBadge?: HostBadgeModel | null;
  leadingProjectName?: string | null;
  leadingProjectIconDataUri?: string | null;
  shortcutNumber: number | null;
  showShortcutBadge: boolean;
  canPin: boolean;
  onToggleWorkspacePin: ToggleSidebarWorkspacePin;
  reserveIdleStatusIndicatorSpace?: boolean;
  isCreating?: boolean;
  /** From agents: a second line names the agent that made the workspace. */
  showOriginAgent?: boolean;
  selectionEnabled: boolean;
  activeWorkspaceSelection: ActiveWorkspaceSelection | null;
  onWorkspacePress?: () => void;
  drag?: () => void;
  isDragging?: boolean;
  dragHandleProps?: DraggableListDragHandleProps;
}

function WorkspaceRowItem({
  workspace,
  workspaceEntry,
  hostBadge,
  leadingProjectName,
  leadingProjectIconDataUri,
  shortcutNumber,
  showShortcutBadge,
  canPin,
  onToggleWorkspacePin,
  reserveIdleStatusIndicatorSpace = true,
  isCreating = false,
  showOriginAgent = false,
  selectionEnabled,
  activeWorkspaceSelection,
  drag,
  isDragging = false,
  dragHandleProps,
}: WorkspaceRowItemProps) {
  const handlePress = useCallback(() => {
    if (!workspace.serverId) {
      return;
    }
    navigateToWorkspace({
      serverId: workspace.serverId,
      workspaceId: workspace.workspaceId,
      openOnDrivingTab: true,
    });
  }, [workspace.serverId, workspace.workspaceId]);

  return (
    <WorkspaceRow
      workspaceEntry={workspaceEntry}
      hostBadge={hostBadge}
      leadingProjectName={leadingProjectName}
      leadingProjectIconDataUri={leadingProjectIconDataUri}
      shortcutNumber={shortcutNumber}
      showShortcutBadge={showShortcutBadge}
      canPin={canPin}
      onToggleWorkspacePin={onToggleWorkspacePin}
      reserveIdleStatusIndicatorSpace={reserveIdleStatusIndicatorSpace}
      isCreating={isCreating}
      showOriginAgent={showOriginAgent}
      selected={isWorkspaceSelected({
        selection: activeWorkspaceSelection,
        serverId: workspace.serverId,
        workspaceId: workspace.workspaceId,
        enabled: selectionEnabled,
      })}
      onPress={handlePress}
      drag={drag}
      isDragging={isDragging}
      dragHandleProps={dragHandleProps}
    />
  );
}

function areWorkspaceRowItemPropsEqual(
  previous: WorkspaceRowItemProps,
  next: WorkspaceRowItemProps,
): boolean {
  const previousSelected = isWorkspaceSelected({
    selection: previous.activeWorkspaceSelection,
    serverId: previous.workspace.serverId,
    workspaceId: previous.workspace.workspaceId,
    enabled: previous.selectionEnabled,
  });
  const nextSelected = isWorkspaceSelected({
    selection: next.activeWorkspaceSelection,
    serverId: next.workspace.serverId,
    workspaceId: next.workspace.workspaceId,
    enabled: next.selectionEnabled,
  });
  return (
    previous.workspace === next.workspace &&
    previous.workspaceEntry === next.workspaceEntry &&
    previous.hostBadge === next.hostBadge &&
    previous.leadingProjectName === next.leadingProjectName &&
    previous.leadingProjectIconDataUri === next.leadingProjectIconDataUri &&
    (!next.showShortcutBadge || previous.shortcutNumber === next.shortcutNumber) &&
    previous.showShortcutBadge === next.showShortcutBadge &&
    previous.canPin === next.canPin &&
    previous.onToggleWorkspacePin === next.onToggleWorkspacePin &&
    previous.reserveIdleStatusIndicatorSpace === next.reserveIdleStatusIndicatorSpace &&
    previous.isCreating === next.isCreating &&
    previous.showOriginAgent === next.showOriginAgent &&
    previous.onWorkspacePress === next.onWorkspacePress &&
    previous.drag === next.drag &&
    previous.isDragging === next.isDragging &&
    previous.dragHandleProps === next.dragHandleProps &&
    previousSelected === nextSelected
  );
}

const MemoWorkspaceRowItem = memo(WorkspaceRowItem, areWorkspaceRowItemPropsEqual);

function WorkspaceRow({
  workspaceEntry,
  hostBadge,
  leadingProjectName,
  leadingProjectIconDataUri,
  shortcutNumber,
  showShortcutBadge,
  onPress,
  drag,
  isDragging,
  dragHandleProps,
  canPin,
  onToggleWorkspacePin,
  reserveIdleStatusIndicatorSpace = true,
  isCreating = false,
  showOriginAgent = false,
  selected,
}: {
  workspaceEntry: SidebarWorkspaceEntry | null;
  hostBadge?: HostBadgeModel | null;
  leadingProjectName?: string | null;
  leadingProjectIconDataUri?: string | null;
  shortcutNumber: number | null;
  showShortcutBadge: boolean;
  onPress: () => void;
  drag?: () => void;
  isDragging: boolean;
  dragHandleProps?: DraggableListDragHandleProps;
  canPin: boolean;
  onToggleWorkspacePin: ToggleSidebarWorkspacePin;
  reserveIdleStatusIndicatorSpace?: boolean;
  isCreating?: boolean;
  showOriginAgent?: boolean;
  selected: boolean;
}) {
  if (!workspaceEntry) {
    return null;
  }

  return (
    <WorkspaceRowWithMenu
      workspace={workspaceEntry}
      hostBadge={hostBadge}
      leadingProjectName={leadingProjectName}
      leadingProjectIconDataUri={leadingProjectIconDataUri}
      selected={selected}
      shortcutNumber={shortcutNumber}
      showShortcutBadge={showShortcutBadge}
      onPress={onPress}
      drag={drag}
      isDragging={isDragging}
      dragHandleProps={dragHandleProps}
      canPin={canPin}
      onToggleWorkspacePin={onToggleWorkspacePin}
      reserveIdleStatusIndicatorSpace={reserveIdleStatusIndicatorSpace}
      isCreating={isCreating}
      showOriginAgent={showOriginAgent}
    />
  );
}

function ProjectBlock({
  project,
  workspaceEntriesByKey,
  foldedIndicator,
  visibilityPolicy,
  collapsed,
  displayName,
  iconDataUri,
  selectionEnabled,
  showShortcutBadges,
  shortcutIndexByWorkspaceKey,
  onToggleCollapsed,
  workspacesExpanded,
  onToggleWorkspacesExpanded,
  onWorkspacePress,
  parentGestureRef,
  onWorkspaceReorder,
  useNestable,
  dragGestureHostActive,
  manualSort,
  showPromptTimestamp,
  onWorktreeCreated,
  drag,
  isDragging,
  dragHandleProps,
  creatingWorkspaceIds,
  activeWorkspaceSelection,
  hostBadgeByServerId,
  supportsMultiplicityByServerId,
  supportsPinningByServerId,
  onToggleWorkspacePin,
}: {
  project: SidebarProjectEntry;
  workspaceEntriesByKey: ReadonlyMap<string, SidebarWorkspaceEntry>;
  /** Which workspaces show before the group's Show more: every one on Rust builds. */
  /** The project's status indicator, from its latest workspace over all of them (`ProjectModeList`). */
  foldedIndicator: FoldedHeaderIndicator | null;
  visibilityPolicy: SidebarGroupVisibilityPolicy<SidebarWorkspacePlacement>;
  collapsed: boolean;
  displayName: string;
  iconDataUri: string | null;
  selectionEnabled: boolean;
  showShortcutBadges: boolean;
  shortcutIndexByWorkspaceKey: Map<string, number>;
  onToggleCollapsed: (aliases: readonly string[]) => void;
  /** "Show more" on this project's workspaces, owned by the list so a drop's remount keeps it. */
  workspacesExpanded: boolean;
  onToggleWorkspacesExpanded: (projectViewKey: string) => void;
  onWorkspacePress?: () => void;
  parentGestureRef?: MutableRefObject<GestureType | undefined>;
  onWorkspaceReorder: (projectViewKey: string, workspaces: SidebarWorkspacePlacement[]) => void;
  useNestable: boolean;
  dragGestureHostActive?: boolean;
  manualSort: boolean;
  showPromptTimestamp: boolean;
  onWorktreeCreated?: (workspaceId: string) => void;
  drag: () => void;
  isDragging: boolean;
  dragHandleProps?: DraggableListDragHandleProps;
  creatingWorkspaceIds: ReadonlySet<string>;
  activeWorkspaceSelection: ActiveWorkspaceSelection | null;
  hostBadgeByServerId: ReadonlyMap<string, HostBadgeModel>;
  supportsMultiplicityByServerId: ReadonlyMap<string, boolean>;
  supportsPinningByServerId: ReadonlyMap<string, boolean>;
  onToggleWorkspacePin: ToggleSidebarWorkspacePin;
}) {
  const groupReveal = useSidebarGroupReveal();
  const promptTimestampEntries = useMemo(() => {
    if (!showPromptTimestamp) return null;
    const entries = new Map<string, SidebarWorkspaceEntry>();
    for (const { workspaceKey } of project.workspaces) {
      const entry = workspaceEntriesByKey.get(workspaceKey);
      if (!entry) continue;
      entries.set(workspaceKey, { ...entry, trailingTimestamp: entry.lastPromptSortAt ?? null });
    }
    return entries;
  }, [project.workspaces, showPromptTimestamp, workspaceEntriesByKey]);
  const {
    leadingItem: leadingWorkspace,
    visibleItems: visibleWorkspaces,
    canToggle: canToggleWorkspaces,
    hiddenCount: hiddenWorkspaceCount,
  } = useLimitedSidebarGroup({
    items: project.workspaces,
    selection: selectionEnabled ? activeWorkspaceSelection : null,
    expanded: workspacesExpanded,
    collapsed,
    policy: visibilityPolicy,
  });
  const activeServerId = activeWorkspaceSelection?.serverId ?? null;
  const activeHostStatus = useHostRuntimeConnectionStatus(activeServerId ?? "");
  const preferredServerId = activeHostStatus === "online" ? activeServerId : null;
  const rowModel = useMemo(
    () =>
      buildSidebarProjectRowModel({
        project,
        collapsed,
        supportsMultiplicityByServerId,
        preferredServerId,
      }),
    [collapsed, preferredServerId, project, supportsMultiplicityByServerId],
  );

  // Collapsed rows hide their workspace rows, so the project row carries the most urgent
  // status among them; expanded rows leave the signal to the child rows themselves.

  const renderWorkspaceRow = useCallback(
    (
      item: SidebarWorkspacePlacement,
      input?: {
        drag?: () => void;
        isDragging?: boolean;
        dragHandleProps?: DraggableListDragHandleProps;
      },
    ) => {
      return (
        <MemoWorkspaceRowItem
          key={item.workspaceKey}
          workspace={item}
          workspaceEntry={
            (promptTimestampEntries ?? workspaceEntriesByKey).get(item.workspaceKey) ?? null
          }
          hostBadge={hostBadgeByServerId.get(item.serverId) ?? null}
          shortcutNumber={shortcutIndexByWorkspaceKey.get(item.workspaceKey) ?? null}
          showShortcutBadge={showShortcutBadges}
          canPin={supportsPinningByServerId.get(item.serverId) === true}
          onToggleWorkspacePin={onToggleWorkspacePin}
          isCreating={creatingWorkspaceIds.has(item.workspaceId)}
          selectionEnabled={selectionEnabled}
          activeWorkspaceSelection={activeWorkspaceSelection}
          onWorkspacePress={onWorkspacePress}
          drag={input?.drag}
          isDragging={input?.isDragging}
          dragHandleProps={input?.dragHandleProps}
        />
      );
    },
    [
      onToggleWorkspacePin,
      supportsPinningByServerId,
      activeWorkspaceSelection,
      creatingWorkspaceIds,
      hostBadgeByServerId,
      onWorkspacePress,
      selectionEnabled,
      shortcutIndexByWorkspaceKey,
      showShortcutBadges,
      workspaceEntriesByKey,
      promptTimestampEntries,
    ],
  );

  const renderWorkspace = useCallback(
    ({
      item,
      drag: workspaceDrag,
      isActive,
      dragHandleProps: workspaceDragHandleProps,
    }: DraggableRenderItemInfo<SidebarWorkspacePlacement>) => {
      return renderWorkspaceRow(item, {
        drag: workspaceDrag,
        isDragging: isActive,
        dragHandleProps: workspaceDragHandleProps,
      });
    },
    [renderWorkspaceRow],
  );

  const handleWorkspaceDragEnd = useCallback(
    (workspaces: SidebarWorkspacePlacement[]) => {
      onWorkspaceReorder(project.viewKey, workspaces);
    },
    [onWorkspaceReorder, project.viewKey],
  );

  const { handleRemoveProject, isRemovingProject } = useProjectRemoveAction({
    project,
    displayName,
  });

  const handleToggleCollapsed = useCallback(() => {
    if (collapsed) groupReveal.expanding();
    onToggleCollapsed(project.aliases);
  }, [collapsed, groupReveal, onToggleCollapsed, project.aliases]);

  const handleToggleWorkspacesExpanded = useCallback(() => {
    onToggleWorkspacesExpanded(project.viewKey);
  }, [onToggleWorkspacesExpanded, project.viewKey]);

  let projectChildren = null;
  if (collapsed) {
    projectChildren = leadingWorkspace ? (
      <View
        testID={`sidebar-workspace-list-${project.viewKey}`}
        style={styles.workspaceListContainer}
      >
        {renderWorkspaceRow(leadingWorkspace)}
      </View>
    ) : null;
  } else {
    if (project.workspaces.length > 0) {
      const leadingWorkspaceRow = leadingWorkspace ? renderWorkspaceRow(leadingWorkspace) : null;
      projectChildren = (
        <>
          {manualSort ? (
            <>
              {leadingWorkspaceRow}
              <DraggableList
                testID={`sidebar-workspace-list-${project.viewKey}`}
                data={visibleWorkspaces}
                keyExtractor={workspaceKeyExtractor}
                renderItem={renderWorkspace}
                onDragEnd={handleWorkspaceDragEnd}
                extraData={activeWorkspaceSelectionKey(activeWorkspaceSelection)}
                scrollEnabled={false}
                useDragHandle
                nestable={useNestable}
                simultaneousGestureRef={parentGestureRef}
                gestureHostPresented={dragGestureHostActive}
                containerStyle={styles.workspaceListContainer}
              />
            </>
          ) : (
            <View
              testID={`sidebar-workspace-list-${project.viewKey}`}
              style={styles.workspaceListContainer}
            >
              {leadingWorkspaceRow}
              {visibleWorkspaces.map((item) => renderWorkspaceRow(item))}
            </View>
          )}
          {canToggleWorkspaces ? (
            <SidebarShowMoreLink
              expanded={workspacesExpanded}
              hiddenCount={hiddenWorkspaceCount}
              onPress={handleToggleWorkspacesExpanded}
              testID={`sidebar-project-show-more-${project.viewKey}`}
            />
          ) : null}
        </>
      );
    } else if (rowModel.trailingAction.kind === "new_workspace") {
      projectChildren = (
        <NewWorkspaceGhostRow
          project={project}
          displayName={displayName}
          worktreeTarget={rowModel.trailingAction.target}
          onWorkspacePress={onWorkspacePress}
        />
      );
    }
  }

  return (
    <View
      ref={groupReveal.ref}
      onLayout={groupReveal.onLayout}
      collapsable={false}
      role="group"
      accessibilityLabel={displayName}
      style={sidebarGroupStyles.block}
    >
      <ProjectHeaderRow
        project={project}
        displayName={displayName}
        iconDataUri={iconDataUri}
        foldedIndicator={foldedIndicator}
        selected={false}
        chevron={rowModel.chevron}
        onPress={handleToggleCollapsed}
        worktreeTarget={
          rowModel.trailingAction.kind === "new_workspace" ? rowModel.trailingAction.target : null
        }
        newWorkspaceBlock={newWorkspaceBlockOf(rowModel.trailingAction)}
        onWorkspacePress={onWorkspacePress}
        onWorktreeCreated={onWorktreeCreated}
        drag={drag}
        isDragging={isDragging}
        isArchiving={isRemovingProject}
        menuController={null}
        onRemoveProject={handleRemoveProject}
        removeProjectStatus={isRemovingProject ? "pending" : "idle"}
        dragHandleProps={dragHandleProps}
      />

      {projectChildren}
    </View>
  );
}

/**
 * The workspaces that belong to no project, as one group above the projects. Built from the same
 * pieces as a project's block, with the same '+' to start a workspace, and without what only a
 * project has: its own icon, a menu and a drag handle.
 */
function NoProjectBlock({
  workspaces,
  workspaceEntriesByKey,
  visibilityPolicy,
  collapsed,
  workspacesExpanded,
  onToggleWorkspacesExpanded,
  selectionEnabled,
  showShortcutBadges,
  shortcutIndexByWorkspaceKey,
  onWorkspacePress,
  activeWorkspaceSelection,
  hostBadgeByServerId,
  supportsPinningByServerId,
  onToggleWorkspacePin,
}: {
  workspaces: SidebarWorkspacePlacement[];
  // FORK(sidebar-sections): the list hands down its entries map and visibility policy, the same
  // ones the visible-keys reader walks, instead of an entries store.
  workspaceEntriesByKey: ReadonlyMap<string, SidebarWorkspaceEntry>;
  visibilityPolicy: SidebarGroupVisibilityPolicy<SidebarWorkspacePlacement>;
  collapsed: boolean;
  workspacesExpanded: boolean;
  onToggleWorkspacesExpanded: () => void;
  selectionEnabled: boolean;
  showShortcutBadges: boolean;
  shortcutIndexByWorkspaceKey: Map<string, number>;
  onWorkspacePress?: () => void;
  activeWorkspaceSelection: ActiveWorkspaceSelection | null;
  hostBadgeByServerId: ReadonlyMap<string, HostBadgeModel>;
  supportsPinningByServerId: ReadonlyMap<string, boolean>;
  onToggleWorkspacePin: ToggleSidebarWorkspacePin;
}) {
  const { t } = useTranslation();
  const groupReveal = useSidebarGroupReveal();
  const toggleWorkspaceGroupCollapsed = useSidebarCollapsedSectionsStore(
    (state) => state.toggleWorkspaceGroupCollapsed,
  );
  const {
    leadingItem: leadingWorkspace,
    visibleItems: visibleWorkspaces,
    canToggle: canToggleWorkspaces,
    hiddenCount: hiddenWorkspaceCount,
  } = useLimitedSidebarGroup({
    items: workspaces,
    selection: selectionEnabled ? activeWorkspaceSelection : null,
    expanded: workspacesExpanded,
    collapsed,
    policy: visibilityPolicy,
  });

  const handleToggleCollapsed = useCallback(() => {
    if (collapsed) groupReveal.expanding();
    toggleWorkspaceGroupCollapsed(NO_PROJECT_GROUP_KEY);
  }, [collapsed, groupReveal, toggleWorkspaceGroupCollapsed]);

  const hosts = useHosts();
  const groupServerIds = useMemo(
    () => [...new Set(workspaces.map((workspace) => workspace.serverId))],
    [workspaces],
  );
  const serverIds = useMemo(
    () => [...new Set([...groupServerIds, ...hosts.map((host) => host.serverId)])],
    [groupServerIds, hosts],
  );
  const connectionStatusByServerId = useHostRuntimeConnectionStatuses(serverIds);
  const supportsNoProjectByServerId = useHostFeatureMap(serverIds, "projectlessWorkspaces");
  const newWorkspaceServerId = resolveNoProjectNewWorkspaceServerId({
    activeServerId: activeWorkspaceSelection?.serverId ?? null,
    groupServerIds,
    serverIds,
    connectionStatusByServerId,
    supportsNoProjectByServerId,
  });
  const handleCreateWorkspace = useCallback(() => {
    if (!newWorkspaceServerId) return;
    onWorkspacePress?.();
    router.navigate(
      buildNewWorkspaceRoute({ serverId: newWorkspaceServerId, noProject: true }) as Href,
    );
  }, [newWorkspaceServerId, onWorkspacePress]);

  const renderWorkspaceRow = (item: SidebarWorkspacePlacement) => (
    <MemoWorkspaceRowItem
      key={item.workspaceKey}
      workspace={item}
      workspaceEntry={workspaceEntriesByKey.get(item.workspaceKey) ?? null}
      hostBadge={hostBadgeByServerId.get(item.serverId) ?? null}
      shortcutNumber={shortcutIndexByWorkspaceKey.get(item.workspaceKey) ?? null}
      showShortcutBadge={showShortcutBadges}
      canPin={supportsPinningByServerId.get(item.serverId) === true}
      onToggleWorkspacePin={onToggleWorkspacePin}
      selectionEnabled={selectionEnabled}
      activeWorkspaceSelection={activeWorkspaceSelection}
      onWorkspacePress={onWorkspacePress}
    />
  );

  if (workspaces.length === 0) return null;
  return (
    <View
      ref={groupReveal.ref}
      onLayout={groupReveal.onLayout}
      collapsable={false}
      role="group"
      accessibilityLabel={t("sidebar.noProject.title")}
      style={sidebarGroupStyles.block}
      testID="sidebar-no-project-group"
    >
      <NoProjectGroupHeader
        collapsed={collapsed}
        onToggleCollapsed={handleToggleCollapsed}
        onCreateWorkspace={newWorkspaceServerId ? handleCreateWorkspace : null}
      />
      {leadingWorkspace || visibleWorkspaces.length > 0 ? (
        <View testID="sidebar-workspace-list-no-project" style={styles.workspaceListContainer}>
          {leadingWorkspace ? renderWorkspaceRow(leadingWorkspace) : null}
          {visibleWorkspaces.map((item) => renderWorkspaceRow(item))}
        </View>
      ) : null}
      {canToggleWorkspaces ? (
        <SidebarShowMoreLink
          expanded={workspacesExpanded}
          hiddenCount={hiddenWorkspaceCount}
          onPress={onToggleWorkspacesExpanded}
          testID="sidebar-no-project-show-more"
        />
      ) : null}
    </View>
  );
}

const MemoNoProjectBlock = memo(NoProjectBlock);

type ProjectBlockProps = Parameters<typeof ProjectBlock>[0];

// oxlint-disable-next-line complexity
function areProjectBlockPropsEqual(previous: ProjectBlockProps, next: ProjectBlockProps): boolean {
  return (
    previous.project === next.project &&
    previous.foldedIndicator === next.foldedIndicator &&
    projectWorkspaceEntriesEqual(previous, next) &&
    previous.collapsed === next.collapsed &&
    previous.displayName === next.displayName &&
    previous.iconDataUri === next.iconDataUri &&
    previous.selectionEnabled === next.selectionEnabled &&
    previous.showShortcutBadges === next.showShortcutBadges &&
    projectShortcutBadgesEqual(previous, next) &&
    previous.hostBadgeByServerId === next.hostBadgeByServerId &&
    previous.supportsMultiplicityByServerId === next.supportsMultiplicityByServerId &&
    previous.supportsPinningByServerId === next.supportsPinningByServerId &&
    previous.onToggleWorkspacePin === next.onToggleWorkspacePin &&
    previous.onToggleCollapsed === next.onToggleCollapsed &&
    previous.workspacesExpanded === next.workspacesExpanded &&
    previous.visibilityPolicy === next.visibilityPolicy &&
    previous.onToggleWorkspacesExpanded === next.onToggleWorkspacesExpanded &&
    previous.onWorkspacePress === next.onWorkspacePress &&
    previous.parentGestureRef === next.parentGestureRef &&
    previous.onWorkspaceReorder === next.onWorkspaceReorder &&
    previous.useNestable === next.useNestable &&
    previous.dragGestureHostActive === next.dragGestureHostActive &&
    previous.manualSort === next.manualSort &&
    previous.showPromptTimestamp === next.showPromptTimestamp &&
    previous.onWorktreeCreated === next.onWorktreeCreated &&
    previous.drag === next.drag &&
    previous.isDragging === next.isDragging &&
    previous.dragHandleProps === next.dragHandleProps &&
    previous.creatingWorkspaceIds === next.creatingWorkspaceIds &&
    previous.activeWorkspaceSelection?.serverId === next.activeWorkspaceSelection?.serverId &&
    areProjectBlockSelectionsEqual(previous, next)
  );
}

function projectShortcutBadgesEqual(previous: ProjectBlockProps, next: ProjectBlockProps): boolean {
  if (
    !next.showShortcutBadges ||
    previous.shortcutIndexByWorkspaceKey === next.shortcutIndexByWorkspaceKey
  )
    return true;
  return next.project.workspaces.every(
    ({ workspaceKey }) =>
      previous.shortcutIndexByWorkspaceKey.get(workspaceKey) ===
      next.shortcutIndexByWorkspaceKey.get(workspaceKey),
  );
}

function projectWorkspaceEntriesEqual(
  previous: ProjectBlockProps,
  next: ProjectBlockProps,
): boolean {
  if (previous.workspaceEntriesByKey === next.workspaceEntriesByKey) return true;
  return next.project.workspaces.every(
    ({ workspaceKey }) =>
      previous.workspaceEntriesByKey.get(workspaceKey) ===
      next.workspaceEntriesByKey.get(workspaceKey),
  );
}

function areProjectBlockSelectionsEqual(
  previous: ProjectBlockProps,
  next: ProjectBlockProps,
): boolean {
  const previousActive = isProjectSelectedByRoute({
    selection: previous.activeWorkspaceSelection,
    project: previous.project,
    enabled: previous.selectionEnabled,
  });
  const nextActive = isProjectSelectedByRoute({
    selection: next.activeWorkspaceSelection,
    project: next.project,
    enabled: next.selectionEnabled,
  });
  if (previousActive !== nextActive) {
    return false;
  }
  if (!previousActive) {
    return true;
  }
  return (
    activeWorkspaceSelectionKey(previous.activeWorkspaceSelection) ===
    activeWorkspaceSelectionKey(next.activeWorkspaceSelection)
  );
}

const MemoProjectBlock = memo(ProjectBlock, areProjectBlockPropsEqual);

const SHOW_ALL_POLICY = { kind: "all" } as const;

/**
 * A project header inside Favorites, Recent or From agents: the same header Show more uses (new workspace, kebab,
 * fold chevron, folded indicator), folding that project's rows in this section.
 */
function SidebarSectionProjectHeader({
  section,
  project,
  displayName,
  iconDataUri,
  folded,
  foldedIndicator,
  onToggleProjectFold,
  supportsMultiplicityByServerId,
  activeWorkspaceSelection,
  onWorkspacePress,
  onWorktreeCreated,
  testID,
}: {
  section: FoldableSidebarSection;
  project: SidebarProjectEntry | null;
  displayName: string;
  iconDataUri: string | null;
  folded: boolean;
  foldedIndicator: FoldedHeaderIndicator | null;
  onToggleProjectFold: (section: FoldableSidebarSection, aliases: readonly string[]) => void;
  supportsMultiplicityByServerId: ReadonlyMap<string, boolean>;
  activeWorkspaceSelection: ActiveWorkspaceSelection | null;
  onWorkspacePress?: () => void;
  onWorktreeCreated?: (workspaceId: string) => void;
  testID: string;
}) {
  const activeServerId = activeWorkspaceSelection?.serverId ?? null;
  const activeHostStatus = useHostRuntimeConnectionStatus(activeServerId ?? "");
  const preferredServerId = activeHostStatus === "online" ? activeServerId : null;
  const rowModel = useMemo(
    () =>
      project
        ? buildSidebarProjectRowModel({
            project,
            collapsed: folded,
            supportsMultiplicityByServerId,
            preferredServerId,
          })
        : null,
    [folded, preferredServerId, project, supportsMultiplicityByServerId],
  );
  const { handleRemoveProject, isRemovingProject } = useProjectRemoveAction({
    project: project ?? EMPTY_SECTION_PROJECT,
    displayName,
  });
  const onToggle = useCallback(() => {
    onToggleProjectFold(section, project?.aliases ?? []);
  }, [onToggleProjectFold, section, project?.aliases]);
  if (!project || !rowModel) return null;
  return (
    <View testID={testID}>
      <ProjectHeaderRow
        project={project}
        displayName={displayName}
        iconDataUri={iconDataUri}
        foldedIndicator={foldedIndicator}
        selected={false}
        chevron={rowModel.chevron}
        onPress={onToggle}
        worktreeTarget={
          rowModel.trailingAction.kind === "new_workspace" ? rowModel.trailingAction.target : null
        }
        newWorkspaceBlock={newWorkspaceBlockOf(rowModel.trailingAction)}
        onWorkspacePress={onWorkspacePress}
        onWorktreeCreated={onWorktreeCreated}
        drag={NO_DRAG}
        isDragging={false}
        isArchiving={isRemovingProject}
        menuController={null}
        onRemoveProject={handleRemoveProject}
        removeProjectStatus={isRemovingProject ? "pending" : "idle"}
      />
    </View>
  );
}

/** The groups of a Favorites, Recent or From agents section that are folded, by project view key. */
function foldedSectionGroupKeys(
  expanded: ReadonlySet<string>,
  groups: readonly SidebarSectionGroup[],
): Set<string> {
  return new Set(
    groups
      .filter((group) => isProjectFolded(expanded, group.projectAliases))
      .map((group) => group.projectViewKey),
  );
}

// Section headers are not dragged; ProjectHeaderRow still takes a drag callback.
const NO_DRAG = () => {};

const EMPTY_SECTION_PROJECT: SidebarProjectEntry = {
  viewKey: "",
  aliases: [],
  projectName: "",
  projectKind: "directory",
  iconWorkingDir: "",
  hosts: [],
  workspaces: [],
};

/**
 * Favorites, Recent and From agents: a collapsible header over project groups. Each group has its
 * project's name as a label, so its rows carry no project name of their own. Nothing when empty.
 */
function SidebarSectionList({
  title,
  testID,
  section,
  ruled,
  collapsed,
  onToggle,
  groups,
  renderRow,
  foldedProjectKeys,
  onToggleProjectFold,
  projectIconByProjectViewKey,
  projectByViewKey,
  indicatorByViewKey,
  supportsMultiplicityByServerId,
  activeWorkspaceSelection,
  onWorkspacePress,
  onWorktreeCreated,
}: {
  title: string;
  testID: string;
  section: FoldableSidebarSection;
  /** False when nothing sits above it in the list and the nav separator already draws the line. */
  ruled: boolean;
  collapsed: boolean;
  onToggle: () => void;
  groups: readonly SidebarSectionGroup[];
  renderRow: (workspace: SidebarWorkspacePlacement) => ReactElement;
  foldedProjectKeys: ReadonlySet<string>;
  onToggleProjectFold: (section: FoldableSidebarSection, aliases: readonly string[]) => void;
  projectIconByProjectViewKey: ReadonlyMap<string, string | null>;
  indicatorByViewKey: ReadonlyMap<string, FoldedHeaderIndicator>;
  projectByViewKey: ReadonlyMap<string, SidebarProjectEntry>;
  supportsMultiplicityByServerId: ReadonlyMap<string, boolean>;
  activeWorkspaceSelection: ActiveWorkspaceSelection | null;
  onWorkspacePress?: () => void;
  onWorktreeCreated?: (workspaceId: string) => void;
}) {
  const foldMenu = useMemo(
    () => <SidebarFoldMenu section={section} testID={`${testID}-fold-menu`} />,
    [section, testID],
  );
  if (groups.length === 0) return null;
  return (
    <View testID={testID}>
      <SidebarSectionHeader
        title={title}
        collapsed={collapsed}
        onToggle={onToggle}
        ruled={ruled}
        actions={foldMenu}
        testID={`${testID}-header`}
      />
      {collapsed ? null : (
        <SidebarSectionBody first="groupHeader">
          {groups.map((group) => {
            const folded = foldedProjectKeys.has(group.projectViewKey);
            return (
              <View
                key={group.projectViewKey}
                style={sidebarGroupStyles.block}
                testID={`${testID}-project-${group.projectViewKey}`}
              >
                <SidebarSectionProjectHeader
                  section={section}
                  project={projectByViewKey.get(group.projectViewKey) ?? null}
                  displayName={group.projectName}
                  iconDataUri={projectIconByProjectViewKey.get(group.projectViewKey) ?? null}
                  folded={folded}
                  // An expanded project shows its workspaces' own status, so the header drops its dot.
                  foldedIndicator={headerIndicatorShownWhen(
                    indicatorByViewKey.get(group.projectViewKey),
                    folded,
                  )}
                  onToggleProjectFold={onToggleProjectFold}
                  supportsMultiplicityByServerId={supportsMultiplicityByServerId}
                  activeWorkspaceSelection={activeWorkspaceSelection}
                  onWorkspacePress={onWorkspacePress}
                  onWorktreeCreated={onWorktreeCreated}
                  testID={`${testID}-header-project-${group.projectViewKey}`}
                />
                {folded ? null : group.workspaces.map((workspace) => renderRow(workspace))}
              </View>
            );
          })}
        </SidebarSectionBody>
      )}
    </View>
  );
}

const EMPTY_ENTRIES: ReadonlyMap<string, SidebarWorkspaceEntry> = new Map();

export function SidebarWorkspaceList(props: SidebarWorkspaceListProps) {
  if (props.entriesStore) {
    return <ConnectedSidebarWorkspaceList {...props} entriesStore={props.entriesStore} />;
  }
  return (
    <SidebarWorkspaceListContent
      {...props}
      workspaceEntriesByKey={props.workspaceEntriesByKey ?? EMPTY_ENTRIES}
    />
  );
}

function ConnectedSidebarWorkspaceList(
  props: SidebarWorkspaceListProps & { entriesStore: SidebarEntriesStore },
) {
  const workspaceEntriesByKey = useSidebarEntriesMap(props.entriesStore);
  return <SidebarWorkspaceListContent {...props} workspaceEntriesByKey={workspaceEntriesByKey} />;
}

function SidebarWorkspaceListContent({
  leading,
  workspaceGroups,
  projectIconTargets,
  pinnedGroups,
  sections,
  projects,
  unownedWorkspaces,
  hasProjectsBeforeFilter,
  hasActiveProjectFilter,
  workspaceEntriesByKey,
  collapsedProjectKeys,
  onToggleProjectCollapsed,
  shortcutIndexByWorkspaceKey,
  groupMode,
  isRefreshing: _isRefreshing = false,
  onRefresh: _onRefresh,
  onWorkspacePress,
  onAddProject,
  onImportSession,
  parentGestureRef,
  dragGestureHostActive,
}: SidebarWorkspaceListProps & {
  workspaceEntriesByKey: ReadonlyMap<string, SidebarWorkspaceEntry>;
}) {
  const pathname = usePathname();
  const hosts = useHosts();
  const rowItems = useSidebarRowItems();
  const { toasts: toastsEnd } = useSidebarListBottomInsets();
  const toastAreaStyle = useMemo(() => [styles.toastArea, { bottom: toastsEnd }], [toastsEnd]);

  // Host badge visibility is a lattice, not three competing switches: this gate is the global
  // "off", `shouldShowSidebarHostLabels` is the automatic "there is only one host so it says
  // nothing", and each host's own `badgeDisplay` decides name vs icon vs hidden. Turning the
  // item off here removes the badge everywhere; leaving it on defers to the per-host setting.
  const hostBadgeByServerId = useHostBadges({
    enabled: rowItems.host && shouldShowSidebarHostLabels({ projects, unownedWorkspaces }),
  });
  const serverIds = useMemo(() => hosts.map((host) => host.serverId), [hosts]);
  const supportsMultiplicityByServerId = useHostFeatureMap(serverIds, "workspaceMultiplicity");
  const supportsPinningByServerId = useHostFeatureMap(serverIds, "workspacePinning");
  const onToggleWorkspacePin = useSidebarWorkspacePinController();
  const getPinnedWorkspaceOrder = useSidebarOrderStore((state) => state.getPinnedWorkspaceOrder);
  const setPinnedWorkspaceOrder = useSidebarOrderStore((state) => state.setPinnedWorkspaceOrder);
  const handlePinnedWorkspaceReorder = useCallback(
    (reorderedWorkspaces: SidebarWorkspacePlacement[]) => {
      const reorderedWorkspaceKeys = reorderedWorkspaces.map((workspace) => workspace.workspaceKey);
      const currentOrder = getPinnedWorkspaceOrder();
      if (
        !hasVisibleOrderChanged({
          currentOrder,
          reorderedVisibleKeys: reorderedWorkspaceKeys,
        })
      ) {
        return;
      }

      setPinnedWorkspaceOrder(
        mergeWithRemainder({
          currentOrder,
          reorderedVisibleKeys: reorderedWorkspaceKeys,
        }),
      );
    },
    [getPinnedWorkspaceOrder, setPinnedWorkspaceOrder],
  );
  // One fetch, one map, every mode — project mode paints icons on its headers and status mode
  // paints them on each row, all keyed by `projectViewKey`. The targets come from the projection
  // that produced the rows, so the question "what is on screen" is answered once.
  const projectIconByProjectViewKey = useProjectIcons({ projects: projectIconTargets });

  // A filter that matches nothing swaps the list's body and nothing above it. It used to replace
  // this whole subtree, which unmounted the header — and the header is where the display menu's
  // trigger lives, so filtering the last row away closed the menu you were filtering from.
  //
  // Background visibility can also hide the last project. Keep the header mounted
  // whenever a local filter empties an otherwise populated directory, so users can
  // reach the display menu to reveal their work again.
  const sidebarFilterEmpty =
    hasProjectsBeforeFilter && projects.length === 0 && unownedWorkspaces.length === 0;

  // Project mode is the one that keeps its project headers; every other grouping mode is a flat
  // list of grouped rows, so a new mode lands in the grouped branch rather than silently in this
  // one's `else`.
  const content =
    groupMode !== "project" ? (
      <SidebarGroupedModeList
        leading={leading}
        workspaceGroups={workspaceGroups}
        pinnedGroups={pinnedGroups}
        workspaceEntriesByKey={workspaceEntriesByKey}
        projectIconByProjectViewKey={projectIconByProjectViewKey}
        shortcutIndexByWorkspaceKey={shortcutIndexByWorkspaceKey}
        onWorkspacePress={onWorkspacePress}
        hostBadgeByServerId={hostBadgeByServerId}
        supportsPinningByServerId={supportsPinningByServerId}
        onToggleWorkspacePin={onToggleWorkspacePin}
        onPinnedWorkspaceReorder={handlePinnedWorkspaceReorder}
        sidebarFilterEmpty={sidebarFilterEmpty}
        parentGestureRef={parentGestureRef}
        dragGestureHostActive={dragGestureHostActive}
      />
    ) : (
      <ProjectModeList
        leading={leading}
        projects={projects}
        pinnedGroups={pinnedGroups}
        sections={sections}
        workspaceEntriesByKey={workspaceEntriesByKey}
        projectIconByProjectViewKey={projectIconByProjectViewKey}
        collapsedProjectKeys={collapsedProjectKeys}
        onToggleProjectCollapsed={onToggleProjectCollapsed}
        shortcutIndexByWorkspaceKey={shortcutIndexByWorkspaceKey}
        onWorkspacePress={onWorkspacePress}
        onAddProject={onAddProject}
        onImportSession={onImportSession}
        sidebarFilterEmpty={sidebarFilterEmpty}
        hasActiveProjectFilter={hasActiveProjectFilter}
        parentGestureRef={parentGestureRef}
        dragGestureHostActive={dragGestureHostActive}
        pathname={pathname}
        hostBadgeByServerId={hostBadgeByServerId}
        supportsMultiplicityByServerId={supportsMultiplicityByServerId}
        supportsPinningByServerId={supportsPinningByServerId}
        onToggleWorkspacePin={onToggleWorkspacePin}
        onPinnedWorkspaceReorder={handlePinnedWorkspaceReorder}
      />
    );

  // Archived lives in Command Center's Archived tab (opened from the sidebar footer on desktop
  // and the More sheet on a phone); the toast stage sits over the bottom edge of the list.
  return (
    <View style={styles.container}>
      <View style={styles.listArea}>{content}</View>
      <View style={toastAreaStyle} pointerEvents="box-none">
        <SidebarToastStage />
      </View>
    </View>
  );
}

/**
 * Every grouping mode except project: the rows are grouped by something that is not a project, so
 * each row carries its own project icon. Named for what it does rather than for the first mode
 * that needed it — `SidebarStatusModeWrapper` is what made a label-mode reader believe the data
 * above it was status-only.
 */
function SidebarGroupedModeList({
  leading,
  workspaceGroups,
  pinnedGroups,
  workspaceEntriesByKey,
  projectIconByProjectViewKey,
  shortcutIndexByWorkspaceKey: _projectShortcutIndex,
  onWorkspacePress,
  hostBadgeByServerId,
  supportsPinningByServerId,
  onToggleWorkspacePin,
  onPinnedWorkspaceReorder,
  sidebarFilterEmpty,
  parentGestureRef,
  dragGestureHostActive,
}: {
  leading?: ReactNode;
  workspaceGroups: SidebarWorkspaceGroup[];
  pinnedGroups: PinnedSidebarGroups;
  workspaceEntriesByKey: ReadonlyMap<string, SidebarWorkspaceEntry>;
  projectIconByProjectViewKey: ReadonlyMap<string, string | null>;
  shortcutIndexByWorkspaceKey: Map<string, number>;
  onWorkspacePress?: () => void;
  hostBadgeByServerId: ReadonlyMap<string, HostBadgeModel>;
  supportsPinningByServerId: ReadonlyMap<string, boolean>;
  onToggleWorkspacePin: ToggleSidebarWorkspacePin;
  onPinnedWorkspaceReorder: (workspaces: SidebarWorkspacePlacement[]) => void;
  sidebarFilterEmpty: boolean;
  parentGestureRef?: MutableRefObject<GestureType | undefined>;
  dragGestureHostActive?: boolean;
}) {
  const showShortcutBadges = useShowShortcutBadges();
  const pinnedWorkspaces = useMemo(
    () =>
      pinnedGroups.pinnedChats.flatMap((workspace) => {
        const entry = workspaceEntriesByKey.get(workspace.workspaceKey);
        return entry ? [entry] : [];
      }),
    [pinnedGroups.pinnedChats, workspaceEntriesByKey],
  );

  return (
    <SidebarStatusWorkspaceList
      leading={leading}
      groups={workspaceGroups}
      pinnedWorkspaces={pinnedWorkspaces}
      projectIconByProjectViewKey={projectIconByProjectViewKey}
      shortcutIndexByWorkspaceKey={_projectShortcutIndex}
      showShortcutBadges={showShortcutBadges}
      onWorkspacePress={onWorkspacePress}
      hostBadgeByServerId={hostBadgeByServerId}
      supportsPinningByServerId={supportsPinningByServerId}
      onToggleWorkspacePin={onToggleWorkspacePin}
      onPinnedWorkspaceReorder={onPinnedWorkspaceReorder}
      sidebarFilterEmpty={sidebarFilterEmpty}
      parentGestureRef={parentGestureRef}
      dragGestureHostActive={dragGestureHostActive}
    />
  );
}

function ProjectModeList({
  leading,
  projects,
  pinnedGroups,
  sections,
  workspaceEntriesByKey,
  projectIconByProjectViewKey,
  collapsedProjectKeys,
  onToggleProjectCollapsed,
  shortcutIndexByWorkspaceKey,
  onWorkspacePress,
  onAddProject,
  onImportSession,
  sidebarFilterEmpty,
  hasActiveProjectFilter,
  parentGestureRef,
  dragGestureHostActive,
  pathname,
  hostBadgeByServerId,
  supportsMultiplicityByServerId,
  supportsPinningByServerId,
  onToggleWorkspacePin,
  onPinnedWorkspaceReorder,
}: Omit<
  SidebarWorkspaceListProps,
  | "workspaceGroups"
  | "projectIconTargets"
  | "groupMode"
  | "hasProjectsBeforeFilter"
  | "isRefreshing"
  | "onRefresh"
  | "unownedWorkspaces"
> & {
  /** Swaps the list body for the label filter's empty state. Never the header above it. */
  workspaceEntriesByKey: ReadonlyMap<string, SidebarWorkspaceEntry>;
  sidebarFilterEmpty: boolean;
  projectIconByProjectViewKey: ReadonlyMap<string, string | null>;
  pathname: string;
  hostBadgeByServerId: ReadonlyMap<string, HostBadgeModel>;
  supportsMultiplicityByServerId: ReadonlyMap<string, boolean>;
  supportsPinningByServerId: ReadonlyMap<string, boolean>;
  onToggleWorkspacePin: ToggleSidebarWorkspacePin;
  onPinnedWorkspaceReorder: (workspaces: SidebarWorkspacePlacement[]) => void;
}) {
  const { t } = useTranslation();
  const hasActiveHostFilter = useSidebarViewStore((state) => state.hostFilters.length > 0);
  const hasActiveLabelFilter = useSidebarViewStore((state) =>
    hasActiveSidebarLabelFilter(state.labelFilter),
  );
  const [creatingWorkspaceIds, setCreatingWorkspaceIds] = useState<Set<string>>(() => new Set());
  const creatingWorkspaceTimeoutsRef = useRef<Map<string, ReturnType<typeof setTimeout>>>(
    new Map(),
  );
  const showShortcutBadges = useShowShortcutBadges();
  const pinnedCollapsed = useSidebarCollapsedSectionsStore((state) => state.collapsedPinned);
  const favoritesCollapsed = useSidebarCollapsedSectionsStore((state) => state.collapsedFavorites);
  const recentCollapsed = useSidebarCollapsedSectionsStore((state) => state.collapsedRecent);
  const fromAgentsCollapsed = useSidebarCollapsedSectionsStore(
    (state) => state.collapsedFromAgents,
  );
  const showAllProjects = useSidebarCollapsedSectionsStore((state) => state.showAllProjects);
  const expandedFavoriteProjectKeys = useSidebarCollapsedSectionsStore(
    (state) => state.expandedFavoriteProjectKeys,
  );
  const expandedRecentProjectKeys = useSidebarCollapsedSectionsStore(
    (state) => state.expandedRecentProjectKeys,
  );
  const expandedFromAgentsProjectKeys = useSidebarCollapsedSectionsStore(
    (state) => state.expandedFromAgentsProjectKeys,
  );
  const { favorites, recent, fromAgents, projects: unpinnedProjects } = sections;
  // Folded is the default: a section folds every project the user has not expanded. Each group
  // reads its own aliases, the same ones Fold all and Unfold all act on.
  const foldedFavoriteProjectKeys = useMemo(
    () => foldedSectionGroupKeys(expandedFavoriteProjectKeys, favorites),
    [expandedFavoriteProjectKeys, favorites],
  );
  const foldedRecentProjectKeys = useMemo(
    () => foldedSectionGroupKeys(expandedRecentProjectKeys, recent),
    [expandedRecentProjectKeys, recent],
  );
  const foldedFromAgentsProjectKeys = useMemo(
    () => foldedSectionGroupKeys(expandedFromAgentsProjectKeys, fromAgents),
    [expandedFromAgentsProjectKeys, fromAgents],
  );
  const toggleSectionProjectFold = useSidebarCollapsedSectionsStore(
    (state) => state.toggleSectionProjectFold,
  );
  const toggleSectionCollapsed = useSidebarCollapsedSectionsStore(
    (state) => state.toggleSectionCollapsed,
  );
  const toggleShowAllProjects = useSidebarCollapsedSectionsStore(
    (state) => state.toggleShowAllProjects,
  );
  const togglePinnedCollapsed = useCallback(
    () => toggleSectionCollapsed("pinned"),
    [toggleSectionCollapsed],
  );
  const toggleFavoritesCollapsed = useCallback(
    () => toggleSectionCollapsed("favorites"),
    [toggleSectionCollapsed],
  );
  const toggleRecentCollapsed = useCallback(
    () => toggleSectionCollapsed("recent"),
    [toggleSectionCollapsed],
  );
  const toggleFromAgentsCollapsed = useCallback(
    () => toggleSectionCollapsed("fromAgents"),
    [toggleSectionCollapsed],
  );
  // Rust builds list Favorites, Recent and From agents first; the project groups wait behind Show more.
  const projectsHidden = isRustDaemonAdapterBuild && !showAllProjects;
  const workspacesCollapsed = useSidebarCollapsedSectionsStore(
    (state) => state.collapsedWorkspaces,
  );
  // Rust builds put the Workspaces header above every section, so folding it folds them all.
  const sectionsFolded = isRustDaemonAdapterBuild && workspacesCollapsed;

  const manualSort = useSidebarViewStore((state) => state.workspaceSort === "manual");
  const showPromptTimestamp = useSidebarViewStore((state) => state.workspaceSort === "lastPrompt");
  const getWorkspaceOrder = useSidebarOrderStore((state) => state.getWorkspaceOrder);
  const setWorkspaceOrder = useSidebarOrderStore((state) => state.setWorkspaceOrder);
  const getProjectOrder = useSidebarOrderStore((state) => state.getProjectOrder);
  const setProjectOrder = useSidebarOrderStore((state) => state.setProjectOrder);

  const selectionEnabled = useSidebarWorkspaceHighlightEnabled(pathname);
  const activeWorkspaceSelection = useSidebarSelectedWorkspace();
  const { pinnedChats, unpinnedUnownedWorkspaces } = pinnedGroups;
  const noProjectCollapsed = useSidebarCollapsedSectionsStore((state) =>
    state.collapsedWorkspaceGroupKeys.has(NO_PROJECT_GROUP_KEY),
  );
  const [noProjectWorkspacesExpanded, setNoProjectWorkspacesExpanded] = useState(false);
  const toggleNoProjectWorkspacesExpanded = useCallback(
    () => setNoProjectWorkspacesExpanded((current) => !current),
    [],
  );
  const hiddenProjectWorkspaceCount = useMemo(
    () =>
      unpinnedUnownedWorkspaces.length +
      unpinnedProjects.reduce((count, project) => count + project.workspaces.length, 0),
    [unpinnedProjects, unpinnedUnownedWorkspaces],
  );
  const [pinnedChatsExpanded, setPinnedChatsExpanded] = useState(false);
  const togglePinnedChatsExpanded = useCallback(
    () => setPinnedChatsExpanded((current) => !current),
    [],
  );
  const [expandedProjectKeys, setExpandedProjectKeys] = useState<ReadonlySet<string>>(
    () => new Set(),
  );
  const toggleProjectWorkspacesExpanded = useCallback((projectViewKey: string) => {
    setExpandedProjectKeys((current) => {
      const next = new Set(current);
      if (!next.delete(projectViewKey)) next.add(projectViewKey);
      return next;
    });
  }, []);
  // Rust builds show a project's whole remainder: its busy and recent rows already moved up.
  const visibilityPolicy = useMemo(
    () =>
      isRustDaemonAdapterBuild
        ? SHOW_ALL_POLICY
        : createWorkspaceVisibilityPolicy<SidebarWorkspacePlacement>(workspaceEntriesByKey),
    [workspaceEntriesByKey],
  );
  const {
    leadingItem: leadingPinnedChat,
    visibleItems: visiblePinnedChats,
    canToggle: canTogglePinnedChats,
    hiddenCount: hiddenPinnedChatCount,
  } = useLimitedSidebarGroup({
    items: pinnedChats,
    selection: selectionEnabled ? activeWorkspaceSelection : null,
    expanded: pinnedChatsExpanded,
    collapsed: pinnedCollapsed,
  });
  // The open workspace's row stays under a folded Workspaces header, from the rows it folds.
  const workspacesPeek = useMemo(() => {
    if (!workspacesCollapsed) return null;
    const projectRows = [
      ...unpinnedUnownedWorkspaces,
      ...unpinnedProjects.flatMap((project) => project.workspaces),
    ];
    return selectCollapsedRow(
      sectionsFolded
        ? [
            ...flattenSectionGroups(favorites),
            ...pinnedChats,
            ...flattenSectionGroups(recent),
            ...flattenSectionGroups(fromAgents),
            ...projectRows,
          ]
        : projectRows,
      selectionEnabled ? activeWorkspaceSelection : null,
    );
  }, [
    activeWorkspaceSelection,
    favorites,
    fromAgents,
    pinnedChats,
    recent,
    sectionsFolded,
    selectionEnabled,
    unpinnedProjects,
    unpinnedUnownedWorkspaces,
    workspacesCollapsed,
  ]);

  // What Fold all acts on: the projects this list shows, read when the command runs.
  const projectByViewKey = useMemo(
    () => new Map(projects.map((project) => [project.viewKey, project])),
    [projects],
  );
  const serverIds = useMemo(
    () => Array.from(new Set(Array.from(workspaceEntriesByKey.values(), (e) => e.serverId))),
    [workspaceEntriesByKey],
  );
  const hostStatusByServerId = useHostRuntimeConnectionStatuses(serverIds);
  // A project header's indicator is per section: its latest workspace among the ones that section
  // lists, so a running workspace in Recent does not show on the same project's header in Show more.
  const entriesOf = useCallback(
    (placements: readonly { workspaceKey: string }[]) =>
      placements.flatMap((placement) => {
        const entry = workspaceEntriesByKey.get(placement.workspaceKey);
        return entry ? [entry] : [];
      }),
    [workspaceEntriesByKey],
  );
  const favoritesIndicatorByViewKey = useMemo(
    () =>
      headerIndicatorsByKey(
        favorites.map((group) => ({
          key: group.projectViewKey,
          workspaces: entriesOf(group.workspaces),
        })),
        hostStatusByServerId,
      ),
    [favorites, entriesOf, hostStatusByServerId],
  );
  const recentIndicatorByViewKey = useMemo(
    () =>
      headerIndicatorsByKey(
        recent.map((group) => ({
          key: group.projectViewKey,
          workspaces: entriesOf(group.workspaces),
        })),
        hostStatusByServerId,
      ),
    [recent, entriesOf, hostStatusByServerId],
  );
  const fromAgentsIndicatorByViewKey = useMemo(
    () =>
      headerIndicatorsByKey(
        fromAgents.map((group) => ({
          key: group.projectViewKey,
          workspaces: entriesOf(group.workspaces),
        })),
        hostStatusByServerId,
      ),
    [fromAgents, entriesOf, hostStatusByServerId],
  );
  // Show more lists the project's workspaces the sections above it do not, so its header reads those.
  const indicatorByViewKey = useMemo(
    () =>
      headerIndicatorsByKey(
        unpinnedProjects.map((project) => ({
          key: project.viewKey,
          workspaces: entriesOf(project.workspaces),
        })),
        hostStatusByServerId,
      ),
    [unpinnedProjects, entriesOf, hostStatusByServerId],
  );
  // What Fold all and Unfold all act on: the project rows on screen. A collapsed section, Show
  // more while closed, and the project list behind a filter's empty state draw none.
  // A folded Workspaces header hides its rows the same way; the global actions still reach them.
  const showsProjectList = !projectsHidden && !sidebarFilterEmpty;
  const foldTargets = useMemo<SidebarFoldTargets>(
    () => ({
      favorites:
        favoritesCollapsed || sectionsFolded ? [] : favorites.map((group) => group.projectAliases),
      recent: recentCollapsed || sectionsFolded ? [] : recent.map((group) => group.projectAliases),
      fromAgents:
        fromAgentsCollapsed || sectionsFolded
          ? []
          : fromAgents.map((group) => group.projectAliases),
      projects:
        showsProjectList && !workspacesCollapsed
          ? unpinnedProjects.map((project) => project.aliases)
          : [],
    }),
    [
      favorites,
      favoritesCollapsed,
      recent,
      recentCollapsed,
      fromAgents,
      fromAgentsCollapsed,
      sectionsFolded,
      unpinnedProjects,
      showsProjectList,
      workspacesCollapsed,
    ],
  );
  const allFoldTargets = useMemo<SidebarFoldTargets>(
    () => ({
      favorites: favorites.map((group) => group.projectAliases),
      recent: recent.map((group) => group.projectAliases),
      fromAgents: fromAgents.map((group) => group.projectAliases),
      projects: showsProjectList ? unpinnedProjects.map((project) => project.aliases) : [],
    }),
    [favorites, recent, fromAgents, unpinnedProjects, showsProjectList],
  );
  useEffect(
    () =>
      publishSidebarFoldTargets(foldTargets, allFoldTargets, {
        favorites: favorites.length > 0,
        recent: recent.length > 0,
        fromAgents: fromAgents.length > 0,
      }),
    [allFoldTargets, favorites.length, foldTargets, recent.length, fromAgents.length],
  );

  const visibleOrderInput = {
    favorites,
    favoritesCollapsed,
    foldedFavoriteProjectKeys,
    recent,
    recentCollapsed,
    foldedRecentProjectKeys,
    fromAgents,
    fromAgentsCollapsed,
    foldedFromAgentsProjectKeys,
    projectsHidden,
    sectionsFolded,
    workspacesCollapsed,
    workspacesPeek,
    leadingPinnedChat,
    visiblePinnedChats,
    unpinnedUnownedWorkspaces,
    noProjectCollapsed,
    noProjectWorkspacesExpanded,
    unpinnedProjects,
    collapsedProjectKeys,
    expandedProjectKeys,
    visibilityPolicy,
    selectionEnabled,
    activeWorkspaceSelection,
  };
  const visibleOrderInputRef = useRef(visibleOrderInput);
  visibleOrderInputRef.current = visibleOrderInput;

  useEffect(() => {
    return registerSidebarVisibleWorkspaceKeysReader(() => {
      const current = visibleOrderInputRef.current;
      const keys: string[] = [];
      if (!current.sectionsFolded) {
        if (!current.favoritesCollapsed) {
          for (const item of unfoldedSectionWorkspaces(
            current.favorites,
            current.foldedFavoriteProjectKeys,
          )) {
            keys.push(item.workspaceKey);
          }
        }
        if (current.leadingPinnedChat) keys.push(current.leadingPinnedChat.workspaceKey);
        for (const item of current.visiblePinnedChats) {
          keys.push(item.workspaceKey);
        }
        if (!current.recentCollapsed) {
          for (const item of unfoldedSectionWorkspaces(
            current.recent,
            current.foldedRecentProjectKeys,
          )) {
            keys.push(item.workspaceKey);
          }
        }
        if (!current.fromAgentsCollapsed) {
          for (const item of unfoldedSectionWorkspaces(
            current.fromAgents,
            current.foldedFromAgentsProjectKeys,
          )) {
            keys.push(item.workspaceKey);
          }
        }
      }
      if (current.workspacesPeek) {
        keys.push(current.workspacesPeek.workspaceKey);
        return keys;
      }
      if (current.workspacesCollapsed || current.projectsHidden) return keys;
      const policy = current.visibilityPolicy;
      const selection = current.selectionEnabled ? current.activeWorkspaceSelection : null;
      const groups = [
        {
          items: current.unpinnedUnownedWorkspaces,
          expanded: current.noProjectWorkspacesExpanded,
          collapsed: current.noProjectCollapsed,
        },
        ...current.unpinnedProjects.map((project) => ({
          items: project.workspaces,
          expanded: current.expandedProjectKeys.has(project.viewKey),
          collapsed: current.collapsedProjectKeys.has(project.viewKey),
        })),
      ];
      for (const group of groups) {
        const { leadingItem, visibleItems } = selectSidebarGroupVisibility({
          ...group,
          selection,
          policy,
        });
        if (leadingItem) keys.push(leadingItem.workspaceKey);
        for (const item of visibleItems) {
          keys.push(item.workspaceKey);
        }
      }
      return keys;
    });
  }, []);

  useEffect(() => {
    const timeouts = creatingWorkspaceTimeoutsRef.current;
    return () => {
      for (const timeout of timeouts.values()) {
        clearTimeout(timeout);
      }
      timeouts.clear();
    };
  }, []);

  useEffect(() => {
    if (creatingWorkspaceIds.size === 0) {
      return;
    }

    const visibleWorkspaceIds = new Set<string>();
    for (const project of projects) {
      for (const workspace of project.workspaces) {
        visibleWorkspaceIds.add(workspace.workspaceId);
      }
    }

    const removedWorkspaceIds = Array.from(creatingWorkspaceIds).filter(
      (workspaceId) => !visibleWorkspaceIds.has(workspaceId),
    );
    if (removedWorkspaceIds.length === 0) {
      return;
    }

    for (const workspaceId of removedWorkspaceIds) {
      const timeout = creatingWorkspaceTimeoutsRef.current.get(workspaceId);
      if (timeout) {
        clearTimeout(timeout);
        creatingWorkspaceTimeoutsRef.current.delete(workspaceId);
      }
    }

    setCreatingWorkspaceIds((current) => {
      const next = new Set(current);
      for (const workspaceId of removedWorkspaceIds) {
        next.delete(workspaceId);
      }
      return next;
    });
  }, [creatingWorkspaceIds, projects]);

  const handleProjectDragEnd = useCallback(
    (reorderedProjects: SidebarProjectEntry[]) => {
      const reorderedProjectKeys = reorderedProjects.map((project) => project.viewKey);
      const currentProjectOrder = getProjectOrder();
      if (
        !hasVisibleOrderChanged({
          currentOrder: currentProjectOrder,
          reorderedVisibleKeys: reorderedProjectKeys,
        })
      ) {
        return;
      }

      setProjectOrder(
        mergeWithRemainder({
          currentOrder: currentProjectOrder,
          reorderedVisibleKeys: reorderedProjectKeys,
        }),
      );
    },
    [getProjectOrder, setProjectOrder],
  );

  const handleWorkspaceReorder = useCallback(
    (projectViewKey: string, reorderedWorkspaces: SidebarWorkspacePlacement[]) => {
      const reorderedWorkspaceKeys = reorderedWorkspaces.map((workspace) => workspace.workspaceKey);
      const currentWorkspaceOrder = getWorkspaceOrder(projectViewKey);
      if (
        !hasVisibleOrderChanged({
          currentOrder: currentWorkspaceOrder,
          reorderedVisibleKeys: reorderedWorkspaceKeys,
        })
      ) {
        return;
      }

      setWorkspaceOrder(
        projectViewKey,
        mergeWithRemainder({
          currentOrder: currentWorkspaceOrder,
          reorderedVisibleKeys: reorderedWorkspaceKeys,
        }),
      );
    },
    [getWorkspaceOrder, setWorkspaceOrder],
  );

  const handleWorktreeCreated = useCallback((workspaceId: string) => {
    setCreatingWorkspaceIds((current) => {
      const next = new Set(current);
      next.add(workspaceId);
      return next;
    });
    const existingTimeout = creatingWorkspaceTimeoutsRef.current.get(workspaceId);
    if (existingTimeout) {
      clearTimeout(existingTimeout);
    }
    creatingWorkspaceTimeoutsRef.current.set(
      workspaceId,
      setTimeout(() => {
        creatingWorkspaceTimeoutsRef.current.delete(workspaceId);
        setCreatingWorkspaceIds((current) => {
          if (!current.has(workspaceId)) {
            return current;
          }
          const next = new Set(current);
          next.delete(workspaceId);
          return next;
        });
      }, 3000),
    );
  }, []);

  const renderProjectBlock = useCallback(
    (
      item: SidebarProjectEntry,
      dragState: {
        drag: () => void;
        isDragging: boolean;
        dragHandleProps?: DraggableRenderItemInfo<SidebarProjectEntry>["dragHandleProps"];
      },
    ) => {
      return (
        <MemoProjectBlock
          key={item.viewKey}
          project={item}
          workspaceEntriesByKey={workspaceEntriesByKey}
          // An expanded project shows its workspaces' own status, so the header drops its dot.
          foldedIndicator={headerIndicatorShownWhen(
            indicatorByViewKey.get(item.viewKey) ?? null,
            collapsedProjectKeys.has(item.viewKey),
          )}
          collapsed={collapsedProjectKeys.has(item.viewKey)}
          displayName={item.projectName}
          iconDataUri={projectIconByProjectViewKey.get(item.viewKey) ?? null}
          selectionEnabled={selectionEnabled}
          showShortcutBadges={showShortcutBadges}
          shortcutIndexByWorkspaceKey={shortcutIndexByWorkspaceKey}
          onToggleCollapsed={onToggleProjectCollapsed}
          visibilityPolicy={visibilityPolicy}
          workspacesExpanded={expandedProjectKeys.has(item.viewKey)}
          onToggleWorkspacesExpanded={toggleProjectWorkspacesExpanded}
          onWorkspacePress={onWorkspacePress}
          manualSort={manualSort}
          showPromptTimestamp={showPromptTimestamp}
          parentGestureRef={parentGestureRef}
          onWorkspaceReorder={handleWorkspaceReorder}
          useNestable={platformIsNative}
          dragGestureHostActive={dragGestureHostActive}
          onWorktreeCreated={handleWorktreeCreated}
          drag={dragState.drag}
          isDragging={dragState.isDragging}
          dragHandleProps={dragState.dragHandleProps}
          creatingWorkspaceIds={creatingWorkspaceIds}
          activeWorkspaceSelection={activeWorkspaceSelection}
          hostBadgeByServerId={hostBadgeByServerId}
          supportsMultiplicityByServerId={supportsMultiplicityByServerId}
          supportsPinningByServerId={supportsPinningByServerId}
          onToggleWorkspacePin={onToggleWorkspacePin}
        />
      );
    },
    [
      collapsedProjectKeys,
      expandedProjectKeys,
      visibilityPolicy,
      toggleProjectWorkspacesExpanded,
      activeWorkspaceSelection,
      handleWorktreeCreated,
      manualSort,
      showPromptTimestamp,
      parentGestureRef,
      dragGestureHostActive,
      handleWorkspaceReorder,
      hostBadgeByServerId,
      supportsMultiplicityByServerId,
      supportsPinningByServerId,
      onToggleWorkspacePin,
      onWorkspacePress,
      onToggleProjectCollapsed,
      projectIconByProjectViewKey,
      selectionEnabled,
      shortcutIndexByWorkspaceKey,
      showShortcutBadges,
      workspaceEntriesByKey,
      indicatorByViewKey,
      creatingWorkspaceIds,
    ],
  );

  const renderProject = useCallback(
    ({ item, drag, isActive, dragHandleProps }: DraggableRenderItemInfo<SidebarProjectEntry>) =>
      renderProjectBlock(item, { drag, isDragging: isActive, dragHandleProps }),
    [renderProjectBlock],
  );

  // A row that names its project, for rows with no project header above them.
  const renderLabelledRow = useCallback(
    (
      workspace: SidebarWorkspacePlacement,
      input?: {
        drag?: () => void;
        isDragging?: boolean;
        dragHandleProps?: DraggableListDragHandleProps;
        /** Rows under a project label in a section: no project name or icon. */
        underProjectLabel?: boolean;
        /** From agents: a second line names the agent that made the workspace. */
        showOriginAgent?: boolean;
      },
    ) => (
      <MemoWorkspaceRowItem
        key={workspace.workspaceKey}
        workspace={workspace}
        workspaceEntry={workspaceEntriesByKey.get(workspace.workspaceKey) ?? null}
        hostBadge={hostBadgeByServerId.get(workspace.serverId) ?? null}
        leadingProjectName={input?.underProjectLabel ? null : workspace.projectName}
        leadingProjectIconDataUri={
          input?.underProjectLabel
            ? null
            : projectIconForViewKey(projectIconByProjectViewKey, workspace.projectViewKey)
        }
        shortcutNumber={shortcutIndexByWorkspaceKey.get(workspace.workspaceKey) ?? null}
        showShortcutBadge={showShortcutBadges}
        canPin={supportsPinningByServerId.get(workspace.serverId) === true}
        onToggleWorkspacePin={onToggleWorkspacePin}
        isCreating={creatingWorkspaceIds.has(workspace.workspaceId)}
        showOriginAgent={input?.showOriginAgent ?? false}
        selectionEnabled={selectionEnabled}
        activeWorkspaceSelection={activeWorkspaceSelection}
        onWorkspacePress={onWorkspacePress}
        drag={input?.drag}
        isDragging={input?.isDragging}
        dragHandleProps={input?.dragHandleProps}
      />
    ),
    [
      activeWorkspaceSelection,
      creatingWorkspaceIds,
      hostBadgeByServerId,
      onWorkspacePress,
      selectionEnabled,
      shortcutIndexByWorkspaceKey,
      showShortcutBadges,
      supportsPinningByServerId,
      onToggleWorkspacePin,
      projectIconByProjectViewKey,
      workspaceEntriesByKey,
    ],
  );

  const renderSectionRow = useCallback(
    (workspace: SidebarWorkspacePlacement) =>
      renderLabelledRow(workspace, { underProjectLabel: true }),
    [renderLabelledRow],
  );

  const renderFromAgentsRow = useCallback(
    (workspace: SidebarWorkspacePlacement) =>
      renderLabelledRow(workspace, { underProjectLabel: true, showOriginAgent: true }),
    [renderLabelledRow],
  );

  const renderPinnedChat = useCallback(
    ({
      item: workspace,
      drag,
      isActive,
      dragHandleProps,
    }: DraggableRenderItemInfo<SidebarWorkspacePlacement>) => {
      return renderLabelledRow(workspace, {
        drag,
        isDragging: isActive,
        dragHandleProps,
      });
    },
    [renderLabelledRow],
  );

  // FORK(sidebar-sections): the No project group sits above the projects, outside their drag
  // list (it is not a project to reorder), and behind the same Show more on Rust builds.
  const projectList = (
    <>
      <MemoNoProjectBlock
        workspaces={unpinnedUnownedWorkspaces}
        workspaceEntriesByKey={workspaceEntriesByKey}
        visibilityPolicy={visibilityPolicy}
        collapsed={noProjectCollapsed}
        workspacesExpanded={noProjectWorkspacesExpanded}
        onToggleWorkspacesExpanded={toggleNoProjectWorkspacesExpanded}
        selectionEnabled={selectionEnabled}
        showShortcutBadges={showShortcutBadges}
        shortcutIndexByWorkspaceKey={shortcutIndexByWorkspaceKey}
        onWorkspacePress={onWorkspacePress}
        activeWorkspaceSelection={activeWorkspaceSelection}
        hostBadgeByServerId={hostBadgeByServerId}
        supportsPinningByServerId={supportsPinningByServerId}
        onToggleWorkspacePin={onToggleWorkspacePin}
      />
      <DraggableList
        testID="sidebar-project-list"
        data={unpinnedProjects}
        keyExtractor={projectViewKeyExtractor}
        renderItem={renderProject}
        onDragEnd={handleProjectDragEnd}
        extraData={activeWorkspaceSelectionKey(activeWorkspaceSelection)}
        scrollEnabled={false}
        useDragHandle
        nestable={platformIsNative}
        simultaneousGestureRef={parentGestureRef}
        gestureHostPresented={dragGestureHostActive}
        containerStyle={styles.projectListContainer}
      />
    </>
  );
  let projectBody: ReactElement;
  if (showsProjectEmptyState(projects, unpinnedUnownedWorkspaces)) {
    projectBody = (
      <SidebarProjectEmptyState onAddProject={onAddProject} onImportSession={onImportSession} />
    );
  } else if (isRustDaemonAdapterBuild) {
    projectBody = (
      <>
        <View style={styles.showMoreRow}>
          <View style={styles.showMoreToggle}>
            <SidebarShowMoreLink
              expanded={!projectsHidden}
              hiddenCount={hiddenProjectWorkspaceCount}
              onPress={toggleShowAllProjects}
              testID="sidebar-projects-show-more"
            />
          </View>
          <SidebarFoldMenu section="projects" testID="sidebar-projects-show-more-fold-menu" />
        </View>
        {projectsHidden ? null : projectList}
      </>
    );
  } else {
    projectBody = projectList;
  }

  const showWorkspacesHeader = shouldShowWorkspacesHeader({
    projects: countUnpinnedGroups(unpinnedProjects, unpinnedUnownedWorkspaces),
    sections: favorites.length + pinnedChats.length + recent.length + fromAgents.length,
    filters: [
      hasActiveHostFilter,
      hasActiveProjectFilter,
      hasActiveLabelFilter,
      sidebarFilterEmpty,
    ],
    emptyState: showsProjectEmptyState(projects, unpinnedUnownedWorkspaces),
  });
  const headerOnTop = isRustDaemonAdapterBuild && showWorkspacesHeader;
  const rules = sectionRules({
    headerOnTop,
    favorites: favorites.length > 0,
    pinned: pinnedChats.length > 0,
    recent: recent.length > 0,
    fromAgents: fromAgents.length > 0,
  });
  const workspacesPeekBody = workspacesPeek ? (
    <SidebarSectionBody first="row" last="row">
      {renderLabelledRow(workspacesPeek)}
    </SidebarSectionBody>
  ) : null;

  const favoritesSection = (
    <SidebarSectionList
      title={t("rustV2.workspaceList.favorites")}
      testID="sidebar-favorites-section"
      section="favorites"
      ruled={rules.favorites}
      collapsed={favoritesCollapsed}
      onToggle={toggleFavoritesCollapsed}
      groups={favorites}
      renderRow={renderSectionRow}
      foldedProjectKeys={foldedFavoriteProjectKeys}
      onToggleProjectFold={toggleSectionProjectFold}
      projectIconByProjectViewKey={projectIconByProjectViewKey}
      projectByViewKey={projectByViewKey}
      indicatorByViewKey={favoritesIndicatorByViewKey}
      supportsMultiplicityByServerId={supportsMultiplicityByServerId}
      activeWorkspaceSelection={activeWorkspaceSelection}
      onWorkspacePress={onWorkspacePress}
      onWorktreeCreated={handleWorktreeCreated}
    />
  );
  const pinnedSection =
    pinnedChats.length > 0 ? (
      <View testID="sidebar-pinned-section">
        <SidebarSectionHeader
          title={t("sidebar.pinned.title")}
          collapsed={pinnedCollapsed}
          onToggle={togglePinnedCollapsed}
          ruled={rules.pinned}
          testID="sidebar-pinned-section-header"
        />
        {pinnedCollapsed && !leadingPinnedChat ? null : (
          <SidebarSectionBody first="row" last={canTogglePinnedChats ? "link" : "row"}>
            {leadingPinnedChat ? renderLabelledRow(leadingPinnedChat) : null}
            {pinnedCollapsed ? null : (
              <DraggableList
                testID="sidebar-pinned-list"
                data={visiblePinnedChats}
                keyExtractor={workspaceKeyExtractor}
                renderItem={renderPinnedChat}
                onDragEnd={onPinnedWorkspaceReorder}
                extraData={activeWorkspaceSelectionKey(activeWorkspaceSelection)}
                scrollEnabled={false}
                useDragHandle
                nestable={platformIsNative}
                simultaneousGestureRef={parentGestureRef}
                gestureHostPresented={dragGestureHostActive}
                containerStyle={styles.workspaceListContainer}
              />
            )}
            {canTogglePinnedChats ? (
              <SidebarShowMoreLink
                expanded={pinnedChatsExpanded}
                hiddenCount={hiddenPinnedChatCount}
                onPress={togglePinnedChatsExpanded}
                testID="sidebar-pinned-show-more"
              />
            ) : null}
          </SidebarSectionBody>
        )}
      </View>
    ) : null;
  const recentSection = (
    <SidebarSectionList
      title={t("rustV2.workspaceList.recent")}
      testID="sidebar-recent-section"
      section="recent"
      ruled={rules.recent}
      collapsed={recentCollapsed}
      onToggle={toggleRecentCollapsed}
      groups={recent}
      renderRow={renderSectionRow}
      foldedProjectKeys={foldedRecentProjectKeys}
      onToggleProjectFold={toggleSectionProjectFold}
      projectIconByProjectViewKey={projectIconByProjectViewKey}
      projectByViewKey={projectByViewKey}
      indicatorByViewKey={recentIndicatorByViewKey}
      supportsMultiplicityByServerId={supportsMultiplicityByServerId}
      activeWorkspaceSelection={activeWorkspaceSelection}
      onWorkspacePress={onWorkspacePress}
      onWorktreeCreated={handleWorktreeCreated}
    />
  );
  // FORK(sidebar-from-agents): workspaces other agents made, from the Rust workspace's origin.
  const fromAgentsSection = (
    <SidebarSectionList
      title={t("rustV2.workspaceList.fromAgents")}
      testID="sidebar-from-agents-section"
      section="fromAgents"
      ruled={rules.fromAgents}
      collapsed={fromAgentsCollapsed}
      onToggle={toggleFromAgentsCollapsed}
      groups={fromAgents}
      renderRow={renderFromAgentsRow}
      foldedProjectKeys={foldedFromAgentsProjectKeys}
      onToggleProjectFold={toggleSectionProjectFold}
      projectIconByProjectViewKey={projectIconByProjectViewKey}
      projectByViewKey={projectByViewKey}
      indicatorByViewKey={fromAgentsIndicatorByViewKey}
      supportsMultiplicityByServerId={supportsMultiplicityByServerId}
      activeWorkspaceSelection={activeWorkspaceSelection}
      onWorkspacePress={onWorkspacePress}
      onWorktreeCreated={handleWorktreeCreated}
    />
  );

  const content = renderProjectModeSections({
    favorites: favoritesSection,
    pinned: pinnedSection,
    recent: recentSection,
    fromAgents: fromAgentsSection,
    workspaces: sidebarFilterEmpty ? <SidebarFilterEmptyState /> : projectBody,
    workspacesPeek: workspacesPeekBody,
    showWorkspacesHeader,
    headerOnTop,
    workspacesHeaderRuled: rules.workspaces,
    workspacesCollapsed,
  });

  return (
    <View style={styles.container}>
      <SidebarListScroll leading={leading} testID="sidebar-project-workspace-list-scroll">
        {content}
      </SidebarListScroll>
    </View>
  );
}

/**
 * The Workspaces header carries the display menu, which is the only way back out of a filter, so
 * it stays for as long as a filter is what emptied the list. It is absent only when the sidebar is
 * genuinely empty, where a section heading would sit over nothing. Every filter that can empty the
 * list needs a term in `filtered`: a project filter pinned to a project whose chats are all pinned
 * leaves no project rows, and without its term the header would go with it, taking the only route
 * back to the filter page. Rust builds put the header above every section, so a row in any of
 * them keeps it.
 */
function shouldShowWorkspacesHeader(input: {
  projects: number;
  sections: number;
  /** Any active filter keeps the header, the only way back out of the filter. */
  filters: readonly boolean[];
  /** The add-project rows sit under the header, as upstream draws them. */
  emptyState: boolean;
}): boolean {
  const rows = isRustDaemonAdapterBuild ? input.projects + input.sections : input.projects;
  return rows > 0 || input.emptyState || input.filters.some(Boolean);
}

/** A group is a project, or the No project group. */
function countUnpinnedGroups(
  unpinnedProjects: readonly unknown[],
  unpinnedUnownedWorkspaces: readonly unknown[],
): number {
  return unpinnedProjects.length + (unpinnedUnownedWorkspaces.length > 0 ? 1 : 0);
}

/**
 * With no projects, the section offers to add one unless workspaces with no project are left
 * outside Pinned; pinning every one of them leaves the offer in place of an empty group.
 */
function showsProjectEmptyState(
  projects: readonly unknown[],
  unpinnedUnownedWorkspaces: readonly unknown[],
): boolean {
  return projects.length === 0 && unpinnedUnownedWorkspaces.length === 0;
}

/** A section header draws its rule unless nothing sits above it and the nav separator does. */
function sectionRules(input: {
  headerOnTop: boolean;
  favorites: boolean;
  pinned: boolean;
  recent: boolean;
  fromAgents: boolean;
}) {
  return {
    favorites: input.headerOnTop,
    pinned: input.headerOnTop || input.favorites,
    recent: input.headerOnTop || input.favorites || input.pinned,
    fromAgents: input.headerOnTop || input.favorites || input.pinned || input.recent,
    workspaces:
      !input.headerOnTop && (input.favorites || input.pinned || input.recent || input.fromAgents),
  };
}

/**
 * Project mode's sections in order. Rust builds put the Workspaces header above every section,
 * since all of them are workspaces, and folding it folds them all. Elsewhere it heads the project
 * groups below Favorites, Pinned, Recent and From agents. A folded header keeps the open
 * workspace's row.
 */
function renderProjectModeSections({
  favorites,
  pinned,
  recent,
  fromAgents,
  workspaces,
  workspacesPeek,
  showWorkspacesHeader,
  headerOnTop,
  workspacesHeaderRuled,
  workspacesCollapsed,
}: {
  leading?: ReactNode;
  favorites: ReactNode;
  pinned: ReactNode;
  recent: ReactNode;
  fromAgents: ReactNode;
  /** The project groups, or the empty state that stands in for them. */
  workspaces: ReactNode;
  workspacesPeek: ReactNode;
  showWorkspacesHeader: boolean;
  headerOnTop: boolean;
  workspacesHeaderRuled: boolean;
  workspacesCollapsed: boolean;
}): ReactElement {
  if (!showWorkspacesHeader) {
    return (
      <>
        {favorites}
        {pinned}
        {recent}
        {fromAgents}
        {workspaces}
      </>
    );
  }
  // Rust builds open the project groups with the Show more link.
  const workspacesBody = (
    <SidebarSectionBody first={headerOnTop ? "link" : "groupHeader"}>
      {workspaces}
    </SidebarSectionBody>
  );
  if (headerOnTop) {
    return (
      <>
        <WorkspacesSectionHeader ruled={false} peek={workspacesPeek !== null} />
        {workspacesCollapsed ? (
          workspacesPeek
        ) : (
          <>
            {favorites}
            {pinned}
            {recent}
            {fromAgents}
            {workspacesBody}
          </>
        )}
      </>
    );
  }
  return (
    <>
      {favorites}
      {pinned}
      {recent}
      {fromAgents}
      <WorkspacesSectionHeader ruled={workspacesHeaderRuled} peek={workspacesPeek !== null} />
      {workspacesCollapsed ? workspacesPeek : workspacesBody}
    </>
  );
}

const styles = StyleSheet.create((theme) => ({
  toastArea: {
    position: "absolute",
    top: 0,
    left: 0,
    right: 0,
  },
  container: {
    flex: 1,
  },
  listArea: {
    flex: 1,
    minHeight: 0,
  },
  projectListContainer: {
    width: "100%",
  },
  showMoreRow: {
    flexDirection: "row",
    alignItems: "center",
    paddingRight: 8,
  },
  showMoreToggle: {
    flex: 1,
    minWidth: 0,
  },
  workspaceListContainer: {},
  // Layered over `sidebarGroupStyles.header`: the shortcut badge is placed against this row.
  projectRow: {
    position: "relative",
    justifyContent: "space-between",
  },
  projectRowDragging: {
    backgroundColor: theme.colors.surfaceSidebarSelected,
    borderWidth: 1,
    borderColor: theme.colors.border,
    transform: [{ scale: 1.02 }],
    zIndex: 3,
    ...theme.shadow.md,
  },
  headerStatusSlot: {
    width: 18,
    height: 20,
    alignItems: "center",
    justifyContent: "center",
    flexShrink: 0,
  },
  headerBadgeDot: (bucket: Exclude<SidebarStateBucket, "done">) => ({
    width: 8,
    height: 8,
    borderRadius: 4,
    backgroundColor: getStatusDotColor({ theme, bucket }) ?? theme.colors.foregroundMuted,
  }),
  projectRowLeft: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    flex: 1,
    minWidth: 0,
  },
  projectTitleGroup: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    flex: 1,
    minWidth: 0,
  },
  projectActionButton: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[1],
    paddingHorizontal: theme.spacing[2],
    paddingVertical: theme.spacing[1],
    borderRadius: theme.borderRadius.md,
    flexShrink: 0,
  },
  projectActionButtonHovered: {
    backgroundColor: theme.colors.surfaceSidebarHover,
  },
  projectActionButtonText: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  projectIconActionButton: {
    width: bySizing({ touch: TOUCH_TARGET, pointer: 24 }),
    height: bySizing({ touch: TOUCH_TARGET, pointer: 24 }),
    alignItems: "center",
    justifyContent: "center",
    flexShrink: 0,
  },
  projectIconActionVisual: {
    width: bySizing({ touch: 28, pointer: 24 }),
    height: bySizing({ touch: 28, pointer: 24 }),
    borderRadius: theme.borderRadius.md,
    alignItems: "center",
    justifyContent: "center",
  },
  projectIconActionButtonHovered: {
    backgroundColor: theme.colors.surfaceSidebarHover,
  },
  projectIconActionButtonDisabled: {
    opacity: theme.opacity[50],
  },
  projectIconActionButtonHidden: {
    opacity: 0,
  },
  projectTrailingActions: {
    flexDirection: "row",
    alignItems: "center",
    gap: 2,
    flexShrink: 0,
  },
  projectTrailingControlSlot: {
    width: bySizing({ touch: TOUCH_TARGET, pointer: 24 }),
    height: bySizing({ touch: TOUCH_TARGET, pointer: 24 }),
    marginRight: bySizing({ touch: TRAILING_GLYPH_INSET - TOUCH_TARGET / 2, pointer: 0 }),
    alignItems: "center",
    justifyContent: "center",
    flexShrink: 0,
  },
  projectActionTooltipRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  projectActionTooltipText: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
  projectShortcutBadgeOverlay: {
    position: "absolute",
    top: theme.spacing[2] + 1,
    right: theme.spacing[2],
  },
  workspaceRow: {
    minHeight: density.rowHeight,
    marginBottom: theme.spacing[0.5],
    paddingVertical: theme.spacing[2],
    paddingLeft: theme.spacing[2],
    paddingRight: SIDEBAR_CONTENT_END_INSET,
    borderRadius: theme.borderRadius.lg,
    flexDirection: "column",
    alignItems: "stretch",
    justifyContent: "center",
    gap: theme.spacing[1],
    userSelect: "none",
  },
  workspaceRowMain: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: theme.spacing[2],
    width: "100%",
  },
  workspaceRowLeft: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    flex: 1,
    minWidth: 0,
  },
  workspaceRowRight: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    flexShrink: 0,
  },
  workspaceRowHovered: {
    backgroundColor: theme.colors.surfaceSidebarHover,
  },
  workspaceRowPressed: {
    backgroundColor: theme.colors.surfaceSidebarSelected,
  },
  workspaceRowDragging: {
    backgroundColor: theme.colors.surfaceSidebarSelected,
    borderWidth: 1,
    borderColor: theme.colors.border,
    transform: [{ scale: 1.02 }],
    zIndex: 3,
    ...theme.shadow.md,
  },
  sidebarRowSelected: {
    backgroundColor: theme.colors.surfaceSidebarSelected,
  },
  workspaceRowContainer: {
    position: "relative",
  },
  workspaceStatusDot: {
    position: "relative",
    width: WORKSPACE_STATUS_DOT_WIDTH,
    height: 16,
    borderRadius: theme.borderRadius.full,
    flexShrink: 0,
    alignItems: "center",
    justifyContent: "center",
  },
  workspaceArchivingOverlay: {
    ...StyleSheet.absoluteFill,
    borderRadius: theme.borderRadius.lg,
    backgroundColor: `${theme.colors.surface0}cc`,
    alignItems: "center",
    justifyContent: "center",
    flexDirection: "row",
    gap: theme.spacing[2],
    zIndex: 1,
  },
  workspaceArchivingText: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
    fontWeight: "600",
  },
  workspaceBranchText: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
    fontWeight: "400",
    lineHeight: 20,
    opacity: 0.76,
    flex: 1,
    minWidth: 0,
  },
  workspaceBranchTextCreating: {
    opacity: 0.92,
  },
  workspaceBranchTextHovered: {
    opacity: 1,
  },
  workspacePrBadgeRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    paddingLeft: WORKSPACE_STATUS_DOT_WIDTH + theme.spacing[2],
  },
  workspaceCreatingText: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
    flexShrink: 0,
  },
  kebabButton: {
    padding: 2,
    borderRadius: 4,
    marginLeft: 2,
  },
  kebabButtonHovered: {
    backgroundColor: theme.colors.interactionHighlight,
  },
}));
