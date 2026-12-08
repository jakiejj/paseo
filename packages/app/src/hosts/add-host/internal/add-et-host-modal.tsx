import { useCallback, useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import * as Clipboard from "expo-clipboard";
import Copy from "lucide-react-native/icons/copy";
import KeyRound from "lucide-react-native/icons/key-round";
import Terminal from "lucide-react-native/icons/terminal";
import { AdaptiveModalSheet, type SheetHeader } from "@/components/adaptive-modal-sheet";
import { Button } from "@/components/ui/button";
import { Field, FormTextInput } from "@/components/ui/form-field";
import type { ImportKeyError } from "@/rust-host/et/et-credentials";
import {
  generateEtClientKey,
  importEtClientKey,
  loadEtClientKey,
  probeEtHostKey,
  trustEtHostKey,
} from "@/rust-host/et/et-host-setup";
import { useHostMutations } from "@/runtime/host-runtime";
import type { EtPairing } from "./et-pairing";
import {
  type AddEtHostDeps,
  type AddEtHostError,
  type AddEtHostForm,
  type AddEtHostState,
  openAddEtHostForm,
} from "./add-et-host-model";

const FLEX_ONE_STYLE = { flex: 1 } as const;
const KEY_COMMENT = "paseo-app";
const ThemedTerminal = withUnistyles(Terminal);
const ThemedCopy = withUnistyles(Copy);
const ThemedKeyRound = withUnistyles(KeyRound);

const styles = StyleSheet.create((theme) => ({
  helper: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  mono: {
    color: theme.colors.foreground,
    fontFamily: theme.fontFamily.mono,
    fontSize: theme.fontSize.sm,
  },
  keyBox: {
    padding: theme.spacing[3],
    borderRadius: theme.borderRadius.lg,
    borderWidth: 1,
    borderColor: theme.colors.border,
    backgroundColor: theme.colors.surface2,
    gap: theme.spacing[2],
  },
  label: {
    color: theme.colors.foregroundMuted,
    fontSize: theme.fontSize.sm,
  },
  error: {
    color: theme.colors.palette.red[300],
    fontSize: theme.fontSize.sm,
  },
  warning: {
    color: theme.colors.statusDanger,
    fontSize: theme.fontSize.base,
  },
  section: {
    gap: theme.spacing[2],
  },
  actions: {
    flexDirection: "row",
    gap: theme.spacing[3],
    marginTop: theme.spacing[2],
  },
}));

export interface AddEtHostModalProps {
  visible: boolean;
  onClose: () => void;
  onCancel?: () => void;
  onSaved?: (result: { serverId: string }) => void;
  initialAddress?: string;
  /** From a `paseo-et` QR code: prefills the address and pins the host key. */
  pairing?: EtPairing;
}

/** Mounts a fresh form per open (docs/forms.md). */
export function AddEtHostModal(props: AddEtHostModalProps) {
  if (!props.visible) return null;
  return <AddEtHostSheet {...props} />;
}

function useAddEtHostForm(
  onSaved: (result: { serverId: string }) => void,
  initialAddress: string | undefined,
  pairing: EtPairing | undefined,
): AddEtHostForm {
  const { probeAndUpsertEtConnection } = useHostMutations();
  const [form] = useState(() => {
    const deps: AddEtHostDeps = {
      loadKey: loadEtClientKey,
      generateKey: () => generateEtClientKey(KEY_COMMENT),
      importKey: importEtClientKey,
      probeHostKey: (address) => probeEtHostKey(address),
      trustHostKey: trustEtHostKey,
      connect: (address) => probeAndUpsertEtConnection({ address }),
    };
    return openAddEtHostForm(deps, onSaved, initialAddress, pairing);
  });
  useEffect(() => () => form.close(), [form]);
  return form;
}

function AddEtHostSheet({
  onClose,
  onCancel,
  onSaved,
  initialAddress,
  pairing,
}: AddEtHostModalProps) {
  const { t } = useTranslation();
  const handleSaved = useCallback(
    (result: { serverId: string }) => {
      onSaved?.(result);
      onClose();
    },
    [onClose, onSaved],
  );
  const form = useAddEtHostForm(handleSaved, initialAddress, pairing);
  const state = useSyncExternalStore(form.subscribe, form.getState);
  const header = useMemo<SheetHeader>(() => ({ title: t("pairing.et.title") }), [t]);

  const handleClose = useCallback(() => {
    if (state.busy && state.phase.kind !== "confirm") return;
    onClose();
  }, [onClose, state.busy, state.phase.kind]);
  const handleCancel = useCallback(() => {
    if (state.busy) return;
    (onCancel ?? onClose)();
  }, [onCancel, onClose, state.busy]);
  const handleSubmit = useCallback(() => void form.submit(), [form]);

  return (
    <AdaptiveModalSheet header={header} visible onClose={handleClose} testID="add-et-host-modal">
      {state.phase.kind === "confirm" ? (
        <HostKeyPrompt form={form} phase={state.phase} />
      ) : (
        <>
          <Text style={styles.helper}>{t("pairing.et.helper")}</Text>
          <Field
            label={t("pairing.et.fields.address")}
            error={addressError(t, state.error)}
            testID="et-address"
          >
            <FormTextInput
              testID="et-address-input"
              accessibilityLabel={t("pairing.et.fields.address")}
              initialValue={form.inputs().address}
              onChangeText={form.setAddress}
              placeholder="et://user@host"
              autoCapitalize="none"
              autoCorrect={false}
              keyboardType="url"
              editable={!state.busy}
              returnKeyType="go"
              onSubmitEditing={handleSubmit}
            />
          </Field>
          <ClientKeySection form={form} state={state} />
          {state.error?.kind === "hostKeyMismatch" ? (
            <Text style={styles.error} testID="et-host-key-mismatch">
              {t("pairing.et.errors.hostKeyMismatch")}
            </Text>
          ) : null}
          {state.error?.kind === "connectFailed" ? (
            <Text style={styles.error} testID="et-connect-error">
              {t("pairing.et.errors.failedToConnect", { detail: state.error.detail })}
            </Text>
          ) : null}
          <View style={styles.actions}>
            <Button
              style={FLEX_ONE_STYLE}
              variant="secondary"
              onPress={handleCancel}
              disabled={state.busy}
            >
              {t("pairing.et.actions.cancel")}
            </Button>
            <Button
              style={FLEX_ONE_STYLE}
              onPress={handleSubmit}
              disabled={state.busy}
              leftIcon={ThemedTerminal}
              testID="et-submit"
            >
              {state.phase.kind === "edit"
                ? t("pairing.et.actions.connect")
                : t("pairing.et.actions.connecting")}
            </Button>
          </View>
        </>
      )}
    </AdaptiveModalSheet>
  );
}

type Translate = ReturnType<typeof useTranslation>["t"];

/** One line that appends the phone's key to the host's authorized keys, with its permissions. */
function authorizedKeysCommand(publicKeyLine: string): string {
  return `mkdir -p ~/.ssh && echo '${publicKeyLine}' >> ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys`;
}

function addressError(t: Translate, error: AddEtHostError | null): string | null {
  switch (error?.kind) {
    case "addressRequired":
      return t("pairing.et.errors.addressRequired");
    case "invalidAddress":
      return t("pairing.et.errors.invalidAddress");
    case "userRequired":
      return t("pairing.et.errors.userRequired");
    case "keyRequired":
      return t("pairing.et.errors.keyRequired");
    case "hostKeyMismatch":
      return t("pairing.et.errors.hostKeyMismatch");
    default:
      return null;
  }
}

function importErrorText(t: Translate, error: ImportKeyError): string {
  switch (error) {
    case "not_openssh":
      return t("pairing.et.key.errors.notOpenSsh");
    case "multiple_keys":
      return t("pairing.et.key.errors.multipleKeys");
    case "passphrase_required":
      return t("pairing.et.key.errors.passphraseRequired");
    case "malformed":
      return t("pairing.et.key.errors.malformed");
  }
}

function ClientKeySection({ form, state }: { form: AddEtHostForm; state: AddEtHostState }) {
  const { t } = useTranslation();
  const [copied, setCopied] = useState(false);
  const publicKeyLine = state.key.status === "ready" ? state.key.publicKeyLine : null;
  const handleCopy = useCallback(() => {
    if (!publicKeyLine) return;
    void Clipboard.setStringAsync(publicKeyLine).then(() => setCopied(true));
  }, [publicKeyLine]);
  const handleGenerate = useCallback(() => void form.generateKey(), [form]);
  const handleImport = useCallback(() => void form.submitImport(), [form]);

  if (state.importOpen) {
    return (
      <View style={styles.section}>
        <Field
          label={t("pairing.et.key.fields.privateKey")}
          error={state.importError ? importErrorText(t, state.importError) : null}
          testID="et-key-import"
        >
          <FormTextInput
            testID="et-key-import-input"
            accessibilityLabel={t("pairing.et.key.fields.privateKey")}
            initialValue={form.inputs().importText}
            onChangeText={form.setImportText}
            placeholder="-----BEGIN OPENSSH PRIVATE KEY-----"
            autoCapitalize="none"
            autoCorrect={false}
            multiline
            editable={!state.busy}
          />
        </Field>
        <Field label={t("pairing.et.key.fields.passphrase")} testID="et-key-passphrase">
          <FormTextInput
            testID="et-key-passphrase-input"
            accessibilityLabel={t("pairing.et.key.fields.passphrase")}
            initialValue=""
            onChangeText={form.setImportPassphrase}
            placeholder={t("pairing.et.key.fields.optional")}
            autoCapitalize="none"
            autoCorrect={false}
            secureTextEntry
            editable={!state.busy}
          />
        </Field>
        <View style={styles.actions}>
          <Button
            style={FLEX_ONE_STYLE}
            variant="secondary"
            onPress={form.cancelImport}
            disabled={state.busy}
          >
            {t("pairing.et.actions.cancel")}
          </Button>
          <Button
            style={FLEX_ONE_STYLE}
            onPress={handleImport}
            disabled={state.busy}
            testID="et-key-import-submit"
          >
            {t("pairing.et.key.actions.save")}
          </Button>
        </View>
      </View>
    );
  }

  return (
    <View style={styles.section}>
      <Text style={styles.label}>{t("pairing.et.key.title")}</Text>
      {state.key.status === "loading" ? (
        <Text style={styles.helper}>{t("pairing.et.key.loading")}</Text>
      ) : null}
      {state.key.status === "error" ? (
        <Text style={styles.error}>
          {t("pairing.et.key.errors.storage", { detail: state.key.detail })}
        </Text>
      ) : null}
      {publicKeyLine ? (
        <View style={styles.keyBox}>
          <Text style={styles.mono} selectable testID="et-public-key">
            {publicKeyLine}
          </Text>
          <Text style={styles.helper}>{t("pairing.et.key.authorizedKeysHint")}</Text>
          <Text style={styles.helper}>{t("pairing.et.key.authorizedKeysCommand")}</Text>
          <Text style={styles.mono} selectable testID="et-authorized-keys-command">
            {authorizedKeysCommand(publicKeyLine)}
          </Text>
        </View>
      ) : null}
      {state.key.status === "missing" ? (
        <Text style={styles.helper}>{t("pairing.et.key.missing")}</Text>
      ) : null}
      <View style={styles.actions}>
        {publicKeyLine ? (
          <Button
            style={FLEX_ONE_STYLE}
            variant="secondary"
            onPress={handleCopy}
            leftIcon={ThemedCopy}
            testID="et-key-copy"
          >
            {copied ? t("pairing.et.key.actions.copied") : t("pairing.et.key.actions.copy")}
          </Button>
        ) : (
          <Button
            style={FLEX_ONE_STYLE}
            variant="secondary"
            onPress={handleGenerate}
            disabled={state.busy || state.key.status === "loading"}
            leftIcon={ThemedKeyRound}
            testID="et-key-generate"
          >
            {t("pairing.et.key.actions.generate")}
          </Button>
        )}
        <Button
          style={FLEX_ONE_STYLE}
          variant="secondary"
          onPress={form.openImport}
          disabled={state.busy || state.key.status === "loading"}
          testID="et-key-import-open"
        >
          {t("pairing.et.key.actions.import")}
        </Button>
      </View>
    </View>
  );
}

function HostKeyPrompt({
  form,
  phase,
}: {
  form: AddEtHostForm;
  phase: { keyType: string; fingerprint: string; mismatch: boolean };
}) {
  const { t } = useTranslation();
  const handleTrust = useCallback(() => void form.trustHostKey(), [form]);
  return (
    <View style={styles.section} testID="et-host-key-prompt">
      {phase.mismatch ? (
        <Text style={styles.warning}>{t("pairing.et.hostKey.mismatch")}</Text>
      ) : (
        <Text style={styles.helper}>{t("pairing.et.hostKey.unknown")}</Text>
      )}
      <View style={styles.keyBox}>
        <Text style={styles.label}>{phase.keyType}</Text>
        <Text style={styles.mono} selectable testID="et-host-key-fingerprint">
          {phase.fingerprint}
        </Text>
      </View>
      <View style={styles.actions}>
        <Button style={FLEX_ONE_STYLE} variant="secondary" onPress={form.rejectHostKey}>
          {t("pairing.et.actions.cancel")}
        </Button>
        <Button
          style={FLEX_ONE_STYLE}
          variant={phase.mismatch ? "destructive" : "default"}
          onPress={handleTrust}
          testID="et-host-key-trust"
        >
          {t("pairing.et.hostKey.trust")}
        </Button>
      </View>
    </View>
  );
}
