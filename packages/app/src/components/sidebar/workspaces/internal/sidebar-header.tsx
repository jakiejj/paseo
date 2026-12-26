import Star from "lucide-react-native/icons/star";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { toggleProjectFavorite } from "@/rust-v2/favorite";
import { useHosts } from "@/runtime/host-runtime";
import { SidebarFoldMenu, SidebarWorkspacesFoldMenu } from "../../sidebar-fold-menu";
import { SidebarFoldedHostDot, SidebarFoldedIdleDot } from "../../sidebar-folded-idle-dot";
import type { FoldedHeaderIndicator } from "../../folded-project-status";
import type { SidebarStateBucket } from "@/utils/sidebar-agent-state";
import type {
  SidebarProjectHostTarget,
  SidebarNewWorkspaceBlockReason,
} from "@/utils/sidebar-project-row-model";
import { placementFolder, placementRowLabel } from "@/projects/placement-label";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import Plus from "lucide-react-native/icons/plus";
import { memo, useCallback, useMemo, useState, type Ref } from "react";
import { router, type Href } from "expo-router";
import { useTranslation } from "react-i18next";
import {
  Text,
  View,
  type GestureResponderEvent,
  type PressableStateCallbackType,
  type PointerEvent,
} from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import CircleAlert from "lucide-react-native/icons/circle-alert";
import CircleCheck from "lucide-react-native/icons/circle-check";
import CircleX from "lucide-react-native/icons/circle-x";
import ExternalLink from "lucide-react-native/icons/external-link";
import Settings from "lucide-react-native/icons/settings";
import Trash2 from "lucide-react-native/icons/trash";
import type { DraggableListDragHandleProps } from "@/components/draggable-list.types";
import { NoProjectFolderIcon } from "@/components/icons/no-project-folder-icon";
import { PieCircleIcon } from "@/components/icons/pie-circle-icon";
import {
  SIDEBAR_DISPLAY_MENU_TRIGGER_SIZE,
  SidebarDisplayPreferencesMenu,
} from "@/components/sidebar/display-preferences/menu";
import { ProjectLeadingVisual } from "@/components/sidebar/project-leading-visual";
import {
  SidebarGroupChevron,
  SidebarGroupNewWorkspaceButton,
  SidebarInlineChevron,
  sidebarGroupStyles,
} from "@/components/sidebar/sidebar-group-header";
import { TRAILING_GLYPH_INSET, sectionActionSlot } from "@/components/sidebar/sidebar-metrics";
import {
  getSidebarBackdropStyle,
  useSidebarSurface,
  useSidebarSurfaceStyles,
} from "@/components/sidebar-surface";
import { getSidebarRowBackdrop } from "@/components/sidebar/sidebar-row-backdrop";
import { SidebarSectionHeader } from "@/components/sidebar/sidebar-section-header";
import { useLongPressDragInteraction } from "@/components/sidebar/use-long-press-drag-interaction";
import { WaitingRingIcon } from "@/components/status-ring/waiting";
import {
  ContextMenu,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuTrigger,
} from "@/components/ui/context-menu";
import { bySizing, TOUCH_TARGET, controlSizingForLayout } from "@/components/ui/control-geometry";
import { DensityIcon } from "@/components/ui/density-icon";
import { isHoverPointer } from "@/components/ui/menu/menu-pointer";
import { PressHighlight } from "@/components/ui/press-highlight";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { useIsCompactFormFactor } from "@/constants/layout";
import { getIsElectron, isWeb as platformIsWeb } from "@/constants/platform";
import { useToast } from "@/contexts/toast-context";
import { getDesktopHost } from "@/desktop/host";
import { useRevealsWithoutHover } from "@/hooks/hover-reveal";
import type { StatusBucket } from "@/hooks/sidebar-status-view-model";
import { useLocalDaemonServerId } from "@/hooks/use-is-local-daemon";
import { useRemoveProject } from "@/projects/use-remove-project";
import { densityIconBox, densityIconProps } from "@/styles/density";
import type { SidebarSurfaceBackdrop } from "@/styles/surface-backdrop";
import type { Theme } from "@/styles/theme";
import { buildNewWorkspaceRoute, buildProjectSettingsRoute } from "@/utils/host-routes";
import {
  orderNewWorkspaceTargets,
  resolveProjectCreateHost,
} from "@/utils/sidebar-project-row-model";
import { getStatusDotColor } from "@/utils/status-dot-color";
import { OpenInFileManagerMenuItem } from "@/workspace/open-in-file-manager/menu-item";
import { useSidebarModelStores } from "./model-provider";
import { resolveNoProjectCreateServerId } from "./projection";
import type { CreateTarget, Fold, Header, Mark, ProjectHeaderMenu } from "./types";

