import { recordFeatureUse } from "@/feature-usage";
// Side chats (`/btw`): forks of the agent's session the user asks questions in without touching
// the agent's history. The daemon owns the conversations (`agent.btw.*`, rust/API.md); the app
// keeps their cards (side-chat-state.ts) and closes one when the user does.

import { useMutation } from "@tanstack/react-query";
import ChevronRight from "lucide-react-native/icons/chevron-right";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Text, type TextInputKeyPressEvent, View } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import { z } from "zod";
import { create } from "zustand";
import { FollowOutputScrollView } from "@/agent-stream/follow-output-scroll-view";
import { MarkdownRenderer } from "@/components/markdown/renderer";
import { Button } from "@/components/ui/button";
import { FormTextInput } from "@/components/ui/form-field";
import { mutedIconColorMapping } from "@/components/ui/icon-color";
import { PressHighlight } from "@/components/ui/press-highlight";
import { isWeb } from "@/constants/platform";
import { useToast } from "@/contexts/toast-context";
import { useHostRuntimeIsConnected } from "@/runtime/host-runtime";
import { ICON_SIZE } from "@/styles/theme";
import type { TopicSource } from "@/subscriptions/source";
import { sideChatTarget } from "@/panels/side-chat-panel";
import { buildWorkspaceTabPersistenceKey } from "@/workspace-tabs/model";
import { openWorkspaceTargetBeside } from "@/workspace-tabs/open-beside";
import { useRustAgentRecord } from "./hooks";
import {
  answeredSideChat,
  closedSideChat,
  EMPTY_SIDE_CHATS,
  openedSideChat,
  syncedSideChats,
  toggledSideChat,
  type AgentSideChats,
} from "./side-chat-state";
import { callRust, toRustCallError, useRustSource } from "./source";
import { MutedSpinner } from "./spinner";
import { agentBtwTopic } from "./topics";
import { useRustTopic } from "./use-topic";
import { sideChatSchema, type SideChat, type SideMessage } from "./wire";

export const SIDE_CHAT_CAPABILITY = "btw";

const ThemedChevron = withUnistyles(ChevronRight);

interface SideChatCards {
  /** Cards by `serverId:agentId`. */
  byAgent: Record<string, AgentSideChats>;
  update: (key: string, change: (state: AgentSideChats) => AgentSideChats) => void;
}

const useSideChatCards = create<SideChatCards>((set) => ({
  byAgent: {},
  update: (key, change) =>
    set((state) => {
      const next = change(state.byAgent[key] ?? EMPTY_SIDE_CHATS);
      const byAgent = { ...state.byAgent };
      if (next.ids.length > 0) byAgent[key] = next;
      else delete byAgent[key];
      return { byAgent };
    }),
}));

function agentKey(serverId: string, agentId: string): string {
  return `${serverId}:${agentId}`;
}

export interface SideChatControls {
  /** The agent's provider can fork a side chat. */
  available: boolean;
  /** Open a new side chat with this question. */
  ask: (question: string) => void;
}

/**
 * What the composer needs to route `/btw <question>`. The answer's side chat opens on the side of
 * the workspace's conversation, in the agent's side chat panel.
 */
export function useRustSideChat(
  serverId: string,
  agentId: string | null,
  workspaceId?: string | null,
): SideChatControls {
  const { t } = useTranslation();
  const toast = useToast();
  const source = useRustSource(serverId);
  const agent = useRustAgentRecord(serverId, source, agentId);
  const available = agent?.capabilities?.includes(SIDE_CHAT_CAPABILITY) ?? false;
  const update = useSideChatCards((state) => state.update);
  const ask = useCallback(
    (question: string) => {
      if (!source || !agentId) return;
      const key = agentKey(serverId, agentId);
      callRust(source, "agent.btw.open", { id: agentId, text: question }, sideChatSchema)
        .then((chat) => {
          recordFeatureUse("sideChat.open");
          update(key, (state) => openedSideChat(state, chat.id));
          const workspaceKey = workspaceId
            ? buildWorkspaceTabPersistenceKey({ serverId, workspaceId })
            : null;
          openWorkspaceTargetBeside({
            workspaceKey,
            target: sideChatTarget(serverId, agentId),
          });
          return chat;
        })
        .catch((error: unknown) => {
          toast.error(t("rustV2.sideChat.failed", { message: toRustCallError(error).message }));
        });
    },
    [agentId, serverId, source, t, toast, update, workspaceId],
  );
  return useMemo(() => ({ available, ask }), [available, ask]);
}

