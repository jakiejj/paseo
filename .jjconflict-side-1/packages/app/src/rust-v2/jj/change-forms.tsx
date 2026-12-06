// The stack row kebab's form actions: Describe…, Set bookmark… and Split…. Each is one focused
// sheet with a single primary action; the new state arrives on `jj.status`.

import { useCallback, useMemo, useState, type ReactElement, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { Button } from "@/components/ui/button";
import { Field, FormTextInput } from "@/components/ui/form-field";
import { useToast } from "@/contexts/toast-context";
import type { TopicSource } from "@/subscriptions/source";
import { useJjBookmarkActions, useJjChangeActions, useJjDiff } from "../hooks";
import { changeIdParts } from "../model";
import { toRustCallError } from "../source";
import { MutedSpinner } from "../spinner";
import type { Change, JjFile } from "../wire";
import { FileChecklist, useFilePicker } from "./commit-sheet";

interface ChangeFormProps {
  source: TopicSource;
  workspaceId: string;
  change: Change;
  onClose: () => void;
}

function changeLabel(change: Change): string {
  const { prefix, rest } = changeIdParts(change);
  return `${prefix}${rest}`;
}

function useFail() {
  const { t } = useTranslation();
  const toast = useToast();
  return useCallback(
    (error: unknown) =>
      toast.error(t("rustV2.jj.panel.failed", { message: toRustCallError(error).message })),
    [t, toast],
  );
}

function FormSheet({
  title,
  change,
  submitLabel,
  pendingLabel,
  pending,
  canSubmit,
  onSubmit,
  onClose,
  testID,
  children,
}: {
  title: string;
  change: Change;
  submitLabel: string;
  pendingLabel: string;
  pending: boolean;
  canSubmit: boolean;
  onSubmit: () => void;
  onClose: () => void;
  testID: string;
  children: ReactNode;
}): ReactElement {
  const header = useMemo(() => ({ title, subtitle: changeLabel(change) }), [change, title]);
  const footer = useMemo(
    () => (
      <Button
        onPress={onSubmit}
        loading={pending}
        disabled={!canSubmit || pending}
        testID={`${testID}-submit`}
      >
        {pending ? pendingLabel : submitLabel}
      </Button>
    ),
    [canSubmit, onSubmit, pending, pendingLabel, submitLabel, testID],
  );
  return (
    <AdaptiveModalSheet visible onClose={onClose} header={header} footer={footer} testID={testID}>
      <View style={styles.body}>{children}</View>
    </AdaptiveModalSheet>
  );
}

export function DescribeSheet({
  source,
  workspaceId,
  change,
  onClose,
}: ChangeFormProps): ReactElement {
  const { t } = useTranslation();
  const fail = useFail();
  const { describe } = useJjChangeActions(source, workspaceId);
  const [message, setMessage] = useState(change.description.trim());
  const submit = useCallback(
    () =>
      describe.mutate(
        { change_id: change.change_id, message: message.trim() },
        { onSuccess: onClose, onError: fail },
      ),
    [change.change_id, describe, fail, message, onClose],
  );
  return (
    <FormSheet
      title={t("rustV2.jj.describe.title")}
      change={change}
      submitLabel={t("rustV2.jj.describe.save")}
      pendingLabel={t("rustV2.jj.describe.saving")}
      pending={describe.isPending}
      canSubmit
      onSubmit={submit}
      onClose={onClose}
      testID="jj-describe-sheet"
    >
      <Field label={t("rustV2.jj.describe.messageLabel")}>
        <FormTextInput
          multiline
          autoFocus
          initialValue={message}
          onChangeText={setMessage}
          testID="jj-describe-message"
        />
      </Field>
    </FormSheet>
  );
}

export function BookmarkSheet({
  source,
  workspaceId,
  change,
  defaultName,
  onClose,
}: ChangeFormProps & { defaultName: string }): ReactElement {
  const { t } = useTranslation();
  const fail = useFail();
  const { set } = useJjBookmarkActions(source, workspaceId);
  const [name, setName] = useState(change.bookmarks[0] ?? defaultName);
  const submit = useCallback(
    () =>
      set.mutate(
        { name: name.trim(), change_id: change.change_id, allow_backwards: true },
        { onSuccess: onClose, onError: fail },
      ),
    [change.change_id, fail, name, onClose, set],
  );
  return (
    <FormSheet
      title={t("rustV2.jj.bookmark.title")}
      change={change}
      submitLabel={t("rustV2.jj.bookmark.save")}
      pendingLabel={t("rustV2.jj.bookmark.saving")}
      pending={set.isPending}
      canSubmit={name.trim() !== ""}
      onSubmit={submit}
      onClose={onClose}
      testID="jj-bookmark-sheet"
    >
      <Field label={t("rustV2.jj.bookmark.nameLabel")}>
        <FormTextInput
          autoFocus
          autoCapitalize="none"
          autoCorrect={false}
          initialValue={name}
          onChangeText={setName}
          onSubmitEditing={submit}
          testID="jj-bookmark-name"
        />
      </Field>
    </FormSheet>
  );
}

/** Split needs the change's files, so it reads them before showing the picker. */
export function SplitSheet({
  serverId,
  source,
  workspaceId,
  change,
  onClose,
}: ChangeFormProps & { serverId: string }): ReactElement {
  const input = useMemo(() => ({ change_id: change.change_id }), [change.change_id]);
  const diff = useJjDiff(serverId, source, workspaceId, input);
  const files = useMemo<JjFile[] | null>(
    () =>
      diff.data?.files.map((file) => ({
        path: file.path,
        old_path: file.old_path,
        status: file.status,
        conflict: Boolean(file.conflict),
      })) ?? null,
    [diff.data],
  );
  // The picker ticks every file when it mounts, so it mounts again once the files arrive.
  return (
    <SplitForm
      key={files ? "files" : "loading"}
      source={source}
      workspaceId={workspaceId}
      change={change}
      files={files}
      onClose={onClose}
    />
  );
}

function SplitForm({
  source,
  workspaceId,
  change,
  files,
  onClose,
}: ChangeFormProps & { files: JjFile[] | null }): ReactElement {
  const { t } = useTranslation();
  const fail = useFail();
  const { split } = useJjChangeActions(source, workspaceId);
  const [message, setMessage] = useState(change.description.trim());
  const picker = useFilePicker(files ?? []);
  const paths = files?.filter((file) => picker.selected.has(file.path)).map((file) => file.path);
  // Taking every file, or none, leaves one side empty: that is a describe, not a split.
  const canSubmit =
    Boolean(files && paths) &&
    (paths?.length ?? 0) > 0 &&
    (paths?.length ?? 0) < (files?.length ?? 0) &&
    message.trim() !== "";
  const submit = useCallback(() => {
    if (!paths) return;
    split.mutate(
      { change_id: change.change_id, paths, message: message.trim() },
      { onSuccess: onClose, onError: fail },
    );
  }, [change.change_id, fail, message, onClose, paths, split]);
  return (
    <FormSheet
      title={t("rustV2.jj.split.title")}
      change={change}
      submitLabel={t("rustV2.jj.split.submit")}
      pendingLabel={t("rustV2.jj.split.submitting")}
      pending={split.isPending}
      canSubmit={canSubmit}
      onSubmit={submit}
      onClose={onClose}
      testID="jj-split-sheet"
    >
      <Text style={styles.meta}>{t("rustV2.jj.split.description")}</Text>
      <Field label={t("rustV2.jj.split.messageLabel")}>
        <FormTextInput
          multiline
          initialValue={message}
          onChangeText={setMessage}
          testID="jj-split-message"
        />
      </Field>
      <Field label={t("rustV2.jj.split.filesLabel")}>
        {files ? (
          <FileChecklist files={files} picker={picker} testIDPrefix="jj-split-file" />
        ) : (
          <MutedSpinner />
        )}
      </Field>
    </FormSheet>
  );
}

const styles = StyleSheet.create((theme) => ({
  body: {
    gap: theme.spacing[4],
  },
  meta: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
}));
