import type { TFunction } from "i18next";
import { useCallback, useEffect, useState } from "react";
import {
  useIsMutating,
  useMutation,
  useMutationState,
  type MutationState,
} from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { View } from "react-native";
import { ProviderAuthentication } from "@/authentication";
import { ProviderInstallationSection } from "@/components/provider-installation-section";
import { SettingsCard, SettingsRow, SettingsSection } from "@/components/settings";
import { Alert } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { readAcpProviderInstallGuide } from "@/hooks/use-acp-provider-catalog";
import { useDaemonConfig } from "@/hooks/use-daemon-config";
import { useProvidersSnapshot } from "@/hooks/use-providers-snapshot";
import { useHostFeature } from "@/runtime/host-features";
import { useHostRuntimeIsConnected } from "@/runtime/host-runtime";
import { useRustHostFeature } from "@/rust-host/client";
import { toRustCallError, useRustSource } from "@/rust-v2/source";
import {
  readDetailPresence,
  readShownInstallation,
  readShownModels,
  type DetailPresence,
} from "./detail-sections";
import { AdvancedSection } from "./advanced-section";
import { readCustomCommand } from "./custom-command";
import { readMissingSecret } from "./instance-settings";
import { useSettingValues } from "./use-setting-values";
import {
  useProviderConfigActions,
  useProviderSettingsWriter,
  type ProviderEntry,
} from "./provider-config";
import { ProviderModels } from "./provider-models";
import { ProviderNotice } from "./provider-notice";
import {
  finishUpdate,
  idleUpdate,
  observeRefresh,
  readInstalledVersion,
  readUpdateOutcome,
  startUpdate,
  type UpdateOutcome,
  type UpdatePhase,
} from "./update-outcome";
import type { ProviderRefresh } from "./provider-refresh";
import { useProviderRemoval } from "./provider-removal";
import { ProviderSettingsForm } from "./provider-settings-form";
import { useSheetOpening } from "./sheet-opening";
import { SignInCommand } from "./sign-in-command";
import {
  useProviderInstallation,
  type ProviderInstallationRead,
} from "./use-provider-installation";

export interface ProviderDetailState {
  provider: string;
  /** The provider's name, kept while this page removes it. */
  label: string;
  presence: DetailPresence;
  /** Config owns the provider, so Remove can delete it. */
  canRemove: (entry: ProviderEntry) => boolean;
  /** A Remove is running, or has succeeded and whatever shows the provider is closing. */
  removing: boolean;
  remove: () => void;
  /** The Enabled switch is being saved. */
  toggling: boolean;
  setEnabled: (enabled: boolean) => void;
  installation: ProviderInstallationRead;
  /** A Check again is running, asked for on the row or the page. */
  checking: boolean;
  /** Asks for the provider's status, version and models again. */
  checkAgain: () => void;
  // FORK(provider-refresh-error): a failed Check again is shown. Upstream: ignored.
  /** Why the last Check again, asked for on the row or the page, failed, or null. */
  checkError: string | null;
  /** The sheet that renames the provider. Each opening is counted, so it starts a fresh form. */
  renameSheet: { visible: boolean; opening: number };
  startRenaming: () => void;
  stopRenaming: () => void;
}

/**
 * What one provider shows and does, for its list row and for its detail's header and body. A
 * provider being removed leaves the host's list before the removal answers; its detail keeps
 * showing it until the frame closes. A caller is keyed by host and provider, so nothing read for
 * one carries over.
 */