interface RustDaemonSideChatProps {
  serverId: string;
  agentId: string;
}

/**
 * The agent's side chats above the composer, one card each, oldest first. Renders nothing when
 * none is open. Each time the host connects (a reload, a reconnect) it asks the daemon which side
 * chats are still open, so they come back after the app forgot them.
 */
export function RustDaemonSideChat({ serverId, agentId }: RustDaemonSideChatProps) {
  const source = useRustSource(serverId);
  const agent = useRustAgentRecord(serverId, source, agentId);
  const available = agent?.capabilities?.includes(SIDE_CHAT_CAPABILITY) ?? false;
  const connected = useHostRuntimeIsConnected(serverId);
  const key = agentKey(serverId, agentId);
  const cards = useSideChatCards((state) => state.byAgent[key] ?? EMPTY_SIDE_CHATS);
  const update = useSideChatCards((state) => state.update);
  useEffect(() => {
    if (!source || !available || !connected) return undefined;
    let cancelled = false;
    openSideChatIds(source, agentId)
      .then((ids) => {
        if (!cancelled) update(key, (state) => syncedSideChats(state, ids));
        return ids;
      })
      // Nothing to recover from; the cards the app knows stay.
      .catch(() => undefined);
    return () => {
      cancelled = true;
    };
  }, [agentId, available, connected, key, source, update]);
  if (!source || cards.ids.length === 0) return null;
  return (
    <View style={styles.stack} testID="rust-side-chats">
      {cards.ids.map((sideId) => (
        <SideChatCard
          key={sideId}
          source={source}
          serverId={serverId}
          sideId={sideId}
          cardsKey={key}
          expanded={cards.expanded === sideId}
          unread={cards.unread.includes(sideId)}
        />
      ))}
    </View>
  );
}

async function openSideChatIds(source: TopicSource, agentId: string): Promise<string[]> {
  const chats = await callRust(source, "agent.btw.list", { id: agentId }, z.array(sideChatSchema));
  return chats.map((chat) => chat.id);
}

interface SideChatCardProps {
  source: TopicSource;
  serverId: string;
  sideId: string;
  cardsKey: string;
  expanded: boolean;
  unread: boolean;
}