const ThemedStar = withUnistyles(Star);
const selectedStar = (theme: Theme) => ({
  color: theme.colors.foreground,
  fill: theme.colors.foreground,
});
const ThemedPlus = withUnistyles(Plus);
const ThemedExternalLink = withUnistyles(ExternalLink);
const ThemedTrash2 = withUnistyles(Trash2);
const ThemedSettings = withUnistyles(Settings);
const ThemedCircleAlert = withUnistyles(CircleAlert);
const ThemedCircleCheck = withUnistyles(CircleCheck);
const ThemedWaitingRingIcon = withUnistyles(WaitingRingIcon);
const ThemedHalfCircle = withUnistyles(function HalfCircle(props: { size: number; color: string }) {
  return <PieCircleIcon {...props} fraction={0.5} />;
});
const ThemedCircleX = withUnistyles(CircleX);

const foregroundMutedColorMapping = (theme: Theme) => ({
  color: theme.colors.foregroundMuted,
});
const mutedGroupIconProps = densityIconProps("sm", (theme) => ({
  color: theme.colors.foregroundMuted,
}));
const needsInputGroupIconProps = densityIconProps("sm", (theme) => ({
  color: getStatusDotColor({ theme, bucket: "needs_input" }) ?? undefined,
}));
const failedGroupIconProps = densityIconProps("sm", (theme) => ({
  color: getStatusDotColor({ theme, bucket: "failed" }) ?? undefined,
}));
const attentionGroupIconProps = densityIconProps("sm", (theme) => ({
  color: getStatusDotColor({ theme, bucket: "attention" }) ?? undefined,
}));
const runningGroupIconProps = densityIconProps("sm", (theme) => ({
  color: getStatusDotColor({ theme, bucket: "running" }) ?? undefined,
}));
const waitingGroupIconProps = densityIconProps("sm", (theme) => ({
  color: getStatusDotColor({ theme, bucket: "waiting" }) ?? undefined,
}));

const trash2LeadingIcon = <ThemedTrash2 size={14} uniProps={foregroundMutedColorMapping} />;
const settingsLeadingIcon = <ThemedSettings size={14} uniProps={foregroundMutedColorMapping} />;
const openInNewWindowLeadingIcon = (
  <ThemedExternalLink size={14} uniProps={foregroundMutedColorMapping} />
);

function DisplayMenuAction() {
  const { t } = useTranslation();
  return (
    <Tooltip delayDuration={300}>
      <TooltipTrigger asChild>
        <View style={styles.displayMenuRailSlot}>
          <SidebarDisplayPreferencesMenu />
        </View>
      </TooltipTrigger>
      <TooltipContent side="bottom" align="center" offset={8}>
        <Text style={styles.tooltipText}>{t("sidebar.display.trigger")}</Text>
      </TooltipContent>
    </Tooltip>
  );
}

// One element for every render, so SidebarSectionHeader's `actions` prop keeps its identity.
const displayMenuAction = <DisplayMenuAction />;

function navigateToCreateTarget(
  target: CreateTarget,
  activeServerId: string | null,
  onBeforeCreateNavigate?: () => void,
): void {
  onBeforeCreateNavigate?.();
  if (target.kind === "inProject") {
    const host = resolveProjectCreateHost(target, activeServerId);
    router.navigate(
      buildNewWorkspaceRoute({
        serverId: host.serverId,
        sourceDirectory: host.iconWorkingDir,
        displayName: target.displayName,
        projectId: host.projectId,
      }) as Href,
    );
    return;
  }
  const serverId = resolveNoProjectCreateServerId(target, activeServerId);
  router.navigate(buildNewWorkspaceRoute({ serverId, noProject: true }) as Href);
}

