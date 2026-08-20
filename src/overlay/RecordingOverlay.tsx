import { listen } from "@tauri-apps/api/event";
import { convertFileSrc } from "@tauri-apps/api/core";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { readFile } from "@tauri-apps/plugin-fs";
import React, {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { useTranslation } from "react-i18next";
import "./RecordingOverlay.css";
import { commands, events } from "@/bindings";
import type {
  StreamPhase,
  StreamPhaseEvent,
  StreamTextEvent,
  StreamWorkKind,
  TrainingReviewPayload,
} from "@/bindings";
import i18n, { syncLanguageFromSettings } from "@/i18n";
import { useOsType } from "@/hooks/useOsType";
import { getLanguageDirection } from "@/lib/utils/rtl";
import { AudioPlayer } from "@/components/ui/AudioPlayer";
type OverlayState =
  "recording" | "streaming" | "transcribing" | "processing" | "review";

// Number of reactive bars in the waveform (the simple, smoothed style shared by
// every overlay form). Mic levels arrive as 16 FFT buckets; we take the first N.
const WAVE_BARS = 9;

const RecordingOverlay: React.FC = () => {
  const { t } = useTranslation();
  const [isVisible, setIsVisible] = useState(false);
  const [state, setState] = useState<OverlayState>("recording");
  // `Stream::play()` returning does not mean hardware callbacks are flowing.
  // Stay visually in an arming state until the backend processes the first
  // actual microphone sample chunk.
  const [captureReady, setCaptureReady] = useState(false);
  const [levels, setLevels] = useState<number[]>(Array(WAVE_BARS).fill(0));
  const [streamText, setStreamText] = useState<StreamTextEvent>({
    committed: "",
    tentative: "",
  });
  const [phase, setPhase] = useState<StreamPhase>("listening");
  const [workKind, setWorkKind] = useState<StreamWorkKind>("transcribing");
  const [elapsed, setElapsed] = useState(0);
  // Bumped on each new streaming session so the Live card remounts fresh (replays
  // the pop-in, and never animates in from the previous panel's open size).
  const [session, setSession] = useState(0);
  // Overlay placement (top vs bottom of the screen). The Live panel grows downward
  // from a top overlay (oldest line under the pill) and upward from a bottom one.
  const [position, setPosition] = useState<"top" | "bottom">("bottom");
  // True once live text overflows the cap. A top overlay fades its top edge only
  // while overflowing, so the resting first line stays crisp flush under the pill.
  const [overflowing, setOverflowing] = useState(false);
  const [review, setReview] = useState<TrainingReviewPayload | null>(null);
  const [reviewSecondsRemaining, setReviewSecondsRemaining] = useState(0);
  const [reviewPaused, setReviewPaused] = useState(false);
  const [reviewEditing, setReviewEditing] = useState(false);
  const [reviewEditText, setReviewEditText] = useState("");
  const [reviewActionError, setReviewActionError] = useState(false);

  const smoothedLevelsRef = useRef<number[]>(Array(16).fill(0));
  // Live-text scroll-back: the text region "sticks" to the newest line while the
  // user is at the bottom; if they scroll up to read history, auto-follow pauses
  // until they scroll back down.
  const capRef = useRef<HTMLDivElement>(null);
  const reviewEditorRef = useRef<HTMLTextAreaElement>(null);
  const pinnedRef = useRef(true);
  const reviewTimeoutRequestedRef = useRef(false);
  const reviewActionRequestedRef = useRef(false);
  const reviewEntryIdRef = useRef<number | null>(null);
  const overlayStateGenerationRef = useRef(0);
  const direction = getLanguageDirection(i18n.language);
  const osType = useOsType();

  useEffect(() => {
    const setupEventListeners = async () => {
      const unlistenShow = await listen("show-overlay", async (event) => {
        const generation = ++overlayStateGenerationRef.current;
        const overlayState = event.payload as OverlayState;
        // Reset synchronously before settings I/O. A fast microphone can emit
        // recording-ready while the awaits below are in flight; resetting after
        // them would overwrite that event and leave the overlay stuck arming.
        if (overlayState === "recording" || overlayState === "streaming") {
          setCaptureReady(false);
          smoothedLevelsRef.current = Array(16).fill(0);
          setLevels(Array(WAVE_BARS).fill(0));
          setStreamText({ committed: "", tentative: "" });
        }

        await syncLanguageFromSettings();
        // The Live panel flows downward from a top overlay and upward from a
        // bottom one; read the placement so the layout can flip to match.
        try {
          const settings = await commands.getAppSettings();
          if (settings.status === "ok") {
            setPosition(
              settings.data.overlay_position === "top" ? "top" : "bottom",
            );
          }
        } catch {
          // Keep the previous/default placement if settings can't be read.
        }
        // Settings I/O above is asynchronous. Do not let an older recording
        // event overwrite a review card that arrived while it was pending.
        if (generation !== overlayStateGenerationRef.current) return;
        setState(overlayState);
        if (overlayState === "streaming") {
          setPhase("listening");
          setWorkKind("transcribing");
          setElapsed(0);
          setSession((s) => s + 1); // remount the card fresh for this session
        }
        setIsVisible(true);
      });

      const unlistenHide = await listen("hide-overlay", () => {
        setIsVisible(false);
        setCaptureReady(false);
      });

      const unlistenReview = await events.trainingReviewPayload.listen(
        (event) => {
          const payload: TrainingReviewPayload = event.payload;
          ++overlayStateGenerationRef.current;
          reviewTimeoutRequestedRef.current = false;
          reviewActionRequestedRef.current = false;
          reviewEntryIdRef.current = payload.history_entry_id;
          setReview(payload);
          setReviewSecondsRemaining(payload.training_review_duration_seconds);
          setReviewPaused(false);
          setReviewEditing(false);
          setReviewEditText(payload.transcription_text);
          setReviewActionError(false);
          setState("review");
          setIsVisible(true);
        },
      );

      const unlistenReady = await listen("recording-ready", () => {
        setElapsed(0);
        setCaptureReady(true);
      });

      const unlistenLevel = await listen<number[]>("mic-level", (event) => {
        const newLevels = event.payload as number[];
        // Exponential smoothing across the 16 buckets, then take the first N
        // bars for the shared waveform.
        const smoothed = smoothedLevelsRef.current.map((prev, i) => {
          const target = newLevels[i] || 0;
          return prev * 0.7 + target * 0.3;
        });
        smoothedLevelsRef.current = smoothed;
        setLevels(smoothed.slice(0, WAVE_BARS));
      });

      const unlistenStream = await events.streamTextEvent.listen((event) => {
        setStreamText(event.payload);
      });

      const unlistenPhase = await events.streamPhaseEvent.listen((event) => {
        const payload: StreamPhaseEvent = event.payload;
        setPhase(payload.phase);
        if (payload.kind) setWorkKind(payload.kind);
      });

      return () => {
        unlistenShow();
        unlistenHide();
        unlistenReview();
        unlistenReady();
        unlistenLevel();
        unlistenStream();
        unlistenPhase();
      };
    };

    setupEventListeners();
  }, []);

  const dismissReview = useCallback((expectedEntryId?: number) => {
    if (
      expectedEntryId !== undefined &&
      reviewEntryIdRef.current !== expectedEntryId
    ) {
      return;
    }
    reviewTimeoutRequestedRef.current = true;
    reviewEntryIdRef.current = null;
    setReviewPaused(true);
    setReviewEditing(false);
    setReviewActionError(false);
    setReview(null);
    setIsVisible(false);
    // This is the same non-focusable overlay webview; hiding it locally avoids
    // introducing an activating window or a second backend action.
    void getCurrentWebviewWindow()
      .hide()
      .catch(() => {});
  }, []);

  const enterReviewEdit = useCallback(() => {
    if (
      !review ||
      reviewEntryIdRef.current !== review.history_entry_id ||
      reviewActionRequestedRef.current ||
      reviewTimeoutRequestedRef.current
    ) {
      return;
    }
    setReviewActionError(false);
    setReviewEditText(review.transcription_text);
    setReviewEditing(true);
    setReviewPaused(true);
  }, [review]);

  useEffect(() => {
    if (!reviewEditing) return;
    reviewEditorRef.current?.focus();
  }, [reviewEditing]);

  const saveReviewCorrection = useCallback(async () => {
    if (
      !review ||
      reviewEntryIdRef.current !== review.history_entry_id ||
      reviewActionRequestedRef.current ||
      reviewTimeoutRequestedRef.current
    ) {
      return;
    }
    if (!reviewEditText.trim()) {
      setReviewActionError(true);
      setReviewPaused(true);
      return;
    }

    const entryId = review.history_entry_id;
    reviewActionRequestedRef.current = true;
    setReviewPaused(true);
    setReviewActionError(false);
    try {
      const result = await commands.saveTrainingCorrection(
        entryId,
        reviewEditText,
      );
      if (
        result.status !== "ok" ||
        result.data.review_status !== "corrected" ||
        result.data.corrected_verbatim !== reviewEditText ||
        result.data.transcription_text !== review.transcription_text
      ) {
        throw new Error("Training correction was not persisted");
      }
      dismissReview(entryId);
    } catch (error) {
      console.error("Failed to save training correction:", error);
      // Keep the card and its direct provenance visible; never infer success
      // from a command failure or a stale result.
      if (reviewEntryIdRef.current === entryId) {
        reviewActionRequestedRef.current = false;
        setReviewActionError(true);
        setReviewPaused(true);
      }
    }
  }, [dismissReview, review, reviewEditText]);

  const excludeReview = useCallback(async () => {
    if (
      !review ||
      reviewEntryIdRef.current !== review.history_entry_id ||
      reviewActionRequestedRef.current ||
      reviewTimeoutRequestedRef.current
    ) {
      return;
    }

    const entryId = review.history_entry_id;
    reviewActionRequestedRef.current = true;
    setReviewPaused(true);
    setReviewActionError(false);
    try {
      const result = await commands.excludeTrainingCandidate(entryId);
      if (
        result.status !== "ok" ||
        result.data.review_status !== "excluded" ||
        result.data.transcription_text !== review.transcription_text
      ) {
        throw new Error("Training exclusion was not persisted");
      }
      dismissReview(entryId);
    } catch (error) {
      console.error("Failed to exclude training candidate:", error);
      if (reviewEntryIdRef.current === entryId) {
        reviewActionRequestedRef.current = false;
        setReviewActionError(true);
        setReviewPaused(true);
      }
    }
  }, [dismissReview, review]);

  const cancelReviewEdit = useCallback(() => {
    if (!review) return;
    setReviewEditText(review.transcription_text);
    setReviewEditing(false);
    setReviewActionError(false);
    setReviewPaused(false);
  }, [review]);

  const confirmReview = useCallback(async () => {
    if (
      !review ||
      reviewEntryIdRef.current !== review.history_entry_id ||
      reviewActionRequestedRef.current ||
      reviewTimeoutRequestedRef.current
    ) {
      return;
    }

    const entryId = review.history_entry_id;
    reviewActionRequestedRef.current = true;
    setReviewPaused(true);
    setReviewActionError(false);
    try {
      const result = await commands.explicitlyConfirmTrainingCandidate(entryId);
      if (
        result.status !== "ok" ||
        result.data.review_status !== "explicitly_correct" ||
        result.data.transcription_text !== review.transcription_text
      ) {
        throw new Error("Training confirmation was not persisted");
      }
      dismissReview(entryId);
    } catch (error) {
      console.error("Failed to confirm training review:", error);
      if (reviewEntryIdRef.current === entryId) {
        reviewActionRequestedRef.current = false;
        setReviewActionError(true);
        setReviewPaused(true);
      }
    }
  }, [dismissReview, review]);

  const getReviewAudioUrl = useCallback(async () => {
    if (!review) return null;
    try {
      const result = await commands.getAudioFilePath(review.file_name);
      if (result.status !== "ok") return null;
      if (osType === "linux") {
        const fileData = await readFile(result.data);
        const blob = new Blob([fileData], { type: "audio/wav" });
        return URL.createObjectURL(blob);
      }
      return convertFileSrc(result.data, "asset");
    } catch (error) {
      console.error("Failed to get training review audio:", error);
      return null;
    }
  }, [osType, review]);

  useEffect(() => {
    if (!review || !isVisible || state !== "review" || reviewPaused) return;
    const id = window.setInterval(() => {
      setReviewSecondsRemaining((seconds) => Math.max(0, seconds - 1));
    }, 1000);
    return () => window.clearInterval(id);
  }, [review, isVisible, state, reviewPaused]);

  useEffect(() => {
    if (
      !review ||
      reviewSecondsRemaining > 0 ||
      reviewPaused ||
      reviewActionRequestedRef.current ||
      reviewTimeoutRequestedRef.current
    ) {
      return;
    }
    reviewTimeoutRequestedRef.current = true;
    // A command failure intentionally leaves the entry pending. The UI still
    // closes: it must never retry or infer a status locally.
    void commands
      .markTrainingReviewTimeout(review.history_entry_id)
      .finally(() => dismissReview(review.history_entry_id));
  }, [dismissReview, review, reviewSecondsRemaining, reviewPaused]);

  // Elapsed capture timer starts only once microphone samples are flowing.
  useEffect(() => {
    if (state !== "streaming" || !isVisible || !captureReady) return;
    const id = setInterval(() => setElapsed((e) => e + 1), 1000);
    return () => clearInterval(id);
  }, [state, isVisible, captureReady]);

  // Stick to the bottom as text streams in — but only while pinned, so a user who
  // has scrolled up to read history isn't yanked back down by the next chunk.
  useLayoutEffect(() => {
    const el = capRef.current;
    if (!el) return;
    // Fade the top edge only once text actually overflows the cap.
    setOverflowing(el.scrollHeight > el.clientHeight + 1);
    if (pinnedRef.current) el.scrollTop = el.scrollHeight;
  }, [streamText]);

  // Each fresh streaming session starts pinned to the bottom, fade cleared.
  useEffect(() => {
    pinnedRef.current = true;
    setOverflowing(false);
  }, [session]);

  if (!isVisible) return null;

  // Re-pin when the user is within ~a line of the bottom; unpin otherwise.
  const handleStreamScroll = () => {
    const el = capRef.current;
    if (!el) return;
    pinnedRef.current = el.scrollHeight - el.scrollTop - el.clientHeight <= 16;
  };

  const fmtTime = (s: number) =>
    `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;

  // ---- Shared building blocks (one visual language for every overlay form) ----
  const waveform = (
    <div className={`swave ${captureReady ? "ready" : "arming"}`}>
      {levels.map((v, i) => (
        <i
          key={i}
          style={{
            height: `${Math.max(3, Math.min(18, 3 + Math.pow(v, 0.7) * 15))}px`,
          }}
        />
      ))}
    </div>
  );

  const cancelBtn = (
    <button
      className="sx"
      aria-label="cancel"
      onClick={() => commands.cancelOperation()}
    >
      <svg viewBox="0 0 16 16" aria-hidden="true">
        <path
          d="M4 4 L12 12 M12 4 L4 12"
          stroke="currentColor"
          strokeWidth="1.6"
          strokeLinecap="round"
        />
      </svg>
    </button>
  );

  // dot (left) | waveform (center) | timer + cancel (right) — same structure for
  // pill & panel, so the Live morph is a pure width change.
  const listeningRow = (showTimer: boolean, showCancel: boolean) => (
    <div className="sbase">
      <div className="sbase-l">
        <span className={`sdot ${captureReady ? "ready" : "arming"}`} />
      </div>
      {waveform}
      <div className="sbase-r">
        {showTimer && <span className="stimer">{fmtTime(elapsed)}</span>}
        {showCancel && cancelBtn}
      </div>
    </div>
  );

  // spinner (left) | label (center) | cancel (right) — same 3-zone grid as the
  // listening row, so the label is centered.
  const workingRow = (label: string, showCancel: boolean) => (
    <div className="sbase">
      <div className="sbase-l">
        <span className="sspinner" />
      </div>
      <span className="swork-label">{label}</span>
      <div className="sbase-r">{showCancel && cancelBtn}</div>
    </div>
  );

  // ---- Training review: non-activating, short-lived direct-model provenance ----
  if (state === "review" && review) {
    const actionInFlight = reviewActionRequestedRef.current;
    return (
      <div dir={direction} className={`ov-stage ${position} review-stage`}>
        <section
          className="review-card"
          onPointerEnter={() => setReviewPaused(true)}
          onPointerLeave={() => {
            if (!reviewEditing && !reviewActionRequestedRef.current) {
              setReviewPaused(false);
            }
          }}
          onPointerDown={() => setReviewPaused(true)}
        >
          <div className="review-heading">
            <span>{t("overlay.review.modelOutput")}</span>
            <span className="review-countdown">
              {t("overlay.review.expiresIn", {
                seconds: reviewSecondsRemaining,
              })}
            </span>
          </div>
          {reviewEditing ? (
            <>
              <label
                className="review-edit-label"
                htmlFor="overlay-training-label"
              >
                {t("overlay.review.trainingLabel")}
              </label>
              <textarea
                ref={reviewEditorRef}
                id="overlay-training-label"
                className="review-editor"
                aria-label={t("overlay.review.trainingLabel")}
                value={reviewEditText}
                disabled={actionInFlight}
                onChange={(event) => {
                  setReviewEditText(event.target.value);
                  setReviewActionError(false);
                }}
              />
              {reviewActionError && (
                <p className="review-error">
                  {reviewEditText.trim()
                    ? t("overlay.review.actionFailed")
                    : t("overlay.review.correctionRequired")}
                </p>
              )}
            </>
          ) : (
            <div className="review-text">{review.transcription_text}</div>
          )}
          {!reviewEditing && reviewActionError && (
            <p className="review-error">{t("overlay.review.actionFailed")}</p>
          )}
          <AudioPlayer
            onLoadRequest={getReviewAudioUrl}
            className="review-player"
          />
          <div className="review-actions">
            {reviewEditing ? (
              <>
                <button
                  className="review-adjust"
                  disabled={actionInFlight}
                  onClick={cancelReviewEdit}
                >
                  {t("overlay.review.cancel")}
                </button>
                <button
                  className="review-confirm"
                  disabled={actionInFlight}
                  onClick={() => void saveReviewCorrection()}
                >
                  {t("overlay.review.save")}
                </button>
              </>
            ) : (
              <button
                className="review-adjust"
                disabled={actionInFlight}
                onClick={enterReviewEdit}
              >
                {t("overlay.review.edit")}
              </button>
            )}
            {!reviewEditing && (
              <button
                className="review-confirm"
                disabled={actionInFlight}
                onClick={() => void confirmReview()}
              >
                {t("overlay.review.confirmCorrect")}
              </button>
            )}
            <button
              className="review-exclude"
              disabled={actionInFlight}
              onClick={() => void excludeReview()}
            >
              {t("overlay.review.exclude")}
            </button>
          </div>
        </section>
      </div>
    );
  }

  // ---- Live overlay: a pill that sculpts open into a panel ----
  if (state === "streaming") {
    const hasText =
      streamText.committed.length > 0 || streamText.tentative.length > 0;
    const working = phase === "working";
    // Keep the panel open whenever there's text — even while finalizing — so the
    // transcript stays put under a working spinner instead of collapsing and
    // squishing the text mid-stream. Only fall back to the small working pill
    // when there was no text to preserve.
    const open = hasText;
    const collapsed = working && !hasText;

    return (
      <div dir={direction} className={`ov-stage ${position}`}>
        <div
          key={session}
          className={`scard ${open ? "open" : ""} ${collapsed ? "working" : ""} ${
            isVisible ? "" : "leaving"
          }`}
        >
          <div className="stext">
            <div className="stext-clip">
              <div
                className={`stext-cap ${overflowing ? "overflowing" : ""}`}
                ref={capRef}
                onScroll={handleStreamScroll}
              >
                <p>
                  <span className="committed">
                    {streamText.committed ? streamText.committed + " " : ""}
                  </span>
                  <span className="tentative">{streamText.tentative}</span>
                  {/* Drop the blinking caret once finalizing — it's no longer
                      capturing, and a static spinner conveys the work. */}
                  {!working && <span className="scaret" />}
                </p>
              </div>
            </div>
          </div>
          {working
            ? workingRow(
                workKind === "polishing"
                  ? t("overlay.processing")
                  : t("overlay.transcribing"),
                true,
              )
            : listeningRow(open, true)}
        </div>
      </div>
    );
  }

  // ---- Minimal overlay: exactly one row at a time — waveform (recording), or a
  // spinner + label (transcribing / processing). Never both. The pill animates its
  // width between them; the cancel button is in both rows so it stays put.
  const working = state === "transcribing" || state === "processing";
  const workLabel =
    state === "processing"
      ? t("overlay.processing")
      : t("overlay.transcribing");

  return (
    <div
      dir={direction}
      className={`ov-stage ${position} ov-fade ${isVisible ? "show" : ""}`}
    >
      <div
        className={`scard compact ${working && isVisible ? "cworking" : ""}`}
      >
        {working ? workingRow(workLabel, true) : listeningRow(false, true)}
      </div>
    </div>
  );
};

export default RecordingOverlay;
