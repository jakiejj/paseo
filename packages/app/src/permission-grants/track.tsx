import X from "lucide-react-native/icons/x";
import { useCallback, useMemo, type ReactElement } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import { ComposerTrackPill, ComposerTrackRow } from "@/composer/tracks";
import { mutedIconColorMapping } from "@/components/ui/icon-button-chrome";
import { ToolbarButton, paneContentToolbarIconSize } from "@/components/ui/pane-content-toolbar";
import { useIsCompactFormFactor } from "@/constants/layout";
import { useToast } from "@/contexts/toast-context";
import type { PermissionGrant } from "@/rust-host/client";
import { useShallow } from "zustand/shallow";
import { useSessionStore } from "@/stores/session-store";
import { toErrorMessage } from "@/utils/error-messages";
import { useAgentPermissionGrants, useRevokePermissionGrant } from "./hooks";
import { grantTargetTitles, parseAgentRef } from "./model";

const ThemedX = withUnistyles(X);

/**
 * The agents this agent may answer permission requests for, beside its other tracks, with a
 * revoke per grant. Absent when it holds no grant or its host does not serve grants.
 */
export function PermissionGrantsTrack({
  serverId,
  agentId,
}: {
  serverId: string;
  agentId: string;
}): ReactElement | null {
  const { grants } = useAgentPermissionGrants(serverId, agentId);
  if (grants.length === 0) return null;
  return <GrantsPill serverId={serverId} agentId={agentId} grants={grants} />;
}

function GrantsPill({
  serverId,
  agentId,
  grants,
}: {
  serverId: string;
  agentId: string;
  grants: readonly PermissionGrant[];
}): ReactElement {
  const { t } = useTranslation();
  const titleOf = useTargetTitles(grants);
  const targets = [...new Set(grants.flatMap((grant) => grantTargetTitles(grant, titleOf)))];
  const pillText =
    targets.length === 1
      ? t("permissionGrants.track.pillOne", { agent: targets[0] })
      : t("permissionGrants.track.pillMany", { agent: targets[0], more: targets.length - 1 });

  return (
    <ComposerTrackPill
      testID="permission-grants"
      panelTitle={t("permissionGrants.track.title")}
      segments={[{ bucket: null, text: pillText }]}
    >
      {grants.map((grant) => (
        <GrantRow
          key={grant.id}
          serverId={serverId}
          agentId={agentId}
          grant={grant}
          titles={grantTargetTitles(grant, titleOf)}
        />
      ))}
    </ComposerTrackPill>
  );
}

/**
 * Titles of the grants' targets from the hosts' agent lists. Selects only those titles, so the
 * pill does not re-render on every other session change.
 */
function useTargetTitles(grants: readonly PermissionGrant[]): (ref: string) => string | null {
  const refs = useMemo(() => [...new Set(grants.flatMap((grant) => grant.targets))], [grants]);
  const titles = useSessionStore(
    useShallow((state) =>
      refs.map((ref) => {
        const parsed = parseAgentRef(ref);
        if (!parsed) return null;
        const session = state.sessions[parsed.serverId];
        const agent =
          session?.agents.get(parsed.agentId) ?? session?.agentDetails.get(parsed.agentId);
        return agent?.title?.trim() || null;
      }),
    ),
  );
  return useMemo(() => {
    const byRef = new Map(refs.map((ref, index) => [ref, titles[index] ?? null]));
    return (ref: string) => byRef.get(ref) ?? null;
  }, [refs, titles]);
}

function GrantRow({
  serverId,
  agentId,
  grant,
  titles,
}: {
  serverId: string;
  agentId: string;
  grant: PermissionGrant;
  titles: string[];
}): ReactElement {
  const { t } = useTranslation();
  const toast = useToast();
  const compact = useIsCompactFormFactor();
  const revoke = useRevokePermissionGrant(serverId, agentId);
  const label = titles.join(", ");
  const handleRevoke = useCallback(() => {
    revoke.mutate(grant.id, {
      onError: (error) =>
        toast.error(t("permissionGrants.track.revokeFailed", { message: toErrorMessage(error) })),
    });
  }, [grant.id, revoke, t, toast]);
  const revokeLabel = t("permissionGrants.track.revoke");
  const tooltip = useMemo(() => <Text style={styles.tooltip}>{revokeLabel}</Text>, [revokeLabel]);

  return (
    <ComposerTrackRow>
      <View style={styles.text} testID={`permission-grant-${grant.id}`}>
        <Text style={styles.title} numberOfLines={2}>
          {label}
        </Text>
      </View>
      <ToolbarButton
        label={`${revokeLabel} ${label}`}
        tooltip={tooltip}
        tooltipSide="top"
        compact={compact}
        disabled={revoke.isPending}
        onPress={handleRevoke}
        testID={`permission-grant-revoke-${grant.id}`}
      >
        <ThemedX size={paneContentToolbarIconSize(compact)} uniProps={mutedIconColorMapping} />
      </ToolbarButton>
    </ComposerTrackRow>
  );
}

const styles = StyleSheet.create((theme) => ({
  // `flexBasis: "auto"` so the panel measures itself by its labels, as the other tracks do.
  text: { flexGrow: 1, flexShrink: 1, flexBasis: "auto", minWidth: 0 },
  title: {
    flexShrink: 1,
    minWidth: 0,
    fontSize: theme.fontSize.base,
    color: theme.colors.foreground,
  },
  tooltip: { fontSize: theme.fontSize.sm, color: theme.colors.foreground },
}));
