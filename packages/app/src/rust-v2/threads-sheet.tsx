// Shared threads (V2): the workspace's threads, one thread's posts, posting with @mentions (each
// mentioned agent gets the post queued), members, and archiving. Opening a thread clears its
// `thread_post` attention.

import { useMutation } from "@tanstack/react-query";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { AdaptiveModalSheet } from "@/components/adaptive-modal-sheet";
import { Button } from "@/components/ui/button";
import { FormTextInput } from "@/components/ui/form-field";
import { PressHighlight } from "@/components/ui/press-highlight";
import type { EditingTextInputHandle } from "@/components/ui/text-input/types";
import { MutedSpinner } from "./spinner";
import { StatusBadge } from "@/components/ui/status-badge";
import { useToast } from "@/contexts/toast-context";
import { useHosts } from "@/runtime/host-runtime";
import type { TopicSource } from "@/subscriptions/source";
import { attentionTopic } from "@/subscriptions/topics";
import { formatTimeAgo } from "@/utils/time";
import { useClusterHosts, useThreadPosts, useThreads, useWorkspaceAgents } from "./hooks";
import {
  displayMentions,
  insertMention,
  isOwnPost,
  mentionedMembers,
  mentionQueryAt,
  mentionSuggestions,
  parseAgentRef,
  shortTitle,
  sortPosts,
  threadsForWorkspace,
  unreadThreadIds,
} from "./model";
import { callRust, toRustCallError } from "./source";
import { topicValue, useRustTopic } from "./use-topic";
import { postResultSchema, threadSchema, type Post, type Thread, type ThreadMember } from "./wire";

const NO_PARAMS = {};

interface ThreadsSheetProps {
  serverId: string;
  workspaceId: string;
  source: TopicSource;
  onClose: () => void;
}

/** The thread's id on its own host: attention targets carry the bare id. */
export function localThreadId(id: string): string {
  const slash = id.lastIndexOf("/");
  return slash === -1 ? id : id.slice(slash + 1);
}

/** The ids of this workspace's threads with an unread `thread_post`. */
export function useUnreadThreads(serverId: string, source: TopicSource | null, enabled: boolean) {
  const attention = topicValue(
    useRustTopic(serverId, source, attentionTopic, enabled ? NO_PARAMS : null),
  );
  return useMemo(() => unreadThreadIds(attention), [attention]);
}

function useThreadCall(source: TopicSource) {
  const { t } = useTranslation();
  const toast = useToast();
  return useMutation({
    mutationFn: (input: { method: string; params: Record<string, unknown> }) =>
      callRust(source, input.method, input.params, threadSchema),
    onError: (error) => {
      toast.error(t("rustV2.threads.failed", { message: toRustCallError(error).message }));
    },
  });
}

export function ThreadsSheet({ serverId, workspaceId, source, onClose }: ThreadsSheetProps) {
  const { t } = useTranslation();
  const threads = useThreads(serverId, source, true);
  const [openId, setOpenId] = useState<string | null>(null);
  const openThread = openId ? (threads?.get(openId) ?? null) : null;
  const back = useCallback(() => setOpenId(null), []);
  const openTitle = openThread?.title ?? null;
  const header = useMemo(
    () =>
      openTitle !== null
        ? { title: openTitle, back: { label: t("rustV2.threads.back"), onPress: back } }
        : { title: t("rustV2.threads.title") },
    [back, openTitle, t],
  );
  return (
    <AdaptiveModalSheet visible onClose={onClose} header={header} testID="rust-threads-sheet">
      {openThread ? (
        <ThreadView
          serverId={serverId}
          workspaceId={workspaceId}
          source={source}
          thread={openThread}
        />
      ) : (
        <ThreadList
          serverId={serverId}
          workspaceId={workspaceId}
          source={source}
          threads={threadsForWorkspace(threads, workspaceId)}
          loading={threads === null}
          onOpen={setOpenId}
        />
      )}
    </AdaptiveModalSheet>
  );
}

interface ThreadListProps {
  serverId: string;
  workspaceId: string;
  source: TopicSource;
  threads: Thread[];
  loading: boolean;
  onOpen: (id: string) => void;
}