export function useProviderDetail({
  serverId,
  provider,
  onRemoved,
}: {
  serverId: string;
  provider: string;
  /** The provider was removed; leave its detail. */
  onRemoved: () => void;
}): ProviderDetailState {
  const { entries, error, refresh } = useProvidersSnapshot(serverId);
  const connected = useHostRuntimeIsConnected(serverId);
  const { canRemove, remove, setEnabled, isToggling } = useProviderConfigActions(serverId);
  const listed = Boolean(entries?.some((entry) => entry.provider === provider));
  const removing = useProviderRemoval({ serverId, providerId: provider, listed });
  const renameSheet = useSheetOpening();
  const { open: startRenaming, close: stopRenaming } = renameSheet;
  const presence = readDetailPresence({ provider, connected, entries, error, removing });
  const shown = presence.kind === "found" ? presence.entry : null;
  const label = shown?.label ?? provider;
  const installation = useProviderInstallation({ serverId, provider, entry: shown });
  const handleRemove = useCallback(() => {
    if (!shown) return;
    void remove(shown, label).then((removed) => {
      if (removed) onRemoved();
      return removed;
    });
  }, [label, onRemoved, remove, shown]);
  const handleSetEnabled = useCallback(
    (enabled: boolean) => setEnabled(provider, enabled),
    [provider, setEnabled],
  );
  // A row and the page beside it each hold this state, so they read a check from its mutation.
  const checkKey = ["provider-check", serverId, provider];
  const refreshInstallation = installation.refresh;
  const { mutate: check } = useMutation({
    mutationKey: checkKey,
    // The host may be on this machine or the local network while the browser reports offline.
    networkMode: "always",
    // Answers with why the provider refresh failed, or null.
    mutationFn: async (): Promise<string | null> => {
      const [refreshed] = await Promise.allSettled([refresh([provider]), refreshInstallation()]);
      if (refreshed.status === "fulfilled") return null;
      const failure: unknown = refreshed.reason;
      return failure instanceof Error ? failure.message : String(failure);
    },
  });
  const checking = useIsMutating({ mutationKey: checkKey }) > 0;
  const checkAgain = useCallback(() => check(), [check]);
  const lastCheck = useMutationState({
    filters: { mutationKey: checkKey },
    select: (mutation) => mutation.state as MutationState<string | null>,
  }).at(-1);
  // A check asked for before this opened is history; the provider may have recovered since.
  const [openedAt] = useState(() => Date.now());
  const checkError =
    lastCheck && lastCheck.submittedAt >= openedAt ? (lastCheck.data ?? null) : null;
  return {
    provider,
    label,
    presence,
    canRemove,
    removing: removing !== null,
    remove: handleRemove,
    toggling: isToggling(provider),
    setEnabled: handleSetEnabled,
    installation,
    checking,
    checkAgain,
    checkError,
    renameSheet: { visible: renameSheet.visible, opening: renameSheet.opening },
    startRenaming,
    stopRenaming,
  };
}

/**
 * The name and description of a duplicate or a custom command provider are the user's, once the
 * host's config says what they are. The host reports `extends` only for a duplicate.
 */
export function useRenamable(serverId: string, entry: ProviderEntry): boolean {
  const instances = useHostFeature(serverId, "providerInstances");
  const { config } = useDaemonConfig(serverId);
  if (!instances || !config) return false;
  return Boolean(entry.extends) || readCustomCommand(entry.provider, config.providers) !== null;
}

/** The parts of a provider's detail that follow from its state. */
export function readProviderView({
  detail,
  entry,
  instances,
}: {
  detail: ProviderDetailState;
  entry: ProviderEntry;
  /** The host can set a provider's settings and secrets. */
  instances: boolean;
}) {
  // Only a host that can save the provider's secrets has a field to send the user to.
  const missingSecret = instances ? readMissingSecret(entry.instanceSettings) : null;
  const installation = readShownInstallation({
    entry,
    installation: detail.installation.state,
    installGuide: readAcpProviderInstallGuide(detail.provider),
  });
  const refresh: ProviderRefresh = {
    checkedAt: entry.fetchedAt,
    // The probe running again is a refresh too, whoever asked for it.
    busy: detail.checking || entry.status === "loading",
    run: detail.checkAgain,
  };
  const models = readShownModels(entry, installation);
  return {
    missingSecret,
    installation,
    models,
    refresh,
    // The model list says when the provider was last checked; without it the status line does.
    checkedIn: models === "all" ? ("models" as const) : ("status" as const),
  };
}

/**
 * Everything about one provider under its header: an instance's settings and sign-in, its
 * installation, what it launches, then its custom models and the models it reports. The page and
 * the sheet frame the same body.
 *
 * The reported models come last: the list comes and goes with the provider's status and its length
 * changes, so nothing sits under it.
 */
export function ProviderDetail(props: ProviderDetailProps) {
  // Keyed so that nothing typed for one account, a secret above all, reaches another.
  return <AccountDetail key={`${props.serverId}:${props.detail.provider}`} {...props} />;
}

interface ProviderDetailProps {
  serverId: string;
  detail: ProviderDetailState;
}

function AccountDetail({ serverId, detail }: ProviderDetailProps) {
  const { provider, presence, installation } = detail;
  const instances = useHostFeature(serverId, "providerInstances");
  if (presence.kind !== "found") return <AbsentProvider presence={presence} />;

  const entry = presence.entry;
  const view = readProviderView({ detail, entry, instances });

  return (
    <View testID="provider-detail">
      {instances ? <InstanceSetup serverId={serverId} entry={entry} /> : null}
      <ProviderAuthentication serverId={serverId} entry={entry} />
      <ProviderInstallationSection
        state={view.installation}
        updates={installation.updates}
        action={installation.action}
      />
      {/* FORK(native-provider-update): in-app updates for the native Codex and Claude CLIs. */}
      {provider === "codex" || provider === "claude" ? (
        <NativeProviderUpdate
          key={`${serverId}:${provider}`}
          serverId={serverId}
          provider={provider}
          onUpdated={detail.checkAgain}
          installedVersion={readInstalledVersion(installation.state)}
          refreshing={detail.checking}
        />
      ) : null}
      {instances ? (
        <AdvancedSection serverId={serverId} provider={entry.provider} disabled={detail.removing} />
      ) : null}
      {view.models ? (
        <ProviderModels
          serverId={serverId}
          entry={entry}
          refresh={view.checkedIn === "models" ? view.refresh : null}
        />
      ) : null}
    </View>
  );
}

