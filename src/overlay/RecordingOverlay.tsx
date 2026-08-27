import { listen } from "@tauri-apps/api/event";
import { convertFileSrc } from "@tauri-apps/api/core";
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
import {
  clearMatchingReviewRequestSlots,
  createAsyncDisposalGate,
  createBoundedRetryRunner,
  createOverlayOperationGuard,
  settleTrainingReviewTimeout,
  type OverlayOperationToken,
} from "./recordingOverlayLifecycle";
import { markReviewTimeout } from "./trainingReview";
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
  const [reviewActionPending, setReviewActionPending] = useState(false);
  const [reviewEditPending, setReviewEditPending] = useState(false);
  const [reviewPasteRetry, setReviewPasteRetry] = useState(false);

  const smoothedLevelsRef = useRef<number[]>(Array(16).fill(0));
  // Live-text scroll-back: the text region "sticks" to the newest line while the
  // user is at the bottom; if they scroll up to read history, auto-follow pauses
  // until they scroll back down.
  const capRef = useRef<HTMLDivElement>(null);
  const reviewEditorRef = useRef<HTMLTextAreaElement>(null);
  const pinnedRef = useRef(true);
  const reviewTimeoutRequestedRef = useRef<OverlayOperationToken | null>(null);
  const reviewActionRequestedRef = useRef<OverlayOperationToken | null>(null);
  const reviewEditRequestedRef = useRef<OverlayOperationToken | null>(null);
  const reviewEditorActivationRef = useRef<OverlayOperationToken | null>(null);
  const reviewEntryIdRef = useRef<number | null>(null);
  const overlayLifecycleRef = useRef(createOverlayOperationGuard());
  const reviewRestoreRetryRef = useRef(createBoundedRetryRunner());
  const reviewDismissRetryRef = useRef(createBoundedRetryRunner());
  const direction = getLanguageDirection(i18n.language);
  const osType = useOsType();

  const invalidateReviewOperations = useCallback(() => {
    const lifecycle = overlayLifecycleRef.current;
    lifecycle.invalidate();
    reviewRestoreRetryRef.current.invalidate();
    reviewDismissRetryRef.current.invalidate();
    reviewTimeoutRequestedRef.current = null;
    reviewActionRequestedRef.current = null;
    reviewEditRequestedRef.current = null;
    reviewEditorActivationRef.current = null;
    if (!lifecycle.isDisposed()) {
      setReviewActionPending(false);
      setReviewEditPending(false);
    }
  }, []);

  const isCurrentReviewOperation = useCallback(
    (operation: OverlayOperationToken, entryId: number) =>
      overlayLifecycleRef.current.isCurrent(operation, entryId) &&
      reviewEntryIdRef.current === entryId,
    [],
  );

  useEffect(() => {
    if (overlayLifecycleRef.current.isDisposed()) {
      // React StrictMode can replay effects while preserving refs. Start a new
      // lifetime for that replay after the previous effect disposed its guard.
      overlayLifecycleRef.current = createOverlayOperationGuard();
    }
    const listenerSetup = createAsyncDisposalGate();
    const lifecycle = overlayLifecycleRef.current;

    const setupEventListeners = async () => {
      if (listenerSetup.isDisposed()) return () => listenerSetup.dispose();

      const unlistenShow = await listen("show-overlay", async (event) => {
        if (listenerSetup.isDisposed()) return;
        invalidateReviewOperations();
        reviewEntryIdRef.current = null;
        setReview(null);
        setReviewEditing(false);
        setReviewActionError(false);
        setReviewPasteRetry(false);
        const generation = lifecycle.currentGeneration();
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
        if (
          listenerSetup.isDisposed() ||
          !lifecycle.isCurrentGeneration(generation)
        ) {
          return;
        }
        // The Live panel flows downward from a top overlay and upward from a
        // bottom one; read the placement so the layout can flip to match.
        try {
          const settings = await commands.getAppSettings();
          if (
            settings.status === "ok" &&
            !listenerSetup.isDisposed() &&
            lifecycle.isCurrentGeneration(generation)
          ) {
            setPosition(
              settings.data.overlay_position === "top" ? "top" : "bottom",
            );
          }
        } catch {
          // Keep the previous/default placement if settings can't be read.
        }
        // Settings I/O above is asynchronous. Do not let an older recording
        // event overwrite a review card that arrived while it was pending.
        if (
          listenerSetup.isDisposed() ||
          !lifecycle.isCurrentGeneration(generation)
        ) {
          return;
        }
        setState(overlayState);
        if (overlayState === "streaming") {
          setPhase("listening");
          setWorkKind("transcribing");
          setElapsed(0);
          setSession((s) => s + 1); // remount the card fresh for this session
        }
        setIsVisible(true);
      });
      listenerSetup.retain(unlistenShow);
      if (listenerSetup.isDisposed()) return () => listenerSetup.dispose();

      const unlistenHide = await listen("hide-overlay", () => {
        if (listenerSetup.isDisposed()) return;
        invalidateReviewOperations();
        reviewEntryIdRef.current = null;
        setReview(null);
        setReviewEditing(false);
        setReviewActionError(false);
        setReviewPasteRetry(false);
        setIsVisible(false);
        setCaptureReady(false);
      });
      listenerSetup.retain(unlistenHide);
      if (listenerSetup.isDisposed()) return () => listenerSetup.dispose();

      const unlistenReview = await events.trainingReviewPayload.listen(
        (event) => {
          if (listenerSetup.isDisposed()) return;
          const payload: TrainingReviewPayload = event.payload;
          invalidateReviewOperations();
          reviewEntryIdRef.current = payload.history_entry_id;
          setReview(payload);
          setReviewSecondsRemaining(payload.training_review_duration_seconds);
          setReviewPaused(false);
          setReviewEditing(false);
          setReviewEditText(payload.transcription_text);
          setReviewActionError(false);
          setReviewPasteRetry(false);
          setState("review");
          setIsVisible(true);
        },
      );
      listenerSetup.retain(unlistenReview);
      if (listenerSetup.isDisposed()) return () => listenerSetup.dispose();

      const unlistenReady = await listen("recording-ready", () => {
        if (listenerSetup.isDisposed()) return;
        setElapsed(0);
        setCaptureReady(true);
      });
      listenerSetup.retain(unlistenReady);
      if (listenerSetup.isDisposed()) return () => listenerSetup.dispose();

      const unlistenLevel = await listen<number[]>("mic-level", (event) => {
        if (listenerSetup.isDisposed()) return;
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
      listenerSetup.retain(unlistenLevel);
      if (listenerSetup.isDisposed()) return () => listenerSetup.dispose();

      const unlistenStream = await events.streamTextEvent.listen((event) => {
        if (listenerSetup.isDisposed()) return;
        setStreamText(event.payload);
      });
      listenerSetup.retain(unlistenStream);
      if (listenerSetup.isDisposed()) return () => listenerSetup.dispose();

      const unlistenPhase = await events.streamPhaseEvent.listen((event) => {
        if (listenerSetup.isDisposed()) return;
        const payload: StreamPhaseEvent = event.payload;
        setPhase(payload.phase);
        if (payload.kind) setWorkKind(payload.kind);
      });
      listenerSetup.retain(unlistenPhase);

      return () => listenerSetup.dispose();
    };

    void setupEventListeners()
      .then((cleanup) => listenerSetup.adopt(cleanup))
      .catch((error) => {
        listenerSetup.dispose();
        console.error("Failed to set up recording overlay listeners:", error);
      });

    return () => {
      listenerSetup.dispose();
      lifecycle.dispose();
    };
  }, [invalidateReviewOperations]);

  const dismissReview = useCallback(
    async (expectedEntryId?: number): Promise<boolean> => {
      const lifecycle = overlayLifecycleRef.current;
      const entryId = expectedEntryId ?? reviewEntryIdRef.current;
      if (
        lifecycle.isDisposed() ||
        entryId === null ||
        entryId === undefined ||
        reviewEntryIdRef.current !== entryId
      ) {
        return false;
      }

      const operation = lifecycle.begin(entryId);
      if (!operation) return false;
      const activeReview = review;
      if (!activeReview || activeReview.history_entry_id !== entryId) {
        return false;
      }
      const isCurrentDismissal = () =>
        isCurrentReviewOperation(operation, entryId) &&
        reviewEntryIdRef.current === entryId;
      const outcome = await reviewDismissRetryRef.current.run({
        maxAttempts: 2,
        delayMs: 150,
        isCurrent: isCurrentDismissal,
        attempt: async () => {
          const result = await commands.dismissTrainingReview(
            entryId,
            activeReview.review_generation,
          );
          if (result.status === "error") {
            console.error("Failed to dismiss training review:", result.error);
            return false;
          }
          return true;
        },
        onAttemptError: (error) => {
          console.error("Failed to dismiss training review:", error);
        },
        onTerminalFailure: () => {
          const cleared = clearMatchingReviewRequestSlots(
            [
              reviewActionRequestedRef,
              reviewEditRequestedRef,
              reviewTimeoutRequestedRef,
            ],
            operation,
            isCurrentDismissal,
          );
          if (!cleared) return;
          setReviewActionPending(false);
          setReviewEditPending(false);
          setReviewActionError(true);
          setReviewPaused(true);
        },
      });

      if (outcome !== "succeeded" || !isCurrentDismissal()) return false;
      invalidateReviewOperations();
      reviewEntryIdRef.current = null;
      setReviewPaused(true);
      setReviewEditing(false);
      setReviewActionError(false);
      setReview(null);
      setIsVisible(false);
      return true;
    },
    [invalidateReviewOperations, isCurrentReviewOperation, review],
  );

  const enterReviewEdit = useCallback(async () => {
    const lifecycle = overlayLifecycleRef.current;
    if (
      lifecycle.isDisposed() ||
      !review ||
      reviewEntryIdRef.current !== review.history_entry_id ||
      reviewActionRequestedRef.current ||
      reviewEditRequestedRef.current ||
      reviewTimeoutRequestedRef.current
    ) {
      return;
    }

    const entryId = review.history_entry_id;
    const operation = lifecycle.begin(entryId);
    if (!operation) return;
    reviewEditRequestedRef.current = operation;
    reviewEditorActivationRef.current = null;
    setReviewEditPending(true);
    setReviewActionError(false);
    setReviewPaused(true);

    let activated = false;
    try {
      const result = await commands.activateTrainingReviewEditor(
        entryId,
        review.review_generation,
      );
      activated = result.status === "ok";
      if (result.status === "error") {
        console.error(
          "Failed to activate the training review editor:",
          result.error,
        );
      }
    } catch (error) {
      console.error("Failed to activate the training review editor:", error);
    }

    // Rust validates the active review again immediately before native focus.
    // Keep the React generation guard around the asynchronous command so a
    // replacement payload can never render the old editor.
    const stillCurrent =
      isCurrentReviewOperation(operation, entryId) &&
      reviewEditRequestedRef.current === operation &&
      !reviewActionRequestedRef.current &&
      !reviewTimeoutRequestedRef.current;
    if (!activated || !stillCurrent) {
      if (reviewEditRequestedRef.current === operation) {
        reviewEditRequestedRef.current = null;
        reviewEditorActivationRef.current = null;
        if (!lifecycle.isDisposed()) setReviewEditPending(false);
      }
      if (stillCurrent) {
        // Rust restores non-focusability when activation fails.
        setReviewEditing(false);
        setReviewPaused(true);
        setReviewActionError(true);
      }
      return;
    }

    reviewEditRequestedRef.current = null;
    reviewEditorActivationRef.current = operation;
    setReviewEditPending(false);
    setReviewEditText(review.transcription_text);
    setReviewEditing(true);
    setReviewPaused(true);
  }, [isCurrentReviewOperation, review]);

  useEffect(() => {
    if (!reviewEditing) return;
    reviewEditorRef.current?.focus();
  }, [reviewEditing]);

  const saveReviewCorrection = useCallback(async () => {
    const lifecycle = overlayLifecycleRef.current;
    if (
      lifecycle.isDisposed() ||
      !review ||
      reviewEntryIdRef.current !== review.history_entry_id ||
      reviewActionRequestedRef.current ||
      reviewEditRequestedRef.current ||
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
    const operation = lifecycle.begin(entryId);
    if (!operation) return;
    reviewActionRequestedRef.current = operation;
    setReviewActionPending(true);
    setReviewPaused(true);
    setReviewActionError(false);
    try {
      const result = await commands.correctTrainingReviewAndPaste(
        entryId,
        review.review_generation,
        reviewEditText,
      );
      if (
        !isCurrentReviewOperation(operation, entryId) ||
        reviewActionRequestedRef.current !== operation
      ) {
        return;
      }
      if (result.status !== "ok") {
        throw new Error(result.error);
      }
      if (result.data === "retry_required") {
        reviewActionRequestedRef.current = null;
        reviewEditorActivationRef.current = null;
        setReviewActionPending(false);
        setReviewEditing(false);
        setReviewPasteRetry(true);
        setReviewActionError(true);
        setReviewPaused(true);
        return;
      }
      invalidateReviewOperations();
      reviewEntryIdRef.current = null;
      setReviewPaused(true);
      setReviewEditing(false);
      setReviewPasteRetry(false);
      setReviewActionError(false);
      setReview(null);
      setIsVisible(false);
    } catch (error) {
      console.error("Failed to save training correction:", error);
      // Keep the card and its direct provenance visible; never infer success
      // from a command failure or a stale result.
      if (
        isCurrentReviewOperation(operation, entryId) &&
        reviewActionRequestedRef.current === operation
      ) {
        reviewActionRequestedRef.current = null;
        setReviewActionPending(false);
        setReviewActionError(true);
        setReviewPaused(true);
      }
    }
  }, [
    invalidateReviewOperations,
    isCurrentReviewOperation,
    review,
    reviewEditText,
  ]);

  const excludeReview = useCallback(async () => {
    const lifecycle = overlayLifecycleRef.current;
    if (
      lifecycle.isDisposed() ||
      !review ||
      reviewEntryIdRef.current !== review.history_entry_id ||
      reviewActionRequestedRef.current ||
      reviewEditRequestedRef.current ||
      reviewTimeoutRequestedRef.current
    ) {
      return;
    }

    const entryId = review.history_entry_id;
    const operation = lifecycle.begin(entryId);
    if (!operation) return;
    reviewActionRequestedRef.current = operation;
    setReviewActionPending(true);
    setReviewPaused(true);
    setReviewActionError(false);
    try {
      const result = await commands.excludeTrainingCandidate(entryId);
      if (
        !isCurrentReviewOperation(operation, entryId) ||
        reviewActionRequestedRef.current !== operation
      ) {
        return;
      }
      if (
        result.status !== "ok" ||
        result.data.review_status !== "excluded" ||
        result.data.transcription_text !== review.transcription_text
      ) {
        throw new Error("Training exclusion was not persisted");
      }
      await dismissReview(entryId);
    } catch (error) {
      console.error("Failed to exclude training candidate:", error);
      if (
        isCurrentReviewOperation(operation, entryId) &&
        reviewActionRequestedRef.current === operation
      ) {
        reviewActionRequestedRef.current = null;
        setReviewActionPending(false);
        setReviewActionError(true);
        setReviewPaused(true);
      }
    }
  }, [dismissReview, isCurrentReviewOperation, review]);

  const cancelReviewEdit = useCallback(async () => {
    const lifecycle = overlayLifecycleRef.current;
    if (
      lifecycle.isDisposed() ||
      !review ||
      reviewActionRequestedRef.current ||
      reviewTimeoutRequestedRef.current ||
      reviewEditRequestedRef.current ||
      reviewEditorActivationRef.current === null
    ) {
      return;
    }

    const entryId = review.history_entry_id;
    const operation = lifecycle.begin(entryId);
    if (!operation) return;
    reviewEditRequestedRef.current = operation;
    setReviewEditPending(true);
    setReviewActionError(false);
    setReviewPaused(true);

    const isCurrentRestore = () =>
      isCurrentReviewOperation(operation, entryId) &&
      reviewEditRequestedRef.current === operation;
    const outcome = await reviewRestoreRetryRef.current.run({
      maxAttempts: 2,
      delayMs: 150,
      isCurrent: isCurrentRestore,
      attempt: async () => {
        const result = await commands.restoreTrainingReviewDisplay(
          entryId,
          review.review_generation,
        );
        if (result.status === "error") {
          console.error(
            "Failed to restore the training review display:",
            result.error,
          );
          return false;
        }
        return true;
      },
      onAttemptError: (error) => {
        console.error("Failed to restore the training review display:", error);
      },
      onTerminalFailure: () => {
        if (!isCurrentRestore()) return;
        reviewEditRequestedRef.current = null;
        setReviewEditPending(false);
        // Keep the editor open: native restoration did not succeed, so the UI
        // must not claim that it returned to non-focusable display mode.
        setReviewActionError(true);
        setReviewPaused(true);
      },
    });

    if (outcome !== "succeeded" || !isCurrentRestore()) return;
    reviewEditRequestedRef.current = null;
    reviewEditorActivationRef.current = null;
    setReviewEditPending(false);
    setReviewEditText(review.transcription_text);
    setReviewEditing(false);
    setReviewActionError(false);
    setReviewPaused(false);
  }, [isCurrentReviewOperation, review]);
  const confirmReview = useCallback(async () => {
    const lifecycle = overlayLifecycleRef.current;
    if (
      lifecycle.isDisposed() ||
      !review ||
      reviewEntryIdRef.current !== review.history_entry_id ||
      reviewActionRequestedRef.current ||
      reviewEditRequestedRef.current ||
      reviewTimeoutRequestedRef.current
    ) {
      return;
    }

    const entryId = review.history_entry_id;
    const operation = lifecycle.begin(entryId);
    if (!operation) return;
    reviewActionRequestedRef.current = operation;
    setReviewActionPending(true);
    setReviewPaused(true);
    setReviewActionError(false);
    try {
      const result = await commands.confirmTrainingReviewAndPaste(
        entryId,
        review.review_generation,
      );
      if (
        !isCurrentReviewOperation(operation, entryId) ||
        reviewActionRequestedRef.current !== operation
      ) {
        return;
      }
      if (result.status !== "ok") {
        throw new Error(result.error);
      }
      if (result.data === "retry_required") {
        reviewActionRequestedRef.current = null;
        setReviewActionPending(false);
        setReviewPasteRetry(true);
        setReviewActionError(true);
        setReviewPaused(true);
        return;
      }
      invalidateReviewOperations();
      reviewEntryIdRef.current = null;
      setReviewPaused(true);
      setReviewEditing(false);
      setReviewPasteRetry(false);
      setReviewActionError(false);
      setReview(null);
      setIsVisible(false);
    } catch (error) {
      console.error("Failed to confirm training review:", error);
      if (
        isCurrentReviewOperation(operation, entryId) &&
        reviewActionRequestedRef.current === operation
      ) {
        reviewActionRequestedRef.current = null;
        setReviewActionPending(false);
        setReviewActionError(true);
        setReviewPaused(true);
      }
    }
  }, [invalidateReviewOperations, isCurrentReviewOperation, review]);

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
    const lifecycle = overlayLifecycleRef.current;
    if (
      lifecycle.isDisposed() ||
      !review ||
      reviewSecondsRemaining > 0 ||
      reviewPaused ||
      reviewActionRequestedRef.current ||
      reviewEditRequestedRef.current ||
      reviewTimeoutRequestedRef.current
    ) {
      return;
    }
    const entryId = review.history_entry_id;
    const operation = lifecycle.begin(entryId);
    if (!operation) return;
    reviewTimeoutRequestedRef.current = operation;
    setReviewActionPending(true);
    setReviewPaused(true);
    // A persistence failure intentionally leaves the entry pending. The UI
    // never retries or infers a review status locally; native dismissal has its
    // own bounded retry. The helper catches rejection before dismissal so a
    // failed persistence request cannot become an unhandled rejection.
    void settleTrainingReviewTimeout(
      async () => {
        const result = await markReviewTimeout(
          review,
          (timeoutEntryId, generation) =>
            commands.markTrainingReviewTimeout(timeoutEntryId, generation),
        );
        if (result.status === "error") {
          console.error(
            "Failed to persist training review timeout:",
            result.error,
          );
        }
      },
      async () => {
        if (
          isCurrentReviewOperation(operation, entryId) &&
          reviewTimeoutRequestedRef.current === operation
        ) {
          await dismissReview(entryId);
        }
      },
      (error) => {
        console.error("Failed to persist training review timeout:", error);
      },
    ).catch((error) => {
      console.error("Failed to dismiss timed-out training review:", error);
    });
  }, [
    dismissReview,
    isCurrentReviewOperation,
    review,
    reviewSecondsRemaining,
    reviewPaused,
  ]);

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
    const actionInFlight =
      reviewActionPending ||
      reviewActionRequestedRef.current !== null ||
      reviewTimeoutRequestedRef.current !== null;
    const editActivationInFlight =
      reviewEditPending || reviewEditRequestedRef.current !== null;
    const reviewControlsInFlight = actionInFlight || editActivationInFlight;
    const editorActivation = reviewEditorActivationRef.current;
    const reviewEditorOpen =
      reviewEditing &&
      editorActivation !== null &&
      isCurrentReviewOperation(editorActivation, review.history_entry_id);
    return (
      <div dir={direction} className={`ov-stage ${position} review-stage`}>
        <section
          className="review-card"
          onPointerEnter={() => setReviewPaused(true)}
          onPointerLeave={() => {
            if (
              !reviewEditorOpen &&
              !reviewActionRequestedRef.current &&
              !reviewEditRequestedRef.current &&
              !reviewActionError
            ) {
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
          {reviewEditorOpen ? (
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
          {!reviewEditorOpen && reviewActionError && (
            <p className="review-error">
              {reviewPasteRetry
                ? t("overlay.review.pasteRetryRequired")
                : t("overlay.review.actionFailed")}
            </p>
          )}
          <AudioPlayer
            onLoadRequest={getReviewAudioUrl}
            className="review-player"
          />
          <div className="review-actions">
            {reviewEditorOpen ? (
              <>
                <button
                  className="review-adjust"
                  disabled={actionInFlight}
                  onClick={() => void cancelReviewEdit()}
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
            ) : !reviewPasteRetry ? (
              <button
                className="review-adjust"
                disabled={reviewControlsInFlight}
                onClick={() => void enterReviewEdit()}
              >
                {t("overlay.review.edit")}
              </button>
            ) : null}
            {!reviewEditorOpen && (
              <button
                className="review-confirm"
                disabled={reviewControlsInFlight}
                onClick={() => void confirmReview()}
              >
                {reviewPasteRetry
                  ? t("overlay.review.retryPaste")
                  : t("overlay.review.confirmCorrect")}
              </button>
            )}
            {!reviewPasteRetry && (
              <button
                className="review-exclude"
                disabled={reviewControlsInFlight}
                onClick={() => void excludeReview()}
              >
                {t("overlay.review.exclude")}
              </button>
            )}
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
