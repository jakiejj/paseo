// One change in the changes panel's Stack section (docs/jj.md, "Changes panel"): `@` or a dot, the
// change id as jj prints it, the description's first line, then bookmark chips, a Conflict or
// Divergent badge, the diff stat and the kebab. The row expands in place to its files.
//
// Hover follows docs/hover.md: a plain View tracks the pointer, the row's own PressHighlight
// handles the press, and the kebab sits inside both so moving onto it never drops the hover.

import {
  ArrowDownToLine,
  Bookmark,
  ChevronRight,
  GitBranchPlus,
  MoreVertical,
  PenLine,
  Pencil,
  Scissors,
  Trash2,
  Upload,
  Waypoints,
} from "lucide-react-native";
import { useCallback, useMemo, useState, type ReactElement, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Text, View, type PressableStateCallbackType } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { foregroundIconColorMapping, mutedIconColorMapping } from "@/components/ui/icon-color";
import { PressHighlight } from "@/components/ui/press-highlight";
import { StatusBadge } from "@/components/ui/status-badge";
import { useIsCompactFormFactor } from "@/constants/layout";
import { isNative } from "@/constants/platform";
import { ICON_SIZE, type Theme } from "@/styles/theme";
import { changeIdParts, changeSubject } from "../model";
import type { Change } from "../wire";

export type StackRowAction =
  | "describe"
  | "new"
  | "edit"
  | "squash"
  | "split"
  | "rebase"
  | "bookmark"
  | "push"
  | "abandon";

export interface StackRowProps {
  change: Change;
  /** This workspace's `@`: leads with `@` instead of a dot. */
  isWorkingCopy: boolean;
  /** The trunk change that ends the stack: muted, no kebab, not expandable. */
  isTrunk?: boolean;
  /** Names of other workspaces whose working copy this change is. */
  otherWorkspaces?: readonly string[];
  /** Its parent is trunk or immutable, so there is nothing to squash into. */
  canSquash?: boolean;
  isFirst?: boolean;
  expanded?: boolean;
  onToggle?: (change: Change) => void;
  onAction?: (action: StackRowAction, change: Change) => void;
  /** The change's files, shown under the row while it is expanded. */
  children?: ReactNode;
  testID?: string;
}

const ThemedChevron = withUnistyles(ChevronRight);
const ThemedKebab = withUnistyles(MoreVertical);
const ThemedPencil = withUnistyles(Pencil);
const ThemedNew = withUnistyles(GitBranchPlus);
const ThemedEdit = withUnistyles(PenLine);
const ThemedSquash = withUnistyles(ArrowDownToLine);
const ThemedSplit = withUnistyles(Scissors);
const ThemedRebase = withUnistyles(Waypoints);
const ThemedBookmark = withUnistyles(Bookmark);
const ThemedPush = withUnistyles(Upload);
const ThemedTrash = withUnistyles(Trash2);

const destructiveColor = (theme: Theme) => ({ color: theme.colors.destructive });

