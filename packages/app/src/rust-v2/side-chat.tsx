// Side chats (`/btw`): a fork of the agent's session the user asks questions in without touching
// the agent's history. The daemon owns the conversation (`agent.btw.*`, rust/API.md); the app keeps
// only which side chat is open on which agent, and closes it when the user does.

import { useMutation } from "@tanstack/react-query";
import { useCallback, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { ScrollView, Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { z } from "zod";
import { create } from "zustand";
import { MarkdownRenderer } from "@/components/markdown/renderer";
import { Button } from "@/components/ui/button";
import { FormTextInput } from "@/components/ui/form-field";
import { useToast } from "@/contexts/toast-context";
import type { TopicSource } from "@/subscriptions/source";
import { useRustAgentRecord } from "./hooks";
import { callRust, toRustCallError, useRustSource } from "./source";
import { MutedSpinner } from "./spinner";
import { agentBtwTopic } from "./topics";
import { topicValue, useRustTopic } from "./use-topic";
import { sideChatSchema, type SideMessage } from "./wire";

export const SIDE_CHAT_CAPABILITY = "btw";

interface OpenSideChats {
  /** Side chat id by `serverId:agentId`. */
  byAgent: Record<string, string>;
  set: (key: string, sideId: string | null) => void;
}

const useOpenSideChats = create<OpenSideChats>((set) => ({
  byAgent: {},
  set: (key, sideId) =>
    set((state) => {
      const byAgent = { ...state.byAgent };
      if (sideId) byAgent[key] = sideId;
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
  /** Ask in the open side chat, or open one with this question. */
  ask: (question: string) => void;
}

/** What the composer needs to route `/btw <question>`. */
export function useRustSideChat(serverId: string, agentId: string | null): SideChatControls {
  const { t } = useTranslation();
  const toast = useToast();
  const source = useRustSource(serverId);
  const agent = useRustAgentRecord(serverId, source, agentId);
  const available = agent?.capabilities?.includes(SIDE_CHAT_CAPABILITY) ?? false;
  const key = agentId ? agentKey(serverId, agentId) : null;
  const openId = useOpenSideChats((state) => (key ? (state.byAgent[key] ?? null) : null));
  const setOpen = useOpenSideChats((state) => state.set);
  const ask = useCallback(
    (question: string) => {
      if (!source || !agentId || !key) return;
      const open = () =>
        callRust(source, "agent.btw.open", { id: agentId, text: question }, sideChatSchema);
      // The daemon drops a side chat left idle; asking again starts a new one.
      const call = openId
        ? callRust(
            source,
            "agent.btw.send",
            { side_id: openId, text: question },
            sideChatSchema,
          ).catch((error: unknown) => {
            if (toRustCallError(error).code === "not_found") return open();
            throw error;
          })
        : open();
      call
        .then((chat) => setOpen(key, chat.id))
        .catch((error: unknown) => {
          toast.error(t("rustV2.sideChat.failed", { message: toRustCallError(error).message }));
        });
    },
    [agentId, key, openId, setOpen, source, t, toast],
  );
  return useMemo(() => ({ available, ask }), [available, ask]);
}

interface RustDaemonSideChatProps {
  serverId: string;
  agentId: string;
}

/** The agent's open side chat above the composer. Renders nothing when none is open. */
export function RustDaemonSideChat({ serverId, agentId }: RustDaemonSideChatProps) {
  const source = useRustSource(serverId);
  const key = agentKey(serverId, agentId);
  const sideId = useOpenSideChats((state) => state.byAgent[key] ?? null);
  if (!source || !sideId) return null;
  return <SideChatPanel source={source} serverId={serverId} sideId={sideId} openKey={key} />;
}

interface SideChatPanelProps {
  source: TopicSource;
  serverId: string;
  sideId: string;
  openKey: string;
}

function SideChatPanel({ source, serverId, sideId, openKey }: SideChatPanelProps) {
  const { t } = useTranslation();
  const toast = useToast();
  const setOpen = useOpenSideChats((state) => state.set);
  const chat = topicValue(useRustTopic(serverId, source, agentBtwTopic, { side_id: sideId }));
  const [text, setText] = useState("");
  const [textKey, setTextKey] = useState(0);
  const onError = useCallback(
    (error: unknown) => {
      toast.error(t("rustV2.sideChat.failed", { message: toRustCallError(error).message }));
    },
    [t, toast],
  );
  const send = useMutation({
    mutationFn: (question: string) =>
      callRust(source, "agent.btw.send", { side_id: sideId, text: question }, sideChatSchema),
    onSuccess: () => {
      setText("");
      setTextKey((value) => value + 1);
    },
    onError,
  });
  const handleClose = useCallback(() => {
    setOpen(openKey, null);
    callRust(source, "agent.btw.close", { side_id: sideId }, z.unknown()).catch(onError);
  }, [onError, openKey, setOpen, sideId, source]);
  const busy = chat?.busy ?? true;
  const question = text.trim();
  const handleSend = useCallback(() => {
    if (question && !busy && !send.isPending) send.mutate(question);
  }, [busy, question, send]);
  const closed = chat?.closed ?? false;
  return (
    <View style={styles.panel} testID="rust-side-chat">
      <View style={styles.header}>
        <View style={styles.headerText}>
          <Text style={styles.title}>{t("rustV2.sideChat.title")}</Text>
          <Text style={styles.hint}>{t("rustV2.sideChat.hint")}</Text>
        </View>
        <Button size="sm" variant="ghost" onPress={handleClose} testID="rust-side-chat-close">
          {t("rustV2.sideChat.close")}
        </Button>
      </View>
      <ScrollView style={styles.messages} contentContainerStyle={styles.messagesContent}>
        {(chat?.messages ?? []).map((message, index) => (
          <SideMessageView
            // Messages are append-only; the index is their identity.
            // eslint-disable-next-line react/no-array-index-key
            key={index}
            message={message}
            streaming={busy && index === (chat?.messages.length ?? 0) - 1}
          />
        ))}
        {busy ? <MutedSpinner /> : null}
      </ScrollView>
      {closed ? null : (
        <View style={styles.inputRow}>
          <View style={styles.grow}>
            <FormTextInput
              key={textKey}
              multiline
              initialValue=""
              onChangeText={setText}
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
            disabled={busy || send.isPending || !question}
            testID="rust-side-chat-send"
          >
            {t("rustV2.sideChat.send")}
          </Button>
        </View>
      )}
    </View>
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
  panel: {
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
  headerText: {
    flex: 1,
    gap: theme.spacing[1],
  },
  title: {
    color: theme.colors.foreground,
    fontSize: theme.fontSize.base,
    fontWeight: theme.fontWeight.medium,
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
