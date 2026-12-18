// The workspace's pull request (V7): live status from `forge.status`, create, merge, and the
// workspace's archive-on-merge setting. Shown only when the host has the `github` capability.

import { useCallback, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { SettingsSwitch } from "@/components/settings";
import { Button } from "@/components/ui/button";
import { ExternalLink } from "@/components/ui/external-link";
import { Field, FormTextInput } from "@/components/ui/form-field";
import { MutedSpinner } from "./spinner";
import { SegmentedControl } from "@/components/ui/segmented-control";
import { StatusBadge } from "@/components/ui/status-badge";
import { useToast } from "@/contexts/toast-context";
import type { TopicSource } from "@/subscriptions/source";
import { confirmDialog } from "@/utils/confirm-dialog";
import { useWorkspaceFields } from "@/stores/session-store-hooks";
import {
  useForgeActions,
  usePrDetails,
  useRustHostCapabilities,
  useForgeStatus,
  useJjGitActions,
  useSetAutoArchiveOnMerge,
} from "./hooks";
import { canMergePullRequest, pullRequestBadge } from "./model";
import { toRustCallError } from "./source";
import { topicValue } from "./use-topic";
import type { PullRequest } from "./wire";

type MergeMethod = "merge" | "squash" | "rebase";

interface PullRequestSheetProps {
  serverId: string;
  workspaceId: string;
  source: TopicSource;
  onClose: () => void;
}

type Translate = ReturnType<typeof useTranslation>["t"];

/** The message for a forge failure: `unavailable` (no gh) and `unsupported` (no GitHub remote) read as setup steps. */
function forgeErrorMessage(error: unknown, t: Translate): string {
  const failure = toRustCallError(error);
  if (failure.code === "unavailable") return t("rustV2.pr.unavailable");
  if (failure.code === "unsupported") return t("rustV2.pr.unsupported");
  return t("rustV2.pr.failed", { message: failure.message });
}

export function PullRequestSheet({
  serverId,
  workspaceId,
  source,
  onClose,
}: PullRequestSheetProps) {
  const { t } = useTranslation();
  const statusState = useForgeStatus(serverId, source, workspaceId, true);
  const status = topicValue(statusState);
  const statusError = statusState.status === "live" ? null : statusState.error;

  let content;
  if (status?.pr) {
    content = (
      <PullRequestStatus
        key={JSON.stringify([serverId, workspaceId, status.pr.number, status.pr.head_sha])}
        serverId={serverId}
        source={source}
        workspaceId={workspaceId}
        pr={status.pr}
      />
    );
  } else if (status && !status.bookmark) {
    content = <NotPushed source={source} workspaceId={workspaceId} />;
  } else if (status) {
    content = <CreatePullRequest source={source} workspaceId={workspaceId} />;
  } else if (statusError) {
    content = <Text style={styles.meta}>{forgeErrorMessage(statusError, t)}</Text>;
  } else {
    content = (
      <View style={styles.loading}>
        <MutedSpinner />
        <Text style={styles.meta}>{t("rustV2.pr.loading")}</Text>
      </View>
    );
  }

  const bookmark = status?.bookmark ?? undefined;
  const header = useMemo(
    () => ({ title: t("rustV2.pr.title"), subtitle: bookmark }),
    [bookmark, t],
  );
  return (
    <AdaptiveModalSheet visible onClose={onClose} header={header} testID="rust-pull-request-sheet">
      <View style={styles.body}>
        {content}
        {/* Without gh or a GitHub remote the daemon never sees the merge, so the switch would do nothing. */}
        {status ? (
          <AutoArchiveSwitch serverId={serverId} workspaceId={workspaceId} source={source} />
        ) : null}
      </View>
    </AdaptiveModalSheet>
  );
}

function PullRequestStatus({
  serverId,
  source,
  workspaceId,
  pr,
}: {
  source: TopicSource;
  workspaceId: string;
  serverId: string;
  pr: PullRequest;
}) {
  const { t } = useTranslation();
  const toast = useToast();
  const { merge } = useForgeActions(source, workspaceId);
  const [method, setMethod] = useState<MergeMethod>("squash");
  const capabilities = useRustHostCapabilities(serverId, source);
  const target =
    capabilities.githubDetails && pr.head_sha
      ? { workspace: workspaceId, number: pr.number, head_sha: pr.head_sha }
      : null;
  const {
    autoMerge,
    update,
    timeline,
    check: details,
  } = usePrDetails(serverId, source, target, pr.state === "open");
  const badge = pullRequestBadge(pr);
  const mergeable = canMergePullRequest(pr);

  const handleMerge = useCallback(async () => {
    const confirmed = await confirmDialog({
      title: t("rustV2.pr.mergeConfirmTitle", { number: pr.number }),
      message: t("rustV2.pr.mergeConfirmMessage", { head: pr.head, base: pr.base }),
      confirmLabel: t("rustV2.pr.merge"),
    });
    if (!confirmed) return;
    merge.mutate(method, { onError: (error) => toast.error(forgeErrorMessage(error, t)) });
  }, [merge, method, pr.base, pr.head, pr.number, t, toast]);

  return (
    <View style={styles.body}>
      <View style={styles.titleRow}>
        <Text style={styles.title} numberOfLines={2}>
          {`#${pr.number} ${pr.title}`}
        </Text>
        <StatusBadge label={t(`rustV2.pr.badges.${badge.label}`)} variant={badge.tone} />
      </View>
      <Text style={styles.meta}>{`${pr.head} → ${pr.base}`}</Text>
      <ExternalLink href={pr.url}>{t("rustV2.pr.open")}</ExternalLink>
      {target ? <Conversation timeline={timeline} /> : null}
      {pr.checks.length > 0 ? (
        <View style={styles.checks}>
          <Text style={styles.sectionLabel}>{t("rustV2.pr.checks")}</Text>
          {pr.checks.map((check) => (
            <PullRequestCheck
              key={`${check.workflow ?? ""}:${check.name}`}
              enabled={Boolean(target)}
              check={check}
              details={details}
            />
          ))}
        </View>
      ) : null}
      {pr.state === "open" ? (
        <View style={styles.body}>
          <Field label={t("rustV2.pr.mergeMethod")}>
            <SegmentedControl
              options={[
                { value: "squash", label: t("rustV2.pr.methods.squash") },
                { value: "merge", label: t("rustV2.pr.methods.merge") },
                { value: "rebase", label: t("rustV2.pr.methods.rebase") },
              ]}
              value={method}
              onValueChange={setMethod}
              testID="rust-pr-merge-method"
            />
          </Field>
          {target && autoMerge.error ? (
            <Text style={styles.meta}>{forgeErrorMessage(autoMerge.error, t)}</Text>
          ) : null}
          {target ? (
            <AutoMergeButton
              autoMerge={autoMerge}
              update={update}
              merging={merge.isPending}
              method={method}
            />
          ) : null}
          <Button
            onPress={handleMerge}
            loading={merge.isPending}
            disabled={!mergeable || merge.isPending || update.isPending}
            testID="rust-pr-merge"
          >
            {merge.isPending ? t("rustV2.pr.merging") : t("rustV2.pr.merge")}
          </Button>
        </View>
      ) : null}
    </View>
  );
}

type PrDetails = ReturnType<typeof usePrDetails>;
function Conversation({ timeline }: Pick<PrDetails, "timeline">) {
  const { t } = useTranslation();
  const loadTimeline = useCallback(() => timeline.mutate(), [timeline]);
  return (
    <View style={styles.checks}>
      <Button loading={timeline.isPending} onPress={loadTimeline}>
        {t("rustV2.pr.conversation")}
      </Button>
      {timeline.error ? (
        <Text style={styles.meta}>{forgeErrorMessage(timeline.error, t)}</Text>
      ) : null}
      {timeline.data?.items.length === 0 ? (
        <Text style={styles.meta}>{t("rustV2.pr.emptyConversation")}</Text>
      ) : null}
      {timeline.data?.items.map((item) => (
        <View key={item.url} style={styles.checks}>
          <ExternalLink href={item.url}>
            {[item.author, item.review, new Date(item.at).toLocaleString()]
              .filter(Boolean)
              .join(" · ")}
          </ExternalLink>
          {item.path ? (
            <Text style={styles.meta}>
              {[
                item.path + (item.line ? `:${item.line}` : ""),
                item.resolved ? t("rustV2.pr.resolved") : null,
                item.outdated ? t("rustV2.pr.outdated") : null,
              ]
                .filter(Boolean)
                .join(" · ")}
            </Text>
          ) : null}
          {item.body ? (
            <Text selectable style={styles.checkNameBody}>
              {item.body}
            </Text>
          ) : null}
        </View>
      ))}
      {timeline.data?.truncated ? <Text style={styles.meta}>{t("rustV2.pr.partial")}</Text> : null}
    </View>
  );
}

function PullRequestCheck({
  enabled,
  check,
  details,
}: {
  enabled: boolean;
  check: PullRequest["checks"][number];
  details: PrDetails["check"];
}) {
  const { t } = useTranslation();
  const loadDetails = useCallback(() => {
    if (check.url) details.mutate(check.url);
  }, [details, check.url]);
  return (
    <View style={styles.checks}>
      <View style={styles.checkRow}>
        <Text style={styles.checkName} numberOfLines={1}>
          {check.workflow ? `${check.workflow} / ${check.name}` : check.name}
        </Text>
        {check.url ? (
          <ExternalLink href={check.url}>{check.status}</ExternalLink>
        ) : (
          <Text style={styles.meta}>{check.status}</Text>
        )}
        {enabled && check.url && /\/(job|runs)\/\d+([?#].*)?$/.test(check.url) ? (
          <Button
            loading={details.isPending && details.variables === check.url}
            onPress={loadDetails}
          >
            {t("rustV2.pr.details")}
          </Button>
        ) : null}
      </View>
      {details.variables && details.variables === check.url && details.error ? (
        <Text style={styles.meta}>{forgeErrorMessage(details.error, t)}</Text>
      ) : null}
      {details.variables === check.url && details.data ? (
        <View>
          <Text selectable style={styles.meta}>
            {[details.data.output, ...details.data.annotations, ...details.data.failed_jobs]
              .filter(Boolean)
              .join("\n") || check.status}
          </Text>
          {details.data.truncated ? (
            <Text style={styles.meta}>{t("rustV2.pr.partial")}</Text>
          ) : null}
        </View>
      ) : null}
    </View>
  );
}

function AutoMergeButton({
  autoMerge,
  update,
  merging,
  method,
}: Pick<PrDetails, "autoMerge" | "update"> & { merging: boolean; method: MergeMethod }) {
  const { t } = useTranslation();
  const toast = useToast();
  const facts = autoMerge.data;
  const autoLabel = {
    merge: t("workspace.git.actions.autoMerge.enableMerge"),
    squash: t("workspace.git.actions.autoMerge.enableSquash"),
    rebase: t("workspace.git.actions.autoMerge.enableRebase"),
  }[method];

  const change = useCallback(() => {
    if (!facts) return;
    update.mutate(
      { enabled: !facts.enabled, method },
      { onError: (error) => toast.error(forgeErrorMessage(error, t)) },
    );
  }, [facts, method, t, toast, update]);
  if (!facts || (!facts.enabled && !facts.methods.includes(method))) return null;
  const enabledLabel = facts.can_disable
    ? t("rustV2.pr.disableAuto")
    : t("workspace.git.actions.autoMerge.enabled");
  return (
    <Button
      testID="rust-pr-auto-merge"
      loading={update.isPending}
      disabled={
        merging || update.isPending || autoMerge.isFetching || (facts.enabled && !facts.can_disable)
      }
      onPress={change}
    >
      {facts.enabled ? enabledLabel : autoLabel}
    </Button>
  );
}

/** The workspace has no bookmark yet: push names one, and the pull request can follow. */
function NotPushed({ source, workspaceId }: { source: TopicSource; workspaceId: string }) {
  const { t } = useTranslation();
  const toast = useToast();
  const { push } = useJjGitActions(source, workspaceId);
  const handlePush = useCallback(() => {
    push.mutate(
      {},
      {
        onSuccess: (pushed) =>
          toast.show(t("rustV2.jj.actions.pushed", { bookmark: pushed.bookmark })),
        onError: (error) =>
          toast.error(t("rustV2.jj.panel.failed", { message: toRustCallError(error).message })),
      },
    );
  }, [push, t, toast]);
  return (
    <View style={styles.body}>
      <Text style={styles.meta}>{t("rustV2.jj.pr.notPushed")}</Text>
      <Button
        onPress={handlePush}
        loading={push.isPending}
        disabled={push.isPending}
        testID="rust-pr-push"
      >
        {push.isPending ? t("rustV2.jj.pr.pushing") : t("rustV2.jj.pr.push")}
      </Button>
    </View>
  );
}

function CreatePullRequest({ source, workspaceId }: { source: TopicSource; workspaceId: string }) {
  const { t } = useTranslation();
  const toast = useToast();
  const { create } = useForgeActions(source, workspaceId);
  const [title, setTitle] = useState("");
  const [body, setBody] = useState("");
  const [draft, setDraft] = useState(false);
  const handleCreate = useCallback(() => {
    create.mutate(
      { title, body, draft },
      { onError: (error) => toast.error(forgeErrorMessage(error, t)) },
    );
  }, [body, create, draft, t, title, toast]);
  return (
    <View style={styles.body}>
      <Text style={styles.meta}>{t("rustV2.pr.none")}</Text>
      <Field label={t("rustV2.pr.titleLabel")}>
        <FormTextInput
          initialValue=""
          onChangeText={setTitle}
          placeholder={t("rustV2.pr.generatedPlaceholder")}
          testID="rust-pr-title"
        />
      </Field>
      <Field label={t("rustV2.pr.bodyLabel")}>
        <FormTextInput
          multiline
          initialValue=""
          onChangeText={setBody}
          placeholder={t("rustV2.pr.generatedPlaceholder")}
          testID="rust-pr-body"
        />
      </Field>
      <SettingsSwitch
        label={t("rustV2.pr.draftLabel")}
        value={draft}
        onValueChange={setDraft}
        testID="rust-pr-draft"
      />
      <Button
        onPress={handleCreate}
        loading={create.isPending}
        disabled={create.isPending}
        testID="rust-pr-create"
      >
        {create.isPending ? t("rustV2.pr.creating") : t("rustV2.pr.create")}
      </Button>
    </View>
  );
}

function AutoArchiveSwitch({
  serverId,
  workspaceId,
  source,
}: {
  serverId: string;
  workspaceId: string;
  source: TopicSource;
}) {
  const { t } = useTranslation();
  const toast = useToast();
  // The workspaces topic, through the session store (workspace-feed.rust.ts).
  const autoArchive = useWorkspaceFields(serverId, workspaceId, (w) => w.autoArchiveOnMerge);
  const update = useSetAutoArchiveOnMerge(source, workspaceId);
  const handleChange = useCallback(
    (enabled: boolean) => {
      update.mutate(enabled, {
        onError: (error) =>
          toast.error(t("rustV2.pr.failed", { message: toRustCallError(error).message })),
      });
    },
    [t, toast, update],
  );
  const value = update.isPending ? (update.variables ?? false) : (autoArchive ?? false);
  return (
    <SettingsSwitch
      label={t("rustV2.pr.autoArchiveLabel")}
      hint={t("rustV2.pr.autoArchiveHint")}
      value={value}
      onValueChange={handleChange}
      disabled={autoArchive === null || update.isPending}
      testID="rust-pr-auto-archive"
    />
  );
}

const styles = StyleSheet.create((theme) => ({
  body: {
    gap: theme.spacing[3],
  },
  loading: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  titleRow: {
    flexDirection: "row",
    alignItems: "flex-start",
    gap: theme.spacing[2],
  },
  title: {
    flex: 1,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
    fontWeight: theme.fontWeight.medium,
  },
  meta: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  sectionLabel: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
    fontWeight: theme.fontWeight.medium,
  },
  checks: {
    gap: theme.spacing[1],
  },
  checkRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  checkNameBody: { color: theme.colors.foreground, fontSize: theme.fontSize.sm },
  checkName: {
    flex: 1,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.sm,
  },
}));