export function StackRow({
  change,
  isWorkingCopy,
  isTrunk = false,
  otherWorkspaces = NO_WORKSPACES,
  canSquash = true,
  isFirst = false,
  expanded = false,
  onToggle,
  onAction,
  children,
  testID,
}: StackRowProps): ReactElement {
  const isCompact = useIsCompactFormFactor();
  const [isHovered, setIsHovered] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const handlePointerEnter = useCallback(() => setIsHovered(true), []);
  const handlePointerLeave = useCallback(() => setIsHovered(false), []);
  const handlePress = useCallback(() => onToggle?.(change), [change, onToggle]);
  const showKebab = isHovered || isNative || isCompact || menuOpen;
  const accessibilityState = useMemo(
    () => (isTrunk ? undefined : { expanded }),
    [expanded, isTrunk],
  );
  const rowTestID = testID ?? `jj-stack-row-${change.change_id}`;
  const rowStyle = useCallback(
    ({ hovered }: PressableStateCallbackType & { hovered?: boolean }) => [
      styles.row,
      !isFirst && styles.rowBorder,
      hovered && !isTrunk && styles.rowHovered,
    ],
    [isFirst, isTrunk],
  );

  return (
    <View
      style={styles.container}
      onPointerEnter={handlePointerEnter}
      onPointerLeave={handlePointerLeave}
      testID={rowTestID}
    >
      <PressHighlight
        accessibilityRole="button"
        accessibilityState={accessibilityState}
        disabled={isTrunk || !onToggle}
        onPress={handlePress}
        style={rowStyle}
        highlightStyle={styles.rowPressed}
      >
        <RowIdentity
          change={change}
          isWorkingCopy={isWorkingCopy}
          isTrunk={isTrunk}
          otherWorkspaces={otherWorkspaces}
          testID={rowTestID}
        />
        <View style={styles.trailing}>
          <RowBadges change={change} />
          <ChangeStat change={change} testID={`${rowTestID}-stat`} />
          {isTrunk ? (
            <View style={styles.kebabSlot} />
          ) : (
            <View
              style={[styles.kebabSlot, !showKebab && styles.hidden]}
              pointerEvents={showKebab ? "auto" : "none"}
            >
              <StackRowMenu
                change={change}
                isWorkingCopy={isWorkingCopy}
                isOtherWorkingCopy={otherWorkspaces.length > 0}
                canSquash={canSquash}
                open={menuOpen}
                onOpenChange={setMenuOpen}
                onAction={onAction}
                testID={`${rowTestID}-kebab`}
              />
            </View>
          )}
          <RowChevron hidden={isTrunk} expanded={expanded} />
        </View>
      </PressHighlight>
      {expanded && !isTrunk ? <View style={styles.files}>{children}</View> : null}
    </View>
  );
}

const NO_WORKSPACES: readonly string[] = [];

/** The leading marker, the change id as jj prints it, the subject and other workspaces' names. */
function RowIdentity({
  change,
  isWorkingCopy,
  isTrunk,
  otherWorkspaces,
  testID,
}: {
  change: Change;
  isWorkingCopy: boolean;
  isTrunk: boolean;
  otherWorkspaces: readonly string[];
  testID: string;
}): ReactElement {
  const { t } = useTranslation();
  const { prefix, rest } = changeIdParts(change);
  const subject = changeSubject(change);
  return (
    <>
      <View style={styles.leading} testID={`${testID}-marker`}>
        {isWorkingCopy ? (
          <Text style={styles.atSign}>@</Text>
        ) : (
          <View style={isTrunk ? styles.dotMuted : styles.dot} />
        )}
      </View>
      <Text style={styles.changeId} numberOfLines={1}>
        <Text style={isTrunk ? styles.idMuted : styles.idPrefix}>{prefix}</Text>
        <Text style={styles.idMuted}>{rest}</Text>
      </Text>
      <View style={styles.subjectGroup}>
        <Text
          style={subject && !isTrunk ? styles.subject : styles.subjectMuted}
          numberOfLines={1}
          testID={`${testID}-subject`}
        >
          {subject ?? t("rustV2.jj.row.noDescription")}
        </Text>
        {otherWorkspaces.length > 0 ? (
          <Text style={styles.workspaces} numberOfLines={1} testID={`${testID}-workspaces`}>
            {otherWorkspaces.join(", ")}
          </Text>
        ) : null}
      </View>
    </>
  );
}

/** The expand chevron; the trunk row keeps the slot empty so its trailing edge lines up. */
function RowChevron({ hidden, expanded }: { hidden: boolean; expanded: boolean }): ReactElement {
  return (
    <View style={styles.chevronSlot}>
      {hidden ? null : (
        <ThemedChevron
          size={ICON_SIZE.sm}
          uniProps={mutedIconColorMapping}
          style={expanded ? styles.chevronOpen : undefined}
        />
      )}
    </View>
  );
}

