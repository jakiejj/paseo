import { useCallback, useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import Terminal from "lucide-react-native/icons/terminal";
import { openRemoteHostForm, type RemoteHostMethod } from "./model";
import { useStore } from "zustand";
import {
  deleteNativeEtIdentity,
  isNativeEtAvailable,
  pickNativeEtIdentity,
} from "@/hosts/native-et";
import type { HostProfile } from "@/types/host-connection";
import { useHostMutations, useHosts } from "@/runtime/host-runtime";
import { Button } from "@/components/ui/button";
import { Field, FormTextInput } from "@/components/ui/form-field";
import { getIsElectron, isWeb } from "@/constants/platform";
import { resolveHostRefusal } from "@/hosts/host-refusal";
import { HostRefusalInlineAlert } from "@/hosts/host-refusal-body";
import { AdaptiveModalSheet, type SheetHeader } from "@/components/adaptive-modal-sheet";

const FLEX_ONE_STYLE = { flex: 1 } as const;
const ThemedTerminal = withUnistyles(Terminal);

const styles = StyleSheet.create((theme) => ({
  helper: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  actions: {
    flexDirection: "row",
    gap: theme.spacing[3],
    marginTop: theme.spacing[2],
  },
}));

interface AddRemoteHostModalProps {
  method: RemoteHostMethod;
  onClose: () => void;
  onCancel?: () => void;
  onSaved?: (result: {
    profile: HostProfile;
    serverId: string;
    hostname: string | null;
    isNewHost: boolean;
  }) => void;
}

export function AddRemoteHostModal({
  method,
  onClose,
  onCancel,
  onSaved,
}: AddRemoteHostModalProps) {
  const { t } = useTranslation();
  const hosts = useHosts();
  const { probeAndUpsertRemoteSshConnection, probeAndUpsertRemoteEtConnection } =
    useHostMutations();
  const nativeEt = method === "et" && isNativeEtAvailable();
  const [form] = useState(() =>
    openRemoteHostForm({
      method,
      nativeEt,
      pickIdentity: pickNativeEtIdentity,
      deleteIdentity: deleteNativeEtIdentity,
    }),
  );
  const { status, hasSshKey, targetError, identityError, hostKeyError } = useStore(form.store);
  const [isPasswordVisible, setIsPasswordVisible] = useState(false);
  const busy = status !== "idle";
  const translation = method === "et" ? "pairing.remoteEt" : "pairing.remoteSsh";
  const title =
    method === "et" ? "pairing.connectionMethods.remoteEt.title" : "pairing.remoteSsh.title";
  const testIdPrefix = `remote-${method}`;
  const header = useMemo<SheetHeader>(() => ({ title: t(title) }), [t, title]);

  useEffect(() => {
    form.mount();
    return form.close;
  }, [form]);

  const handleChooseKey = useCallback(() => void form.chooseIdentity(), [form]);
  const handleClose = useCallback(() => {
    if (!form.isBusy()) onClose();
  }, [form, onClose]);
  const handleCancel = useCallback(() => {
    if (!form.isBusy()) (onCancel ?? onClose)();
  }, [form, onCancel, onClose]);
  const handleSave = useCallback(async () => {
    const result = await form.submit((input, nativeIdentity) =>
      input.method === "et"
        ? probeAndUpsertRemoteEtConnection({ ...input.target, nativeIdentity })
        : probeAndUpsertRemoteSshConnection(input.target),
    );
    if (!result) return;
    onSaved?.({
      ...result,
      isNewHost: !hosts.some((profile) => profile.serverId === result.serverId),
    });
    onClose();
  }, [
    form,
    hosts,
    onClose,
    onSaved,
    probeAndUpsertRemoteEtConnection,
    probeAndUpsertRemoteSshConnection,
  ]);

  let errorMessage: string | undefined;
  switch (targetError?.type) {
    case "targetRequired":
    case "invalidTarget":
      errorMessage = t(`${translation}.errors.${targetError.type}`);
      break;
    case "failedToConnect":
      errorMessage = t(`${translation}.errors.failedToConnect`, { detail: targetError.detail });
      break;
    case "usernameRequired":
      errorMessage = t("pairing.remoteEt.native.usernameRequired");
      break;
    case "unableToSave":
      errorMessage = t("common.errors.unableToSave");
      break;
  }
  const refusalPresentation = useMemo(
    () =>
      targetError?.type === "refused"
        ? resolveHostRefusal({
            rejection: targetError.rejection,
            hostName: targetError.hostName,
            t,
            canUpdateApp: getIsElectron(),
            canScanQr: !isWeb,
          })
        : null,
    [t, targetError],
  );
  const handleSubmit = useCallback(() => void handleSave(), [handleSave]);

  return (
    <AdaptiveModalSheet
      header={header}
      visible
      onClose={handleClose}
      testID={`add-${testIdPrefix}-host-modal`}
    >
      <Text style={styles.helper}>{t("pairing.remoteSsh.helper")}</Text>
      <Field
        label={t(`${translation}.fields.target`)}
        error={errorMessage}
        testID={`${testIdPrefix}-target`}
      >
        <FormTextInput
          testID={`${testIdPrefix}-target-input`}
          accessibilityLabel={t(`${translation}.fields.target`)}
          initialValue=""
          onChangeText={form.setTarget}
          placeholder={`${method}://user@host`}
          autoCapitalize="none"
          autoCorrect={false}
          editable={!busy}
          returnKeyType="done"
          onSubmitEditing={handleSubmit}
        />
      </Field>
      {nativeEt ? (
        <>
          <Field
            label={t("pairing.remoteEt.native.sshKey")}
            error={identityError ? t(`pairing.remoteEt.native.${identityError}`) : undefined}
            testID="remote-et-ssh-key"
          >
            <Button variant="outline" onPress={handleChooseKey} disabled={busy}>
              {t(
                hasSshKey
                  ? "pairing.remoteEt.native.replaceKey"
                  : "pairing.remoteEt.native.chooseKey",
              )}
            </Button>
          </Field>
          <Field
            label={t("pairing.remoteEt.native.hostKey")}
            error={hostKeyError ? t(`pairing.remoteEt.native.${hostKeyError}`) : undefined}
            testID="remote-et-host-key"
          >
            <FormTextInput
              testID="remote-et-host-key-input"
              accessibilityLabel={t("pairing.remoteEt.native.hostKey")}
              initialValue=""
              onChangeText={form.setHostKey}
              placeholder="ssh-ed25519"
              autoCapitalize="none"
              autoCorrect={false}
              editable={!busy}
            />
          </Field>
        </>
      ) : null}
      <Field label={t(`${translation}.fields.password`)} testID={`${testIdPrefix}-password`}>
        <FormTextInput
          testID={`${testIdPrefix}-password-input`}
          accessibilityLabel={t(`${translation}.fields.password`)}
          initialValue=""
          onChangeText={form.setPassword}
          placeholder={t("pairing.remoteSsh.fields.optional")}
          autoCapitalize="none"
          autoCorrect={false}
          secureTextEntry
          revealable
          revealed={isPasswordVisible}
          onRevealedChange={setIsPasswordVisible}
          revealAccessibilityLabel={t("pairing.remoteSsh.passwordVisibility.show")}
          hideAccessibilityLabel={t("pairing.remoteSsh.passwordVisibility.hide")}
          revealTestID={`${testIdPrefix}-password-visibility-toggle`}
          editable={!busy}
          returnKeyType="done"
          onSubmitEditing={handleSubmit}
        />
      </Field>
      {refusalPresentation ? (
        <HostRefusalInlineAlert
          presentation={refusalPresentation}
          testID={`${testIdPrefix}-refusal`}
        />
      ) : null}
      <View style={styles.actions}>
        <Button style={FLEX_ONE_STYLE} variant="secondary" onPress={handleCancel} disabled={busy}>
          {t("pairing.remoteSsh.actions.cancel")}
        </Button>
        <Button
          style={FLEX_ONE_STYLE}
          onPress={handleSubmit}
          disabled={busy}
          leftIcon={ThemedTerminal}
          testID={`${testIdPrefix}-submit`}
        >
          {status === "saving"
            ? t("pairing.remoteSsh.actions.connecting")
            : t("pairing.remoteSsh.actions.connect")}
        </Button>
      </View>
    </AdaptiveModalSheet>
  );
}