export interface SidebarHeaderProps {
  header: Header;
  peek?: boolean;
  onToggleFold: (fold: Fold) => void;
  onExpand?: () => void;
  onBeforeCreateNavigate?: () => void;
  drag?: () => void;
  isDragging?: boolean;
  dragHandleProps?: DraggableListDragHandleProps;
}

/**
 * Generic header renderer for both section-level and group-level sidebar headers.
 * Switches solely on `header.level`, `header.mark`, `header.chevron`, `header.create`,
 * `header.displayMenu`, and `header.menu`.
 */
export const SidebarHeader = memo(function SidebarHeader({
  header,
  peek = false,
  onToggleFold,
  onExpand,
  onBeforeCreateNavigate,
  drag,
  isDragging = false,
  dragHandleProps,
}: SidebarHeaderProps) {
  if (header.level === "section") {
    return <SectionLevelHeader header={header} peek={peek} onToggleFold={onToggleFold} />;
  }
  return (
    <GroupLevelHeader
      header={header}
      onToggleFold={onToggleFold}
      onExpand={onExpand}
      onBeforeCreateNavigate={onBeforeCreateNavigate}
      drag={drag}
      isDragging={isDragging}
      dragHandleProps={dragHandleProps}
    />
  );
});

function SectionLevelHeader({
  header,
  peek,
  onToggleFold,
}: {
  header: Header;
  peek: boolean;
  onToggleFold: (fold: Fold) => void;
}) {
  const isCompact = useIsCompactFormFactor();
  const handleToggle = useCallback(() => {
    onToggleFold(header.fold);
  }, [header.fold, onToggleFold]);

  let actions;
  if (header.fold.kind === "special") {
    actions = (
      <SidebarFoldMenu
        section={header.fold.section}
        testID={header.testID.replace(/-header$/, "-fold-menu")}
      />
    );
  } else if (header.displayMenu) {
    actions = (
      <>
        <SidebarWorkspacesFoldMenu />
        {!isCompact ? displayMenuAction : null}
      </>
    );
  }
  return (
    <SidebarSectionHeader
      title={header.title}
      collapsed={header.collapsed}
      onToggle={handleToggle}
      ruled={header.ruled ?? true}
      showRule={header.showRule ?? true}
      peek={peek}
      chevron={header.chevron === "trailing" ? "trailing" : "afterTitle"}
      actions={actions}
      testID={header.testID}
    />
  );
}

function GroupLevelHeader({
  header,
  onToggleFold,
  onExpand,
  onBeforeCreateNavigate,
  drag,
  isDragging,
  dragHandleProps,
}: {
  header: Header;
  onToggleFold: (fold: Fold) => void;
  onExpand?: () => void;
  onBeforeCreateNavigate?: () => void;
  drag?: () => void;
  isDragging: boolean;
  dragHandleProps?: DraggableListDragHandleProps;
}) {
  if (header.menu) {
    return (
      <GroupHeaderWithMenu
        header={header}
        menu={header.menu}
        onToggleFold={onToggleFold}
        onExpand={onExpand}
        onBeforeCreateNavigate={onBeforeCreateNavigate}
        drag={drag}
        isDragging={isDragging}
        dragHandleProps={dragHandleProps}
      />
    );
  }
  return (
    <PlainGroupHeader
      header={header}
      onToggleFold={onToggleFold}
      onExpand={onExpand}
      onBeforeCreateNavigate={onBeforeCreateNavigate}
      drag={drag}
      isDragging={isDragging}
      dragHandleProps={dragHandleProps}
    />
  );
}

function resolveProjectLocalPath(menu: ProjectHeaderMenu, localServerId: string | null): string {
  if (!localServerId) return "";
  return menu.hosts.find((host) => host.serverId === localServerId)?.iconWorkingDir.trim() ?? "";
}