/** Bookmark chips, then Conflict or Divergent. */
function RowBadges({ change }: { change: Change }): ReactElement {
  const { t } = useTranslation();
  return (
    <>
      {change.bookmarks.map((name) => (
        <StatusBadge key={name} label={name} size="xs" />
      ))}
      {change.conflict ? (
        <StatusBadge label={t("rustV2.jj.row.conflict")} variant="error" size="xs" />
      ) : null}
      {change.divergent ? (
        <StatusBadge label={t("rustV2.jj.row.divergent")} variant="warning" size="xs" />
      ) : null}
    </>
  );
}

/** `+12 −3`, "Empty", or the reserved slot while stats are unknown. */
function ChangeStat({ change, testID }: { change: Change; testID: string }): ReactElement {
  const { t } = useTranslation();
  if (change.empty) {
    return (
      <Text style={[styles.stat, styles.statMuted]} testID={testID}>
        {t("rustV2.jj.row.empty")}
      </Text>
    );
  }
  if (!change.stats) return <View style={styles.stat} testID={testID} />;
  return (
    <Text style={styles.stat} numberOfLines={1} testID={testID}>
      <Text style={styles.additions}>{`+${change.stats.additions}`}</Text>
      <Text style={styles.statMuted}> </Text>
      <Text style={styles.deletions}>{`−${change.stats.deletions}`}</Text>
    </Text>
  );
}

function renderKebabIcon({ hovered }: { hovered?: boolean }): ReactElement {
  return (
    <ThemedKebab
      size={ICON_SIZE.sm}
      uniProps={hovered ? foregroundIconColorMapping : mutedIconColorMapping}
    />
  );
}

const describeIcon = <ThemedPencil size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const newIcon = <ThemedNew size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const editIcon = <ThemedEdit size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const squashIcon = <ThemedSquash size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const splitIcon = <ThemedSplit size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const rebaseIcon = <ThemedRebase size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const bookmarkIcon = <ThemedBookmark size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const pushIcon = <ThemedPush size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;
const abandonIcon = <ThemedTrash size={ICON_SIZE.sm} uniProps={destructiveColor} />;