function SideChatCard({ source, serverId, sideId, cardsKey, expanded, unread }: SideChatCardProps) {
  const { t } = useTranslation();
  const toast = useToast();
  const update = useSideChatCards((state) => state.update);
  const topic = useRustTopic(serverId, source, agentBtwTopic, { side_id: sideId });
  const chat = topic.status === "loading" ? null : topic.value;
  const topicError = topic.status === "live" ? null : topic.error;
  // The daemon closed it (idle for 30 minutes) or no longer knows it: the card goes.
  const gone = chat?.closed === true || toRustCallError(topicError).code === "not_found";
  useEffect(() => {
    if (gone) update(cardsKey, (state) => closedSideChat(state, sideId));
  }, [cardsKey, gone, sideId, update]);
  const busy = chat?.busy ?? true;
  // Only an answer seen finishing counts as unread, not one already done when the card mounted.
  const answering = chat ? chat.busy : null;
  const wasAnswering = useRef(answering);
  useEffect(() => {
    if (wasAnswering.current === true && answering === false) {
      update(cardsKey, (state) => answeredSideChat(state, sideId));
    }
    wasAnswering.current = answering;
  }, [answering, cardsKey, sideId, update]);
  const onError = useCallback(
    (error: unknown) => {
      toast.error(t("rustV2.sideChat.failed", { message: toRustCallError(error).message }));
    },
    [t, toast],
  );
  const handleToggle = useCallback(() => {
    update(cardsKey, (state) => toggledSideChat(state, sideId));
  }, [cardsKey, sideId, update]);
  const handleClose = useCallback(() => {
    update(cardsKey, (state) => closedSideChat(state, sideId));
    callRust(source, "agent.btw.close", { side_id: sideId }, z.unknown()).catch(onError);
  }, [cardsKey, onError, sideId, source, update]);
  const title = firstQuestion(chat) ?? t("rustV2.sideChat.title");
  const accessibilityState = useMemo(() => ({ expanded }), [expanded]);
  // React Native Web does not map `accessibilityState.expanded` to `aria-expanded`.
  const webExpandedProps = isWeb ? ({ "aria-expanded": expanded } as const) : null;
  return (
    <View style={styles.card} testID="rust-side-chat">
      <View style={styles.header}>
        <PressHighlight
          style={styles.toggle}
          highlightStyle={styles.togglePressed}
          onPress={handleToggle}
          accessibilityRole="button"
          accessibilityLabel={
            expanded ? t("rustV2.sideChat.collapse") : t("rustV2.sideChat.expand")
          }
          accessibilityState={accessibilityState}
          {...webExpandedProps}
          testID="rust-side-chat-toggle"
        >
          <View style={expanded ? styles.chevronExpanded : null}>
            <ThemedChevron size={ICON_SIZE.sm} uniProps={mutedIconColorMapping} />
          </View>
          <Text style={styles.title} numberOfLines={1}>
            {title}
          </Text>
          <View style={styles.status}>
            {busy ? <MutedSpinner size="small" /> : null}
            {!busy && unread ? (
              <View
                style={styles.unreadDot}
                accessibilityLabel={t("rustV2.sideChat.unread")}
                testID="rust-side-chat-unread"
              />
            ) : null}
          </View>
        </PressHighlight>
        <Button size="sm" variant="ghost" onPress={handleClose} testID="rust-side-chat-close">
          {t("rustV2.sideChat.close")}
        </Button>
      </View>
      {expanded && chat ? (
        <SideChatBody source={source} sideId={sideId} chat={chat} onError={onError} />
      ) : null}
    </View>
  );
}

function firstQuestion(chat: SideChat | null): string | null {
  const text = chat?.messages.find((message) => message.role === "user")?.text.trim();
  return text ? text.replace(/\s+/g, " ") : null;
}

interface SideChatBodyProps {
  source: TopicSource;
  sideId: string;
  chat: SideChat;
  onError: (error: unknown) => void;
}