function GroupHeaderWithMenu({
  header,
  menu,
  onToggleFold,
  onExpand,
  onBeforeCreateNavigate,
  drag,
  isDragging,
  dragHandleProps,
}: {
  header: Header;
  menu: ProjectHeaderMenu;
  onToggleFold: (fold: Fold) => void;
  onExpand?: () => void;
  onBeforeCreateNavigate?: () => void;
  drag?: () => void;
  isDragging: boolean;
  dragHandleProps?: DraggableListDragHandleProps;
}) {
  const [isHovered, setIsHovered] = useState(false);
  const [isHighlighted, setIsHighlighted] = useState(false);
  const [contextMenuOpen, setContextMenuOpen] = useState(false);
  const sidebarSurface = useSidebarSurface();
  const surfaceStyles = useSidebarSurfaceStyles();
  const localDaemonServerId = useLocalDaemonServerId();
  const projectPath = resolveProjectLocalPath(menu, localDaemonServerId);
  const settingsTarget = menu.hosts[0] ?? null;
  const { isRemoving, removeProject } = useRemoveProject({
    displayName: menu.projectName,
    hosts: menu.hosts,
  });

  const interaction = useLongPressDragInteraction({
    drag,
    menuController: null,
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
    if (header.collapsed) onExpand?.();
    onToggleFold(header.fold);
  }, [header.collapsed, header.fold, interaction.didLongPressRef, onExpand, onToggleFold]);

  const handlePointerEnter = useCallback(
    (event: PointerEvent) => {
      if (!isHoverPointer(event)) return;
      if (!contextMenuOpen) setIsHovered(true);
    },
    [contextMenuOpen],
  );
  const handlePointerLeave = useCallback((event: PointerEvent) => {
    if (!isHoverPointer(event)) return;
    setIsHovered(false);
  }, []);
  const handleContextMenuOpenChange = useCallback((open: boolean) => {
    setContextMenuOpen(open);
    if (open) setIsHovered(false);
  }, []);

  const restingBackdrop = getSidebarRowBackdrop({
    surface: sidebarSurface,
    isDragging,
    selected: false,
    isHovered,
  });
  const backdrop = getSidebarRowBackdrop({
    surface: sidebarSurface,
    isDragging,
    isHighlighted,
    selected: false,
    isHovered,
  });
  const fillStyle =
    restingBackdrop === sidebarSurface ? undefined : getSidebarBackdropStyle(restingBackdrop);
  const rowStyle = useMemo(
    () => [
      sidebarGroupStyles.header,
      styles.groupHeaderWithMenu,
      isDragging && styles.groupHeaderDragging,
      fillStyle,
    ],
    [fillStyle, isDragging],
  );

  return (
    <ContextMenu open={contextMenuOpen} onOpenChange={handleContextMenuOpenChange}>
      <View
        testID={
          header.fold.kind === "project" && header.fold.section
            ? `sidebar-${header.fold.section}-section-header-project-${menu.viewKey}`
            : undefined
        }
        {...dragAttributes}
        {...dragHandleProps?.listeners}
        ref={dragHandleProps?.setActivatorNodeRef as unknown as Ref<View>}
        onPointerEnter={handlePointerEnter}
        onPointerLeave={handlePointerLeave}
      >
        <ContextMenuTrigger
          enabledOnMobile={false}
          accessibilityRole="button"
          aria-expanded={!header.collapsed}
          style={rowStyle}
          highlightStyle={surfaceStyles.selected}
          onHighlightChange={setIsHighlighted}
          onPressIn={interaction.handlePressIn}
          onTouchMove={interaction.handleTouchMove}
          onPressOut={interaction.handlePressOut}
          onPress={handlePress}
          testID={header.testID}
        >
          <GroupHeaderBody
            header={header}
            isHovered={isHovered}
            backdrop={backdrop}
            isArchiving={isRemoving}
            onBeforeCreateNavigate={onBeforeCreateNavigate}
          />
        </ContextMenuTrigger>
      </View>
      <ContextMenuContent
        align="start"
        width={220}
        testID={`sidebar-project-context-menu-${menu.viewKey}`}
      >
        <ProjectMenuItems
          projectViewKey={menu.viewKey}
          settingsTarget={settingsTarget}
          projectPath={projectPath}
          onRemoveProject={removeProject}
          removeProjectStatus={isRemoving ? "pending" : "idle"}
        />
      </ContextMenuContent>
    </ContextMenu>
  );
}

