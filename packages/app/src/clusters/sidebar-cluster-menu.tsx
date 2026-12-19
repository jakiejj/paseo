import { useCallback, useMemo, useState, type ReactElement } from "react";
import { useTranslation } from "react-i18next";
import { View } from "react-native";
import Boxes from "lucide-react-native/icons/boxes";
import Pencil from "lucide-react-native/icons/pencil";
import Plus from "lucide-react-native/icons/plus";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import { HostStatusDot } from "@/components/host-status-dot";
import { SidebarFooterMenuTrigger } from "@/components/sidebar/sidebar-footer-menu-trigger";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
} from "@/components/ui/dropdown-menu";
import { useAddHost } from "@/hosts/add-host";
import { useHosts } from "@/runtime/host-runtime";
import { useSidebarViewStore } from "@/stores/sidebar-view-store";
import { ICON_SIZE, type Theme } from "@/styles/theme";
import { getStatusDotColor } from "@/utils/status-dot-color";
import { deriveClusterAttention } from "./cluster-attention";
import { useHostsNeedingAttention } from "./use-hosts-needing-attention";
import { openEditClusterSheet } from "./cluster-form-request";
import type { Cluster } from "./model";
import { clusterHostIds, useClusterListState } from "./runtime";

const mutedIconMapping = (theme: Theme) => ({ color: theme.colors.foregroundMuted });
const ThemedPlus = withUnistyles(Plus);
const ThemedPencil = withUnistyles(Pencil);
const addLeading = <ThemedPlus size={ICON_SIZE.sm} uniProps={mutedIconMapping} />;
const editLeading = <ThemedPencil size={ICON_SIZE.sm} uniProps={mutedIconMapping} />;