function NativeProviderUpdate({
  serverId,
  provider,
  onUpdated,
  installedVersion,
  refreshing,
}: {
  serverId: string;
  provider: "codex" | "claude";
  onUpdated: () => void;
  installedVersion: string | null;
  refreshing: boolean;
}) {
  const { t } = useTranslation();
  const supported = useRustHostFeature(serverId, "providerCliUpdate");
  const source = useRustSource(serverId);
  const connected = useHostRuntimeIsConnected(serverId);
  const [pending, setPending] = useState(false);
  const [phase, setPhase] = useState<UpdatePhase>(idleUpdate);
  const [error, setError] = useState<string | null>(null);
  const run = useCallback(async () => {
    if (!source || !connected || pending) return;
    setPending(true);
    setPhase(startUpdate(installedVersion));
    setError(null);
    try {
      await source.call(
        "provider.installation.update.request",
        { provider },
        { timeoutMs: 185_000 },
      );
      setPhase(finishUpdate);
      onUpdated();
    } catch (failure) {
      setPhase(idleUpdate);
      setError(toRustCallError(failure).message);
    } finally {
      setPending(false);
    }
  }, [connected, installedVersion, onUpdated, pending, provider, source]);
  useEffect(() => {
    setPhase((current) => observeRefresh(current, { refreshing, version: installedVersion }));
  }, [installedVersion, refreshing]);
  if (!supported) return null;
  const hint = describeUpdatePhase(phase, provider, t);
  return (
    <SettingsSection title={t("settings.providers.installation.title")}>
      <SettingsCard>
        <SettingsRow label={t("settings.providers.installation.updates")} hint={hint}>
          <Button
            variant="outline"
            disabled={!connected}
            loading={pending}
            onPress={run}
            testID="provider-native-update"
          >
            {t("settings.providers.installation.update")}
          </Button>
        </SettingsRow>
      </SettingsCard>
      {error ? (
        <Alert
          variant="error"
          title={t("settings.providers.installation.updateFailed")}
          description={error}
        />
      ) : null}
    </SettingsSection>
  );
}

function describeUpdatePhase(phase: UpdatePhase, provider: string, t: TFunction): string {
  const outcome = readUpdateOutcome(phase);
  if (outcome) return describeUpdateOutcome(outcome, t);
  if (phase.kind === "refreshing" || phase.kind === "done") {
    return t("settings.providers.installation.updated");
  }
  return `${provider} update`;
}

function describeUpdateOutcome(outcome: UpdateOutcome, t: TFunction): string {
  switch (outcome.kind) {
    case "changed":
      return t("settings.providers.installation.versionChanged", {
        from: outcome.from,
        to: outcome.to,
      });
    case "unchanged":
      return t("settings.providers.installation.alreadyUpToDate", { version: outcome.version });
    case "installed":
      return outcome.version;
  }
}

function AbsentProvider({ presence }: { presence: Exclude<DetailPresence, { kind: "found" }> }) {
  const { t } = useTranslation();
  const messages = {
    loading: t("settings.providers.loading"),
    missing: t("settings.providers.detail.notOnHost"),
    offline: t("settings.providers.unavailable"),
  };
  const message = presence.kind === "failed" ? presence.message : messages[presence.kind];
  return <ProviderNotice message={message} testID={`provider-detail-${presence.kind}`} />;
}

/** The settings form and sign-in command, for hosts that support provider instances. */
function InstanceSetup({ serverId, entry }: { serverId: string; entry: ProviderEntry }) {
  return (
    <>
      {entry.instanceSettings ? (
        <InstanceSettings
          serverId={serverId}
          provider={entry.provider}
          settings={entry.instanceSettings}
        />
      ) : null}
      {entry.signInCommand ? <SignInCommand command={entry.signInCommand} /> : null}
    </>
  );
}

function InstanceSettings({
  serverId,
  provider,
  settings,
}: {
  serverId: string;
  provider: string;
  settings: NonNullable<ProviderEntry["instanceSettings"]>;
}) {
  const writer = useProviderSettingsWriter(serverId, provider);
  const { config } = useDaemonConfig(serverId);
  const values = useSettingValues({ serverId, providerId: provider, fields: settings.fields });
  // A write sends the stored record back whole, so there is nothing to edit until it has loaded.
  if (!config) return null;
  return <ProviderSettingsForm settings={settings} values={values} writer={writer} />;
}