function StackRowMenu({
  change,
  isWorkingCopy,
  isOtherWorkingCopy,
  canSquash,
  open,
  onOpenChange,
  onAction,
  testID,
}: {
  change: Change;
  isWorkingCopy: boolean;
  isOtherWorkingCopy: boolean;
  canSquash: boolean;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onAction?: (action: StackRowAction, change: Change) => void;
  testID: string;
}): ReactElement {
  const { t } = useTranslation();
  const select = (action: StackRowAction) => () => onAction?.(action, change);
  return (
    <DropdownMenu open={open} onOpenChange={onOpenChange}>
      <DropdownMenuTrigger
        hitSlop={8}
        style={kebabTriggerStyle}
        accessibilityRole="button"
        accessibilityLabel={t("rustV2.jj.row.actions")}
        testID={testID}
      >
        {renderKebabIcon}
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" width={220}>
        <DropdownMenuItem leading={describeIcon} onSelect={select("describe")}>
          {t("rustV2.jj.row.describe")}
        </DropdownMenuItem>
        <DropdownMenuItem leading={newIcon} onSelect={select("new")}>
          {t("rustV2.jj.row.newOnTop")}
        </DropdownMenuItem>
        <DropdownMenuItem
          leading={editIcon}
          disabled={isWorkingCopy || isOtherWorkingCopy}
          onSelect={select("edit")}
        >
          {t("rustV2.jj.row.edit")}
        </DropdownMenuItem>
        <DropdownMenuItem
          leading={squashIcon}
          disabled={!canSquash || change.empty}
          onSelect={select("squash")}
        >
          {t("rustV2.jj.row.squash")}
        </DropdownMenuItem>
        <DropdownMenuItem leading={splitIcon} disabled={change.empty} onSelect={select("split")}>
          {t("rustV2.jj.row.split")}
        </DropdownMenuItem>
        <DropdownMenuItem leading={rebaseIcon} onSelect={select("rebase")}>
          {t("rustV2.jj.row.rebaseOntoTrunk")}
        </DropdownMenuItem>
        <DropdownMenuSeparator />
        <DropdownMenuItem leading={bookmarkIcon} onSelect={select("bookmark")}>
          {t("rustV2.jj.row.setBookmark")}
        </DropdownMenuItem>
        <DropdownMenuItem leading={pushIcon} disabled={change.empty} onSelect={select("push")}>
          {t("rustV2.jj.row.push")}
        </DropdownMenuItem>
        <DropdownMenuSeparator />
        <DropdownMenuItem leading={abandonIcon} destructive onSelect={select("abandon")}>
          {t("rustV2.jj.row.abandon")}
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

function kebabTriggerStyle({ hovered = false }: { hovered?: boolean }) {
  return [styles.kebabTrigger, hovered && styles.kebabTriggerHovered];
}

const styles = StyleSheet.create((theme) => ({
  container: {
    position: "relative",
  },
  row: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    minHeight: 40,
    paddingVertical: theme.spacing[2],
    paddingHorizontal: theme.spacing[3],
  },
  rowBorder: {
    borderTopWidth: 1,
    borderTopColor: theme.colors.border,
  },
  rowHovered: {
    backgroundColor: theme.colors.surface2,
  },
  rowPressed: {
    backgroundColor: theme.colors.surface3,
  },
  leading: {
    width: 12,
    alignItems: "center",
    justifyContent: "center",
  },
  atSign: {
    color: theme.colors.foreground,
    fontFamily: theme.fontFamily.mono,
    fontSize: theme.fontSize.sm,
  },
  dot: {
    width: 6,
    height: 6,
    borderRadius: theme.borderRadius.full,
    backgroundColor: theme.colors.foregroundMuted,
  },
  dotMuted: {
    width: 6,
    height: 6,
    borderRadius: theme.borderRadius.full,
    borderWidth: 1,
    borderColor: theme.colors.foregroundMuted,
  },
  changeId: {
    fontFamily: theme.fontFamily.mono,
    fontSize: theme.fontSize.sm,
  },
  idPrefix: {
    color: theme.colors.foreground,
  },
  idMuted: {
    color: theme.colors.foregroundMuted,
  },
  subjectGroup: {
    flex: 1,
    minWidth: 0,
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  subject: {
    flexShrink: 1,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
  subjectMuted: {
    flexShrink: 1,
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.base,
  },
  workspaces: {
    flexShrink: 2,
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  trailing: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  stat: {
    minWidth: 56,
    textAlign: "right",
    fontFamily: theme.fontFamily.mono,
    fontSize: theme.fontSize.sm,
  },
  statMuted: {
    color: theme.colors.foregroundMuted,
  },
  additions: {
    color: theme.colors.statusSuccess,
  },
  deletions: {
    color: theme.colors.statusDanger,
  },
  kebabSlot: {
    width: 22,
    height: 22,
    alignItems: "center",
    justifyContent: "center",
  },
  hidden: {
    opacity: 0,
  },
  kebabTrigger: {
    padding: 2,
    borderRadius: 4,
  },
  kebabTriggerHovered: {
    backgroundColor: theme.colors.surface2,
  },
  chevronSlot: {
    width: ICON_SIZE.sm,
    alignItems: "center",
  },
  chevronOpen: {
    transform: [{ rotate: "90deg" }],
  },
  files: {
    paddingLeft: theme.spacing[3] + 12 + theme.spacing[2],
    paddingRight: theme.spacing[3],
    paddingBottom: theme.spacing[2],
  },
}));
