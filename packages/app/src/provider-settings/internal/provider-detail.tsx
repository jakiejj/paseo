import type { TFunction } from "i18next";
import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { View } from "react-native";
import { ProviderAuthentication } from "@/authentication";
import { ProviderInstallationSection } from "@/components/provider-installation-section";
import { useProviderInstallation } from "@/components/provider-installation";
import {
  SettingsCard,
  SettingsDetailRow,
  SettingsRow,
  SettingsSection,
  SettingsSwitch,
} from "@/components/settings";
import { Alert } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { readAcpProviderInstallGuide } from "@/hooks/use-acp-provider-catalog";
import { useDaemonConfig } from "@/hooks/use-daemon-config";
import { useProvidersSnapshot } from "@/hooks/use-providers-snapshot";
import { useHostFeature } from "@/runtime/host-features";
import { useHostRuntimeIsConnected } from "@/runtime/host-runtime";
import { useRustHostFeature } from "@/rust-host/client";
import { toRustCallError, useRustSource } from "@/rust-v2/source";
import { settingsStyles } from "@/styles/settings";
import { openExternalUrl } from "@/utils/open-external-url";
import {
  readDetailPresence,
  readDetailSections,
  readShownInstallation,
  type DetailPresence,
} from "./detail-sections";
import { AdvancedSection } from "./advanced-section";
import { DiagnosticSheet } from "./diagnostic-sheet";
import { readBaseProviderId, readRemovalCopy } from "./instance";
import { InstanceIdentity } from "./instance-identity";
import { readMissingSecret } from "./instance-settings";
import { InstanceSheet } from "./instance-sheet";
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
import { ProviderRefreshButton, useCheckedLabel, type ProviderRefresh } from "./provider-refresh";
import { ProviderSettingsForm } from "./provider-settings-form";
import { SignInCommand } from "./sign-in-command";

export interface ProviderDetailState {
  provider: string;
  /** The provider's name, kept while this page removes it. */
  label: string;
  presence: DetailPresence;
  /** Config owns the provider, so Remove can delete it. */
  canRemove: (entry: ProviderEntry) => boolean;
  /** This page's Remove is running, or has succeeded and the page is closing. */
  removing: boolean;
  remove: () => void;
}

/**
 * What a provider's detail shows and its Remove, shared by the frame's title and the body. A
 * provider this page removes leaves the host's list before the removal answers; both keep showing
 * it until the frame closes.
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
  const { entries, error } = useProvidersSnapshot(serverId);
  const connected = useHostRuntimeIsConnected(serverId);
  const { canRemove, remove, removing } = useProviderConfigActions(serverId);
  const presence = readDetailPresence({ provider, connected, entries, error, removing });
  const shown = presence.kind === "found" ? presence.entry : null;
  const label = shown?.label ?? provider;
  const handleRemove = useCallback(() => {
    if (!shown) return;
    void remove(shown, label).then((removed) => {
      if (removed) onRemoved();
      return removed;
    });
  }, [label, onRemoved, remove, shown]);
  return {
    provider,
    label,
    presence,
    canRemove,
    removing: removing?.provider === provider,
    remove: handleRemove,
  };
}

/**
 * Everything about one provider, top to bottom: what is wrong, an instance's name, whether it runs,
 * its installation, its settings and sign-in, its models, then the rare actions. The page and the
 * sheet frame the same body.
 *
 * Refresh sits with the model list, which is what it is most often pressed for. A provider that
 * lists no models of its own keeps it under Troubleshooting.
 */
export function ProviderDetail(props: ProviderDetailProps) {
  // Keyed so that nothing typed for one account, a secret above all, reaches another.
  return <AccountDetail key={`${props.serverId}:${props.detail.provider}`} {...props} />;
}

interface ProviderDetailProps {
  serverId: string;
  detail: ProviderDetailState;
  /** Opens another provider's detail in the same frame, as after duplicating this one. */
  onOpenProvider: (providerId: string) => void;
}