function ThreadList({ serverId, workspaceId, source, threads, loading, onOpen }: ThreadListProps) {
  const { t } = useTranslation();
  const unread = useUnreadThreads(serverId, source, true);
  const create = useThreadCall(source);
  const [title, setTitle] = useState("");
  const [titleKey, setTitleKey] = useState(0);
  const handleCreate = useCallback(() => {
    const trimmed = title.trim();
    if (!trimmed) return;
    create.mutate(
      { method: "thread.create", params: { title: trimmed, workspace: workspaceId } },
      {
        onSuccess: (thread) => {
          setTitle("");
          setTitleKey((key) => key + 1);
          onOpen(thread.id);
        },
      },
    );
  }, [create, onOpen, title, workspaceId]);
  return (
    <View style={styles.body}>
      <View style={styles.inputRow}>
        <View style={styles.grow}>
          <FormTextInput
            key={titleKey}
            initialValue=""
            onChangeText={setTitle}
            placeholder={t("rustV2.threads.newTitlePlaceholder")}
            onSubmitEditing={handleCreate}
            testID="rust-thread-title"
          />
        </View>
        <Button
          onPress={handleCreate}
          loading={create.isPending}
          disabled={create.isPending || !title.trim()}
          testID="rust-thread-create"
        >
          {create.isPending ? t("rustV2.threads.creating") : t("rustV2.threads.create")}
        </Button>
      </View>
      {loading ? <MutedSpinner /> : null}
      {!loading && threads.length === 0 ? (
        <Text style={styles.meta}>{t("rustV2.threads.empty")}</Text>
      ) : null}
      {threads.map((thread) => (
        <ThreadRow
          key={thread.id}
          thread={thread}
          unread={unread.has(localThreadId(thread.id))}
          onOpen={onOpen}
        />
      ))}
    </View>
  );
}

function ThreadRow({
  thread,
  unread,
  onOpen,
}: {
  thread: Thread;
  unread: boolean;
  onOpen: (id: string) => void;
}) {
  const { t } = useTranslation();
  const handleOpen = useCallback(() => onOpen(thread.id), [onOpen, thread.id]);
  return (
    <View style={styles.row} testID={`rust-thread-${thread.id}`}>
      {unread ? <View style={styles.unreadDot} /> : null}
      <View style={styles.grow}>
        <Text style={styles.rowTitle} numberOfLines={1}>
          {thread.title}
        </Text>
        <Text style={styles.meta} numberOfLines={1}>
          {thread.members.map((member) => member.name).join(", ") || t("rustV2.threads.noMembers")}
        </Text>
      </View>
      {thread.archived ? <StatusBadge label={t("rustV2.threads.archived")} /> : null}
      <Button size="sm" variant="outline" onPress={handleOpen}>
        {t("rustV2.threads.open")}
      </Button>
    </View>
  );
}

interface ThreadViewProps {
  serverId: string;
  workspaceId: string;
  source: TopicSource;
  thread: Thread;
}