/** The footer's cluster switcher in Rust builds, in the slot the host picker has otherwise. */
export function SidebarClusterMenu({ label }: { label: string }): ReactElement {
  const [open, setOpen] = useState(false);
  const { hiddenByFilter } = useClusterAttention();
  return (
    <DropdownMenu open={open} onOpenChange={setOpen}>
      <SidebarFooterMenuTrigger
        icon={Boxes}
        label={label}
        menuOpen={open}
        testID="sidebar-clusters-trigger"
        attention={hiddenByFilter}
      />
      <DropdownMenuContent
        side="top"
        align="start"
        offset={8}
        width={280}
        scrollable
        testID="sidebar-clusters-menu"
      >
        <SidebarClusterMenuItems />
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

function useClusterRows() {
  const { clusters } = useClusterListState();
  const hosts = useHosts();
  return useMemo(
    () => clusters.map((cluster) => ({ cluster, hostIds: clusterHostIds(cluster, hosts) })),
    [clusters, hosts],
  );
}

/**
 * Attention on every cluster, not only the one the sidebar shows: an agent waiting on the user in
 * another cluster marks the switcher and that cluster's row.
 */
function useClusterAttention() {
  const rows = useClusterRows();
  const hostFilters = useSidebarViewStore((state) => state.hostFilters);
  const serverIds = useMemo(() => rows.flatMap((row) => row.hostIds), [rows]);
  const attentionHostIds = useHostsNeedingAttention(serverIds);
  return useMemo(
    () =>
      deriveClusterAttention({
        clusters: rows.map((row) => ({ id: row.cluster.id, hostIds: row.hostIds })),
        hostFilters,
        attentionHostIds,
      }),
    [attentionHostIds, hostFilters, rows],
  );
}

function sameMembers(filter: readonly string[], ids: readonly string[]): boolean {
  if (ids.length === 0 || filter.length !== ids.length) return false;
  const members = new Set(ids);
  return filter.every((id) => members.has(id));
}

/**
 * Choosing a cluster narrows the sidebar to its hosts as connected right now; All clusters clears
 * the filter. Shared by the switcher and the footer's overflow page for it.
 */
export function SidebarClusterMenuItems(): ReactElement {
  const connectToHost = useAddHost();
  const { t } = useTranslation();
  const rows = useClusterRows();
  const { clusterIds: attentionClusterIds } = useClusterAttention();
  const hostFilters = useSidebarViewStore((state) => state.hostFilters);
  const clearHostFilters = useSidebarViewStore((state) => state.clearHostFilters);
  const focusHosts = useSidebarViewStore((state) => state.focusHosts);

  return (
    <>
      {rows.length > 0 ? (
        <DropdownMenuItem
          testID="sidebar-clusters-all"
          showSelectedCheck
          selected={hostFilters.length === 0}
          onSelect={clearHostFilters}
        >
          {t("rustHost.clusters.allClusters")}
        </DropdownMenuItem>
      ) : null}
      {rows.map(({ cluster, hostIds }) => (
        <ClusterRow
          key={cluster.id}
          cluster={cluster}
          hostIds={hostIds}
          selected={sameMembers(hostFilters, hostIds)}
          attention={attentionClusterIds.has(cluster.id)}
          onFocus={focusHosts}
        />
      ))}
      {rows.length > 0 ? <DropdownMenuSeparator /> : null}
      {rows.map(({ cluster }) => (
        <EditClusterRow key={cluster.id} cluster={cluster} />
      ))}
      <DropdownMenuItem testID="sidebar-clusters-add" leading={addLeading} onSelect={connectToHost}>
        {t("pairing.connectionMethods.title")}
      </DropdownMenuItem>
    </>
  );
}

function ClusterRow({
  cluster,
  hostIds,
  selected,
  attention,
  onFocus,
}: {
  cluster: Cluster;
  hostIds: string[];
  selected: boolean;
  attention: boolean;
  onFocus: (serverIds: readonly string[]) => void;
}): ReactElement {
  const { t } = useTranslation();
  const entryHostId = cluster.entryHostId;
  const handleSelect = useCallback(() => onFocus(hostIds), [hostIds, onFocus]);
  const trailing = useMemo(
    () => (
      <View style={styles.trailing}>
        {attention ? (
          <View
            style={styles.attentionDot}
            testID={`sidebar-cluster-attention-${cluster.id}`}
            accessibilityLabel={t("rustHost.clusters.needsAttention")}
          />
        ) : null}
        {entryHostId ? (
          <View style={styles.statusDotSlot}>
            <HostStatusDot serverId={entryHostId} />
          </View>
        ) : null}
      </View>
    ),
    [attention, cluster.id, entryHostId, t],
  );
  return (
    <DropdownMenuItem
      testID={`sidebar-cluster-row-${cluster.id}`}
      showSelectedCheck
      selected={selected}
      // A cluster with no connected host has nothing to narrow the sidebar to.
      disabled={hostIds.length === 0}
      description={hostIds.length === 0 ? t("rustHost.clusters.offline") : undefined}
      trailing={trailing}
      onSelect={handleSelect}
    >
      {cluster.name}
    </DropdownMenuItem>
  );
}

function EditClusterRow({ cluster }: { cluster: Cluster }): ReactElement {
  const { t } = useTranslation();
  const handleSelect = useCallback(() => openEditClusterSheet(cluster.id), [cluster.id]);
  return (
    <DropdownMenuItem
      testID={`sidebar-cluster-edit-${cluster.id}`}
      leading={editLeading}
      onSelect={handleSelect}
    >
      {t("rustHost.clusters.editCluster", { name: cluster.name })}
    </DropdownMenuItem>
  );
}

const styles = StyleSheet.create((theme) => ({
  trailing: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  statusDotSlot: {
    width: theme.iconSize.sm,
    height: theme.iconSize.sm,
    alignItems: "center",
    justifyContent: "center",
  },
  attentionDot: {
    width: 8,
    height: 8,
    borderRadius: theme.borderRadius.full,
    backgroundColor: getStatusDotColor({ theme, bucket: "needs_input" }) ?? undefined,
  },
}));
