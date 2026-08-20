use anyhow::{anyhow, Result};
use log::error;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use specta::Type;
use std::sync::Mutex;
use tauri::AppHandle;
use tauri_specta::Event;

use crate::settings::{get_settings, write_settings, AppSettings};

pub const CUSTOM_READING_PROFILE: &str = "custom_reading";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct CustomReadingSessionState {
    pub sentences: Vec<String>,
    pub current_index: usize,
    pub captured_count: usize,
    pub session_active: bool,
}

impl CustomReadingSessionState {
    pub fn new(sentences: Vec<String>) -> Self {
        Self {
            sentences,
            current_index: 0,
            captured_count: 0,
            session_active: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum CustomReadingCaptureOutcome {
    Completed,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum CustomReadingCaptureError {
    AudioPersistence,
    Transcription,
    EmptyTranscription,
    HistoryPersistence,
    SessionState,
    Busy,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type, Event)]
pub struct CustomReadingCaptureEvent {
    pub outcome: CustomReadingCaptureOutcome,
    pub history_entry_id: Option<i64>,
    pub expected_text: String,
    pub transcription_text: Option<String>,
    pub current_index: usize,
    pub captured_count: usize,
    pub total_count: usize,
    pub error: Option<CustomReadingCaptureError>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureReservation {
    pub index: usize,
    pub expected_text: String,
}

#[derive(Default)]
struct RuntimeState {
    in_flight: Option<CaptureReservation>,
}

static RUNTIME: Lazy<Mutex<RuntimeState>> = Lazy::new(|| Mutex::new(RuntimeState::default()));

/// Normalize UTF-8, newline-delimited custom-reading input into one sentence
/// per nonblank line. Only the list marker and its separator are removed; the
/// sentence body is otherwise retained.
pub fn normalize_custom_reading_sentences(input: &str) -> Vec<String> {
    input
        .lines()
        .filter_map(|line| {
            let line = line.trim_start_matches('\u{FEFF}').trim();
            if line.is_empty() {
                return None;
            }
            let sentence = strip_leading_numbering(line);
            (!sentence.is_empty()).then(|| sentence.to_string())
        })
        .collect()
}

fn strip_leading_numbering(line: &str) -> &str {
    let digit_end = line
        .char_indices()
        .take_while(|(_, character)| character.is_ascii_digit())
        .map(|(index, character)| index + character.len_utf8())
        .last();
    let Some(digit_end) = digit_end else {
        return line;
    };

    let rest = &line[digit_end..];
    if matches!(rest.as_bytes().first(), Some(b'.' | b')')) {
        return rest[1..].trim_start();
    }

    let separator = rest.trim_start();
    let Some(marker) = separator.chars().next() else {
        return line;
    };
    if matches!(marker, '-' | '–' | '—') {
        return separator[marker.len_utf8()..].trim_start();
    }

    line
}

pub fn start_session(state: &mut CustomReadingSessionState) -> std::result::Result<(), String> {
    if state.sentences.is_empty() {
        return Err("custom reading list is empty".to_string());
    }
    if state.current_index >= state.sentences.len() {
        state.current_index = 0;
        state.captured_count = 0;
    }
    state.session_active = true;
    Ok(())
}

pub fn skip_sentence(state: &mut CustomReadingSessionState) -> std::result::Result<(), String> {
    if !state.session_active {
        return Err("custom reading session is not active".to_string());
    }
    if state.current_index < state.sentences.len() {
        state.current_index += 1;
    }
    if state.current_index >= state.sentences.len() {
        state.session_active = false;
    }
    Ok(())
}

pub fn stop_session(state: &mut CustomReadingSessionState) -> std::result::Result<(), String> {
    state.session_active = false;
    Ok(())
}

pub fn complete_capture(
    state: &mut CustomReadingSessionState,
    index: usize,
    expected_text: &str,
) -> std::result::Result<(), String> {
    if !state.session_active {
        return Err("custom reading session is not active".to_string());
    }
    if state.current_index != index
        || state.sentences.get(index).map(String::as_str) != Some(expected_text)
    {
        return Err("custom reading sentence changed during capture".to_string());
    }

    state.current_index += 1;
    state.captured_count = state.captured_count.saturating_add(1);
    if state.current_index >= state.sentences.len() {
        state.session_active = false;
    }
    Ok(())
}

fn state_from_settings(settings: &AppSettings) -> CustomReadingSessionState {
    let current_index = settings
        .custom_reading_current_index
        .min(settings.custom_reading_sentences.len());
    CustomReadingSessionState {
        sentences: settings.custom_reading_sentences.clone(),
        current_index,
        captured_count: settings.custom_reading_captured_count,
        session_active: settings.custom_reading_session_active
            && current_index < settings.custom_reading_sentences.len(),
    }
}

fn write_state_to_settings(settings: &mut AppSettings, state: &CustomReadingSessionState) {
    settings.custom_reading_sentences = state.sentences.clone();
    settings.custom_reading_current_index = state.current_index;
    settings.custom_reading_captured_count = state.captured_count;
    settings.custom_reading_session_active = state.session_active;
}

fn lock_runtime() -> Result<std::sync::MutexGuard<'static, RuntimeState>> {
    RUNTIME
        .lock()
        .map_err(|_| anyhow!("custom reading runtime state is poisoned"))
}

pub fn get_state(app: &AppHandle) -> Result<CustomReadingSessionState> {
    let _runtime = lock_runtime()?;
    Ok(state_from_settings(&get_settings(app)))
}

pub fn set_text(app: &AppHandle, input: &str) -> Result<CustomReadingSessionState> {
    let runtime = lock_runtime()?;
    if runtime.in_flight.is_some() {
        return Err(anyhow!("custom reading capture is already in progress"));
    }

    let mut settings = get_settings(app);
    if settings.custom_reading_session_active {
        return Err(anyhow!(
            "stop the custom reading session before changing its list"
        ));
    }
    let state = CustomReadingSessionState::new(normalize_custom_reading_sentences(input));
    write_state_to_settings(&mut settings, &state);
    write_settings(app, settings);
    Ok(state)
}

pub fn start(app: &AppHandle) -> Result<CustomReadingSessionState> {
    let runtime = lock_runtime()?;
    if runtime.in_flight.is_some() {
        return Err(anyhow!("custom reading capture is already in progress"));
    }

    let mut settings = get_settings(app);
    let mut state = state_from_settings(&settings);
    start_session(&mut state).map_err(|error| anyhow!(error))?;
    write_state_to_settings(&mut settings, &state);
    write_settings(app, settings);
    drop(runtime);
    Ok(state)
}

pub fn skip(app: &AppHandle) -> Result<CustomReadingSessionState> {
    let runtime = lock_runtime()?;
    if runtime.in_flight.is_some() {
        return Err(anyhow!("custom reading capture is already in progress"));
    }

    let mut settings = get_settings(app);
    let mut state = state_from_settings(&settings);
    skip_sentence(&mut state).map_err(|error| anyhow!(error))?;
    write_state_to_settings(&mut settings, &state);
    write_settings(app, settings);
    drop(runtime);
    Ok(state)
}

pub fn stop(app: &AppHandle) -> Result<CustomReadingSessionState> {
    let runtime = lock_runtime()?;
    if runtime.in_flight.is_some() {
        return Err(anyhow!("custom reading capture is already in progress"));
    }

    let mut settings = get_settings(app);
    let mut state = state_from_settings(&settings);
    stop_session(&mut state).map_err(|error| anyhow!(error))?;
    write_state_to_settings(&mut settings, &state);
    write_settings(app, settings);
    drop(runtime);
    Ok(state)
}

/// Reserve the current sentence when recording starts. The short-lived
/// reservation prevents two shortcut invocations from completing the same
/// sentence while the model or WAV writer is still working.
pub fn reserve_capture(app: &AppHandle) -> Result<Option<CaptureReservation>> {
    let mut runtime = lock_runtime()?;
    if runtime.in_flight.is_some() {
        return Err(anyhow!("custom reading capture is already in progress"));
    }

    let state = state_from_settings(&get_settings(app));
    if !state.session_active {
        return Ok(None);
    }
    let Some(expected_text) = state.sentences.get(state.current_index).cloned() else {
        return Err(anyhow!("custom reading session has no current sentence"));
    };
    let reservation = CaptureReservation {
        index: state.current_index,
        expected_text,
    };
    runtime.in_flight = Some(reservation.clone());
    Ok(Some(reservation))
}

pub fn current_reservation() -> Option<CaptureReservation> {
    RUNTIME
        .lock()
        .ok()
        .and_then(|runtime| runtime.in_flight.clone())
}

pub fn release_capture(reservation: &CaptureReservation) {
    if let Ok(mut runtime) = RUNTIME.lock() {
        if runtime.in_flight.as_ref() == Some(reservation) {
            runtime.in_flight = None;
        }
    }
}

pub fn complete_reserved_capture(
    app: &AppHandle,
    reservation: &CaptureReservation,
) -> Result<CustomReadingSessionState> {
    let mut runtime = lock_runtime()?;
    if runtime.in_flight.as_ref() != Some(reservation) {
        return Err(anyhow!("custom reading capture reservation is stale"));
    }

    let mut settings = get_settings(app);
    let mut state = state_from_settings(&settings);
    let result = complete_capture(&mut state, reservation.index, &reservation.expected_text);
    if let Err(error) = result {
        runtime.in_flight = None;
        return Err(anyhow!(error));
    }
    write_state_to_settings(&mut settings, &state);
    write_settings(app, settings);
    runtime.in_flight = None;
    Ok(state)
}

pub fn emit_capture_completed(
    app: &AppHandle,
    reservation: &CaptureReservation,
    history_entry_id: i64,
    transcription_text: String,
    state: &CustomReadingSessionState,
) {
    if let Err(error) = (CustomReadingCaptureEvent {
        outcome: CustomReadingCaptureOutcome::Completed,
        history_entry_id: Some(history_entry_id),
        expected_text: reservation.expected_text.clone(),
        transcription_text: Some(transcription_text),
        current_index: state.current_index,
        captured_count: state.captured_count,
        total_count: state.sentences.len(),
        error: None,
    })
    .emit(app)
    {
        error!("Failed to emit custom reading capture event: {}", error);
    }
}

pub fn emit_capture_failed(
    app: &AppHandle,
    reservation: &CaptureReservation,
    error_code: CustomReadingCaptureError,
) {
    let state = get_state(app).unwrap_or_else(|_| CustomReadingSessionState::new(Vec::new()));
    if let Err(error) = (CustomReadingCaptureEvent {
        outcome: CustomReadingCaptureOutcome::Failed,
        history_entry_id: None,
        expected_text: reservation.expected_text.clone(),
        transcription_text: None,
        current_index: state.current_index,
        captured_count: state.captured_count,
        total_count: state.sentences.len(),
        error: Some(error_code),
    })
    .emit(app)
    {
        error!("Failed to emit custom reading failure event: {}", error);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        complete_capture, normalize_custom_reading_sentences, skip_sentence, start_session,
        stop_session, CustomReadingSessionState,
    };

    #[test]
    fn normalize_numbered_sentences_and_ignore_blank_lines() {
        assert_eq!(
            normalize_custom_reading_sentences(
                "\n1. First sentence.\n2) Second sentence.\n3 - Third sentence.\n  Fourth sentence.  \n"
            ),
            vec![
                "First sentence.",
                "Second sentence.",
                "Third sentence.",
                "Fourth sentence.",
            ]
        );
    }

    #[test]
    fn failed_capture_does_not_advance_custom_session() {
        let mut state = CustomReadingSessionState::new(vec!["Expected.".to_string()]);
        start_session(&mut state).expect("start custom session");

        assert!(complete_capture(&mut state, 0, "Different output").is_err());
        assert_eq!(state.current_index, 0);
        assert_eq!(state.captured_count, 0);
        assert!(state.session_active);
    }

    #[test]
    fn custom_session_state_persists_across_start_skip_capture_and_stop() {
        let mut state = CustomReadingSessionState::new(vec![
            "First sentence.".to_string(),
            "Second sentence.".to_string(),
        ]);

        start_session(&mut state).expect("start custom session");
        assert!(state.session_active);
        assert_eq!(state.current_index, 0);
        assert_eq!(state.captured_count, 0);

        skip_sentence(&mut state).expect("skip first sentence");
        assert_eq!(state.current_index, 1);
        assert_eq!(state.captured_count, 0);

        complete_capture(&mut state, 1, "Second sentence.")
            .expect("complete current sentence capture");
        assert_eq!(state.current_index, 2);
        assert_eq!(state.captured_count, 1);
        assert!(!state.session_active);
        assert!(complete_capture(&mut state, 1, "Second sentence.").is_err());
        assert_eq!(state.captured_count, 1);

        let persisted = serde_json::to_string(&state).expect("serialize session state");
        let restored: CustomReadingSessionState =
            serde_json::from_str(&persisted).expect("restore session state");
        assert_eq!(restored, state);

        stop_session(&mut state).expect("stop completed session");
        assert_eq!(state.current_index, 2);
        assert_eq!(state.captured_count, 1);
    }
}