function PlainGroupHeader({
  header,
  onToggleFold,
  onExpand,
  onBeforeCreateNavigate,
  drag,
  isDragging,
  dragHandleProps,
}: {
  header: Header;
  onToggleFold: (fold: Fold) => void;
  onExpand?: () => void;
  onBeforeCreateNavigate?: () => void;
  drag?: () => void;
  isDragging: boolean;
  dragHandleProps?: DraggableListDragHandleProps;
}) {
  const [isHovered, setIsHovered] = useState(false);
  const [isHighlighted, setIsHighlighted] = useState(false);
  const sidebarSurface = useSidebarSurface();
  const surfaceStyles = useSidebarSurfaceStyles();

  const interaction = useLongPressDragInteraction({
    drag,
    menuController: null,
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
    if (header.collapsed) onExpand?.();
    onToggleFold(header.fold);
  }, [header.collapsed, header.fold, interaction.didLongPressRef, onExpand, onToggleFold]);

  const handlePointerEnter = useCallback((event: PointerEvent) => {
    if (isHoverPointer(event)) setIsHovered(true);
  }, []);
  const handlePointerLeave = useCallback((event: PointerEvent) => {
    if (isHoverPointer(event)) setIsHovered(false);
  }, []);

  const restingBackdrop = getSidebarRowBackdrop({
    surface: sidebarSurface,
    isDragging,
    selected: false,
    isHovered,
  });
  const backdrop = getSidebarRowBackdrop({
    surface: sidebarSurface,
    isDragging,
    isHighlighted,
    selected: false,
    isHovered,
  });
  const fillStyle =
    restingBackdrop === sidebarSurface ? undefined : getSidebarBackdropStyle(restingBackdrop);
  const rowStyle = useMemo(
    () => [sidebarGroupStyles.header, isDragging && styles.groupHeaderDragging, fillStyle],
    [fillStyle, isDragging],
  );
  const hasExplicitLabel = header.label !== header.title;
  const accessibilityState = useMemo(
    () => (hasExplicitLabel ? { expanded: !header.collapsed } : undefined),
    [hasExplicitLabel, header.collapsed],
  );

  return (
    <View
      {...dragAttributes}
      {...dragHandleProps?.listeners}
      ref={dragHandleProps?.setActivatorNodeRef as unknown as Ref<View>}
      onPointerEnter={handlePointerEnter}
      onPointerLeave={handlePointerLeave}
    >
      <PressHighlight
        accessibilityRole={hasExplicitLabel && platformIsWeb ? undefined : "button"}
        accessibilityLabel={hasExplicitLabel ? header.label : undefined}
        accessibilityState={accessibilityState}
        aria-expanded={!header.collapsed}
        style={rowStyle}
        highlightStyle={surfaceStyles.selected}
        onHighlightChange={setIsHighlighted}
        onPressIn={drag ? interaction.handlePressIn : undefined}
        onTouchMove={drag ? interaction.handleTouchMove : undefined}
        onPressOut={drag ? interaction.handlePressOut : undefined}
        onPress={handlePress}
        testID={header.testID}
      >
        <GroupHeaderBody
          header={header}
          isHovered={isHovered}
          backdrop={backdrop}
          isArchiving={false}
          onBeforeCreateNavigate={onBeforeCreateNavigate}
        />
      </PressHighlight>
    </View>
  );
}

