import React, { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  commands,
  events,
  type CustomReadingCaptureEvent,
  type CustomReadingSessionState,
} from "@/bindings";
import { useSettings } from "../../hooks/useSettings";
import { Input } from "../ui/Input";
import { Button } from "../ui/Button";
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
    const [customReading, setCustomReading] =
      useState<CustomReadingSessionState | null>(null);
    const [customReadingText, setCustomReadingText] = useState("");
    const [customReadingLoading, setCustomReadingLoading] = useState(true);
    const [customReadingUpdating, setCustomReadingUpdating] = useState(false);
    const [lastCapture, setLastCapture] =
      useState<CustomReadingCaptureEvent | null>(null);
    const fileInputRef = useRef<HTMLInputElement>(null);

    useEffect(() => {
      let mounted = true;
      void commands
        .getCustomReadingState()
        .then((result) => {
          if (!mounted) return;
          if (result.status === "ok") {
            setCustomReading(result.data);
            setCustomReadingText(result.data.sentences.join("\n"));
          }
        })
        .catch(() => undefined)
        .finally(() => {
          if (mounted) setCustomReadingLoading(false);
        });
      return () => {
        mounted = false;
      };
    }, []);

    useEffect(() => {
      let unlisten: (() => void) | undefined;
      void events.customReadingCapture
        .listen((event) => {
          const payload = event.payload;
          setLastCapture(payload);
          setCustomReading((current) =>
            current
              ? {
                  ...current,
                  current_index: payload.current_index,
                  captured_count: payload.captured_count,
                  session_active:
                    payload.outcome === "completed" &&
                    payload.current_index < payload.total_count,
                }
              : current,
          );
        })
        .then((cleanup) => {
          unlisten = cleanup;
        })
        .catch(() => undefined);
      return () => unlisten?.();
    }, []);

    const handleDurationChange = (
      event: React.ChangeEvent<HTMLInputElement>,
    ) => {
      const seconds = Number.parseInt(event.target.value, 10);
      if (seconds >= 1 && seconds <= 30) {
        updateSetting("training_review_duration_seconds", seconds);
      }
    };

    const applyCustomReadingCommand = async (
      command: Promise<
        | { status: "ok"; data: CustomReadingSessionState }
        | { status: "error"; error: string }
      >,
    ) => {
      setCustomReadingUpdating(true);
      try {
        const result = await command;
        if (result.status === "ok") {
          setCustomReading(result.data);
          setCustomReadingText(result.data.sentences.join("\n"));
        }
        return result;
      } finally {
        setCustomReadingUpdating(false);
      }
    };

    const saveCustomReadingList = async () => {
      const result = await applyCustomReadingCommand(
        commands.setCustomReadingText(customReadingText),
      );
      if (result.status === "error") {
        setLastCapture(null);
      }
    };

    const handleFileChange = async (
      event: React.ChangeEvent<HTMLInputElement>,
    ) => {
      const file = event.target.files?.[0];
      event.target.value = "";
      if (!file) return;
      try {
        const text = await file.text();
        setCustomReadingText(text);
        const result = await applyCustomReadingCommand(
          commands.setCustomReadingText(text),
        );
        if (result.status === "error") setLastCapture(null);
      } catch {
        setLastCapture(null);
      }
    };

    const startCustomReading = async () => {
      await applyCustomReadingCommand(commands.startCustomReadingSession());
    };

    const skipCustomReading = async () => {
      await applyCustomReadingCommand(commands.skipCustomReadingSentence());
    };

    const stopCustomReading = async () => {
      await applyCustomReadingCommand(commands.stopCustomReadingSession());
    };

    const currentExpectedSentence =
      customReading &&
      customReading.current_index < customReading.sentences.length
        ? customReading.sentences[customReading.current_index]
        : null;
    const actionDisabled = customReadingLoading || customReadingUpdating;
    const listEditingDisabled =
      actionDisabled || customReading?.session_active === true;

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
            onChange={(event) =>
              updateSetting(
                "training_capture_profile",
                event.target.value as typeof profile,
              )
            }
            disabled={isUpdating("training_capture_profile")}
            className="rounded border border-border bg-background px-2 py-1 text-sm text-text"
          >
            <option value="assisted_train">
              {t("settings.advanced.trainingMode.profile.assisted")}
            </option>
            <option value="unassisted_held_out">
              {t("settings.advanced.trainingMode.profile.unassisted")}
            </option>
          </select>
        </SettingContainer>
        <SettingContainer
          title={t("settings.advanced.trainingMode.reviewDuration.title")}
          description={t(
            "settings.advanced.trainingMode.reviewDuration.description",
          )}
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
        <SettingContainer
          title={t("settings.advanced.trainingMode.customReading.title")}
          description={t(
            "settings.advanced.trainingMode.customReading.description",
          )}
          descriptionMode={descriptionMode}
          grouped={grouped}
          layout="stacked"
        >
          <div className="space-y-3">
            <textarea
              value={customReadingText}
              onChange={(event) => setCustomReadingText(event.target.value)}
              disabled={listEditingDisabled}
              aria-label={t(
                "settings.advanced.trainingMode.customReading.inputLabel",
              )}
              placeholder={t(
                "settings.advanced.trainingMode.customReading.placeholder",
              )}
              className="min-h-28 w-full rounded-md border border-mid-gray/40 bg-mid-gray/10 p-2 text-sm text-text focus:border-logo-primary focus:outline-none"
            />
            <div className="flex flex-wrap items-center gap-2">
              <Button
                size="sm"
                variant="secondary"
                onClick={() => fileInputRef.current?.click()}
                disabled={listEditingDisabled}
              >
                {t("settings.advanced.trainingMode.customReading.importFile")}
              </Button>
              <input
                ref={fileInputRef}
                type="file"
                accept=".txt,text/plain"
                className="hidden"
                onChange={(event) => void handleFileChange(event)}
              />
              <Button
                size="sm"
                onClick={() => void saveCustomReadingList()}
                disabled={listEditingDisabled}
              >
                {t("settings.advanced.trainingMode.customReading.saveList")}
              </Button>
            </div>
            {customReading && (
              <>
                <p className="text-sm text-text/70">
                  {t(
                    "settings.advanced.trainingMode.customReading.normalizedCount",
                    {
                      count: customReading.sentences.length,
                    },
                  )}
                </p>
                {customReading.sentences.length > 0 && (
                  <ol className="max-h-40 list-decimal space-y-1 overflow-y-auto rounded-md bg-mid-gray/10 px-7 py-2 text-sm text-text/80">
                    {customReading.sentences.map((sentence, index) => (
                      <li
                        key={`${index}-${sentence}`}
                        className={
                          index === customReading.current_index &&
                          customReading.session_active
                            ? "font-semibold text-text"
                            : undefined
                        }
                      >
                        {sentence}
                      </li>
                    ))}
                  </ol>
                )}
                <div className="rounded-md border border-mid-gray/20 p-3">
                  <p className="text-xs font-medium uppercase tracking-wide text-mid-gray">
                    {t(
                      "settings.advanced.trainingMode.customReading.currentSentence",
                    )}
                  </p>
                  <p className="mt-1 min-h-6 text-sm text-text">
                    {currentExpectedSentence ??
                      t(
                        "settings.advanced.trainingMode.customReading.complete",
                      )}
                  </p>
                  <p className="mt-2 text-xs text-text/70">
                    {t(
                      "settings.advanced.trainingMode.customReading.progress",
                      {
                        current:
                          customReading.sentences.length === 0
                            ? 0
                            : Math.min(
                                customReading.current_index + 1,
                                customReading.sentences.length,
                              ),
                        total: customReading.sentences.length,
                        captured: customReading.captured_count,
                      },
                    )}
                  </p>
                </div>
                <div className="flex flex-wrap gap-2">
                  <Button
                    size="sm"
                    onClick={() => void startCustomReading()}
                    disabled={
                      actionDisabled ||
                      customReading.sentences.length === 0 ||
                      customReading.session_active
                    }
                  >
                    {t("settings.advanced.trainingMode.customReading.start")}
                  </Button>
                  <Button
                    size="sm"
                    variant="secondary"
                    onClick={() => void skipCustomReading()}
                    disabled={actionDisabled || !customReading.session_active}
                  >
                    {t("settings.advanced.trainingMode.customReading.skip")}
                  </Button>
                  <Button
                    size="sm"
                    variant="secondary"
                    onClick={() => void stopCustomReading()}
                    disabled={actionDisabled || !customReading.session_active}
                  >
                    {t("settings.advanced.trainingMode.customReading.stop")}
                  </Button>
                </div>
              </>
            )}
            {lastCapture && (
              <div className="rounded-md bg-mid-gray/10 p-3 text-sm">
                <p className="font-medium text-text">
                  {lastCapture.outcome === "completed"
                    ? t(
                        "settings.advanced.trainingMode.customReading.lastSuccess",
                      )
                    : t(
                        "settings.advanced.trainingMode.customReading.lastFailure",
                      )}
                </p>
                {lastCapture.transcription_text && (
                  <p className="mt-1 whitespace-pre-wrap text-text/80">
                    {lastCapture.transcription_text}
                  </p>
                )}
              </div>
            )}
          </div>
        </SettingContainer>
      </>
    );
  },
);

TrainingMode.displayName = "TrainingMode";
