use crate::actions::process_transcription_output;
use crate::managers::{
    history::{
        CorrectionRequestPayload, HistoryEntry, HistoryFilter, HistoryManager, PaginatedHistory,
        TrainingExportSummary, TrainingReviewStatus, TrainingStorageSummary,
    },
    transcription::TranscriptionManager,
};
use std::sync::Arc;
use tauri::{AppHandle, Manager, State};
use tauri_specta::Event;

#[tauri::command]
#[specta::specta]
pub async fn get_history_entries(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    cursor: Option<i64>,
    limit: Option<usize>,
    filter: HistoryFilter,
) -> Result<PaginatedHistory, String> {
    history_manager
        .get_history_entries(cursor, limit, filter)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn get_training_storage_summary(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
) -> Result<TrainingStorageSummary, String> {
    history_manager
        .training_storage_summary()
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn export_training_dataset(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    include_timeout_assumed_correct: bool,
) -> Result<TrainingExportSummary, String> {
    history_manager
        .export_training_dataset(include_timeout_assumed_correct)
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn get_history_entry(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
) -> Result<HistoryEntry, String> {
    history_manager
        .get_entry_by_id(id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("History entry {} not found", id))
}

#[tauri::command]
#[specta::specta]
pub async fn toggle_history_entry_saved(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
) -> Result<(), String> {
    history_manager
        .toggle_saved_status(id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn get_audio_file_path(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    file_name: String,
) -> Result<String, String> {
    let path = history_manager.get_audio_file_path(&file_name);
    path.to_str()
        .ok_or_else(|| "Invalid file path".to_string())
        .map(|s| s.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn delete_history_entry(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
) -> Result<(), String> {
    history_manager
        .delete_entry(id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn retry_history_entry_transcription(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    transcription_manager: State<'_, Arc<TranscriptionManager>>,
    id: i64,
) -> Result<(), String> {
    let entry = history_manager
        .get_entry_by_id(id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("History entry {} not found", id))?;

    let audio_path = history_manager.get_audio_file_path(&entry.file_name);
    let samples = crate::audio_toolkit::read_wav_samples(&audio_path)
        .map_err(|e| format!("Failed to load audio: {}", e))?;

    if samples.is_empty() {
        return Err("Recording has no audio samples".to_string());
    }

    transcription_manager.initiate_model_load();

    let tm = Arc::clone(&transcription_manager);
    let transcription = tauri::async_runtime::spawn_blocking(move || tm.transcribe(samples))
        .await
        .map_err(|e| format!("Transcription task panicked: {}", e))?
        .map_err(|e| e.to_string())?;

    if transcription.is_empty() {
        return Err("Recording contains no speech".to_string());
    }

    let processed =
        process_transcription_output(&app, &transcription, entry.post_process_requested).await;
    history_manager
        .update_transcription(
            id,
            transcription,
            processed.post_processed_text,
            processed.post_process_prompt,
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Deliberate review intent is the only overlay action allowed to focus Handy.
/// It validates the pending candidate before showing the existing main window.
#[tauri::command]
#[specta::specta]
pub async fn request_training_correction(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
) -> Result<(), String> {
    let entry = history_manager
        .get_entry_by_id(id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("History entry {} not found", id))?;
    if !entry.training_candidate || entry.review_status != TrainingReviewStatus::Pending {
        return Err("Training candidate is no longer pending review".to_string());
    }
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "Main window is unavailable".to_string())?;
    window.show().map_err(|e| e.to_string())?;
    window.unminimize().map_err(|e| e.to_string())?;
    window.set_focus().map_err(|e| e.to_string())?;
    CorrectionRequestPayload {
        history_entry_id: id,
    }
    .emit(&app)
    .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn save_training_correction(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
    corrected_verbatim: String,
) -> Result<HistoryEntry, String> {
    history_manager
        .save_training_correction(id, corrected_verbatim)
        .map_err(|e| e.to_string())
}

/// Atomically update a training candidate's review classification and label.
/// The expected status prevents a stale history editor from overwriting a newer
/// review action. Direct model output is never accepted as an update field.
#[tauri::command]
#[specta::specta]
pub async fn update_training_candidate_review(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
    expected_status: TrainingReviewStatus,
    status: TrainingReviewStatus,
    corrected_verbatim: Option<String>,
) -> Result<HistoryEntry, String> {
    history_manager
        .update_training_candidate_review(id, expected_status, status, corrected_verbatim)
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn explicitly_confirm_training_candidate(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
) -> Result<HistoryEntry, String> {
    history_manager
        .explicitly_confirm_training_candidate(id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn confirm_training_review_and_paste(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
    review_generation: u64,
) -> Result<crate::overlay::TrainingReviewActionOutcome, String> {
    let history_manager = Arc::clone(&history_manager);
    crate::overlay::run_training_review_decision(
        app,
        id,
        review_generation,
        crate::overlay::TrainingReviewDecision::Confirm,
        move || {
            history_manager
                .explicitly_confirm_pending_training_candidate(id)
                .map_err(|error| error.to_string())
        },
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn correct_training_review_and_paste(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
    review_generation: u64,
    corrected_verbatim: String,
) -> Result<crate::overlay::TrainingReviewActionOutcome, String> {
    if corrected_verbatim.trim().is_empty() {
        return Err("Training correction cannot be blank".to_string());
    }
    let history_manager = Arc::clone(&history_manager);
    let value_to_persist = corrected_verbatim.clone();
    crate::overlay::run_training_review_decision(
        app,
        id,
        review_generation,
        crate::overlay::TrainingReviewDecision::Corrected(corrected_verbatim),
        move || {
            history_manager
                .save_training_correction_if_pending(id, value_to_persist)
                .map_err(|error| error.to_string())
        },
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn exclude_training_candidate(
    _app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
) -> Result<HistoryEntry, String> {
    history_manager
        .exclude_training_candidate(id)
        .map_err(|e| e.to_string())
}

/// Persist timeout provenance only if this is still the pending candidate the
/// review card was created for. A stale card receives the current entry without
/// altering its later review status.
#[tauri::command]
#[specta::specta]
pub async fn mark_training_review_timeout(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    id: i64,
    review_generation: u64,
) -> Result<HistoryEntry, String> {
    let history_manager = Arc::clone(&history_manager);
    let (sender, receiver) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let result =
            crate::overlay::authorize_training_review_timeout(id, review_generation, || {
                history_manager
                    .mark_training_review_timeout(id)
                    .map_err(|error| error.to_string())
            });
        let _ = sender.send(result);
    })
    .map_err(|error| format!("Failed to queue training review timeout: {error}"))?;

    receiver
        .await
        .map_err(|_| "Training review timeout operation was cancelled".to_string())?
}

#[tauri::command]
#[specta::specta]
pub async fn update_history_limit(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    limit: usize,
) -> Result<(), String> {
    let mut settings = crate::settings::get_settings(&app);
    settings.history_limit = limit;
    crate::settings::write_settings(&app, settings);

    history_manager
        .cleanup_old_entries()
        .map_err(|e| e.to_string())?;

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn update_recording_retention_period(
    app: AppHandle,
    history_manager: State<'_, Arc<HistoryManager>>,
    period: String,
) -> Result<(), String> {
    use crate::settings::RecordingRetentionPeriod;

    let retention_period = match period.as_str() {
        "never" => RecordingRetentionPeriod::Never,
        "preserve_limit" => RecordingRetentionPeriod::PreserveLimit,
        "days3" => RecordingRetentionPeriod::Days3,
        "weeks2" => RecordingRetentionPeriod::Weeks2,
        "months3" => RecordingRetentionPeriod::Months3,
        _ => return Err(format!("Invalid retention period: {}", period)),
    };

    let mut settings = crate::settings::get_settings(&app);
    settings.recording_retention_period = retention_period;
    crate::settings::write_settings(&app, settings);

    history_manager
        .cleanup_old_entries()
        .map_err(|e| e.to_string())?;

    Ok(())
}