function ThreadView({ serverId, workspaceId, source, thread }: ThreadViewProps) {
  const { t } = useTranslation();
  const toast = useToast();
  const postsState = useThreadPosts(serverId, source, thread.id);
  const posts = sortPosts(topicValue(postsState));
  const agents = useWorkspaceAgents(serverId, source, workspaceId);
  const membership = useThreadCall(source);
  const [text, setText] = useState("");
  const [textKey, setTextKey] = useState(0);
  const [cursor, setCursor] = useState(0);
  const inputRef = useRef<EditingTextInputHandle>(null);
  const callerName = source.callerName?.() ?? null;
  const mention = mentionQueryAt(text, cursor);
  const suggestions = mention ? mentionSuggestions(thread.members, mention.query) : [];
  const handleTextChange = useCallback((value: string) => {
    setText(value);
    // Typing moves the cursor to the end of the change; a selection event refines it.
    setCursor(value.length);
  }, []);
  const handleSelectionChange = useCallback(
    (event: { nativeEvent: { selection: { start: number; end: number } } }) => {
      setCursor(event.nativeEvent.selection.end);
    },
    [],
  );
  const handlePickMention = useCallback(
    (agent: string) => {
      if (!mention) return;
      const next = insertMention(text, mention.start, cursor, agent);
      setText(next.text);
      setCursor(next.cursor);
      inputRef.current?.replaceText(next.text, { start: next.cursor, end: next.cursor });
      inputRef.current?.focus();
    },
    [cursor, mention, text],
  );

  useEffect(() => {
    // Watching the thread stops new attention; clear what is already there.
    source
      .call("attention.clear", { kind: "thread_post", target: localThreadId(thread.id) })
      .catch(() => {});
  }, [source, thread.id]);

  const post = useMutation({
    mutationFn: (body: string) =>
      callRust(
        source,
        "thread.post",
        { id: thread.id, text: body, mentions: mentionedMembers(body, thread.members) },
        postResultSchema,
      ),
    onSuccess: (result) => {
      setText("");
      setCursor(0);
      setTextKey((key) => key + 1);
      if (result.delivered.length > 0) {
        toast.show(t("rustV2.threads.delivered", { count: result.delivered.length }));
      }
    },
    onError: (error) => {
      toast.error(t("rustV2.threads.failed", { message: toRustCallError(error).message }));
    },
  });
  const handlePost = useCallback(() => {
    const body = text.trim();
    if (body) post.mutate(body);
  }, [post, text]);
  const handleArchive = useCallback(() => {
    membership.mutate({ method: "thread.archive", params: { id: thread.id } });
  }, [membership, thread.id]);
  const handleMembership = useCallback(
    (agent: string, method: MembershipMethod) => {
      membership.mutate({ method, params: { id: thread.id, agent } });
    },
    [membership, thread.id],
  );
  const memberIds = new Set(thread.members.map((member) => member.agent));
  const candidates = agents.filter(
    (agent) =>
      !memberIds.has(agent.id) && !thread.members.some((m) => m.agent.endsWith(`/${agent.id}`)),
  );

  return (
    <View style={styles.body}>
      <Text style={styles.sectionLabel}>{t("rustV2.threads.members")}</Text>
      {thread.members.length === 0 ? (
        <Text style={styles.meta}>{t("rustV2.threads.noMembers")}</Text>
      ) : null}
      {thread.members.map((member) => (
        <MemberRow
          key={member.agent}
          name={member.name}
          actionLabel={t("rustV2.threads.removeMember")}
          disabled={membership.isPending || thread.archived}
          agentId={member.agent}
          method="thread.leave"
          onAction={handleMembership}
        />
      ))}
      {thread.archived
        ? null
        : candidates.map((agent) => (
            <MemberRow
              key={agent.id}
              name={agent.title}
              muted
              actionLabel={t("rustV2.threads.addMember")}
              disabled={membership.isPending}
              agentId={agent.id}
              method="thread.join"
              onAction={handleMembership}
            />
          ))}
      <View style={styles.divider} />
      {postsState.status === "loading" ? <MutedSpinner /> : null}
      {postsState.status !== "loading" && posts.length === 0 ? (
        <Text style={styles.meta}>{t("rustV2.threads.noPosts")}</Text>
      ) : null}
      {posts.map((entry) => (
        <PostView key={entry.id} post={entry} members={thread.members} callerName={callerName} />
      ))}
      {thread.archived ? (
        <StatusBadge label={t("rustV2.threads.archived")} />
      ) : (
        <>
          <FormTextInput
            key={textKey}
            multiline
            initialValue=""
            ref={inputRef}
            onChangeText={handleTextChange}
            onSelectionChange={handleSelectionChange}
            placeholder={t("rustV2.threads.postPlaceholder")}
            testID="rust-thread-post-text"
          />
          {suggestions.length > 0 ? (
            <MentionSuggestions
              serverId={serverId}
              members={suggestions}
              onPick={handlePickMention}
            />
          ) : null}
          <View style={styles.inputRow}>
            <Button
              variant="ghost"
              onPress={handleArchive}
              disabled={membership.isPending}
              testID="rust-thread-archive"
            >
              {t("rustV2.threads.archive")}
            </Button>
            <View style={styles.grow} />
            <Button
              onPress={handlePost}
              loading={post.isPending}
              disabled={post.isPending || !text.trim()}
              testID="rust-thread-post"
            >
              {post.isPending ? t("rustV2.threads.posting") : t("rustV2.threads.post")}
            </Button>
          </View>
        </>
      )}
    </View>
  );
}

type MembershipMethod = "thread.join" | "thread.leave";

