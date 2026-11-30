import { useMutation, useQueryClient } from "@tanstack/react-query";
import * as Linking from "expo-linking";
import * as QRCode from "qrcode";
import { useCallback, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Platform, Text, View } from "react-native";
import { SvgXml } from "react-native-svg";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import { SettingsCard, SettingsRow, SettingsSection, SettingsSwitch } from "@/components/settings";
import { Alert } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { LoadingSpinner } from "@/components/ui/loading-spinner";
import { useFetchQuery } from "@/data/query";
import { useHostRuntimeClient } from "@/runtime/host-runtime";
import { openExternalUrl } from "@/utils/open-external-url";
import {
  getRustHostClient,
  type NotifyConfig,
  type NotifyConfigInput,
  useRustHostFeature,
} from "./client";
import {
  listUnreachedHosts,
  parseNtfyServerDraft,
  parseNtfyTopicDraft,
  resolveNtfySubscribeLink,
} from "./ntfy-model";
import { TextEditRow } from "./text-edit-row";

function ntfyConfigQueryKey(serverId: string) {
  return ["rust-host-ntfy-config", serverId] as const;
}

/** ntfy settings for a Rust host, which notifies through ntfy instead of Expo push. */
export function NtfyNotificationsSection({ serverId }: { serverId: string }) {
  const supported = useRustHostFeature(serverId, "ntfyNotifications");
  const daemonClient = useHostRuntimeClient(serverId);
  const client = useMemo(() => getRustHostClient(daemonClient), [daemonClient]);
  if (!supported || !client) {
    return null;
  }
  return <NtfySettings serverId={serverId} client={client} />;
}

function NtfySettings({
  serverId,
  client,
}: {
  serverId: string;
  client: NonNullable<ReturnType<typeof getRustHostClient>>;
}) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const configQuery = useFetchQuery({
    queryKey: ntfyConfigQueryKey(serverId),
    queryFn: () => client.getNotifyConfig(),
    dataShape: "value",
    staleTimeMs: 30_000,
  });
  const config = configQuery.data;
  const topic = config?.topic ?? "";
  const server = config?.server ?? "";
  const subscribeQuery = useFetchQuery({
    queryKey: ["rust-host-ntfy-subscribe-url", serverId, topic, server],
    queryFn: () => client.getNotifySubscribeUrl(),
    enabled: Boolean(config),
    dataShape: "value",
    staleTimeMs: 5 * 60 * 1000,
  });
  const subscribeUrl = subscribeQuery.data?.url ?? "";
  const qrQuery = useFetchQuery({
    queryKey: ["rust-host-ntfy-qr", subscribeUrl],
    queryFn: () =>
      QRCode.toString(subscribeUrl, { type: "svg", errorCorrectionLevel: "M", margin: 1 }),
    enabled: Boolean(subscribeUrl),
    dataShape: "value",
    staleTimeMs: 5 * 60 * 1000,
  });

  const save = useMutation({
    mutationFn: (input: NotifyConfigInput) => client.setNotifyConfig(input),
    onSuccess: (next: NotifyConfig) => {
      queryClient.setQueryData(ntfyConfigQueryKey(serverId), next);
    },
  });
  const unreached = listUnreachedHosts(save.data?.unreached);

  const handleEnabledChange = useCallback((enabled: boolean) => save.mutate({ enabled }), [save]);
  const enabled = config?.enabled ?? false;
  const editDisabled = !config || save.isPending;
  const handleTopicSave = useCallback(
    (nextTopic: string) => save.mutateAsync({ enabled, topic: nextTopic }),
    [enabled, save],
  );
  const handleServerSave = useCallback(
    (nextServer: string) => save.mutateAsync({ enabled, server: nextServer }),
    [enabled, save],
  );
  const handleSubscribe = useCallback(() => {
    const link = subscribeQuery.data;
    if (!link) return;
    const target = resolveNtfySubscribeLink(link, Platform.OS);
    if (target === link.url) {
      void openExternalUrl(target);
      return;
    }
    // No ntfy app to take the deep link: open the topic in the browser instead.
    Linking.openURL(target).catch(() => openExternalUrl(link.url));
  }, [subscribeQuery.data]);

  return (
    <SettingsSection title={t("rustHost.ntfy.title")} testID="rust-host-ntfy-section">
      {configQuery.isError ? (
        <Alert size="sm" variant="error" description={t("rustHost.ntfy.loadFailed")} />
      ) : (
        <SettingsCard testID="rust-host-ntfy-card">
          <SettingsSwitch
            label={t("rustHost.ntfy.enabled.label")}
            hint={t("rustHost.ntfy.enabled.hint")}
            value={config ? config.enabled : null}
            onValueChange={handleEnabledChange}
            disabled={editDisabled}
            testID="rust-host-ntfy-enabled"
          />
          <NtfyTextRow
            label={t("rustHost.ntfy.topic.label")}
            value={topic}
            editHint={t("rustHost.ntfy.topic.hint")}
            invalidMessage={t("rustHost.ntfy.topic.invalid")}
            parse={parseNtfyTopicDraft}
            disabled={editDisabled}
            saving={save.isPending}
            onSave={handleTopicSave}
            testID="rust-host-ntfy-topic"
          />
          <NtfyTextRow
            label={t("rustHost.ntfy.server.label")}
            value={server}
            editHint={t("rustHost.ntfy.server.hint")}
            invalidMessage={t("rustHost.ntfy.server.invalid")}
            parse={parseNtfyServerDraft}
            disabled={editDisabled}
            saving={save.isPending}
            onSave={handleServerSave}
            testID="rust-host-ntfy-server"
          />
          <SettingsRow
            label={t("rustHost.ntfy.subscribe.label")}
            hint={t("rustHost.ntfy.subscribe.hint")}
          >
            <Button
              variant="outline"
              onPress={handleSubscribe}
              disabled={!subscribeQuery.data}
              testID="rust-host-ntfy-subscribe"
            >
              {t("rustHost.ntfy.subscribe.action")}
            </Button>
          </SettingsRow>
          <View style={styles.qrRow}>
            <View style={styles.qrTile}>
              <NtfyQr
                svg={qrQuery.data ?? null}
                isError={subscribeQuery.isError || qrQuery.isError}
              />
            </View>
            {subscribeUrl ? (
              <Text selectable style={styles.url}>
                {subscribeUrl}
              </Text>
            ) : null}
          </View>
        </SettingsCard>
      )}
      {save.isError ? (
        <Alert size="sm" variant="error" description={t("rustHost.ntfy.saveFailed")} />
      ) : null}
      {unreached.length > 0 ? (
        <Alert
          size="sm"
          variant="warning"
          title={t("rustHost.ntfy.unreachedTitle")}
          description={t("rustHost.ntfy.unreachedDescription", { hosts: unreached.join(", ") })}
          testID="rust-host-ntfy-unreached"
        />
      ) : null}
    </SettingsSection>
  );
}