function GroupCreateAction({
  header,
  visible,
  onBeforeCreateNavigate,
}: {
  header: Header;
  visible: boolean;
  onBeforeCreateNavigate?: () => void;
}) {
  const { t } = useTranslation();
  const stores = useSidebarModelStores();
  const create = header.create;
  const handleCreate = useCallback(() => {
    if (!create) return;
    navigateToCreateTarget(create, stores.selectionStore.getRawServerId(), onBeforeCreateNavigate);
  }, [create, onBeforeCreateNavigate, stores]);

  // FORK(sidebar-new-workspace-targets): a picked placement opens New workspace on that host.
  const handlePick = useCallback(
    (host: SidebarProjectHostTarget) => {
      if (create?.kind === "inProject")
        navigateToCreateTarget(
          { ...create, fallbackHost: host, connectedHosts: [] },
          null,
          onBeforeCreateNavigate,
        );
    },
    [create, onBeforeCreateNavigate],
  );
  let createAccessibilityLabel = "";
  if (create) {
    createAccessibilityLabel =
      create.kind === "inProject"
        ? t("sidebar.workspace.actions.createWorkspaceFor", { projectName: create.displayName })
        : t("sidebar.noProject.createWorkspace");
  }

  if (header.menu && header.targets && header.targets.length > 1)
    return (
      <NewWorkspacePicker
        projectViewKey={header.menu.viewKey}
        displayName={header.title}
        targets={orderNewWorkspaceTargets(header.targets, stores.selectionStore.getRawServerId())}
        onPick={handlePick}
        visible={visible}
      />
    );
  if (header.blocked && header.menu)
    return (
      <BlockedNewWorkspaceButton
        reason={header.blocked}
        visible={visible}
        testID={`sidebar-project-new-worktree-blocked-${header.menu.viewKey}`}
      />
    );
  return create ? (
    <SidebarGroupNewWorkspaceButton
      accessibilityLabel={createAccessibilityLabel}
      onPress={handleCreate}
      visible={visible}
      testID={create.testID}
    />
  ) : null;
}

function ProjectStar({
  project,
  hovered,
}: {
  project: Extract<Fold, { kind: "project" }>;
  hovered: boolean;
}) {
  const { t } = useTranslation();
  const revealsWithoutHover = useRevealsWithoutHover();
  const starred = project.section === "favorites";
  const toggle = useCallback(() => {
    toggleProjectFavorite(project);
  }, [project]);
  return (
    <PressHighlight
      style={[
        styles.projectIconActionButton,
        !starred && !hovered && !revealsWithoutHover && styles.projectIconActionButtonHidden,
      ]}
      accessibilityRole={platformIsWeb ? undefined : "button"}
      accessibilityLabel={
        starred ? t("rustV2.workspaceList.unfavorite") : t("rustV2.workspaceList.favorite")
      }
      testID={`sidebar-project-favorite-button-${project.viewKey}`}
      onPress={toggle}
    >
      {() => (
        <ThemedStar size={14} uniProps={starred ? selectedStar : foregroundMutedColorMapping} />
      )}
    </PressHighlight>
  );
}

function GroupHeaderBody({
  header,
  isHovered,
  backdrop,
  isArchiving,
  onBeforeCreateNavigate,
}: {
  header: Header;
  isHovered: boolean;
  backdrop: SidebarSurfaceBackdrop;
  isArchiving: boolean;
  onBeforeCreateNavigate?: () => void;
}) {
  const revealsWithoutHover = useRevealsWithoutHover();
  const isTouchSizing = controlSizingForLayout(useIsCompactFormFactor()) === "touch";

  const showInlineChevron =
    header.chevron === "afterTitle" || (header.chevron === "adaptive" && isTouchSizing);
  const showTrailingChevron =
    header.chevron === "trailing" || (header.chevron === "adaptive" && !isTouchSizing);
  const hasTrailingActions =
    header.menu ||
    header.create !== null ||
    showTrailingChevron ||
    header.blocked ||
    header.indicator;

  return (
    <>
      <View style={styles.groupHeaderLeft}>
        {header.mark ? (
          <GroupHeaderMark
            mark={header.mark}
            title={header.title}
            backdrop={backdrop}
            isArchiving={isArchiving}
          />
        ) : null}
        <View style={styles.titleGroup}>
          <Text style={sidebarGroupStyles.name} numberOfLines={1}>
            {header.title}
          </Text>
          {showInlineChevron ? (
            <SidebarInlineChevron
              collapsed={header.collapsed}
              testID={header.inlineChevronTestID}
            />
          ) : null}
        </View>
      </View>
      {hasTrailingActions ? (
        <View style={sidebarGroupStyles.trailingActions}>
          {header.indicator && header.menu ? (
            <FoldedHeaderStatus indicator={header.indicator} projectViewKey={header.menu.viewKey} />
          ) : null}
          {isRustDaemonAdapterBuild && header.fold.kind === "project" ? (
            <ProjectStar project={header.fold} hovered={isHovered} />
          ) : null}
          <GroupCreateAction
            header={header}
            visible={isHovered || revealsWithoutHover}
            onBeforeCreateNavigate={onBeforeCreateNavigate}
          />
          {showTrailingChevron ? <SidebarGroupChevron collapsed={header.collapsed} /> : null}
        </View>
      ) : null}
    </>
  );
}

