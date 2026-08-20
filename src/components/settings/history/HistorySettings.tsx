import React, { useCallback, useEffect, useRef, useState } from "react";
import { convertFileSrc } from "@tauri-apps/api/core";
import { readFile } from "@tauri-apps/plugin-fs";
import {
  Check,
  Copy,
  Download,
  FolderOpen,
  Pencil,
  RotateCcw,
  Star,
  Trash2,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import {
  commands,
  events,
  type HistoryEntry,
  type HistoryFilter,
  type HistoryUpdatePayload,
  type TrainingReviewStatus,
  type TrainingStorageSummary,
} from "@/bindings";
import { useOsType } from "@/hooks/useOsType";
import { formatDateTime } from "@/utils/dateFormat";
import { AudioPlayer, AudioPlayerGroup } from "../../ui/AudioPlayer";
import { Button } from "../../ui/Button";
import { Dialog } from "../../ui/Dialog";

const IconButton: React.FC<{
  onClick: () => void;
  title: string;
  disabled?: boolean;
  active?: boolean;
  children: React.ReactNode;
}> = ({ onClick, title, disabled, active, children }) => (
  <button
    onClick={onClick}
    disabled={disabled}
    className={`p-1.5 rounded-md flex items-center justify-center transition-colors cursor-pointer disabled:cursor-not-allowed disabled:text-text/20 ${
      active
        ? "text-logo-primary hover:text-logo-primary/80"
        : "text-text/50 hover:text-logo-primary"
    }`}
    title={title}
  >
    {children}
  </button>
);

const PAGE_SIZE = 30;

interface OpenRecordingsButtonProps {
  onClick: () => void;
  label: string;
}

const OpenRecordingsButton: React.FC<OpenRecordingsButtonProps> = ({
  onClick,
  label,
}) => (
  <Button
    onClick={onClick}
    variant="secondary"
    size="sm"
    className="flex items-center gap-2"
    title={label}
  >
    <FolderOpen className="w-4 h-4" />
    <span>{label}</span>
  </Button>
);

interface HistorySettingsProps {
  correctionEntryId?: number | null;
  onCorrectionHandled?: () => void;
}

export const HistorySettings: React.FC<HistorySettingsProps> = ({
  correctionEntryId = null,
  onCorrectionHandled = () => {},
}) => {
  const { t } = useTranslation();
  const osType = useOsType();
  const [entries, setEntries] = useState<HistoryEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [hasMore, setHasMore] = useState(true);
  const [filter, setFilter] = useState<HistoryFilter>("all");
  const [storageSummary, setStorageSummary] =
    useState<TrainingStorageSummary | null>(null);
  const [includeTimeout, setIncludeTimeout] = useState(false);
  const [exporting, setExporting] = useState(false);
  const sentinelRef = useRef<HTMLDivElement>(null);
  const entriesRef = useRef<HistoryEntry[]>([]);
  const loadingRef = useRef(false);
  const [correctionEntry, setCorrectionEntry] = useState<HistoryEntry | null>(
    null,
  );

  // Keep ref in sync for use in IntersectionObserver callback
  useEffect(() => {
    entriesRef.current = entries;
  }, [entries]);

  const loadStorageSummary = useCallback(async () => {
    const result = await commands.getTrainingStorageSummary();
    if (result.status === "ok") setStorageSummary(result.data);
  }, []);

  const loadPage = useCallback(
    async (cursor?: number) => {
      const isFirstPage = cursor === undefined;
      if (!isFirstPage && loadingRef.current) return;
      loadingRef.current = true;

      if (isFirstPage) setLoading(true);

      try {
        const result = await commands.getHistoryEntries(
          cursor ?? null,
          PAGE_SIZE,
          filter,
        );
        if (result.status === "ok") {
          const { entries: newEntries, has_more } = result.data;
          setEntries((prev) =>
            isFirstPage ? newEntries : [...prev, ...newEntries],
          );
          setHasMore(has_more);
        }
      } catch (error) {
        console.error("Failed to load history entries:", error);
      } finally {
        setLoading(false);
        loadingRef.current = false;
      }
    },
    [filter],
  );

  // Initial load
  useEffect(() => {
    loadPage();
    void loadStorageSummary();
  }, [loadPage, loadStorageSummary]);

  useEffect(() => {
    if (correctionEntryId === null) return;
    let cancelled = false;
    void commands
      .getHistoryEntry(correctionEntryId)
      .then((result) => {
        if (cancelled) return;
        if (
          result.status === "ok" &&
          result.data.training_candidate &&
          result.data.review_status !== "not_requested"
        ) {
          setCorrectionEntry(result.data);
        } else {
          toast.error(t("settings.history.correctionUnavailable"));
          onCorrectionHandled();
        }
      })
      .catch(() => {
        if (cancelled) return;
        toast.error(t("settings.history.correctionUnavailable"));
        onCorrectionHandled();
      });
    return () => {
      cancelled = true;
    };
  }, [correctionEntryId, onCorrectionHandled, t]);

  // Infinite scroll via IntersectionObserver
  useEffect(() => {
    if (loading) return;

    const sentinel = sentinelRef.current;
    if (!sentinel || !hasMore) return;

    const observer = new IntersectionObserver(
      (observerEntries) => {
        const first = observerEntries[0];
        if (first.isIntersecting) {
          const lastEntry = entriesRef.current[entriesRef.current.length - 1];
          if (lastEntry) {
            loadPage(lastEntry.id);
          }
        }
      },
      { threshold: 0 },
    );

    observer.observe(sentinel);
    return () => observer.disconnect();
  }, [loading, hasMore, loadPage]);

  // Listen for new entries added from the transcription pipeline
  useEffect(() => {
    const unlisten = events.historyUpdatePayload.listen((event) => {
      const payload: HistoryUpdatePayload = event.payload;
      const matchesFilter = (entry: HistoryEntry) =>
        filter === "all" ||
        (filter === "pending" &&
          entry.training_candidate &&
          entry.review_status === "pending") ||
        (filter === "reviewed" &&
          entry.training_candidate &&
          ["corrected", "explicitly_correct"].includes(entry.review_status));
      if (payload.action === "added") {
        if (matchesFilter(payload.entry)) {
          setEntries((prev) => [payload.entry, ...prev]);
        }
        void loadStorageSummary();
      } else if (payload.action === "updated") {
        setEntries((prev) =>
          matchesFilter(payload.entry)
            ? prev.map((entry) =>
                entry.id === payload.entry.id ? payload.entry : entry,
              )
            : prev.filter((entry) => entry.id !== payload.entry.id),
        );
        void loadStorageSummary();
      }
      // "deleted" and "toggled" are handled by optimistic updates only,
      // so we intentionally ignore them here to avoid double-mutation.
    });

    return () => {
      unlisten.then((fn) => fn());
    };
  }, [filter, loadStorageSummary]);

  const toggleSaved = async (id: number) => {
    // Optimistic update
    setEntries((prev) =>
      prev.map((e) => (e.id === id ? { ...e, saved: !e.saved } : e)),
    );
    try {
      const result = await commands.toggleHistoryEntrySaved(id);
      if (result.status !== "ok") {
        // Revert on failure
        setEntries((prev) =>
          prev.map((e) => (e.id === id ? { ...e, saved: !e.saved } : e)),
        );
      }
    } catch (error) {
      console.error("Failed to toggle saved status:", error);
      // Revert on failure
      setEntries((prev) =>
        prev.map((e) => (e.id === id ? { ...e, saved: !e.saved } : e)),
      );
    }
  };

  const copyToClipboard = async (text: string) => {
    try {
      await navigator.clipboard.writeText(text);
    } catch (error) {
      console.error("Failed to copy to clipboard:", error);
    }
  };

  const getAudioUrl = useCallback(
    async (fileName: string) => {
      try {
        const result = await commands.getAudioFilePath(fileName);
        if (result.status === "ok") {
          if (osType === "linux") {
            const fileData = await readFile(result.data);
            const blob = new Blob([fileData], { type: "audio/wav" });
            return URL.createObjectURL(blob);
          }
          return convertFileSrc(result.data, "asset");
        }
        return null;
      } catch (error) {
        console.error("Failed to get audio file path:", error);
        return null;
      }
    },
    [osType],
  );

  const deleteAudioEntry = async (id: number) => {
    // Optimistically remove
    setEntries((prev) => prev.filter((e) => e.id !== id));
    try {
      const result = await commands.deleteHistoryEntry(id);
      if (result.status !== "ok") {
        // Reload on failure
        loadPage();
      }
    } catch (error) {
      console.error("Failed to delete entry:", error);
      loadPage();
    }
  };

  const retryHistoryEntry = async (id: number) => {
    const result = await commands.retryHistoryEntryTranscription(id);
    if (result.status !== "ok") {
      throw new Error(String(result.error));
    }
  };

  const exportDataset = async () => {
    setExporting(true);
    try {
      const result = await commands.exportTrainingDataset(includeTimeout);
      if (result.status !== "ok") throw new Error(String(result.error));
      toast.success(
        t("settings.history.exportSuccess", {
          count: result.data.exported_count,
          path: result.data.output_path,
        }),
      );
    } catch {
      toast.error(t("settings.history.exportError"));
    } finally {
      setExporting(false);
    }
  };

  const requestReview = async (entry: HistoryEntry) => {
    try {
      if (entry.review_status === "pending") {
        const result = await commands.requestTrainingCorrection(entry.id);
        if (result.status !== "ok") throw new Error(String(result.error));
        return;
      }

      const result = await commands.getHistoryEntry(entry.id);
      if (
        result.status !== "ok" ||
        !result.data.training_candidate ||
        result.data.review_status === "not_requested"
      ) {
        throw new Error("Training candidate is unavailable");
      }
      setCorrectionEntry(result.data);
    } catch {
      toast.error(t("settings.history.correctionUnavailable"));
    }
  };

  const openRecordingsFolder = async () => {
    try {
      const result = await commands.openRecordingsFolder();
      if (result.status !== "ok") {
        throw new Error(String(result.error));
      }
    } catch (error) {
      console.error("Failed to open recordings folder:", error);
    }
  };

  let content: React.ReactNode;

  if (loading) {
    content = (
      <div className="px-4 py-3 text-center text-text/60">
        {t("settings.history.loading")}
      </div>
    );
  } else if (entries.length === 0) {
    content = (
      <div className="px-4 py-3 text-center text-text/60">
        {t("settings.history.empty")}
      </div>
    );
  } else {
    content = (
      <>
        <AudioPlayerGroup>
          <div className="divide-y divide-mid-gray/20">
            {entries.map((entry) => (
              <HistoryEntryComponent
                key={entry.id}
                entry={entry}
                onToggleSaved={() => toggleSaved(entry.id)}
                onCopyText={() => copyToClipboard(entry.transcription_text)}
                getAudioUrl={getAudioUrl}
                deleteAudio={deleteAudioEntry}
                retryTranscription={retryHistoryEntry}
                onReview={() => void requestReview(entry)}
              />
            ))}
          </div>
        </AudioPlayerGroup>
        {/* Sentinel for infinite scroll */}
        <div ref={sentinelRef} className="h-1" />
      </>
    );
  }

  return (
    <div className="max-w-3xl w-full mx-auto space-y-6">
      <div className="space-y-2">
        <div className="px-4 flex items-center justify-between">
          <div>
            <h2 className="text-xs font-medium text-mid-gray uppercase tracking-wide">
              {t("settings.history.title")}
            </h2>
          </div>
          <OpenRecordingsButton
            onClick={openRecordingsFolder}
            label={t("settings.history.openFolder")}
          />
        </div>
        <div className="px-4 py-3 flex flex-wrap items-center gap-3">
          <label className="text-xs flex items-center gap-2">
            <input
              type="checkbox"
              checked={includeTimeout}
              onChange={(event) => setIncludeTimeout(event.target.checked)}
            />
            {t("settings.history.includeTimeout")}
          </label>
          <Button
            size="sm"
            onClick={() => void exportDataset()}
            disabled={exporting}
          >
            <Download className="w-4 h-4" />
            {t("settings.history.export")}
          </Button>
        </div>
        <div className="px-4 py-3 flex flex-wrap items-center justify-between gap-3 border border-mid-gray/20 rounded-t-lg bg-background">
          <div className="flex gap-2">
            {(["all", "pending", "reviewed"] as HistoryFilter[]).map(
              (value) => (
                <Button
                  key={value}
                  size="sm"
                  variant={filter === value ? "primary" : "secondary"}
                  onClick={() => setFilter(value)}
                >
                  {t(`settings.history.filter.${value}`)}
                </Button>
              ),
            )}
          </div>
          {storageSummary && (
            <div className="flex flex-wrap gap-x-2 text-xs text-text/60">
              <span>
                {t("settings.history.trainingStatusSummary", {
                  reviewed: storageSummary.reviewed_count,
                  assumedCorrect: storageSummary.timeout_assumed_correct_count,
                  corrected: storageSummary.corrected_count,
                  excluded: storageSummary.excluded_count,
                  pending: storageSummary.pending_count,
                })}
              </span>
              <span>
                {t("settings.history.trainingSummary", {
                  count: storageSummary.candidate_count,
                  duration:
                    storageSummary.valid_audio_duration_seconds.toFixed(1),
                  bytes: storageSummary.valid_audio_bytes,
                  unavailable: storageSummary.unavailable_audio_count,
                })}
              </span>
            </div>
          )}
        </div>
        <div className="bg-background border-x border-b border-mid-gray/20 rounded-b-lg overflow-visible">
          {content}
        </div>
      </div>
      <CorrectionDialog
        entry={correctionEntry}
        getAudioUrl={getAudioUrl}
        onClose={() => {
          setCorrectionEntry(null);
          onCorrectionHandled();
        }}
      />
    </div>
  );
};

interface HistoryEntryProps {
  entry: HistoryEntry;
  onToggleSaved: () => void;
  onCopyText: () => void;
  getAudioUrl: (fileName: string) => Promise<string | null>;
  deleteAudio: (id: number) => Promise<void>;
  retryTranscription: (id: number) => Promise<void>;
  onReview: () => void;
}

const HistoryEntryComponent: React.FC<HistoryEntryProps> = ({
  entry,
  onToggleSaved,
  onCopyText,
  getAudioUrl,
  deleteAudio,
  retryTranscription,
  onReview,
}) => {
  const { t, i18n } = useTranslation();
  const [showCopied, setShowCopied] = useState(false);
  const [retrying, setRetrying] = useState(false);

  const hasTranscription = entry.transcription_text.trim().length > 0;

  const handleLoadAudio = useCallback(
    () => getAudioUrl(entry.file_name),
    [getAudioUrl, entry.file_name],
  );

  const handleCopyText = () => {
    if (!hasTranscription) {
      return;
    }

    onCopyText();
    setShowCopied(true);
    setTimeout(() => setShowCopied(false), 2000);
  };

  const handleDeleteEntry = async () => {
    try {
      await deleteAudio(entry.id);
    } catch (error) {
      console.error("Failed to delete entry:", error);
      toast.error(t("settings.history.deleteError"));
    }
  };

  const handleRetranscribe = async () => {
    try {
      setRetrying(true);
      await retryTranscription(entry.id);
    } catch (error) {
      console.error("Failed to re-transcribe:", error);
      toast.error(t("settings.history.retranscribeError"));
    } finally {
      setRetrying(false);
    }
  };

  const formattedDate = formatDateTime(String(entry.timestamp), i18n.language);

  return (
    <div className="px-4 py-2 pb-5 flex flex-col gap-3">
      <div className="flex justify-between items-center">
        <div className="flex items-center gap-2">
          <p className="text-sm font-medium">{formattedDate}</p>
          {entry.training_candidate && (
            <span className="rounded bg-mid-gray/15 px-1.5 py-0.5 text-xs text-text/70">
              {t(`settings.history.status.${entry.review_status}`)}
            </span>
          )}
        </div>
        <div className="flex items-center">
          <IconButton
            onClick={handleCopyText}
            disabled={!hasTranscription || retrying}
            title={t("settings.history.copyToClipboard")}
          >
            {showCopied ? (
              <Check width={16} height={16} />
            ) : (
              <Copy width={16} height={16} />
            )}
          </IconButton>
          <IconButton
            onClick={onToggleSaved}
            disabled={retrying}
            active={entry.saved}
            title={
              entry.saved
                ? t("settings.history.unsave")
                : t("settings.history.save")
            }
          >
            <Star
              width={16}
              height={16}
              fill={entry.saved ? "currentColor" : "none"}
            />
          </IconButton>
          {entry.training_candidate &&
            entry.review_status !== "not_requested" && (
              <IconButton
                onClick={onReview}
                title={t("settings.history.review")}
              >
                <Pencil width={16} height={16} />
              </IconButton>
            )}
          <IconButton
            onClick={handleRetranscribe}
            disabled={retrying || entry.training_candidate}
            title={t("settings.history.retranscribe")}
          >
            <RotateCcw
              width={16}
              height={16}
              style={
                retrying
                  ? { animation: "spin 1s linear infinite reverse" }
                  : undefined
              }
            />
          </IconButton>
          <IconButton
            onClick={handleDeleteEntry}
            disabled={retrying}
            title={t("settings.history.delete")}
          >
            <Trash2 width={16} height={16} />
          </IconButton>
        </div>
      </div>

      <p
        className={`italic text-sm pb-2 ${
          retrying
            ? ""
            : hasTranscription
              ? "text-text/90 select-text cursor-text whitespace-pre-wrap break-words"
              : "text-text/40"
        }`}
        style={
          retrying
            ? { animation: "transcribe-pulse 3s ease-in-out infinite" }
            : undefined
        }
      >
        {retrying && (
          <style>{`
            @keyframes transcribe-pulse {
              0%, 100% { color: color-mix(in srgb, var(--color-text) 40%, transparent); }
              50% { color: color-mix(in srgb, var(--color-text) 90%, transparent); }
            }
          `}</style>
        )}
        {retrying
          ? t("settings.history.transcribing")
          : hasTranscription
            ? entry.transcription_text
            : t("settings.history.transcriptionFailed")}
      </p>

      <AudioPlayer onLoadRequest={handleLoadAudio} className="w-full" />
    </div>
  );
};

const CorrectionDialog: React.FC<{
  entry: HistoryEntry | null;
  getAudioUrl: (fileName: string) => Promise<string | null>;
  onClose: () => void;
}> = ({ entry, getAudioUrl, onClose }) => {
  const { t } = useTranslation();
  const [text, setText] = useState("");
  const [saving, setSaving] = useState(false);
  const inputRef = useRef<HTMLTextAreaElement>(null);

  useEffect(
    () => setText(entry?.corrected_verbatim ?? entry?.transcription_text ?? ""),
    [entry],
  );
  if (!entry) return null;

  const persist = async (status: TrainingReviewStatus) => {
    if (!entry.training_candidate || entry.review_status === "not_requested") {
      toast.error(t("settings.history.correctionUnavailable"));
      return;
    }
    if (status === "corrected" && !text.trim()) {
      toast.error(t("settings.history.correctionRequired"));
      return;
    }

    setSaving(true);
    try {
      const result = await commands.updateTrainingCandidateReview(
        entry.id,
        entry.review_status,
        status,
        status === "corrected" ? text : null,
      );
      const persisted =
        result.status === "ok" &&
        result.data.training_candidate &&
        result.data.transcription_text === entry.transcription_text &&
        result.data.review_status === status &&
        (status === "corrected"
          ? result.data.corrected_verbatim === text
          : result.data.corrected_verbatim === null);
      if (!persisted) {
        throw new Error("Training review was not persisted");
      }
      onClose();
    } catch (error) {
      console.error("Failed to persist training review:", error);
      toast.error(t("settings.history.correctionSaveError"));
    } finally {
      setSaving(false);
    }
  };

  return (
    <Dialog
      open
      title={t("settings.history.correctionTitle")}
      description={t("settings.history.correctionDescription")}
      closeLabel={t("settings.history.cancel")}
      onOpenChange={(open) => !open && onClose()}
      initialFocusRef={inputRef}
      footer={
        <div className="flex flex-wrap justify-end gap-2">
          <Button variant="secondary" onClick={onClose} disabled={saving}>
            {t("settings.history.cancel")}
          </Button>
          <Button
            variant="secondary"
            onClick={() => void persist("excluded")}
            disabled={saving}
          >
            {t("settings.history.exclude")}
          </Button>
          <Button
            variant="secondary"
            onClick={() => void persist("timeout_assumed_correct")}
            disabled={saving}
          >
            {t("settings.history.assumeCorrect")}
          </Button>
          <Button
            variant="secondary"
            onClick={() => void persist("explicitly_correct")}
            disabled={saving}
          >
            {t("settings.history.confirmCorrect")}
          </Button>
          <Button onClick={() => void persist("corrected")} disabled={saving}>
            {t("settings.history.saveCorrection")}
          </Button>
        </div>
      }
    >
      <div className="space-y-4">
        <div>
          <p className="text-xs font-medium text-mid-gray uppercase tracking-wide">
            {t("settings.history.modelOutput")}
          </p>
          <p className="mt-1 rounded-md bg-mid-gray/10 p-3 text-sm whitespace-pre-wrap break-words select-text">
            {entry.transcription_text}
          </p>
        </div>
        {entry.post_processed_text !== null && (
          <div>
            <p className="text-xs font-medium text-mid-gray uppercase tracking-wide">
              {t("settings.history.postProcessedOutput")}
            </p>
            <p className="mt-1 rounded-md bg-mid-gray/10 p-3 text-sm whitespace-pre-wrap break-words select-text">
              {entry.post_processed_text}
            </p>
          </div>
        )}
        {entry.expected_text !== null && (
          <div>
            <p className="text-xs font-medium text-mid-gray uppercase tracking-wide">
              {t("settings.history.expectedText")}
            </p>
            <p className="mt-1 rounded-md bg-mid-gray/10 p-3 text-sm whitespace-pre-wrap break-words select-text">
              {entry.expected_text}
            </p>
          </div>
        )}
        <label
          className="block text-sm font-medium"
          htmlFor="training-correction"
        >
          {t("settings.history.correctionLabel")}
        </label>
        <textarea
          ref={inputRef}
          id="training-correction"
          className="w-full min-h-28 rounded-md border border-mid-gray/30 bg-background p-3 text-sm"
          value={text}
          disabled={saving}
          onChange={(event) => setText(event.target.value)}
        />
        <AudioPlayer
          onLoadRequest={() => getAudioUrl(entry.file_name)}
          className="w-full"
        />
      </div>
    </Dialog>
  );
};
