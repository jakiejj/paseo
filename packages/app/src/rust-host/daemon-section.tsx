import { useQueryClient } from "@tanstack/react-query";
import { useCallback, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { SettingsCard, SettingsRow, SettingsSection } from "@/components/settings";
import { Alert } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import type { EditingTextInputHandle } from "@/components/ui/text-input";
import { useFetchQuery } from "@/data/query";
import { useHostRuntimeClient } from "@/runtime/host-runtime";
import { useSessionStore } from "@/stores/session-store";
import { getRustHostClient, rustDaemonStatusQueryKey, type RustHostClient } from "./client";
import type { PluginListItem } from "@getpaseo/protocol/messages";
import { ConfirmSheet } from "./confirm-sheet";
import {
  classifyGroqKeyError,
  describeClusterMembership,
  describeGroqKey,
  type GroqKeyFailure,
  parseGroqKeyDraft,
  toDaemonStatusRows,
} from "./daemon-model";
import { RelaySection } from "./relay/relay-section";
import { TextEditRow } from "./text-edit-row";
import { useRustHostFeature } from "./client";

/**
 * What a Rust host reports about itself (`daemon.status`, `host.list`), and its Groq key
 * (`groq.key.*`), which the app can set unless config.toml sets it.
 */
export function RustDaemonSection({ serverId }: { serverId: string }) {
  const daemonClient = useHostRuntimeClient(serverId);
  const client = useMemo(() => getRustHostClient(daemonClient), [daemonClient]);
  const supportsNativePlugins = useRustHostFeature(serverId, "nativePluginManagement");
  if (!client) {
    return null;
  }
  return (
    <>
      <RustDaemonStatusCard serverId={serverId} client={client} />
      <RelaySection serverId={serverId} />
      {supportsNativePlugins ? (
        <RustPluginManagementSection serverId={serverId} client={client} />
      ) : null}
    </>
  );
}

function RustPluginManagementSection({
  serverId,
  client,
}: {
  serverId: string;
  client: RustHostClient;
}) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const key = useMemo(() => ["rust-host-plugins", serverId] as const, [serverId]);
  const plugins = useFetchQuery({
    queryKey: key,
    queryFn: () => client.listPlugins(),
    dataShape: "list",
    staleTimeMs: 1_000,
  });
  const refresh = useCallback(
    () => queryClient.invalidateQueries({ queryKey: key }),
    [key, queryClient],
  );
  const [busyId, setBusyId] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const manage = useCallback(
    async (id: string, action: "enable" | "disable" | "reload") => {
      setBusyId(id);
      try {
        if (action === "enable") await client.enablePlugin(id);
        else if (action === "disable") await client.disablePlugin(id);
        else await client.reloadPlugin(id);
        await refresh();
      } catch (error) {
        setActionError(error instanceof Error ? error.message : String(error));
      } finally {
        setBusyId(null);
      }
    },
    [client, refresh],
  );
  return (
    <SettingsSection title={t("rustHost.plugins.title")} testID="rust-host-plugins">
      {actionError ? <Alert size="sm" variant="error" description={actionError} /> : null}
      {plugins.isError ? (
        <Alert size="sm" variant="error" description={t("rustHost.plugins.loadFailed")} />
      ) : null}
      <SettingsCard>
        {(plugins.data ?? []).map((plugin) => (
          <NativePluginRow
            key={plugin.id}
            plugin={plugin}
            busy={busyId === plugin.id}
            onManage={manage}
            client={client}
          />
        ))}
        {plugins.data?.length === 0 ? <SettingsRow hint={t("rustHost.plugins.empty")} /> : null}
      </SettingsCard>
    </SettingsSection>
  );
}