interface NtfyTextRowProps {
  label: string;
  /** The saved value, shown under the label until the row is edited. */
  value: string;
  editHint: string;
  invalidMessage: string;
  /** The value to save, or null when the draft is invalid. */
  parse: (draft: string) => string | null;
  disabled: boolean;
  saving: boolean;
  onSave: (value: string) => Promise<unknown>;
  testID: string;
}

function NtfyTextRow({
  label,
  value,
  editHint,
  invalidMessage,
  parse,
  disabled,
  saving,
  onSave,
  testID,
}: NtfyTextRowProps) {
  const { t } = useTranslation();
  const [draft, setDraft] = useState<string | null>(null);
  const parsed = draft === null ? null : parse(draft);
  const invalid = draft !== null && draft.trim() !== "" && parsed === null;

  const handleEdit = useCallback(() => setDraft(value), [value]);
  const handleCancel = useCallback(() => setDraft(null), []);
  const handleSave = useCallback(() => {
    if (parsed === null) return;
    if (parsed === value) {
      setDraft(null);
      return;
    }
    onSave(parsed).then(
      () => setDraft(null),
      () => undefined,
    );
  }, [onSave, parsed, value]);

  if (draft === null) {
    return (
      <SettingsRow label={label} hint={value || "—"}>
        <Button
          variant="outline"
          onPress={handleEdit}
          disabled={disabled}
          testID={`${testID}-change`}
        >
          {t("common.actions.change")}
        </Button>
      </SettingsRow>
    );
  }

  return (
    <TextEditRow
      label={label}
      hint={editHint}
      error={invalid ? invalidMessage : undefined}
      initialValue={value}
      onChangeText={setDraft}
      invalid={invalid}
      saveDisabled={disabled || parsed === null}
      saving={saving}
      onSave={handleSave}
      onCancel={handleCancel}
      testID={testID}
    />
  );
}

function NtfyQr({ svg, isError }: { svg: string | null; isError: boolean }) {
  const { t } = useTranslation();
  if (svg) {
    return (
      <SvgXml
        xml={svg}
        width="100%"
        height="100%"
        accessibilityRole="image"
        accessibilityLabel={t("rustHost.ntfy.subscribe.qrAccessibility")}
      />
    );
  }
  if (isError) {
    return <Text style={styles.qrMessage}>{t("rustHost.ntfy.subscribe.qrUnavailable")}</Text>;
  }
  return <QrSpinner />;
}

// The QR tile stays white in every theme, so its contents use a fixed gray.
const QrSpinner = withUnistyles(LoadingSpinner, (theme) => ({
  color: theme.colors.palette.zinc[500],
}));

const styles = StyleSheet.create((theme) => ({
  qrRow: {
    alignItems: "center",
    gap: theme.spacing[3],
    padding: theme.spacing[4],
  },
  qrTile: {
    alignItems: "center",
    justifyContent: "center",
    width: 200,
    maxWidth: "100%",
    aspectRatio: 1,
    padding: theme.spacing[3],
    borderRadius: theme.borderRadius.xl,
    borderWidth: 1,
    borderColor: theme.colors.border,
    backgroundColor: theme.colors.palette.white,
  },
  qrMessage: {
    color: theme.colors.palette.zinc[500],
    fontSize: theme.fontSize.sm,
    textAlign: "center",
  },
  url: {
    color: theme.colors.foregroundMuted,
    fontFamily: theme.fontFamily.mono,
    fontSize: theme.fontSize.sm,
    textAlign: "center",
  },
}));