function MemberRow({
  name,
  agentId,
  method,
  actionLabel,
  disabled,
  muted = false,
  onAction,
}: {
  name: string;
  agentId: string;
  method: MembershipMethod;
  actionLabel: string;
  disabled: boolean;
  muted?: boolean;
  onAction: (agent: string, method: MembershipMethod) => void;
}) {
  const handlePress = useCallback(() => onAction(agentId, method), [agentId, method, onAction]);
  return (
    <View style={styles.memberRow}>
      <Text style={muted ? styles.meta : styles.memberName} numberOfLines={1}>
        {name}
      </Text>
      <Button size="sm" variant="ghost" onPress={handlePress} disabled={disabled}>
        {actionLabel}
      </Button>
    </View>
  );
}

function MentionSuggestions({
  serverId,
  members,
  onPick,
}: {
  serverId: string;
  members: readonly ThreadMember[];
  onPick: (agent: string) => void;
}) {
  const { t } = useTranslation();
  const hosts = useHosts();
  const needsCluster = members.some((member) => {
    const host = parseAgentRef(member.agent).host;
    return host !== null && host !== serverId && !hosts.some((entry) => entry.serverId === host);
  });
  const cluster = useClusterHosts(serverId, needsCluster);
  const hostLabel = (agent: string): string => {
    const host = parseAgentRef(agent).host ?? serverId;
    const saved = hosts.find((entry) => entry.serverId === host);
    if (saved?.label) return saved.label;
    return cluster.data?.find((entry) => entry.serverId === host)?.label ?? host;
  };
  return (
    <View
      style={styles.suggestions}
      accessibilityLabel={t("rustV2.threads.mentionSuggestions")}
      testID="rust-thread-mentions"
    >
      {members.map((member) => (
        <MentionRow
          key={member.agent}
          member={member}
          host={hostLabel(member.agent)}
          onPick={onPick}
        />
      ))}
    </View>
  );
}

function MentionRow({
  member,
  host,
  onPick,
}: {
  member: ThreadMember;
  host: string;
  onPick: (agent: string) => void;
}) {
  const handlePress = useCallback(() => onPick(member.agent), [member.agent, onPick]);
  return (
    <PressHighlight
      onPress={handlePress}
      accessibilityRole="button"
      style={styles.suggestion}
      highlightStyle={styles.suggestionPressed}
      testID={`rust-thread-mention-${member.agent}`}
    >
      <Text style={styles.memberName} numberOfLines={1}>
        {shortTitle(member.name)}
      </Text>
      <Text style={styles.meta} numberOfLines={1}>
        {host}
      </Text>
    </PressHighlight>
  );
}

function PostView({
  post,
  members,
  callerName,
}: {
  post: Post;
  members: readonly ThreadMember[];
  callerName: string | null;
}) {
  const { t } = useTranslation();
  const author = isOwnPost(post, callerName) ? t("rustV2.threads.you") : post.author_name;
  return (
    <View style={styles.post} testID={`rust-thread-post-${post.seq}`}>
      <Text style={styles.meta}>{`${author} · ${formatTimeAgo(new Date(post.created_at))}`}</Text>
      <Text selectable style={styles.postText}>
        {displayMentions(post.text, members)}
      </Text>
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  suggestions: {
    borderWidth: theme.borderWidth[1],
    borderColor: theme.colors.border,
    borderRadius: theme.borderRadius.md,
    paddingVertical: theme.spacing[1],
  },
  suggestion: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: theme.spacing[2],
    paddingVertical: theme.spacing[1],
    paddingHorizontal: theme.spacing[2],
  },
  suggestionPressed: {
    backgroundColor: theme.colors.surface3,
  },
  body: {
    gap: theme.spacing[3],
  },
  inputRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  grow: {
    flex: 1,
    minWidth: 0,
  },
  row: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    paddingVertical: theme.spacing[2],
    borderBottomWidth: theme.borderWidth[1],
    borderBottomColor: theme.colors.border,
  },
  unreadDot: {
    width: 6,
    height: 6,
    borderRadius: theme.borderRadius.full,
    backgroundColor: theme.colors.accent,
  },
  rowTitle: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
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
  memberRow: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: theme.spacing[2],
  },
  memberName: {
    flex: 1,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.sm,
  },
  divider: {
    height: theme.borderWidth[1],
    backgroundColor: theme.colors.border,
  },
  post: {
    gap: theme.spacing[1],
  },
  postText: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
  },
}));
