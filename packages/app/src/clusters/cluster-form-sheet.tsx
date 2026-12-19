import { useCallback, useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import {
  Text,
  View,
  type PressableStateCallbackType,
  type StyleProp,
  type ViewStyle,
} from "react-native";
import { StyleSheet, withUnistyles } from "react-native-unistyles";
import Eye from "lucide-react-native/icons/eye";
import EyeOff from "lucide-react-native/icons/eye-off";
import type { TFunction } from "i18next";
import { AdaptiveModalSheet, type SheetHeader } from "@/components/adaptive-modal-sheet";
import { Button } from "@/components/ui/button";
import {
  CONTROL_HEIGHTS,
  createControlGeometry,
  resolveControlInteractionStyles,
} from "@/components/ui/control-geometry";
import { Field, FormTextInput } from "@/components/ui/form-field";
import { PressHighlight } from "@/components/ui/press-highlight";
import { useOpenEtHost } from "@/hosts/add-host";
import { confirmDialog } from "@/utils/confirm-dialog";
import {
  type ClusterFormFieldError,
  type ClusterFormMode,
  type ClusterFormModel,
  type ClusterFormState,
  openClusterForm,
} from "./form-model";
import { formatEntryAddress } from "./model";
import { useClusterFormRequest } from "./cluster-form-request";
import { getClusterList, removeClusterAndHosts } from "./runtime";
import { saveClusterForm } from "./save";

const FLEX_ONE_STYLE = { flex: 1 } as const;
const ThemedEye = withUnistyles(Eye, (theme) => ({ color: theme.colors.foregroundMuted }));
const ThemedEyeOff = withUnistyles(EyeOff, (theme) => ({ color: theme.colors.foregroundMuted }));

/** Mount once. Renders the add/edit cluster sheet whenever one is requested. */
export function ClusterFormSheetHost() {
  const request = useClusterFormRequest((state) => state.request);
  const openCount = useClusterFormRequest((state) => state.openCount);
  const close = useClusterFormRequest((state) => state.close);
  if (!request) return null;
  let mode: ClusterFormMode;
  if (request.kind === "create") {
    mode = { kind: "create" };
  } else {
    const cluster = getClusterList().getCluster(request.id);
    if (!cluster) return null;
    mode = { kind: "edit", cluster };
  }
  return (
    <ClusterFormSheet
      key={openCount}
      mode={mode}
      addEntry={request.kind === "addEntry"}
      onClose={close}
    />
  );
}

function fieldError(
  errors: readonly ClusterFormFieldError[],
  field: ClusterFormFieldError["field"],
  t: TFunction,
): string | null {
  const error = errors.find((candidate) => candidate.field === field);
  if (!error) return null;
  switch (error.field) {
    case "name":
      return t("rustHost.clusters.form.errors.nameRequired");
    case "token":
      return t("rustHost.clusters.form.errors.tokenRequired");
    case "addresses":
      return error.code === "required"
        ? t("rustHost.clusters.form.errors.addressesRequired")
        : t("rustHost.clusters.form.errors.addressesInvalid", {
            addresses: error.invalid.join(", "),
          });
  }
}

function submitError(state: ClusterFormState, t: TFunction): string | null {
  if (state.submit.status !== "failed") return null;
  return state.submit.reason === "unreachable"
    ? t("rustHost.clusters.form.errors.unreachable", { detail: state.submit.detail })
    : t("rustHost.clusters.form.errors.save");
}

function ClusterFormSheet({
  mode,
  addEntry,
  onClose,
}: {
  mode: ClusterFormMode;
  addEntry: boolean;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const openEtHost = useOpenEtHost();
  const [form] = useState<ClusterFormModel>(() =>
    openClusterForm(mode, {
      // Close this sheet first, the way Add host switches between its own sheets.
      openEt: (address) => {
        onClose();
        openEtHost(address);
      },
    }),
  );
  useEffect(() => () => form.close(), [form]);
  const state = useSyncExternalStore(form.subscribe, form.getState, form.getState);
  const [isTokenVisible, setIsTokenVisible] = useState(false);
  const [isRemoving, setIsRemoving] = useState(false);
  const isPending = state.submit.status === "pending" || isRemoving;
  const isEdit = mode.kind === "edit";
  const existingAddresses = isEdit ? mode.cluster.addresses.map(formatEntryAddress).join("\n") : "";
  const [entryAddress, setEntryAddress] = useState("");
  const handleEntryChange = useCallback(
    (value: string) => {
      setEntryAddress(value);
      form.setAddressesText(`${existingAddresses}\n${value}`);
    },
    [existingAddresses, form],
  );

  let title = t("rustHost.clusters.form.addTitle");
  if (addEntry) title = t("rustHost.clusters.addEntry");
  else if (isEdit) title = t("rustHost.clusters.form.editTitle");
  const header = useMemo<SheetHeader>(() => ({ title }), [title]);

  const handleClose = useCallback(() => {
    if (isPending) return;
    onClose();
  }, [isPending, onClose]);

  const handleSubmit = useCallback(() => {
    if (addEntry && !entryAddress.trim()) return;
    void form
      .submit((submission) => saveClusterForm(mode, submission))
      .then((saved) => {
        if (saved) onClose();
        return saved;
      });
  }, [addEntry, entryAddress, form, mode, onClose]);

  const handleRemove = useCallback(async () => {
    if (mode.kind !== "edit" || isPending) return;
    const confirmed = await confirmDialog({
      title: t("rustHost.clusters.form.removeConfirmTitle", { name: mode.cluster.name }),
      message: t("rustHost.clusters.form.removeConfirmMessage"),
      confirmLabel: t("rustHost.clusters.form.removeConfirm"),
      cancelLabel: t("rustHost.clusters.form.cancel"),
      destructive: true,
    });
    if (!confirmed) return;
    setIsRemoving(true);
    try {
      await removeClusterAndHosts(mode.cluster.id);
    } finally {
      setIsRemoving(false);
    }
    onClose();
  }, [isPending, mode, onClose, t]);
  const handleRemovePress = useCallback(() => void handleRemove(), [handleRemove]);

  const handleToggleToken = useCallback(() => setIsTokenVisible((visible) => !visible), []);
  const iconButtonStyle = useCallback(
    (
      pressState: PressableStateCallbackType & { hovered?: boolean; focused?: boolean },
    ): StyleProp<ViewStyle> => [
      styles.iconButton,
      resolveControlInteractionStyles(
        {
          controlRest: styles.controlRest,
          controlHover: styles.controlHover,
          controlActive: styles.controlActive,
          controlDisabled: styles.controlDisabled,
        },
        {
          hovered: pressState.hovered,
          pressed: pressState.pressed,
          focused: pressState.focused,
          disabled: isPending,
        },
      ),
    ],
    [isPending],
  );

  const tokenLabel = t("rustHost.clusters.form.token");
  const error = submitError(state, t);

  return (
    <AdaptiveModalSheet header={header} visible onClose={handleClose} testID="cluster-form-sheet">
      {!addEntry ? (
        <>
          <Text style={styles.helper}>{t("rustHost.clusters.form.helper")}</Text>
          <Field
            label={t("rustHost.clusters.form.name")}
            error={fieldError(state.errors, "name", t)}
            testID="cluster-form-name"
          >
            <FormTextInput
              testID="cluster-form-name-input"
              accessibilityLabel={t("rustHost.clusters.form.name")}
              initialValue={state.name}
              onChangeText={form.setName}
              placeholder={t("rustHost.clusters.form.namePlaceholder")}
              autoCorrect={false}
              editable={!isPending}
            />
          </Field>
        </>
      ) : null}
      <Field
        label={t("rustHost.clusters.form.addresses")}
        hint={t("rustHost.clusters.form.addressesHint")}
        error={fieldError(state.errors, "addresses", t)}
        testID="cluster-form-addresses"
      >
        <FormTextInput
          testID="cluster-form-addresses-input"
          accessibilityLabel={t("rustHost.clusters.form.addresses")}
          initialValue={addEntry ? "" : state.addressesText}
          onChangeText={addEntry ? handleEntryChange : form.setAddressesText}
          placeholder={"laptop.local:6866\nwss://paseo.example.com"}
          autoCapitalize="none"
          autoCorrect={false}
          multiline
          editable={!isPending}
        />
      </Field>
      {!addEntry ? (
        <Field
          label={tokenLabel}
          hint={isEdit ? t("rustHost.clusters.form.tokenKeepHint") : undefined}
          error={fieldError(state.errors, "token", t)}
          testID="cluster-form-token"
        >
          <View style={styles.tokenRow}>
            <View style={styles.tokenInputWrap}>
              <FormTextInput
                testID="cluster-form-token-input"
                accessibilityLabel={tokenLabel}
                initialValue=""
                onChangeText={form.setToken}
                autoCapitalize="none"
                autoCorrect={false}
                secureTextEntry={!isTokenVisible}
                editable={!isPending}
                returnKeyType="done"
                onSubmitEditing={handleSubmit}
              />
            </View>
            <PressHighlight
              style={iconButtonStyle}
              onPress={handleToggleToken}
              disabled={isPending}
              accessibilityRole="button"
              accessibilityLabel={
                isTokenVisible
                  ? t("rustHost.clusters.form.hideToken")
                  : t("rustHost.clusters.form.showToken")
              }
              testID="cluster-form-token-visibility"
            >
              {isTokenVisible ? <ThemedEyeOff size={18} /> : <ThemedEye size={18} />}
            </PressHighlight>
          </View>
        </Field>
      ) : null}
      {error ? (
        <Text style={styles.error} testID="cluster-form-error">
          {error}
        </Text>
      ) : null}
      <View style={styles.actions}>
        <Button
          style={FLEX_ONE_STYLE}
          variant="secondary"
          onPress={handleClose}
          disabled={isPending}
        >
          {t("rustHost.clusters.form.cancel")}
        </Button>
        <Button
          style={FLEX_ONE_STYLE}
          variant="default"
          onPress={handleSubmit}
          disabled={isPending || (addEntry && !entryAddress.trim())}
          testID="cluster-form-submit"
        >
          {state.submit.status === "pending"
            ? t("rustHost.clusters.form.saving")
            : t("rustHost.clusters.form.save")}
        </Button>
      </View>
      {isEdit && !addEntry ? (
        <Button
          variant="outline"
          onPress={handleRemovePress}
          disabled={isPending}
          testID="cluster-form-remove"
        >
          {t("rustHost.clusters.form.remove")}
        </Button>
      ) : null}
    </AdaptiveModalSheet>
  );
}

const styles = StyleSheet.create((theme) => {
  const geometry = createControlGeometry(theme);
  return {
    helper: {
      color: theme.colors.foregroundMuted,
      fontSize: theme.fontSize.sm,
    },
    error: {
      color: theme.colors.palette.red[300],
      fontSize: theme.fontSize.sm,
    },
    tokenRow: {
      flexDirection: "row",
      alignItems: "center",
      alignSelf: "stretch",
      width: "100%",
      gap: theme.spacing[2],
    },
    tokenInputWrap: {
      flex: 1,
      minWidth: 0,
    },
    iconButton: {
      minHeight: CONTROL_HEIGHTS.md,
      width: CONTROL_HEIGHTS.md,
      alignItems: "center",
      justifyContent: "center",
      borderRadius: theme.borderRadius.lg,
      backgroundColor: theme.colors.surface2,
    },
    controlRest: {
      ...geometry.controlRest,
    },
    controlHover: {
      ...geometry.controlHover,
    },
    controlActive: {
      ...geometry.controlActive,
    },
    controlDisabled: {
      ...geometry.controlDisabled,
    },
    actions: {
      flexDirection: "row",
      gap: theme.spacing[3],
      marginTop: theme.spacing[2],
    },
  };
});