export function NativePluginRow({
  plugin,
  busy,
  onManage,
  client,
}: {
  plugin: PluginListItem;
  busy: boolean;
  onManage(id: string, action: "enable" | "disable" | "reload"): Promise<void>;
  client: RustHostClient;
}) {
  const { t } = useTranslation();
  const [logs, setLogs] = useState<string | null>(null);
  const [logsError, setLogsError] = useState<string | null>(null);
  const loadLogs = useCallback(async () => {
    setLogsError(null);
    try {
      const entries = await client.getPluginLogs(plugin.id);
      setLogs(entries.map((entry) => entry.message).join("\n") || t("rustHost.plugins.logsEmpty"));
    } catch (error) {
      setLogsError(error instanceof Error ? error.message : String(error));
    }
  }, [client, plugin.id, t]);
  const enableDisable = useCallback(
    () => onManage(plugin.id, plugin.enabled ? "disable" : "enable"),
    [onManage, plugin.enabled, plugin.id],
  );
  const reload = useCallback(() => onManage(plugin.id, "reload"), [onManage, plugin.id]);
  return (
    <>
      <SettingsRow
        label={plugin.name ?? plugin.id}
        hint={`${plugin.id} · ${plugin.nativeStatus ?? plugin.status}`}
      >
        <View style={nativePluginStyles.actions}>
          <Button size="sm" disabled={busy} loading={busy} onPress={enableDisable}>
            {plugin.enabled ? t("rustHost.plugins.disable") : t("rustHost.plugins.enable")}
          </Button>
          {plugin.builtin === false ? (
            <Button size="sm" disabled={busy} onPress={reload}>
              {t("rustHost.plugins.reload")}
            </Button>
          ) : null}
          {plugin.builtin === false ? (
            <Button size="sm" disabled={busy} onPress={loadLogs}>
              {t("rustHost.plugins.logs")}
            </Button>
          ) : null}
        </View>
      </SettingsRow>
      {logsError ? (
        <SettingsRow error={logsError} errorTestID={`plugin-logs-error-${plugin.id}`} />
      ) : null}
      {logs !== null ? (
        <SettingsRow label={t("rustHost.plugins.logsTitle", { name: plugin.name ?? plugin.id })}>
          <Text selectable style={nativePluginStyles.logs}>
            {logs}
          </Text>
        </SettingsRow>
      ) : null}
    </>
  );
}

const nativePluginStyles = StyleSheet.create((theme) => ({
  actions: { flexDirection: "row", flexWrap: "wrap", gap: theme.spacing[2] },
  logs: { fontFamily: theme.fontFamily.mono, color: theme.colors.foreground, maxHeight: 220 },
}));

function RustDaemonStatusCard({ serverId, client }: { serverId: string; client: RustHostClient }) {
  const { t } = useTranslation();
  const statusQuery = useFetchQuery({
    queryKey: rustDaemonStatusQueryKey(serverId),
    queryFn: () => client.getDaemonStatus(),
    dataShape: "value",
    staleTimeMs: 30_000,
  });
  const clusterQuery = useFetchQuery({
    queryKey: ["rust-host-cluster-hosts", serverId],
    queryFn: () => client.listClusterHosts(),
    dataShape: "value",
    staleTimeMs: 30_000,
  });
  // The adapter sets this from the host's `dictation` capability: its own Groq key, a `via_host`,
  // or a cluster member with a key.
  const dictationAvailable = useSessionStore(
    (state) =>
      state.sessions[serverId]?.serverInfo?.capabilities?.voice?.dictation?.enabled === true,
  );

  const rows = statusQuery.data ? toDaemonStatusRows(statusQuery.data) : null;
  const membership = clusterQuery.data ? describeClusterMembership(clusterQuery.data) : null;
  let clusterValue: string | undefined;
  if (clusterQuery.isError) {
    clusterValue = t("rustHost.daemon.cluster.unavailable");
  } else if (membership?.kind === "solo") {
    clusterValue = t("rustHost.daemon.cluster.solo");
  } else if (membership?.kind === "member") {
    clusterValue = t("rustHost.daemon.cluster.member", {
      hosts: membership.names.join(", "),
      online: membership.online,
      total: membership.others,
    });
  }

  return (
    <SettingsSection title={t("rustHost.daemon.title")} testID="rust-host-daemon-section">
      {statusQuery.isError ? (
        <Alert size="sm" variant="error" description={t("rustHost.daemon.loadFailed")} />
      ) : null}
      <SettingsCard testID="rust-host-daemon-card">
        {/* SettingsCard borders each direct child, so the status rows go in as an array. */}
        {statusQuery.isError
          ? null
          : [
              <ValueRow key="version" label={t("rustHost.daemon.version")} value={rows?.version} />,
              <ValueRow key="uptime" label={t("rustHost.daemon.uptime")} value={rows?.uptime} />,
              <ValueRow
                key="listen"
                label={t("rustHost.daemon.listen")}
                value={rows?.listen}
                mono
              />,
              <ValueRow key="home" label={t("rustHost.daemon.home")} value={rows?.home} mono />,
              <ValueRow
                key="logFile"
                label={t("rustHost.daemon.logFile")}
                value={rows?.logFile}
                mono
              />,
            ]}
        <ValueRow
          label={t("rustHost.daemon.cluster.label")}
          value={clusterValue}
          testID="rust-host-daemon-cluster"
        />
        <GroqKeyRow serverId={serverId} client={client} />
        <ValueRow
          label={t("rustHost.daemon.dictation.label")}
          value={
            dictationAvailable
              ? t("rustHost.daemon.dictation.available")
              : t("rustHost.daemon.dictation.unavailable")
          }
          testID="rust-host-daemon-dictation"
        />
      </SettingsCard>
    </SettingsSection>
  );
}

