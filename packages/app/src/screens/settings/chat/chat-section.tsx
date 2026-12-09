import { useCallback, useMemo } from "react";
import { View } from "react-native";
import { useTranslation } from "react-i18next";
import {
  SettingsCard,
  SettingsSection,
  SettingsSelect,
  SettingsSwitch,
} from "@/components/settings";
import { isNative } from "@/constants/platform";
import { useAppSettings, type ChatDisplay } from "@/hooks/use-settings";

const CHAT_DISPLAYS: readonly ChatDisplay[] = ["full", "collapseToolCalls", "collapseTurns"];
const PILL_TRANSPARENCY_PERCENTS: readonly number[] = [0, 25, 50, 75, 90];

/** The preset percentages, plus a value stored by hand that matches none of them. */
function pillTransparencyPercents(current: number): number[] {
  return PILL_TRANSPARENCY_PERCENTS.includes(current)
    ? [...PILL_TRANSPARENCY_PERCENTS]
    : [...PILL_TRANSPARENCY_PERCENTS, current].sort((left, right) => left - right);
}

export function ChatSection() {
  const { t } = useTranslation();
  const { settings, updateSettings } = useAppSettings();

  const chatDisplayOptions = useMemo(
    () =>
      CHAT_DISPLAYS.map((value) => ({
        value,
        label: t(`settings.general.chatDisplay.options.${value}`),
      })),
    [t],
  );

  const changeChatDisplay = useCallback(
    (chatDisplay: ChatDisplay) => void updateSettings({ chatDisplay }),
    [updateSettings],
  );
  const changeAutoExpandReasoning = useCallback(
    (autoExpandReasoning: boolean) => void updateSettings({ autoExpandReasoning }),
    [updateSettings],
  );
  const changeChatOutline = useCallback(
    (chatOutlineEnabled: boolean) => void updateSettings({ chatOutlineEnabled }),
    [updateSettings],
  );
  const changeComposerAutoHide = useCallback(
    (composerAutoHide: boolean) => void updateSettings({ composerAutoHide }),
    [updateSettings],
  );
  const pillTransparencyPercent = Math.round(settings.composerPillTransparency * 100);
  const pillTransparencyOptions = useMemo(
    () =>
      pillTransparencyPercents(pillTransparencyPercent).map((percent) => ({
        value: String(percent),
        label: `${percent}%`,
      })),
    [pillTransparencyPercent],
  );
  const changePillTransparency = useCallback(
    (percent: string) => void updateSettings({ composerPillTransparency: Number(percent) / 100 }),
    [updateSettings],
  );

  return (
    <View>
      <SettingsSection title={t("settings.appearance.detailLevel.title")}>
        <SettingsCard>
          <SettingsSwitch
            label={t("settings.general.autoExpandReasoning.label")}
            hint={t("settings.general.autoExpandReasoning.description")}
            value={settings.autoExpandReasoning}
            onValueChange={changeAutoExpandReasoning}
          />
          <SettingsSelect
            label={t("settings.general.chatDisplay.label")}
            hint={t("settings.general.chatDisplay.description")}
            value={settings.chatDisplay}
            options={chatDisplayOptions}
            onValueChange={changeChatDisplay}
          />
          {isNative ? null : (
            <SettingsSwitch
              label={t("settings.appearance.chatOutline.title")}
              hint={t("settings.appearance.chatOutline.description")}
              value={settings.chatOutlineEnabled}
              onValueChange={changeChatOutline}
            />
          )}
        </SettingsCard>
      </SettingsSection>
      <SettingsSection title={t("settings.general.composerAutoHide.title")}>
        <SettingsCard>
          <SettingsSwitch
            label={t("settings.general.composerAutoHide.label")}
            hint={t("settings.general.composerAutoHide.description")}
            value={settings.composerAutoHide}
            onValueChange={changeComposerAutoHide}
          />
          <SettingsSelect
            label={t("settings.general.composerPillTransparency.label")}
            hint={t("settings.general.composerPillTransparency.description")}
            value={String(pillTransparencyPercent)}
            options={pillTransparencyOptions}
            onValueChange={changePillTransparency}
            disabled={!settings.composerAutoHide}
          />
        </SettingsCard>
      </SettingsSection>
    </View>
  );
}
