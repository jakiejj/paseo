import { type Ref, useMemo } from "react";
import { useTranslation } from "react-i18next";
import { Text, View } from "react-native";
import { StyleSheet } from "react-native-unistyles";
import { SettingsRow } from "@/components/settings";
import { Button } from "@/components/ui/button";
import { FormTextInput } from "@/components/ui/form-field";
import type { EditingTextInputHandle } from "@/components/ui/text-input";

interface TextEditRowProps {
  label: string;
  hint: string;
  error?: string;
  /** Seeds the input once; the input owns the text after that. */
  initialValue?: string;
  onChangeText: (text: string) => void;
  invalid?: boolean;
  /** For secrets: the input masks the text. */
  secureTextEntry?: boolean;
  saveDisabled: boolean;
  /** The save is running: Save shows a spinner. */
  saving?: boolean;
  onSave: () => void;
  onCancel: () => void;
  inputRef?: Ref<EditingTextInputHandle>;
  testID: string;
}

/**
 * A settings row in edit mode: the input spans the row under the label, focused, with Cancel and
 * Save after it. The row's read mode is the caller's; it mounts this one per edit.
 */
export function TextEditRow({
  label,
  hint,
  error,
  initialValue,
  onChangeText,
  invalid = false,
  secureTextEntry = false,
  saveDisabled,
  saving = false,
  onSave,
  onCancel,
  inputRef,
  testID,
}: TextEditRowProps) {
  const { t } = useTranslation();
  const body = useMemo(
    () => (
      <View>
        <Text style={styles.hint}>{hint}</Text>
        <View style={styles.editor}>
          <FormTextInput
            ref={inputRef}
            initialValue={initialValue}
            onChangeText={onChangeText}
            onSubmitEditing={saveDisabled ? undefined : onSave}
            invalid={invalid}
            secureTextEntry={secureTextEntry}
            // A secret must not be offered to password managers to save.
            {...(secureTextEntry ? SECRET_AUTOFILL_PROPS : null)}
            autoCapitalize="none"
            autoCorrect={false}
            autoFocus
            accessibilityLabel={label}
            style={styles.input}
            testID={`${testID}-input`}
          />
          <Button variant="ghost" onPress={onCancel} testID={`${testID}-cancel`}>
            {t("common.actions.cancel")}
          </Button>
          <Button
            variant="outline"
            onPress={onSave}
            disabled={saveDisabled}
            loading={saving}
            testID={`${testID}-save`}
          >
            {t("common.actions.save")}
          </Button>
        </View>
      </View>
    ),
    [
      hint,
      initialValue,
      inputRef,
      invalid,
      label,
      onCancel,
      onChangeText,
      onSave,
      saveDisabled,
      saving,
      secureTextEntry,
      t,
      testID,
    ],
  );
  return <SettingsRow label={label} hint={body} error={error} testID={testID} />;
}

const SECRET_AUTOFILL_PROPS = {
  autoComplete: "off",
  textContentType: "none",
  importantForAutofill: "no",
} as const;

const styles = StyleSheet.create((theme) => ({
  hint: { color: theme.colors.foregroundMuted, fontSize: theme.fontSize.sm },
  editor: {
    flexDirection: "row",
    alignItems: "center",
    gap: theme.spacing[2],
    marginTop: theme.spacing[3],
  },
  input: {
    flex: 1,
    minWidth: 0,
  },
}));
