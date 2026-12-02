// The notice at the top of a forked, rewound or handed-off agent's chat (`seeded_from`): it names
// the source agent by title, links to it, and shows the conversation the agent carried over,
// read-only and collapsed until you open it.

import { useCallback, useMemo, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { useDisclosureHold } from "@/agent-stream/disclosure";
import { MarkdownRenderer } from "@/components/markdown/renderer";
import { Notification } from "@/components/message";
import { Button } from "@/components/ui/button";
import { useFetchQuery } from "@/data/query";
import { useHosts } from "@/runtime/host-runtime";
import { navigateToWorkspace } from "@/stores/navigation-active-workspace-store";
import type { TopicSource } from "@/subscriptions/source";
import type { NotificationItem, SeededFrom } from "@/types/stream";
import { navigateToAgent } from "@/utils/navigate-to-agent";
import { useClusterHosts, useRustAgentRecord } from "./hooks";
import { itemsUpToRev, parseAgentRef } from "./model";
import { callRust, useRustSource } from "./source";
import { agentSchema, timelinePageSchema, type TimelineItem } from "./wire";

/** Page size when reading the source's timeline back to the cut (the daemon's maximum). */
const PAGE_LIMIT = 1000;
/** Pages read at most; a longer history shows its latest part. */
const MAX_PAGES = 5;
/** Rows shown at most, the latest ones. */
const MAX_SHOWN = 200;

/** Open state per notice, so it survives the row remounting (docs/agent-stream-disclosure.md). */
const openNotices = new Set<string>();

interface SeededFromNoticeProps {
  /** The host of the agent whose chat shows the notice. */
  serverId: string;
  agentId: string;
  item: NotificationItem;
  seededFrom: SeededFrom;
}

export function SeededFromNotice({ serverId, agentId, item, seededFrom }: SeededFromNoticeProps) {
  const { t } = useTranslation();
  const hold = useDisclosureHold();
  const ref = parseAgentRef(seededFrom.agent);
  const sourceHost = ref.host ?? serverId;
  const isOtherHost = sourceHost !== serverId;
  const source = useRustSource(sourceHost);
  const record = useRustAgentRecord(sourceHost, source, ref.id || null);
  const fetched = useFetchQuery({
    queryKey: ["rust-v2-agent", sourceHost, ref.id],
    queryFn: () => {
      if (!source) throw new Error("No Rust host source");
      return callRust(source, "agent.get", { id: ref.id }, agentSchema);
    },
    enabled: Boolean(source && ref.id && !record),
    dataShape: "value",
    staleTimeMs: 60_000,
  });
  const agent = record ?? fetched.data ?? null;
  const hostLabel = useHostLabel(serverId, sourceHost, isOtherHost);

  const name = agent?.title || ref.id || seededFrom.agent;
  const title = hostLabel ? t("rustV2.agent.seededFrom.onHost", { agent: name, host: hostLabel }) : name;

  const openKey = `${serverId}:${agentId}:${item.id}`;
  const [open, setOpen] = useState(() => openNotices.has(openKey));
  const toggle = useCallback(() => {
    // The toggle sits under the conversation it opens.
    hold(
      () => {
        setOpen((value) => {
          if (value) openNotices.delete(openKey);
          else openNotices.add(openKey);
          return !value;
        });
      },
      { triggerEdge: "bottom" },
    );
  }, [hold, openKey]);

  const openSource = useCallback(() => {
    if (!ref.id) return;
    if (agent) {
      navigateToWorkspace({
        serverId: sourceHost,
        workspaceId: agent.workspace_id,
        target: { kind: "agent", agentId: ref.id },
      });
      return;
    }
    navigateToAgent({ serverId: sourceHost, agentId: ref.id });
  }, [agent, ref.id, sourceHost]);

  const message = useMemo(() => {
    const key = seededFrom.mode === "summary" ? "summary" : "full";
    // Split the sentence around the agent so the title can be a link in any language.
    const marker = "\u0000";
    const sentence = t(`rustV2.agent.seededFrom.${key}`, { agent: marker });
    const [before = "", after = ""] = sentence.split(marker);
    return (
      <>
        {before}
        <Text
          style={styles.link}
          onPress={openSource}
          accessibilityRole="link"
          testID="rust-seeded-from-source"
        >
          {title}
        </Text>
        {after}
      </>
    );
  }, [openSource, seededFrom.mode, t, title]);

  const canOpen = Boolean(source && ref.id);
  const footer = useMemo(
    () =>
      canOpen ? (
        <View style={styles.toggle}>
          <Button size="sm" variant="ghost" onPress={toggle} testID="rust-seeded-from-toggle">
            {open
              ? t("rustV2.agent.seededFrom.hideEarlier")
              : t("rustV2.agent.seededFrom.showEarlier")}
          </Button>
        </View>
      ) : null,
    [canOpen, open, t, toggle],
  );

  return (
    <View testID="rust-seeded-from">
      {open && source ? (
        <SeededTranscript
          sourceHost={sourceHost}
          source={source}
          sourceAgentId={ref.id}
          rev={seededFrom.rev}
        />
      ) : null}
      <Notification
        level="info"
        message={message}
        footer={footer}
      />
    </View>
  );
}

/** The source host's label when it is not this host: the saved host, else the cluster's name. */
function useHostLabel(serverId: string, sourceHost: string, isOtherHost: boolean): string | null {
  const hosts = useHosts();
  const saved = isOtherHost ? hosts.find((host) => host.serverId === sourceHost) : undefined;
  const cluster = useClusterHosts(serverId, isOtherHost && !saved);
  if (!isOtherHost) return null;
  if (saved?.label) return saved.label;
  return cluster.data?.find((host) => host.serverId === sourceHost)?.label ?? sourceHost;
}

interface SeededConversation {
  items: TimelineItem[];
  /** Earlier items exist that are not shown. */
  truncated: boolean;
}

/** The source's items up to the cut: pages back from the newest until the cut and enough rows. */
async function readSeededConversation(
  source: TopicSource,
  agentId: string,
  rev: number | undefined,
): Promise<SeededConversation> {
  // Pages arrive newest first; each page is oldest first.
  const pages: TimelineItem[][] = [];
  let items: TimelineItem[] = [];
  let before: number | undefined;
  let hasMore = true;
  for (let page = 0; page < MAX_PAGES && hasMore; page += 1) {
    const params: Record<string, unknown> = { id: agentId, limit: PAGE_LIMIT };
    if (before !== undefined) params.before = before;
    const result = await callRust(source, "agent.timeline.page", params, timelinePageSchema);
    pages.unshift(result.items);
    items = pages.flat();
    hasMore = result.has_more;
    before = result.items[0]?.index;
    if (before === undefined) hasMore = false;
    if (visibleRows(itemsUpToRev(items, rev)).length >= MAX_SHOWN) break;
  }
  const rows = visibleRows(itemsUpToRev(items, rev));
  return {
    items: rows.slice(-MAX_SHOWN),
    truncated: hasMore || rows.length > MAX_SHOWN,
  };
}

function visibleRows(items: readonly TimelineItem[]): TimelineItem[] {
  return items.filter(
    (item) =>
      (item.kind === "user_message" || item.kind === "assistant_message") && textOf(item)
        ? true
        : item.kind === "tool_call",
  );
}

function field(item: TimelineItem, key: string): string {
  const data = item.data;
  if (data === null || typeof data !== "object") return "";
  const value = Reflect.get(data, key);
  return typeof value === "string" ? value : "";
}

function textOf(item: TimelineItem): string {
  return field(item, "text");
}

function SeededTranscript({
  sourceHost,
  source,
  sourceAgentId,
  rev,
}: {
  sourceHost: string;
  source: TopicSource;
  sourceAgentId: string;
  rev: number | undefined;
}) {
  const { t } = useTranslation();
  // What was carried over never changes.
  const conversation = useFetchQuery({
    queryKey: ["rust-v2-seeded-conversation", sourceHost, sourceAgentId, rev ?? null],
    queryFn: () => readSeededConversation(source, sourceAgentId, rev),
    dataShape: "value",
    immutableWhen: () => true,
  });

  let body: ReactNode;
  if (conversation.isError) {
    body = <Text style={styles.status}>{t("rustV2.agent.seededFrom.failed")}</Text>;
  } else if (!conversation.data) {
    body = <Text style={styles.status}>{t("rustV2.agent.seededFrom.loading")}</Text>;
  } else if (conversation.data.items.length === 0) {
    body = <Text style={styles.status}>{t("rustV2.agent.seededFrom.empty")}</Text>;
  } else {
    body = (
      <>
        {conversation.data.truncated ? (
          <Text style={styles.status}>{t("rustV2.agent.seededFrom.truncated")}</Text>
        ) : null}
        {conversation.data.items.map((row) => (
          <SeededRow key={row.id} item={row} serverId={sourceHost} />
        ))}
      </>
    );
  }

  return (
    <View style={styles.transcript} testID="rust-seeded-conversation">
      <Text style={styles.transcriptLabel}>{t("rustV2.agent.seededFrom.readOnly")}</Text>
      {body}
    </View>
  );
}

function SeededRow({ item, serverId }: { item: TimelineItem; serverId: string }) {
  if (item.kind === "user_message") {
    return (
      <View style={styles.userRow}>
        <Text style={styles.userText} selectable>
          {textOf(item)}
        </Text>
      </View>
    );
  }
  if (item.kind === "assistant_message") {
    return <MarkdownRenderer text={textOf(item)} serverId={serverId} compact muted selectable />;
  }
  const label = field(item, "title") || field(item, "name") || field(item, "kind") || item.kind;
  return (
    <Text style={styles.toolRow} numberOfLines={1}>
      {label}
    </Text>
  );
}

const styles = StyleSheet.create((theme) => ({
  link: {
    color: theme.colors.accent,
    textDecorationLine: "underline",
  },
  toggle: {
    alignSelf: "flex-start",
    marginTop: theme.spacing[1],
  },
  transcript: {
    gap: theme.spacing[2],
    marginBottom: theme.spacing[2],
    paddingVertical: theme.spacing[2],
    paddingHorizontal: theme.spacing[3],
    borderLeftWidth: 2,
    borderLeftColor: theme.colors.border,
    opacity: 0.85,
  },
  transcriptLabel: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.xs,
    textTransform: "uppercase",
    letterSpacing: 0.5,
  },
  status: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  userRow: {
    alignSelf: "flex-end",
    maxWidth: "85%",
    paddingHorizontal: theme.spacing[3],
    paddingVertical: theme.spacing[2],
    borderRadius: theme.borderRadius.lg,
    backgroundColor: theme.colors.surface2,
  },
  userText: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
    lineHeight: 20,
  },
  toolRow: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
    fontFamily: theme.fontFamily.mono,
  },
}));
