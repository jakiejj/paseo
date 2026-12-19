import { useCallback, useMemo, useState, type ReactElement } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import {
  AdaptiveModalSheet,
  SheetHeaderSubtitle,
  type SheetHeader,
} from "@/components/adaptive-modal-sheet";
import { SettingsCard, SettingsRow, SettingsSection } from "@/components/settings";
import { Button } from "@/components/ui/button";
import { CheckboxRow } from "@/components/ui/checkbox";
import { useHostNames } from "@/hosts/display-name";
import { hostHasRustFeature } from "@/rust-host/client";
import { useSessionStore } from "@/stores/session-store";
import { settingsStyles } from "@/styles/settings";
import { toErrorMessage } from "@/utils/error-messages";
import { useAgentPermissionGrants, useCreatePermissionGrant, useGrantPickerStore } from "./hooks";
import {
  agentRef,
  buildGrantCandidates,
  type GrantCandidate,
  type GrantCandidateHost,
} from "./model";

/** The app's one grant picker; opened from an agent's tab menu (`useOpenGrantPicker`). */
export function PermissionGrantPickerHost(): ReactElement | null {
  const target = useGrantPickerStore((state) => state.target);
  const close = useGrantPickerStore((state) => state.close);
  if (!target) return null;
  return (
    <GrantPickerSheet
      key={`${target.serverId}/${target.agentId}`}
      serverId={target.serverId}
      agentId={target.agentId}
      onClose={close}
    />
  );
}

function GrantPickerSheet({
  serverId,
  agentId,
  onClose,
}: {
  serverId: string;
  agentId: string;
  onClose: () => void;
}): ReactElement {
  const { t } = useTranslation();
  const sessions = useSessionStore((state) => state.sessions);
  const hostNames = useHostNames();
  const { grants } = useAgentPermissionGrants(serverId, agentId);
  const create = useCreatePermissionGrant(serverId, agentId);
  const [selected, setSelected] = useState<ReadonlySet<string>>(() => new Set());
  const [error, setError] = useState<string | null>(null);

  const granted = agentRef(serverId, agentId);
  const session = sessions[serverId];
  const agentTitle =
    (session?.agents.get(agentId) ?? session?.agentDetails.get(agentId))?.title?.trim() ||
    t("permissionGrants.untitledAgent");

  const sections = useMemo(() => {
    const hosts: GrantCandidateHost[] = Object.entries(sessions)
      .filter(([, hostSession]) => hostHasRustFeature(hostSession.serverInfo, "permissionGrants"))
      .map(([hostId, hostSession]) => ({
        serverId: hostId,
        hostName: hostNames(hostId),
        agents: hostSession.agents.values(),
        workspaceName: (workspaceId) => {
          const workspace = hostSession.workspaces.get(workspaceId);
          return workspace ? (workspace.title ?? workspace.name) : null;
        },
      }));
    return buildGrantCandidates({
      granted,
      hosts,
      grants,
      untitled: t("permissionGrants.untitledAgent"),
    });
  }, [granted, grants, hostNames, sessions, t]);

  const toggle = useCallback((ref: string) => {
    setError(null);
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(ref)) next.delete(ref);
      else next.add(ref);
      return next;
    });
  }, []);

  const handleDismiss = useCallback(() => {
    if (create.isPending) return;
    onClose();
  }, [create.isPending, onClose]);

  const handleSubmit = useCallback(() => {
    setError(null);
    create.mutate([...selected], {
      onSuccess: onClose,
      onError: (failure) => setError(toErrorMessage(failure)),
    });
  }, [create, onClose, selected]);

  const header = useMemo<SheetHeader>(
    () => ({
      title: t("permissionGrants.picker.title"),
      subtitle: <SheetHeaderSubtitle text={agentTitle} />,
    }),
    [agentTitle, t],
  );

  const footer = useMemo(
    () => (
      <View style={styles.footer}>
        <Button
          style={styles.footerButton}
          variant="secondary"
          onPress={handleDismiss}
          disabled={create.isPending}
        >
          {t("common.actions.cancel")}
        </Button>
        <Button
          style={styles.footerButton}
          variant="default"
          onPress={handleSubmit}
          disabled={selected.size === 0}
          loading={create.isPending}
          testID="permission-grant-picker-submit"
        >
          {t("permissionGrants.picker.submit")}
        </Button>
      </View>
    ),
    [create.isPending, handleDismiss, handleSubmit, selected.size, t],
  );

  const showHostTitles = sections.length > 1;

  return (
    <AdaptiveModalSheet
      visible
      header={header}
      onClose={handleDismiss}
      footer={footer}
      testID="permission-grant-picker"
    >
      <Text style={styles.intro}>{t("permissionGrants.picker.intro", { agent: agentTitle })}</Text>
      {sections.length === 0 ? (
        <SettingsCard>
          <SettingsRow hint={t("permissionGrants.picker.empty")} />
        </SettingsCard>
      ) : (
        sections.map((section) => {
          const card = (
            <SettingsCard
              key={section.serverId}
              testID={`permission-grant-host-${section.serverId}`}
            >
              {section.candidates.map((candidate) => (
                <CandidateRow
                  key={candidate.ref}
                  candidate={candidate}
                  checked={candidate.granted || selected.has(candidate.ref)}
                  disabled={candidate.granted || create.isPending}
                  onToggle={toggle}
                />
              ))}
            </SettingsCard>
          );
          return showHostTitles ? (
            <SettingsSection key={section.serverId} title={section.hostName} flush>
              {card}
            </SettingsSection>
          ) : (
            card
          );
        })
      )}
      {error ? <Text style={settingsStyles.rowError}>{error}</Text> : null}
    </AdaptiveModalSheet>
  );
}

function CandidateRow({
  candidate,
  checked,
  disabled,
  onToggle,
}: {
  candidate: GrantCandidate;
  checked: boolean;
  disabled: boolean;
  onToggle: (ref: string) => void;
}): ReactElement {
  const { t } = useTranslation();
  const handleToggle = useCallback(() => onToggle(candidate.ref), [candidate.ref, onToggle]);
  const detail = candidate.granted
    ? t("permissionGrants.picker.alreadyGranted")
    : candidate.workspaceName;
  return (
    <CheckboxRow
      checked={checked}
      onToggle={handleToggle}
      disabled={disabled}
      accessibilityLabel={candidate.title}
      style={styles.row}
      testID={`permission-grant-candidate-${candidate.ref}`}
    >
      <View style={styles.details}>
        <Text style={styles.title} numberOfLines={1}>
          {candidate.title}
        </Text>
        {detail ? (
          <Text style={styles.detail} numberOfLines={1}>
            {detail}
          </Text>
        ) : null}
      </View>
    </CheckboxRow>
  );
}

const styles = StyleSheet.create((theme) => ({
  intro: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  row: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[3],
    paddingVertical: theme.spacing[2],
    paddingHorizontal: theme.spacing[3],
    minHeight: 40,
  },
  details: { flex: 1, minWidth: 0 },
  title: { color: theme.colors.foreground, fontSize: theme.fontSize.base },
  detail: { color: theme.colors.foregroundMuted, fontSize: theme.fontSize.sm },
  footer: {
    flex: 1,
    flexDirection: "row",
    gap: theme.spacing[3],
  },
  footerButton: {
    flex: 1,
  },
}));
