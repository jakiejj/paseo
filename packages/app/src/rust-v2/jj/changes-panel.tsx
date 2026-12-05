// The changes panel (docs/jj.md, "Changes panel"): replaces the git diff panel and commits section
// in RS builds. It reads `jj.status` and shows the workspace's bookmark and change count, a
// conflicts alert, the working copy's files with Commit, and the stack down to trunk.
//
// `ChangesPanelView` draws a status it is given; `JjChangesPanel` reads it and owns the actions
// and sheets.

import { MoreVertical, RotateCcw } from "lucide-react-native";
import { useCallback, useMemo, useRef, useState, type ReactElement, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { ScrollView, Text, View, type PressableStateCallbackType } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import { SettingsSection } from "@/components/settings/headings/settings-section";
import { Alert } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { foregroundIconColorMapping, mutedIconColorMapping } from "@/components/ui/icon-color";
import { PressHighlight } from "@/components/ui/press-highlight";
import { useIsCompactFormFactor } from "@/constants/layout";
import { isNative } from "@/constants/platform";
import { useToast } from "@/contexts/toast-context";
import { ICON_SIZE } from "@/styles/theme";
import type { TopicSource } from "@/subscriptions/source";
import { confirmDialog } from "@/utils/confirm-dialog";
import {
  useJjBookmarkActions,
  useJjChangeActions,
  useJjDiff,
  useJjGitActions,
  useJjStatus,
  useRustWorkspaces,
} from "../hooks";
import {
  canSquashResolution,
  changeIdParts,
  conflictedChangeCount,
  firstConflictedChangeId,
  isBehindTrunk,
  otherWorkingCopies,
  stackChangeCount,
} from "../model";
import { toRustCallError, useRustSource } from "../source";
import { MutedSpinner } from "../spinner";
import { topicValue } from "../use-topic";
import type { Change, JjDiffFile, JjFile, WorkspaceJj } from "../wire";
import { BookmarkSheet, DescribeSheet, SplitSheet } from "./change-forms";
import { CommitSheet } from "./commit-sheet";
import { ConflictView, type ConflictTarget } from "./conflict-view";
import { JjDiffSheet } from "./diff-files";
import { FileStatusIcon } from "./file-status-icon";
import { StackRow, type StackRowAction } from "./stack-row";

const ThemedKebab = withUnistyles(MoreVertical);
const ThemedRestore = withUnistyles(RotateCcw);

// ---------------------------------------------------------------- view

export interface ChangesPanelViewProps {
  status: WorkspaceJj;
  /** Workspace titles by id, for other workspaces' working copies. */
  workspaceNames: ReadonlyMap<string, string>;
  expanded: ReadonlySet<string>;
  onToggleChange: (change: Change) => void;
  onChangeAction: (action: StackRowAction, change: Change) => void;
  /** Opens a working-copy file: its diff, or the conflict view when it is conflicted. */
  onOpenFile: (file: JjFile) => void;
  onRestoreFile: (file: JjFile) => void;
  onCommit: () => void;
  onRebase: () => void;
  rebasing?: boolean;
  onSquashResolution: () => void;
  squashing?: boolean;
  /** The files of an expanded stack change. */
  renderChangeFiles: (change: Change) => ReactNode;
}

export function ChangesPanelView({
  status,
  workspaceNames,
  expanded,
  onToggleChange,
  onChangeAction,
  onOpenFile,
  onRestoreFile,
  onCommit,
  onRebase,
  rebasing = false,
  onSquashResolution,
  squashing = false,
  renderChangeFiles,
}: ChangesPanelViewProps): ReactElement {
  const { t } = useTranslation();
  const scrollRef = useRef<ScrollView>(null);
  const contentRef = useRef<View>(null);
  const rowRefs = useRef(new Map<string, View>());
  const conflicts = conflictedChangeCount(status);
  const firstConflict = firstConflictedChangeId(status);
  const showSquashResolution = canSquashResolution(status);
  const changes = useMemo(
    () => [status.working_copy, ...status.stack, status.trunk],
    [status.stack, status.trunk, status.working_copy],
  );

  const commitButton = useMemo(
    () => (
      <Button size="sm" onPress={onCommit} disabled={status.files.length === 0} testID="jj-commit">
        {t("rustV2.jj.panel.commit")}
      </Button>
    ),
    [onCommit, status.files.length, t],
  );
  const registerRow = useCallback((changeId: string, node: View | null) => {
    if (node) rowRefs.current.set(changeId, node);
    else rowRefs.current.delete(changeId);
  }, []);

  const handleShowConflict = useCallback(() => {
    if (!firstConflict) return;
    const row = rowRefs.current.get(firstConflict);
    const content = contentRef.current;
    const change = changes.find((candidate) => candidate.change_id === firstConflict);
    if (change && !expanded.has(change.change_id)) onToggleChange(change);
    if (!row || !content) return;
    row.measureLayout(content, (_x, y) => {
      scrollRef.current?.scrollTo({ y, animated: true });
    });
  }, [changes, expanded, firstConflict, onToggleChange]);

  return (
    <View style={styles.container} testID="jj-changes-panel">
      <ScrollView
        ref={scrollRef}
        style={styles.scroll}
        contentContainerStyle={styles.scrollContent}
      >
        <View ref={contentRef} collapsable={false}>
          <PanelHeader status={status} onRebase={onRebase} rebasing={rebasing} />
          {conflicts > 0 || showSquashResolution ? (
            <View style={styles.alert}>
              <Alert
                variant="warning"
                title={
                  conflicts > 0
                    ? t("rustV2.jj.panel.conflicts", { count: conflicts })
                    : t("rustV2.jj.panel.squashResolution")
                }
                description={conflicts > 0 ? t("rustV2.jj.panel.conflictsHint") : undefined}
                testID="jj-conflicts-alert"
              >
                <View style={styles.alertActions}>
                  {conflicts > 0 ? (
                    <Button
                      variant="outline"
                      size="sm"
                      onPress={handleShowConflict}
                      testID="jj-conflicts-show"
                    >
                      {t("rustV2.jj.panel.show")}
                    </Button>
                  ) : null}
                  {showSquashResolution ? (
                    <Button
                      variant="outline"
                      size="sm"
                      loading={squashing}
                      disabled={squashing}
                      onPress={onSquashResolution}
                      testID="jj-squash-resolution"
                    >
                      {t("rustV2.jj.panel.squashResolution")}
                    </Button>
                  ) : null}
                </View>
              </Alert>
            </View>
          ) : null}
          <SettingsSection
            title={t("rustV2.jj.panel.workingCopy")}
            trailing={commitButton}
            testID="jj-working-copy-section"
          >
            {status.files.length === 0 ? (
              <Text style={styles.muted} testID="jj-no-changes">
                {t("rustV2.jj.panel.noChanges")}
              </Text>
            ) : (
              <View style={styles.card}>
                {status.files.map((file, index) => (
                  <WorkingCopyFileRow
                    key={file.path}
                    file={file}
                    isFirst={index === 0}
                    onOpen={onOpenFile}
                    onRestore={onRestoreFile}
                  />
                ))}
              </View>
            )}
          </SettingsSection>
          <SettingsSection title={t("rustV2.jj.panel.stack")} testID="jj-stack-section">
            <View style={styles.card}>
              {changes.map((change, index) => (
                <StackEntry
                  key={change.change_id}
                  change={change}
                  status={status}
                  isWorkingCopy={index === 0}
                  isTrunk={index === changes.length - 1}
                  workspaceNames={workspaceNames}
                  expanded={expanded.has(change.change_id)}
                  onToggle={onToggleChange}
                  onAction={onChangeAction}
                  registerRow={registerRow}
                  renderFiles={renderChangeFiles}
                />
              ))}
            </View>
          </SettingsSection>
        </View>
      </ScrollView>
    </View>
  );
}

function StackEntry({
  change,
  status,
  isWorkingCopy,
  isTrunk,
  workspaceNames,
  expanded,
  onToggle,
  onAction,
  registerRow,
  renderFiles,
}: {
  change: Change;
  status: WorkspaceJj;
  isWorkingCopy: boolean;
  isTrunk: boolean;
  workspaceNames: ReadonlyMap<string, string>;
  expanded: boolean;
  onToggle: (change: Change) => void;
  onAction: (action: StackRowAction, change: Change) => void;
  registerRow: (changeId: string, node: View | null) => void;
  renderFiles: (change: Change) => ReactNode;
}): ReactElement {
  const changeId = change.change_id;
  const ref = useCallback(
    (node: View | null) => registerRow(changeId, node),
    [changeId, registerRow],
  );
  const others = useMemo(
    () => otherWorkingCopies(change, status.workspace_id).map((id) => workspaceNames.get(id) ?? id),
    [change, status.workspace_id, workspaceNames],
  );
  return (
    <View collapsable={false} ref={ref}>
      <StackRow
        change={change}
        isWorkingCopy={isWorkingCopy}
        isTrunk={isTrunk}
        otherWorkspaces={others}
        canSquash={!change.parents.includes(status.trunk.change_id) && !change.immutable}
        isFirst={isWorkingCopy}
        expanded={expanded}
        onToggle={onToggle}
        onAction={onAction}
      >
        {expanded ? renderFiles(change) : null}
      </StackRow>
    </View>
  );
}

function PanelHeader({
  status,
  onRebase,
  rebasing,
}: {
  status: WorkspaceJj;
  onRebase: () => void;
  rebasing: boolean;
}): ReactElement {
  const { t } = useTranslation();
  const bookmark = status.bookmark?.name ?? null;
  const behind = isBehindTrunk(status);
  return (
    <View style={styles.header} testID="jj-panel-header">
      <Text style={styles.headerText} numberOfLines={1}>
        <Text style={bookmark ? styles.bookmark : styles.headerMuted} testID="jj-panel-bookmark">
          {bookmark ?? t("rustV2.jj.panel.notPushed")}
        </Text>
        <Text style={styles.headerMuted}>
          {` · ${t("rustV2.jj.panel.changeCount", { count: stackChangeCount(status) })}`}
        </Text>
      </Text>
      {/* The slot keeps its height whether or not trunk moved, so nothing below shifts. */}
      <View style={styles.headerTrailing}>
        {behind ? (
          <>
            <Text style={styles.headerMuted} testID="jj-trunk-moved">
              {t("rustV2.jj.panel.trunkMoved")}
            </Text>
            <Button
              variant="outline"
              size="sm"
              loading={rebasing}
              disabled={rebasing}
              onPress={onRebase}
              testID="jj-rebase"
            >
              {rebasing ? t("rustV2.jj.panel.rebasing") : t("rustV2.jj.panel.rebase")}
            </Button>
          </>
        ) : null}
      </View>
    </View>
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

const restoreIcon = <ThemedRestore size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />;

function WorkingCopyFileRow({
  file,
  isFirst,
  onOpen,
  onRestore,
}: {
  file: JjFile;
  isFirst: boolean;
  onOpen: (file: JjFile) => void;
  onRestore: (file: JjFile) => void;
}): ReactElement {
  const { t } = useTranslation();
  const isCompact = useIsCompactFormFactor();
  const [isHovered, setIsHovered] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const handlePointerEnter = useCallback(() => setIsHovered(true), []);
  const handlePointerLeave = useCallback(() => setIsHovered(false), []);
  const handleOpen = useCallback(() => onOpen(file), [file, onOpen]);
  const handleRestore = useCallback(() => onRestore(file), [file, onRestore]);
  const showKebab = isHovered || isNative || isCompact || menuOpen;
  const rowStyle = useCallback(
    ({ hovered }: PressableStateCallbackType & { hovered?: boolean }) => [
      styles.fileRow,
      !isFirst && styles.rowBorder,
      hovered && styles.rowHovered,
    ],
    [isFirst],
  );
  const path =
    file.old_path && file.old_path !== file.path ? `${file.old_path} → ${file.path}` : file.path;
  return (
    <View
      style={styles.rowContainer}
      onPointerEnter={handlePointerEnter}
      onPointerLeave={handlePointerLeave}
      testID={`jj-file-${file.path}`}
    >
      <PressHighlight
        accessibilityRole="button"
        accessibilityLabel={file.path}
        onPress={handleOpen}
        style={rowStyle}
        highlightStyle={styles.rowPressed}
      >
        <FileStatusIcon file={file} />
        <Text style={styles.filePath} numberOfLines={1}>
          {path}
        </Text>
        <View
          style={[styles.kebabSlot, !showKebab && styles.hidden]}
          pointerEvents={showKebab ? "auto" : "none"}
        >
          <DropdownMenu open={menuOpen} onOpenChange={setMenuOpen}>
            <DropdownMenuTrigger
              hitSlop={8}
              style={kebabTriggerStyle}
              accessibilityRole="button"
              accessibilityLabel={t("rustV2.jj.file.actions")}
              testID={`jj-file-kebab-${file.path}`}
            >
              {renderKebabIcon}
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" width={200}>
              <DropdownMenuItem leading={restoreIcon} onSelect={handleRestore}>
                {t("rustV2.jj.file.restore")}
              </DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </View>
      </PressHighlight>
    </View>
  );
}

function kebabTriggerStyle({ hovered = false }: { hovered?: boolean }) {
  return [styles.kebabTrigger, hovered && styles.kebabTriggerHovered];
}

/** An expanded stack change's files, read with `jj.diff`. */
function ChangeFiles({
  serverId,
  source,
  workspaceId,
  change,
  onOpen,
}: {
  serverId: string;
  source: TopicSource;
  workspaceId: string;
  change: Change;
  onOpen: (change: Change, file: JjFile) => void;
}): ReactElement {
  const { t } = useTranslation();
  const input = useMemo(() => ({ change_id: change.change_id }), [change.change_id]);
  const diff = useJjDiff(serverId, source, workspaceId, input);
  if (!diff.data) {
    return (
      <View style={styles.changeFilesState}>
        <MutedSpinner />
        <Text style={styles.muted}>{t("rustV2.jj.row.filesLoading")}</Text>
      </View>
    );
  }
  if (diff.data.files.length === 0) {
    return <Text style={styles.muted}>{t("rustV2.jj.row.noFiles")}</Text>;
  }
  return (
    <View>
      {diff.data.files.map((file) => (
        <ChangeFileRow key={file.path} change={change} file={file} onOpen={onOpen} />
      ))}
    </View>
  );
}

function ChangeFileRow({
  change,
  file,
  onOpen,
}: {
  change: Change;
  file: JjDiffFile;
  onOpen: (change: Change, file: JjFile) => void;
}): ReactElement {
  const jjFile = useMemo<JjFile>(
    () => ({
      path: file.path,
      old_path: file.old_path,
      status: file.status,
      conflict: Boolean(file.conflict) || change.conflicted_paths.includes(file.path),
    }),
    [change.conflicted_paths, file],
  );
  const handlePress = useCallback(() => onOpen(change, jjFile), [change, jjFile, onOpen]);
  return (
    <PressHighlight
      accessibilityRole="button"
      accessibilityLabel={file.path}
      onPress={handlePress}
      style={styles.changeFileRow}
      highlightStyle={styles.rowPressed}
      testID={`jj-change-file-${change.change_id}-${file.path}`}
    >
      <FileStatusIcon file={jjFile} />
      <Text style={styles.filePath} numberOfLines={1}>
        {file.path}
      </Text>
      <Text style={styles.statText}>
        <Text style={styles.additions}>{`+${file.additions}`}</Text>
        <Text> </Text>
        <Text style={styles.deletions}>{`−${file.deletions}`}</Text>
      </Text>
    </PressHighlight>
  );
}

// ---------------------------------------------------------------- container

type OpenSheet =
  | { kind: "commit" }
  | { kind: "describe"; change: Change }
  | { kind: "bookmark"; change: Change }
  | { kind: "split"; change: Change }
  | { kind: "conflict"; target: ConflictTarget }
  | { kind: "diff"; change: Change; path: string; input: { change_id: string; path: string } };

interface JjChangesPanelProps {
  serverId: string;
  workspaceId: string;
  /** Opens a working-copy file's diff in the diff panel. */
  onOpenWorkingCopyFile: (path: string) => void;
}

export function JjChangesPanel({
  serverId,
  workspaceId,
  onOpenWorkingCopyFile,
}: JjChangesPanelProps): ReactElement {
  const { t } = useTranslation();
  const source = useRustSource(serverId);
  const state = useJjStatus(serverId, source, workspaceId);
  const status = topicValue(state);
  const workspaces = useRustWorkspaces(serverId, source, Boolean(source));
  const workspaceNames = useMemo(
    () => new Map((workspaces.data ?? []).map((workspace) => [workspace.id, workspace.title])),
    [workspaces.data],
  );
  const workspaceBookmark = useMemo(
    () => workspaces.data?.find((workspace) => workspace.id === workspaceId)?.bookmark ?? null,
    [workspaceId, workspaces.data],
  );

  if (!source) return <View style={styles.container} />;
  if (!status) {
    const error = state.status === "loading" ? state.error : null;
    return (
      <View style={styles.centerState} testID="jj-changes-panel-loading">
        {error ? (
          <Text style={styles.muted}>
            {t("rustV2.jj.panel.loadFailed", { message: error.message })}
          </Text>
        ) : (
          <MutedSpinner />
        )}
      </View>
    );
  }
  return (
    <LoadedChangesPanel
      serverId={serverId}
      source={source}
      workspaceId={workspaceId}
      status={status}
      workspaceNames={workspaceNames}
      defaultBookmark={status.bookmark?.name ?? workspaceBookmark ?? ""}
      onOpenWorkingCopyFile={onOpenWorkingCopyFile}
    />
  );
}

function LoadedChangesPanel({
  serverId,
  source,
  workspaceId,
  status,
  workspaceNames,
  defaultBookmark,
  onOpenWorkingCopyFile,
}: {
  serverId: string;
  source: TopicSource;
  workspaceId: string;
  status: WorkspaceJj;
  workspaceNames: ReadonlyMap<string, string>;
  defaultBookmark: string;
  onOpenWorkingCopyFile: (path: string) => void;
}): ReactElement {
  const { t } = useTranslation();
  const toast = useToast();
  const changeActions = useJjChangeActions(source, workspaceId);
  const bookmarkActions = useJjBookmarkActions(source, workspaceId);
  const gitActions = useJjGitActions(source, workspaceId);
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(() => new Set());
  const [sheet, setSheet] = useState<OpenSheet | null>(null);
  const closeSheet = useCallback(() => setSheet(null), []);

  const fail = useCallback(
    (error: unknown) =>
      toast.error(t("rustV2.jj.panel.failed", { message: toRustCallError(error).message })),
    [t, toast],
  );

  const toggleChange = useCallback((change: Change) => {
    setExpanded((current) => {
      const next = new Set(current);
      if (next.has(change.change_id)) next.delete(change.change_id);
      else next.add(change.change_id);
      return next;
    });
  }, []);

  const push = useCallback(
    async (change: Change) => {
      try {
        let bookmark = change.bookmarks[0];
        if (!bookmark && defaultBookmark) {
          await bookmarkActions.set.mutateAsync({
            name: defaultBookmark,
            change_id: change.change_id,
            allow_backwards: true,
          });
          bookmark = defaultBookmark;
        }
        const pushed = await gitActions.push.mutateAsync(bookmark ? { bookmark } : {});
        toast.show(t("rustV2.jj.actions.pushed", { bookmark: pushed.bookmark }));
      } catch (error) {
        fail(error);
      }
    },
    [bookmarkActions.set, defaultBookmark, fail, gitActions.push, t, toast],
  );

  const handleAction = useCallback(
    async (action: StackRowAction, change: Change) => {
      const onError = { onError: fail };
      switch (action) {
        case "describe":
        case "bookmark":
        case "split":
          setSheet({ kind: action, change });
          return;
        case "new":
          changeActions.create.mutate({ parents: [change.change_id] }, onError);
          return;
        case "edit":
          changeActions.edit.mutate({ change_id: change.change_id }, onError);
          return;
        case "squash":
          changeActions.squash.mutate({ from: change.change_id, into: change.parents[0] }, onError);
          return;
        case "rebase":
          changeActions.rebase.mutate({ branch: change.change_id, onto: "trunk()" }, onError);
          return;
        case "push":
          await push(change);
          return;
        case "abandon": {
          const { prefix, rest } = changeIdParts(change);
          const confirmed = await confirmDialog({
            title: t("rustV2.jj.row.abandonConfirmTitle", { change: `${prefix}${rest}` }),
            message: t("rustV2.jj.row.abandonConfirmMessage"),
            confirmLabel: t("rustV2.jj.row.abandon"),
            destructive: true,
          });
          if (confirmed) changeActions.abandon.mutate({ change_id: change.change_id }, onError);
          return;
        }
      }
    },
    [changeActions, fail, push, t],
  );

  const openFile = useCallback(
    (file: JjFile) => {
      if (file.conflict) {
        setSheet({
          kind: "conflict",
          target: { changeId: status.working_copy.change_id, path: file.path },
        });
        return;
      }
      onOpenWorkingCopyFile(file.path);
    },
    [onOpenWorkingCopyFile, status.working_copy.change_id],
  );

  const openChangeFile = useCallback((change: Change, file: JjFile) => {
    if (file.conflict) {
      setSheet({ kind: "conflict", target: { changeId: change.change_id, path: file.path } });
      return;
    }
    setSheet({
      kind: "diff",
      change,
      path: file.path,
      input: { change_id: change.change_id, path: file.path },
    });
  }, []);

  const restoreFile = useCallback(
    async (file: JjFile) => {
      const confirmed = await confirmDialog({
        title: t("rustV2.jj.file.restoreConfirmTitle", { path: file.path }),
        message: t("rustV2.jj.file.restoreConfirmMessage"),
        confirmLabel: t("rustV2.jj.file.restore"),
        destructive: true,
      });
      if (!confirmed) return;
      changeActions.restore.mutate({ paths: [file.path] }, { onError: fail });
    },
    [changeActions.restore, fail, t],
  );

  const rebase = useCallback(
    () => changeActions.rebase.mutate({}, { onError: fail }),
    [changeActions.rebase, fail],
  );
  const squashResolution = useCallback(
    () => changeActions.squash.mutate({}, { onError: fail }),
    [changeActions.squash, fail],
  );
  const openCommit = useCallback(() => setSheet({ kind: "commit" }), []);

  const renderChangeFiles = useCallback(
    (change: Change) => (
      <ChangeFiles
        serverId={serverId}
        source={source}
        workspaceId={workspaceId}
        change={change}
        onOpen={openChangeFile}
      />
    ),
    [openChangeFile, serverId, source, workspaceId],
  );

  const formProps = { source, workspaceId, onClose: closeSheet };
  let sheetNode: ReactNode = null;
  if (sheet?.kind === "commit") {
    sheetNode = (
      <CommitSheet
        {...formProps}
        files={status.files}
        initialMessage={status.working_copy.description}
      />
    );
  } else if (sheet?.kind === "describe") {
    sheetNode = <DescribeSheet {...formProps} change={sheet.change} />;
  } else if (sheet?.kind === "bookmark") {
    sheetNode = (
      <BookmarkSheet {...formProps} change={sheet.change} defaultName={defaultBookmark} />
    );
  } else if (sheet?.kind === "split") {
    sheetNode = <SplitSheet {...formProps} serverId={serverId} change={sheet.change} />;
  } else if (sheet?.kind === "conflict") {
    sheetNode = <ConflictView {...formProps} serverId={serverId} {...sheet.target} />;
  } else if (sheet?.kind === "diff") {
    const { prefix, rest } = changeIdParts(sheet.change);
    sheetNode = (
      <JjDiffSheet
        serverId={serverId}
        source={source}
        workspaceId={workspaceId}
        input={sheet.input}
        subtitle={`${prefix}${rest} · ${sheet.path}`}
        onClose={closeSheet}
      />
    );
  }

  return (
    <>
      <ChangesPanelView
        status={status}
        workspaceNames={workspaceNames}
        expanded={expanded}
        onToggleChange={toggleChange}
        onChangeAction={handleAction}
        onOpenFile={openFile}
        onRestoreFile={restoreFile}
        onCommit={openCommit}
        onRebase={rebase}
        rebasing={changeActions.rebase.isPending}
        onSquashResolution={squashResolution}
        squashing={changeActions.squash.isPending}
        renderChangeFiles={renderChangeFiles}
      />
      {sheetNode}
    </>
  );
}

const styles = StyleSheet.create((theme) => ({
  container: {
    flex: 1,
    minHeight: 0,
  },
  scroll: {
    flex: 1,
  },
  scrollContent: {
    padding: theme.spacing[4],
  },
  centerState: {
    flex: 1,
    alignItems: "center",
    justifyContent: "center",
    padding: theme.spacing[6],
  },
  header: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: theme.spacing[2],
    minHeight: 32,
    marginBottom: theme.spacing[4],
  },
  headerText: {
    flexShrink: 1,
    fontSize: theme.fontSize.base,
  },
  bookmark: {
    color: theme.colors.foreground,
    fontFamily: theme.fontFamily.mono,
    fontSize: theme.fontSize.sm,
  },
  headerMuted: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  headerTrailing: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  alert: {
    marginBottom: theme.spacing[6],
  },
  alertActions: {
    flexDirection: "row",
    gap: theme.spacing[2],
  },
  card: {
    backgroundColor: theme.colors.surface1,
    borderRadius: theme.borderRadius.lg,
    borderWidth: 1,
    borderColor: theme.colors.border,
    overflow: "hidden",
  },
  muted: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  rowContainer: {
    position: "relative",
  },
  fileRow: {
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
  filePath: {
    flex: 1,
    minWidth: 0,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.sm,
    fontFamily: theme.fontFamily.mono,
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
  changeFilesState: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    paddingVertical: theme.spacing[1],
  },
  changeFileRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    paddingVertical: theme.spacing[1],
    borderRadius: theme.borderRadius.base,
  },
  statText: {
    fontFamily: theme.fontFamily.mono,
    fontSize: theme.fontSize.sm,
  },
  additions: {
    color: theme.colors.statusSuccess,
  },
  deletions: {
    color: theme.colors.statusDanger,
  },
}));
