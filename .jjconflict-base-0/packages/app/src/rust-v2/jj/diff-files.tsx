// A `jj.diff` result as a list of files with their patches, for sheets: a stack change's files and
// History's "Show changes". The working copy's own files open in the diff panel instead.

import { useMemo, type ReactElement } from "react";
import { useTranslation } from "react-i18next";
import { ScrollView, Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import type { TopicSource } from "@/subscriptions/source";
import { useJjDiff, type JjDiffInput } from "../hooks";
import { toRustCallError } from "../source";
import { MutedSpinner } from "../spinner";
import type { JjDiffFile } from "../wire";

interface JjDiffFilesProps {
  serverId: string;
  source: TopicSource;
  workspaceId: string;
  input: JjDiffInput;
}

export function JjDiffFiles({
  serverId,
  source,
  workspaceId,
  input,
}: JjDiffFilesProps): ReactElement {
  const { t } = useTranslation();
  const diff = useJjDiff(serverId, source, workspaceId, input);
  if (diff.isError) {
    return (
      <Text style={styles.meta}>
        {t("rustV2.jj.diff.loadFailed", { message: toRustCallError(diff.error).message })}
      </Text>
    );
  }
  if (!diff.data) return <MutedSpinner />;
  if (diff.data.files.length === 0) {
    return <Text style={styles.meta}>{t("rustV2.jj.diff.empty")}</Text>;
  }
  return (
    <View style={styles.list}>
      {diff.data.files.map((file) => (
        <DiffFileView key={`${file.old_path ?? ""}:${file.path}`} file={file} />
      ))}
    </View>
  );
}

/** A sheet over `JjDiffFiles`; `subtitle` names what is compared. */
export function JjDiffSheet({
  subtitle,
  onClose,
  ...props
}: JjDiffFilesProps & { subtitle?: string; onClose: () => void }): ReactElement {
  const { t } = useTranslation();
  const header = useMemo(() => ({ title: t("rustV2.jj.diff.title"), subtitle }), [subtitle, t]);
  return (
    <AdaptiveModalSheet visible onClose={onClose} header={header} testID="jj-diff-sheet">
      <JjDiffFiles {...props} />
    </AdaptiveModalSheet>
  );
}

function DiffFileView({ file }: { file: JjDiffFile }): ReactElement {
  const { t } = useTranslation();
  const path =
    file.old_path && file.old_path !== file.path ? `${file.old_path} → ${file.path}` : file.path;
  return (
    <View style={styles.file}>
      <View style={styles.fileHeader}>
        <Text style={styles.filePath} numberOfLines={1}>
          {path}
        </Text>
        <Text style={styles.additions}>{`+${file.additions}`}</Text>
        <Text style={styles.deletions}>{`−${file.deletions}`}</Text>
      </View>
      {file.binary ? (
        <Text style={styles.meta}>{t("rustV2.jj.diff.binary")}</Text>
      ) : (
        <ScrollView horizontal>
          <Text selectable style={styles.patch}>
            {file.patch}
          </Text>
        </ScrollView>
      )}
      {file.truncated ? <Text style={styles.meta}>{t("rustV2.jj.diff.truncated")}</Text> : null}
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  list: {
    gap: theme.spacing[3],
  },
  meta: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  file: {
    gap: theme.spacing[1],
    borderWidth: 1,
    borderColor: theme.colors.border,
    borderRadius: theme.borderRadius.md,
    padding: theme.spacing[2],
  },
  fileHeader: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  filePath: {
    flex: 1,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.sm,
    fontFamily: theme.fontFamily.mono,
  },
  additions: {
    color: theme.colors.statusSuccess,
    fontSize: theme.fontSize.sm,
    fontFamily: theme.fontFamily.mono,
  },
  deletions: {
    color: theme.colors.statusDanger,
    fontSize: theme.fontSize.sm,
    fontFamily: theme.fontFamily.mono,
  },
  patch: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.sm,
    fontFamily: theme.fontFamily.mono,
  },
}));
