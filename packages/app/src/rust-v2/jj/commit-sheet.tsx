// Commit from the changes panel (docs/jj.md, "Changes panel"): a message prefilled from `@`'s
// description and the working copy's files with checkboxes, then `jj.change.commit {paths}`.
// Unticked files stay in the new `@`.

import { useCallback, useMemo, useState, type ReactElement } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { Button } from "@/components/ui/button";
import { CheckboxRow } from "@/components/ui/checkbox";
import { Field, FormTextInput } from "@/components/ui/form-field";
import { useToast } from "@/contexts/toast-context";
import type { TopicSource } from "@/subscriptions/source";
import { agentsTopic } from "@/subscriptions/topics";
import { topicValue, useRustTopic } from "../use-topic";
import { useJjChangeActions } from "../hooks";
import { changeIdParts } from "../model";
import { toRustCallError } from "../source";
import type { JjFile } from "../wire";
import { FileStatusIcon } from "./file-status-icon";

const NO_PARAMS = {};

interface CommitSheetProps {
  serverId: string;
  source: TopicSource;
  workspaceId: string;
  files: readonly JjFile[];
  /** `@`'s description, which the message starts from. */
  initialMessage: string;
  onClose: () => void;
}

export function CommitSheet({
  serverId,
  source,
  workspaceId,
  files,
  initialMessage,
  onClose,
}: CommitSheetProps): ReactElement {
  const { t } = useTranslation();
  const agents = topicValue(useRustTopic(serverId, source, agentsTopic, NO_PARAMS));
  const agentName = useCallback((id: string) => agents?.get(id)?.title || id, [agents]);
  const toast = useToast();
  const { commit } = useJjChangeActions(source, workspaceId);
  const [message, setMessage] = useState(initialMessage.trim());
  const picker = useFilePicker(files);
  const canSubmit =
    message.trim() !== "" && (files.length === 0 || picker.selected.size > 0) && !commit.isPending;

  const handleSubmit = useCallback(() => {
    commit.mutate(
      { message: message.trim(), ...picker.pathsParam() },
      {
        onSuccess: (result) => {
          const { prefix, rest } = changeIdParts(result.committed);
          toast.show(t("rustV2.jj.commit.committed", { change: `${prefix}${rest}` }));
          onClose();
        },
        onError: (error) =>
          toast.error(t("rustV2.jj.panel.failed", { message: toRustCallError(error).message })),
      },
    );
  }, [commit, message, onClose, picker, t, toast]);

  const header = useMemo(() => ({ title: t("rustV2.jj.commit.title") }), [t]);
  const footer = useMemo(
    () => (
      <Button
        onPress={handleSubmit}
        loading={commit.isPending}
        disabled={!canSubmit}
        testID="jj-commit-submit"
      >
        {commit.isPending ? t("rustV2.jj.commit.submitting") : t("rustV2.jj.commit.submit")}
      </Button>
    ),
    [canSubmit, commit.isPending, handleSubmit, t],
  );

  return (
    <AdaptiveModalSheet
      visible
      onClose={onClose}
      header={header}
      footer={footer}
      testID="jj-commit-sheet"
    >
      <View style={styles.body}>
        <Field label={t("rustV2.jj.commit.messageLabel")}>
          <FormTextInput
            multiline
            autoFocus
            initialValue={message}
            onChangeText={setMessage}
            placeholder={t("rustV2.jj.commit.messagePlaceholder")}
            testID="jj-commit-message"
          />
        </Field>
        {files.length > 0 ? (
          <Field label={t("rustV2.jj.commit.filesLabel")}>
            <FileChecklist
              agentName={agentName}
              files={files}
              picker={picker}
              testIDPrefix="jj-commit-file"
            />
          </Field>
        ) : null}
      </View>
    </AdaptiveModalSheet>
  );
}

export interface FilePicker {
  selected: ReadonlySet<string>;
  toggle: (path: string) => void;
  /** `{paths}` when only some files are picked; nothing when all are, so jj takes the whole change. */
  pathsParam: () => { paths?: string[] };
}

/** Every file starts ticked. */
export function useFilePicker(files: readonly JjFile[]): FilePicker {
  const [selected, setSelected] = useState<ReadonlySet<string>>(
    () => new Set(files.map((file) => file.path)),
  );
  const toggle = useCallback((path: string) => {
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });
  }, []);
  const pathsParam = useCallback(() => {
    if (files.every((file) => selected.has(file.path))) return {};
    return { paths: files.filter((file) => selected.has(file.path)).map((file) => file.path) };
  }, [files, selected]);
  return { selected, toggle, pathsParam };
}

export function FileChecklist({
  agentName,
  files,
  picker,
  testIDPrefix,
}: {
  files: readonly JjFile[];
  agentName?: (id: string) => string;
  picker: FilePicker;
  testIDPrefix: string;
}): ReactElement {
  return (
    <View style={styles.card}>
      {files.map((file, index) => (
        <FileCheckRow
          key={file.path}
          file={file}
          claimants={file.claimed_by?.map((id) => agentName?.(id) ?? id).join(", ")}
          checked={picker.selected.has(file.path)}
          onToggle={picker.toggle}
          isFirst={index === 0}
          testID={`${testIDPrefix}-${file.path}`}
        />
      ))}
    </View>
  );
}

function FileCheckRow({
  claimants,
  file,
  checked,
  onToggle,
  isFirst,
  testID,
}: {
  file: JjFile;
  claimants?: string;
  checked: boolean;
  onToggle: (path: string) => void;
  isFirst: boolean;
  testID: string;
}): ReactElement {
  const { t } = useTranslation();
  const claim = claimants ? t("rustV2.jj.commit.claimedBy", { agents: claimants }) : null;
  const handleToggle = useCallback(() => onToggle(file.path), [file.path, onToggle]);
  return (
    <CheckboxRow
      checked={checked}
      onToggle={handleToggle}
      accessibilityLabel={claim ? `${file.path}, ${claim}` : file.path}
      style={[styles.checkRow, !isFirst && styles.rowBorder]}
      testID={testID}
    >
      <FileStatusIcon file={file} />
      <View style={styles.details}>
        <Text style={styles.path} numberOfLines={1}>
          {file.path}
        </Text>
        {claim ? <Text style={styles.claim}>{claim}</Text> : null}
      </View>
    </CheckboxRow>
  );
}

const styles = StyleSheet.create((theme) => ({
  body: {
    gap: theme.spacing[4],
  },
  card: {
    backgroundColor: theme.colors.surface1,
    borderRadius: theme.borderRadius.lg,
    borderWidth: 1,
    borderColor: theme.colors.border,
    overflow: "hidden",
  },
  checkRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[3],
    paddingVertical: theme.spacing[2],
    paddingHorizontal: theme.spacing[3],
    minHeight: 40,
  },
  rowBorder: {
    borderTopWidth: 1,
    borderTopColor: theme.colors.border,
  },
  details: { flex: 1, minWidth: 0 },
  claim: { color: theme.colors.foregroundMuted, fontSize: theme.fontSize.sm },
  path: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.sm,
    fontFamily: theme.fontFamily.mono,
  },
}));