type GroqKeyState =
  | { kind: "idle"; failure: GroqKeyFailure | null }
  | { kind: "editing"; hasDraft: boolean; failure: GroqKeyFailure | null }
  | { kind: "saving" }
  | { kind: "confirmingClear" }
  | { kind: "clearing" };

const IDLE: GroqKeyState = { kind: "idle", failure: null };

function groqKeyQueryKey(serverId: string) {
  return ["rust-host-groq-key", serverId] as const;
}

/**
 * The host's Groq key: its status, and Set/Change/Clear unless config.toml sets it. The key is read
 * from the input when saving and the input is cleared at once, so it never sits in React state.
 * Saving re-sends server_info (see the adapter's `setGroqKey`), which refreshes the Dictation row.
 */
function GroqKeyRow({ serverId, client }: { serverId: string; client: RustHostClient }) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const statusQuery = useFetchQuery({
    queryKey: groqKeyQueryKey(serverId),
    queryFn: () => client.getGroqKeyStatus(),
    dataShape: "value",
    staleTimeMs: 30_000,
  });
  const inputRef = useRef<EditingTextInputHandle>(null);
  const [state, setState] = useState<GroqKeyState>(IDLE);

  // The key is only an argument here: it never enters React state or the query cache.
  const submit = useCallback(
    async (key: string) => {
      const clearing = key === "";
      setState({ kind: clearing ? "clearing" : "saving" });
      const settle = (next: GroqKeyState) =>
        setState((current) =>
          current.kind === "saving" || current.kind === "clearing" ? next : current,
        );
      try {
        const next = await client.setGroqKey(key);
        queryClient.setQueryData(groqKeyQueryKey(serverId), next);
        settle(IDLE);
      } catch (error) {
        const failure = classifyGroqKeyError(error);
        if (failure === "conflict") {
          void queryClient.invalidateQueries({ queryKey: groqKeyQueryKey(serverId) });
        }
        settle(
          failure === "failed" && !clearing
            ? { kind: "editing", hasDraft: false, failure }
            : { kind: "idle", failure },
        );
      }
    },
    [client, queryClient, serverId],
  );

  const handleEdit = useCallback(
    () => setState({ kind: "editing", hasDraft: false, failure: null }),
    [],
  );
  const handleCancel = useCallback(() => setState(IDLE), []);
  const handleChangeText = useCallback((text: string) => {
    const hasDraft = parseGroqKeyDraft(text) !== null;
    setState((current) => (current.kind === "editing" ? { ...current, hasDraft } : current));
  }, []);
  const handleSave = useCallback(() => {
    const input = inputRef.current;
    const key = parseGroqKeyDraft(input?.getText() ?? "");
    input?.reset();
    if (key !== null) void submit(key);
  }, [submit]);
  const handleClear = useCallback(() => setState({ kind: "confirmingClear" }), []);
  const handleConfirmClear = useCallback(() => void submit(""), [submit]);

  const label = t("rustHost.daemon.groqKey.label");
  const failure = state.kind === "idle" || state.kind === "editing" ? state.failure : null;
  const pending = state.kind === "saving" || state.kind === "clearing";
  let error: string | undefined;
  if (failure === "conflict") {
    error = t("rustHost.daemon.groqKey.conflict");
  } else if (failure === "failed") {
    error = t("rustHost.daemon.groqKey.saveFailed");
  }

  if (state.kind === "editing" || state.kind === "saving") {
    return (
      <TextEditRow
        label={label}
        hint={t("rustHost.daemon.groqKey.editHint")}
        error={error}
        onChangeText={handleChangeText}
        secureTextEntry
        saveDisabled={state.kind === "saving" || !state.hasDraft}
        saving={state.kind === "saving"}
        onSave={handleSave}
        onCancel={handleCancel}
        inputRef={inputRef}
        testID="rust-host-daemon-groq-key"
      />
    );
  }

  if (statusQuery.isError) {
    return (
      <ValueRow
        label={label}
        value={t("rustHost.daemon.groqKey.unavailable")}
        testID="rust-host-daemon-groq-key"
      />
    );
  }
  const row = statusQuery.data ? describeGroqKey(statusQuery.data) : null;
  if (!row) {
    return <ValueRow label={label} value={undefined} testID="rust-host-daemon-groq-key" />;
  }
  if (!row.editable) {
    return <ConfigGroqKeyRow label={label} error={error} />;
  }
  return (
    <>
      <SettingsRow
        label={label}
        hint={
          row.display === "set"
            ? t("rustHost.daemon.groqKey.status.set")
            : t("rustHost.daemon.groqKey.status.notSet")
        }
        error={error}
        testID="rust-host-daemon-groq-key"
      >
        <View style={styles.actions}>
          {row.clearable ? (
            <Button
              variant="outline"
              onPress={handleClear}
              disabled={pending}
              testID="rust-host-daemon-groq-key-clear"
            >
              {t("rustHost.daemon.groqKey.clear")}
            </Button>
          ) : null}
          <Button
            variant="outline"
            onPress={handleEdit}
            disabled={pending}
            testID="rust-host-daemon-groq-key-edit"
          >
            {row.display === "set" ? t("common.actions.change") : t("rustHost.daemon.groqKey.set")}
          </Button>
        </View>
      </SettingsRow>
      {state.kind === "confirmingClear" || state.kind === "clearing" ? (
        <ConfirmSheet
          title={t("rustHost.daemon.groqKey.clearConfirmTitle")}
          message={t("rustHost.daemon.groqKey.clearConfirmMessage")}
          confirmLabel={t("rustHost.daemon.groqKey.clear")}
          destructive
          pending={pending}
          onConfirm={handleConfirmClear}
          onCancel={handleCancel}
          testID="rust-host-daemon-groq-key-clear-confirm"
        />
      ) : null}
    </>
  );
}

