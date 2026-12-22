// Fork and hand off on the Rust daemon (`agent.fork` / `agent.handoff`): the existing fork menus
// open this sheet instead of the TypeScript daemon's fork-context flow, so you choose the seed
// mode, the provider, a new workspace and, for a handoff, the host.

import { useMutation } from "@tanstack/react-query";
import { useCallback, useMemo, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import type { AssistantTurnForkBoundary } from "@/agent-stream/turn-boundary";
import type { AssistantForkTarget } from "@/components/assistant-fork-menu";
import { SettingsSwitch } from "@/components/settings";
import { Button } from "@/components/ui/button";
import { Field, FormTextInput } from "@/components/ui/form-field";
import { SegmentedControl } from "@/components/ui/segmented-control";
import {
  SelectField,
  type SelectFieldDisplay,
  type SelectFieldOption,
} from "@/components/ui/select-field";
import { useToast } from "@/contexts/toast-context";
import { navigateToWorkspace } from "@/stores/navigation-active-workspace-store";
import type { TopicSource } from "@/subscriptions/source";
import {
  useAgentTimelinePage,
  useClusterHosts,
  useRustAgentRecord,
  useRustHostCapabilities,
  useRustProviders,
  useRustWorkspaces,
} from "./hooks";
import { forkBoundaryItemId, revAtItem, transcriptSize } from "./model";
import { callRust, toRustCallError, useRustSource } from "./source";
import { agentSchema } from "./wire";

type BranchKind = "fork" | "handoff";
type SeedMode = "full" | "summary";

interface BranchRequest {
  target: AssistantForkTarget;
  /** The turn end the fork keeps history up to; absent forks at the latest rev. */
  boundary?: AssistantTurnForkBoundary;
}

export interface RustAgentBranching {
  /** Opens the sheet; null on the TypeScript daemon, where the old fork flow runs. */
  openFork: ((target: AssistantForkTarget, boundary?: AssistantTurnForkBoundary) => void) | null;
  sheet: ReactNode;
}

export function useRustAgentBranching(input: {
  serverId: string;
  agentId: string;
  readOnly: boolean;
}): RustAgentBranching {
  const source = useRustSource(input.serverId);
  const [request, setRequest] = useState<BranchRequest | null>(null);
  const openFork = useCallback(
    (target: AssistantForkTarget, boundary?: AssistantTurnForkBoundary) => {
      setRequest(boundary ? { target, boundary } : { target });
    },
    [],
  );
  const close = useCallback(() => setRequest(null), []);
  const enabled = Boolean(source) && !input.readOnly;
  return {
    openFork: enabled ? openFork : null,
    sheet:
      source && request ? (
        <AgentBranchSheet
          serverId={input.serverId}
          agentId={input.agentId}
          source={source}
          request={request}
          onClose={close}
        />
      ) : null,
  };
}

interface AgentBranchSheetProps {
  serverId: string;
  agentId: string;
  source: TopicSource;
  request: BranchRequest;
  onClose: () => void;
}

const SAME = "";

// The page bound is exclusive. Older footers can be far outside the latest page.
function forkPageEnd(boundary: AssistantTurnForkBoundary | undefined): number | undefined {
  const cursor = boundary?.boundaryCursor;
  return cursor ? cursor.seq + 1 : undefined;
}

function AgentBranchSheet({ serverId, agentId, source, request, onClose }: AgentBranchSheetProps) {
  const { t } = useTranslation();
  const toast = useToast();
  const agent = useRustAgentRecord(serverId, source, agentId);
  const capabilities = useRustHostCapabilities(serverId, source);
  const timeline = useAgentTimelinePage(serverId, source, agentId, forkPageEnd(request.boundary));
  const providers = useRustProviders(serverId, source, true);
  const [kind, setKind] = useState<BranchKind>("fork");
  const [mode, setMode] = useState<SeedMode>("full");
  const [provider, setProvider] = useState(SAME);
  const [worktree, setWorktree] = useState(request.target === "workspace");
  const [host, setHost] = useState(SAME);
  const [targetWorkspace, setTargetWorkspace] = useState<string | null>(null);
  const [prompt, setPrompt] = useState("");
  const hosts = useClusterHosts(serverId, kind === "handoff");
  const targetSource = useRustSource(host || null);
  const targetWorkspaces = useRustWorkspaces(host, targetSource, kind === "handoff" && !!host);

  const boundaryItemId = timeline.data
    ? forkBoundaryItemId(timeline.data.items, request.boundary)
    : undefined;
  const size = timeline.data
    ? transcriptSize(timeline.data.items, timeline.data.has_more, boundaryItemId)
    : null;
  const atRev =
    boundaryItemId && timeline.data ? revAtItem(timeline.data.items, boundaryItemId) : null;

  const submit = useMutation({
    mutationFn: () => {
      const text = prompt.trim();
      if (kind === "fork") {
        const params: Record<string, unknown> = { id: agentId, mode, worktree };
        if (atRev !== null) params.at_rev = atRev;
        if (provider) params.provider = provider;
        if (text) params.prompt = text;
        return callRust(source, "agent.fork", params, agentSchema);
      }
      const to: Record<string, unknown> = {};
      if (provider) to.provider = provider;
      if (host) {
        to.host = host;
        if (targetWorkspace) to.workspace_id = targetWorkspace;
      }
      const params: Record<string, unknown> = { id: agentId, to, mode };
      if (text) params.prompt = text;
      return callRust(source, "agent.handoff", params, agentSchema);
    },
    onSuccess: (created) => {
      onClose();
      navigateToWorkspace({
        serverId: host || serverId,
        workspaceId: created.workspace_id,
        target: { kind: "agent", agentId: created.id },
      });
    },
    onError: (error) => {
      const message = toRustCallError(error).message;
      toast.error(
        kind === "fork"
          ? t("rustV2.agent.fork.failed", { message })
          : t("rustV2.agent.handoff.failed", { message }),
      );
    },
  });

  const providerOptions = useMemo<SelectFieldOption<string>[]>(
    () => [
      { id: "same", value: SAME, label: t("rustV2.agent.fork.providerSame") },
      ...(providers.data ?? [])
        .filter(
          (entry) => entry.available && entry.enabled !== false && entry.id !== agent?.provider,
        )
        .map((entry) => ({ id: entry.id, value: entry.id, label: entry.name })),
    ],
    [agent?.provider, providers.data, t],
  );
  const hostOptions = useMemo<SelectFieldOption<string>[]>(
    () => [
      { id: "same", value: SAME, label: t("rustV2.agent.handoff.hostSame") },
      ...(hosts.data ?? []).map((entry) => ({
        id: entry.serverId,
        value: entry.serverId,
        label: entry.label,
      })),
    ],
    [hosts.data, t],
  );
  const workspaceOptions = useMemo<SelectFieldOption<string>[]>(
    () =>
      (targetWorkspaces.data ?? []).map((entry) => ({
        id: entry.id,
        value: entry.id,
        label: entry.title,
        description: entry.bookmark ?? undefined,
      })),
    [targetWorkspaces.data],
  );

  const handleHost = useCallback((value: string) => {
    setHost(value);
    setTargetWorkspace(null);
  }, []);
  const handleSubmit = useCallback(() => submit.mutate(), [submit]);
  const needsWorkspace = kind === "handoff" && Boolean(host) && !targetWorkspace;
  const isFork = kind === "fork";
  const needsRevision = isFork && !!request.boundary && atRev === null;

  const header = useMemo(
    () => ({ title: isFork ? t("rustV2.agent.fork.title") : t("rustV2.agent.handoff.title") }),
    [isFork, t],
  );
  const footer = useMemo(
    () => (
      <Button
        onPress={handleSubmit}
        loading={submit.isPending}
        disabled={submit.isPending || needsWorkspace || needsRevision}
        testID="rust-agent-branch-submit"
      >
        {submitLabel(kind, submit.isPending, t)}
      </Button>
    ),
    [handleSubmit, kind, needsWorkspace, needsRevision, submit.isPending, t],
  );

  return (
    <AdaptiveModalSheet
      visible
      onClose={onClose}
      header={header}
      testID="rust-agent-branch-sheet"
      footer={footer}
    >
      <View style={styles.body}>
        <SegmentedControl
          fill
          options={[
            { value: "fork", label: t("rustV2.agent.menu.fork") },
            { value: "handoff", label: t("rustV2.agent.menu.handoff") },
          ]}
          value={kind}
          onValueChange={setKind}
          testID="rust-agent-branch-kind"
        />
        <Text style={styles.description}>
          {isFork ? t("rustV2.agent.fork.description") : t("rustV2.agent.handoff.description")}
        </Text>
        <Text style={styles.meta} testID="rust-agent-branch-size">
          {size ? transcriptSizeLabel(size, t) : t("rustV2.agent.fork.transcriptLoading")}
        </Text>
        <Text style={styles.meta}>{t("rustV2.agent.fork.stateLost")}</Text>
        <Field
          label={t("rustV2.agent.fork.seedLabel")}
          hint={capabilities.llm ? undefined : t("rustV2.agent.fork.seedSummaryUnavailable")}
        >
          <SegmentedControl
            options={[
              { value: "full", label: t("rustV2.agent.fork.seedFull") },
              {
                value: "summary",
                label: t("rustV2.agent.fork.seedSummary"),
                disabled: !capabilities.llm,
              },
            ]}
            value={mode}
            onValueChange={setMode}
            testID="rust-agent-branch-mode"
          />
        </Field>
        <SelectField
          label={t("rustV2.agent.fork.providerLabel")}
          value={provider}
          selectedDisplay={displayOf(providerOptions, provider)}
          options={providerOptions}
          onChange={setProvider}
          placeholder={t("rustV2.agent.fork.providerSame")}
          emptyText={t("rustV2.agent.fork.providerSame")}
          loading={providers.isLoading}
          testID="rust-agent-branch-provider"
        />
        {isFork ? (
          <SettingsSwitch
            label={t("rustV2.jj.fork.newWorkspaceLabel")}
            hint={t("rustV2.jj.fork.newWorkspaceHint")}
            value={worktree}
            onValueChange={setWorktree}
            testID="rust-agent-branch-worktree"
          />
        ) : (
          <SelectField
            label={t("rustV2.agent.handoff.hostLabel")}
            value={host}
            selectedDisplay={displayOf(hostOptions, host)}
            options={hostOptions}
            onChange={handleHost}
            placeholder={t("rustV2.agent.handoff.hostSame")}
            emptyText={t("rustV2.agent.handoff.hostSame")}
            loading={hosts.isLoading}
            testID="rust-agent-branch-host"
          />
        )}
        {!isFork && host ? (
          <SelectField
            label={t("rustV2.agent.handoff.workspaceLabel")}
            value={targetWorkspace}
            selectedDisplay={targetWorkspace ? displayOf(workspaceOptions, targetWorkspace) : null}
            options={workspaceOptions}
            onChange={setTargetWorkspace}
            placeholder={t("rustV2.agent.handoff.workspacePlaceholder")}
            emptyText={t("rustV2.agent.handoff.workspaceEmpty")}
            loading={targetWorkspaces.isLoading}
            searchable
            testID="rust-agent-branch-workspace"
          />
        ) : null}
        <Field label={t("rustV2.agent.fork.promptLabel")}>
          <FormTextInput
            multiline
            initialValue=""
            onChangeText={setPrompt}
            placeholder={t("rustV2.agent.fork.promptPlaceholder")}
            testID="rust-agent-branch-prompt"
          />
        </Field>
      </View>
    </AdaptiveModalSheet>
  );
}

type Translate = ReturnType<typeof useTranslation>["t"];

function submitLabel(kind: BranchKind, pending: boolean, t: Translate): string {
  if (kind === "fork") {
    return pending ? t("rustV2.agent.fork.submitting") : t("rustV2.agent.fork.submit");
  }
  return pending ? t("rustV2.agent.handoff.submitting") : t("rustV2.agent.handoff.submit");
}

function transcriptSizeLabel(size: ReturnType<typeof transcriptSize>, t: Translate): string {
  const values = { messages: size.messages, characters: size.characters.toLocaleString() };
  return size.partial
    ? t("rustV2.agent.fork.transcriptSizePartial", values)
    : t("rustV2.agent.fork.transcriptSize", values);
}

function displayOf(
  options: readonly SelectFieldOption<string>[],
  value: string,
): SelectFieldDisplay | null {
  const option = options.find((entry) => entry.value === value);
  return option ? { label: option.label } : null;
}

const styles = StyleSheet.create((theme) => ({
  body: {
    gap: theme.spacing[4],
  },
  description: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
  meta: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
}));