function GroupHeaderMark({
  mark,
  title,
  backdrop,
  isArchiving,
}: {
  mark: Mark;
  title: string;
  backdrop: SidebarSurfaceBackdrop;
  isArchiving: boolean;
}) {
  switch (mark.kind) {
    case "icon":
      return (
        <ProjectLeadingVisual
          displayName={title}
          iconDataUri={mark.uri}
          statusBucket={mark.status}
          projectViewKey={mark.viewKey}
          backdrop={backdrop}
          isArchiving={isArchiving}
        />
      );
    case "folder":
      return (
        <View style={styles.leadingVisualSlot}>
          <DensityIcon icon={NoProjectFolderIcon} size="md" color="foregroundMuted" />
        </View>
      );
    case "bucket":
      return (
        <View style={styles.leadingVisualSlot}>
          <StatusBucketIcon bucket={mark.bucket} />
        </View>
      );
  }
}

function StatusBucketIcon({ bucket }: { bucket: StatusBucket }) {
  switch (bucket) {
    case "needs_input":
      return <ThemedCircleAlert uniProps={needsInputGroupIconProps} />;
    case "failed":
      return <ThemedCircleX uniProps={failedGroupIconProps} />;
    case "attention":
      return <ThemedCircleCheck uniProps={attentionGroupIconProps} />;
    case "running":
      return <ThemedHalfCircle uniProps={runningGroupIconProps} />;
    case "waiting":
      return <ThemedWaitingRingIcon uniProps={waitingGroupIconProps} />;
    case "done":
      return <ThemedCircleCheck uniProps={mutedGroupIconProps} />;
  }
}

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
          <PressHighlight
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
          </PressHighlight>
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

const styles = StyleSheet.create((theme) => ({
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
  projectIconActionButton: {
    width: bySizing({ touch: TOUCH_TARGET, pointer: 24 }),
    height: bySizing({ touch: TOUCH_TARGET, pointer: 24 }),
    alignItems: "center",
    justifyContent: "center",
    flexShrink: 0,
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
  projectTrailingControlSlot: {
    width: bySizing({ touch: TOUCH_TARGET, pointer: 24 }),
    height: bySizing({ touch: TOUCH_TARGET, pointer: 24 }),
    marginRight: bySizing({ touch: TRAILING_GLYPH_INSET - TOUCH_TARGET / 2, pointer: 0 }),
    alignItems: "center",
    justifyContent: "center",
    flexShrink: 0,
  },
  projectActionTooltipText: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },

  displayMenuRailSlot: sectionActionSlot(SIDEBAR_DISPLAY_MENU_TRIGGER_SIZE),
  tooltipText: {
    fontSize: theme.fontSize.base,
    color: theme.colors.popoverForeground,
  },
  groupHeaderWithMenu: {
    position: "relative",
    justifyContent: "space-between",
  },
  groupHeaderDragging: {
    borderWidth: 1,
    borderColor: theme.colors.border,
    transform: [{ scale: 1.02 }],
    zIndex: 3,
    ...theme.shadow.md,
  },
  groupHeaderLeft: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    flex: 1,
    minWidth: 0,
  },
  titleGroup: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    flex: 1,
    minWidth: 0,
  },
  leadingVisualSlot: {
    position: "relative",
    width: densityIconBox("md"),
    height: densityIconBox("md"),
    flexShrink: 0,
    alignItems: "center",
    justifyContent: "center",
  },
}));