/** A key from config.toml: shown, not editable here. */
function ConfigGroqKeyRow({ label, error }: { label: string; error: string | undefined }) {
  const { t } = useTranslation();
  const hint = useMemo(
    () => (
      <View>
        <Text style={styles.hint}>{t("rustHost.daemon.groqKey.status.config")}</Text>
        <Text style={styles.hint}>{t("rustHost.daemon.groqKey.configHint")}</Text>
      </View>
    ),
    [t],
  );
  return <SettingsRow label={label} hint={hint} error={error} testID="rust-host-daemon-groq-key" />;
}

function ValueRow({
  label,
  value,
  mono = false,
  testID,
}: {
  label: string;
  /** Undefined while loading. */
  value: string | undefined;
  mono?: boolean;
  testID?: string;
}) {
  const hint = useMemo(
    () => (
      <Text selectable style={mono ? styles.monoValue : styles.hint}>
        {value ?? "—"}
      </Text>
    ),
    [mono, value],
  );
  return <SettingsRow label={label} hint={hint} testID={testID} />;
}

const styles = StyleSheet.create((theme) => ({
  hint: { color: theme.colors.foregroundMuted, fontSize: theme.fontSize.sm },
  actions: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  monoValue: {
    color: theme.colors.foregroundMuted,
    fontFamily: theme.fontFamily.mono,
    fontSize: theme.fontSize.sm,
    marginTop: theme.spacing[1],
  },
}));