function SideChatBody({ source, sideId, chat, onError }: SideChatBodyProps) {
  const { t } = useTranslation();
  const [text, setText] = useState("");
  const [textKey, setTextKey] = useState(0);
  const send = useMutation({
    mutationFn: (question: string) =>
      callRust(source, "agent.btw.send", { side_id: sideId, text: question }, sideChatSchema),
    onSuccess: () => {
      setText("");
      setTextKey((value) => value + 1);
    },
    onError,
  });
  const question = text.trim();
  const handleSend = useCallback(() => {
    if (question && !chat.busy && !send.isPending) send.mutate(question);
  }, [chat.busy, question, send]);
  // A multiline input never submits on Enter by itself, so Enter sends and Shift+Enter adds a line.
  const handleKeyPress = useCallback(
    (event: TextInputKeyPressEvent) => {
      const native = event.nativeEvent as TextInputKeyPressEvent["nativeEvent"] & {
        shiftKey?: boolean;
        isComposing?: boolean;
      };
      if (native.key !== "Enter" || native.shiftKey || native.isComposing) return;
      event.preventDefault();
      handleSend();
    },
    [handleSend],
  );
  return (
    <>
      <Text style={styles.hint}>{t("rustV2.sideChat.hint")}</Text>
      <FollowOutputScrollView
        testID="side-chat-messages"
        style={styles.messages}
        contentContainerStyle={styles.messagesContent}
      >
        {chat.messages.map((message, index) => (
          <SideMessageView
            // Messages are append-only; the index is their identity.
            // eslint-disable-next-line react/no-array-index-key
            key={index}
            message={message}
            streaming={chat.busy && index === chat.messages.length - 1}
          />
        ))}
      </FollowOutputScrollView>
      {chat.closed ? null : (
        <View style={styles.inputRow}>
          <View style={styles.grow}>
            <FormTextInput
              key={textKey}
              multiline
              // One line to start; the field grows with what is typed (form-field.tsx).
              numberOfLines={1}
              initialValue=""
              onChangeText={setText}
              autoFocus={textKey > 0}
              onKeyPress={isWeb ? handleKeyPress : undefined}
              submitBehavior={isWeb ? undefined : "submit"}
              onSubmitEditing={handleSend}
              placeholder={t("rustV2.sideChat.placeholder")}
              testID="rust-side-chat-input"
            />
          </View>
          <Button
            size="sm"
            variant="outline"
            onPress={handleSend}
            loading={send.isPending}
            disabled={chat.busy || send.isPending || !question}
            testID="rust-side-chat-send"
          >
            {t("rustV2.sideChat.send")}
          </Button>
        </View>
      )}
    </>
  );
}

function SideMessageView({ message, streaming }: { message: SideMessage; streaming: boolean }) {
  if (message.role === "user") {
    return (
      <View style={styles.userRow}>
        <Text style={styles.user}>{message.text}</Text>
      </View>
    );
  }
  return (
    <View style={styles.assistant}>
      {message.text ? <MarkdownRenderer text={message.text} compact streaming={streaming} /> : null}
      {message.error ? <Text style={styles.error}>{message.error}</Text> : null}
    </View>
  );
}

const styles = StyleSheet.create((theme) => ({
  stack: {
    gap: theme.spacing[2],
  },
  card: {
    gap: theme.spacing[2],
    padding: theme.spacing[3],
    backgroundColor: theme.colors.surface1,
    borderRadius: theme.borderRadius.lg,
    borderWidth: theme.borderWidth[1],
    borderColor: theme.colors.border,
  },
  header: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
  },
  toggle: {
    flex: 1,
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    minWidth: 0,
  },
  togglePressed: {
    backgroundColor: theme.colors.surface2,
  },
  chevronExpanded: {
    transform: [{ rotate: "90deg" }],
  },
  title: {
    flex: 1,
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
    fontWeight: theme.fontWeight.medium,
  },
  // Holds the spinner or the unread dot in the same box, so the header does not shift.
  status: {
    width: ICON_SIZE.sm,
    alignItems: "center",
    justifyContent: "center",
  },
  unreadDot: {
    width: 6,
    height: 6,
    borderRadius: theme.borderRadius.full,
    backgroundColor: theme.colors.accent,
  },
  hint: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  messages: {
    maxHeight: 320,
  },
  messagesContent: {
    gap: theme.spacing[2],
  },
  userRow: {
    alignItems: "flex-end",
  },
  user: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
    paddingHorizontal: theme.spacing[3],
    paddingVertical: theme.spacing[2],
    backgroundColor: theme.colors.surface2,
    borderRadius: theme.borderRadius.lg,
  },
  assistant: {
    gap: theme.spacing[1],
  },
  error: {
    color: theme.colors.destructive,
    fontSize: theme.fontSize.sm,
  },
  inputRow: {
    flexDirection: "row",
    alignItems: "flex-end",
    gap: theme.spacing[2],
  },
  grow: {
    flex: 1,
  },
}));
