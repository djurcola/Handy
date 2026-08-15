import React from "react";
import { useTranslation } from "react-i18next";
import { useSettings } from "../../hooks/useSettings";
import { Input } from "../ui/Input";
import { SettingContainer } from "../ui/SettingContainer";
import { ToggleSwitch } from "../ui/ToggleSwitch";

interface TrainingModeProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

export const TrainingMode: React.FC<TrainingModeProps> = React.memo(
  ({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, updateSetting, isUpdating } = useSettings();
    const enabled = getSetting("training_mode_enabled") ?? false;
    const reviewDuration = getSetting("training_review_duration_seconds") ?? 5;
    const profile = getSetting("training_capture_profile") ?? "assisted_train";

    const handleDurationChange = (event: React.ChangeEvent<HTMLInputElement>) => {
      const seconds = Number.parseInt(event.target.value, 10);
      if (seconds >= 1 && seconds <= 30) {
        updateSetting("training_review_duration_seconds", seconds);
      }
    };

    return (
      <>
        <ToggleSwitch
          checked={enabled}
          onChange={(value) => updateSetting("training_mode_enabled", value)}
          isUpdating={isUpdating("training_mode_enabled")}
          label={t("settings.advanced.trainingMode.label")}
          description={t("settings.advanced.trainingMode.description")}
          descriptionMode={descriptionMode}
          grouped={grouped}
        />
        <SettingContainer
          title={t("settings.advanced.trainingMode.profile.title")}
          description={t("settings.advanced.trainingMode.profile.description")}
          descriptionMode={descriptionMode}
          grouped={grouped}
          layout="horizontal"
        >
          <select
            value={profile}
            onChange={(event) => updateSetting("training_capture_profile", event.target.value as typeof profile)}
            disabled={isUpdating("training_capture_profile")}
            className="rounded border border-border bg-background px-2 py-1 text-sm text-text"
          >
            <option value="assisted_train">{t("settings.advanced.trainingMode.profile.assisted")}</option>
            <option value="unassisted_held_out">{t("settings.advanced.trainingMode.profile.unassisted")}</option>
          </select>
        </SettingContainer>
        <SettingContainer
          title={t("settings.advanced.trainingMode.reviewDuration.title")}
          description={t("settings.advanced.trainingMode.reviewDuration.description")}
          descriptionMode={descriptionMode}
          grouped={grouped}
          layout="horizontal"
        >
          <div className="flex items-center space-x-2">
            <Input
              type="number"
              min="1"
              max="30"
              value={reviewDuration}
              onChange={handleDurationChange}
              disabled={isUpdating("training_review_duration_seconds")}
              className="w-20"
            />
            <span className="text-sm text-text">
              {t("settings.advanced.trainingMode.reviewDuration.seconds")}
            </span>
          </div>
        </SettingContainer>
      </>
    );
  },
);

TrainingMode.displayName = "TrainingMode";