function AccountDetail({ serverId, detail, onOpenProvider }: ProviderDetailProps) {
  const { provider, presence, label } = detail;
  const instances = useHostFeature(serverId, "providerInstances");
  const { refresh, isRefreshing } = useProvidersSnapshot(serverId);
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const installation = useProviderInstallation({ serverId, provider, visible: true });
  const refreshInstallation = installation.refresh;
  const handleRefresh = useCallback(() => {
    setRefreshError(null);
    void refresh([provider]).catch((error: unknown) => {
      setRefreshError(error instanceof Error ? error.message : String(error));
    });
    refreshInstallation();
  }, [provider, refresh, refreshInstallation]);
  if (presence.kind !== "found") return <AbsentProvider presence={presence} />;

  const entry = presence.entry;
  // Named only where the form below can set it.
  const missingSecret = instances ? readMissingSecret(entry.instanceSettings) : null;
  const shownInstallation = readShownInstallation({
    entry,
    installation: installation.state,
    installGuide: readAcpProviderInstallGuide(provider),
    secretMissing: missingSecret !== null,
  });
  const sections = readDetailSections(entry, shownInstallation);
  const listsModels = sections.models === "all";
  const providerRefresh: ProviderRefresh = {
    checkedAt: entry.fetchedAt,
    // The probe running again is a refresh too, whoever asked for it.
    busy: isRefreshing || installation.refreshing || entry.status === "loading",
    run: handleRefresh,
  };

  const error = refreshError ?? sections.error;
  return (
    <View testID="provider-detail">
      {error !== null ? (
        <ProviderErrorAlert
          label={label}
          error={error}
          missingSecret={refreshError === null ? missingSecret : null}
        />
      ) : null}
      {instances && entry.extends ? <InstanceIdentity serverId={serverId} entry={entry} /> : null}
      <EnabledCard serverId={serverId} entry={entry} />
      <ProviderInstallationSection
        state={shownInstallation}
        updates={installation.updates}
        action={installation.action}
      />
      {/* FORK(native-provider-update): in-app updates for the native Codex and Claude CLIs. */}
      {provider === "codex" || provider === "claude" ? (
        <NativeProviderUpdate
          key={`${serverId}:${provider}`}
          serverId={serverId}
          provider={provider}
          onUpdated={handleRefresh}
          installedVersion={readInstalledVersion(installation.state)}
          refreshing={installation.refreshing}
        />
      ) : null}
      {instances ? <InstanceSetup serverId={serverId} entry={entry} /> : null}
      <ProviderAuthentication serverId={serverId} entry={entry} />
      {sections.models ? (
        <ProviderModels
          serverId={serverId}
          entry={entry}
          refresh={listsModels ? providerRefresh : null}
        />
      ) : null}
      {instances ? (
        <>
          <DuplicateCard serverId={serverId} entry={entry} onCreated={onOpenProvider} />
          <AdvancedSection serverId={serverId} provider={entry.provider} />
        </>
      ) : null}
      <Troubleshooting
        serverId={serverId}
        entry={entry}
        refresh={listsModels ? null : providerRefresh}
      />
      {/* Config no longer owns a provider whose removal has succeeded. */}
      {detail.removing || detail.canRemove(entry) ? (
        <DangerZone
          serverId={serverId}
          entry={entry}
          removing={detail.removing}
          onRemove={detail.remove}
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

function ProviderErrorAlert({
  label,
  error,
  missingSecret,
}: {
  label: string;
  error: string;
  /** Stands in for the host's message: an unset required secret is setup left to do. */
  missingSecret: string | null;
}) {
  const { t } = useTranslation();
  const setup = missingSecret === null ? null : { field: missingSecret };
  return (
    <View style={settingsStyles.section}>
      <Alert
        variant={setup ? "warning" : "error"}
        title={
          setup
            ? t("settings.providers.instance.secretRequiredTitle", setup)
            : t("settings.providers.detail.unavailableTitle", { name: label })
        }
        description={
          setup
            ? t("settings.providers.instance.secretRequiredDescription", setup)
            : error || t("settings.providers.diagnostic.unknownError")
        }
        testID="provider-error"
      />
    </View>
  );
}

function EnabledCard({ serverId, entry }: { serverId: string; entry: ProviderEntry }) {
  const { t } = useTranslation();
  const { setEnabled, togglingProviderId } = useProviderConfigActions(serverId);
  const handleChange = useCallback(
    (enabled: boolean) => setEnabled(entry.provider, enabled),
    [entry.provider, setEnabled],
  );
  return (
    <View style={settingsStyles.section}>
      <SettingsCard>
        <SettingsSwitch
          label={t("settings.providers.detail.enabled")}
          value={entry.enabled}
          onValueChange={handleChange}
          disabled={togglingProviderId === entry.provider}
        />
      </SettingsCard>
    </View>
  );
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
  // A write sends the stored record back whole, so there is nothing to edit until it has loaded.
  if (!config) return null;
  return <ProviderSettingsForm settings={settings} writer={writer} />;
}

function DuplicateCard({
  serverId,
  entry,
  onCreated,
}: {
  serverId: string;
  entry: ProviderEntry;
  onCreated: (providerId: string) => void;
}) {
  const { t } = useTranslation();
  const { config } = useDaemonConfig(serverId);
  const [open, setOpen] = useState(false);
  const openSheet = useCallback(() => setOpen(true), []);
  const closeSheet = useCallback(() => setOpen(false), []);
  const handleCreated = useCallback(
    (providerId: string) => {
      setOpen(false);
      onCreated(providerId);
    },
    [onCreated],
  );
  const baseId = config ? readBaseProviderId(entry, config.providers) : null;
  if (baseId === null) return null;
  return (
    <View style={settingsStyles.section}>
      <SettingsCard>
        <SettingsRow
          label={t("settings.providers.instance.copyLabel")}
          hint={t("settings.providers.instance.duplicateHint")}
        >
          <Button variant="outline" onPress={openSheet} testID="provider-duplicate">
            {t("settings.providers.instance.duplicate")}
          </Button>
        </SettingsRow>
      </SettingsCard>
      <InstanceSheet
        serverId={serverId}
        visible={open}
        initialBaseId={baseId}
        onClose={closeSheet}
        onCreated={handleCreated}
      />
    </View>
  );
}

function Troubleshooting({
  serverId,
  entry,
  refresh,
}: {
  serverId: string;
  entry: ProviderEntry;
  /** Null when the model list carries Refresh. */
  refresh: ProviderRefresh | null;
}) {
  const { t } = useTranslation();
  const [diagnosticOpen, setDiagnosticOpen] = useState(false);
  const openDiagnostic = useCallback(() => setDiagnosticOpen(true), []);
  const closeDiagnostic = useCallback(() => setDiagnosticOpen(false), []);
  const docsUrl = entry.docsUrl;
  const openDocs = useCallback(() => {
    if (docsUrl) void openExternalUrl(docsUrl);
  }, [docsUrl]);

  return (
    <SettingsSection title={t("settings.providers.detail.troubleshooting")}>
      <SettingsCard>
        {refresh ? <ProviderStatusRow refresh={refresh} /> : null}
        <SettingsDetailRow
          label={t("settings.providers.detail.diagnosticReport")}
          onPress={openDiagnostic}
          testID="provider-diagnostic-report"
        />
        {docsUrl ? (
          <SettingsDetailRow
            label={t("settings.providers.detail.docs")}
            onPress={openDocs}
            external
            testID="provider-docs"
          />
        ) : null}
      </SettingsCard>
      <DiagnosticSheet
        serverId={serverId}
        provider={entry.provider}
        visible={diagnosticOpen}
        onClose={closeDiagnostic}
      />
    </SettingsSection>
  );
}

function ProviderStatusRow({ refresh }: { refresh: ProviderRefresh }) {
  const { t } = useTranslation();
  const checked = useCheckedLabel(refresh);
  return (
    <SettingsRow label={t("settings.providers.detail.status")} hint={checked}>
      <ProviderRefreshButton refresh={refresh} form="labelled" />
    </SettingsRow>
  );
}

function DangerZone({
  serverId,
  entry,
  removing,
  onRemove,
}: {
  serverId: string;
  entry: ProviderEntry;
  removing: boolean;
  onRemove: () => void;
}) {
  const { t } = useTranslation();
  const { config } = useDaemonConfig(serverId);
  const { hint } = readRemovalCopy(entry, config?.providers?.[entry.provider]);
  return (
    <SettingsSection title={t("settings.providers.detail.dangerZone")}>
      <SettingsCard>
        <SettingsRow label={t("settings.providers.actions.remove")} hint={t(hint)}>
          <Button variant="outline" onPress={onRemove} loading={removing} testID="provider-remove">
            {removing
              ? t("settings.providers.actions.removing")
              : t("settings.providers.remove.confirm")}
          </Button>
        </SettingsRow>
      </SettingsCard>
    </SettingsSection>
  );
}
