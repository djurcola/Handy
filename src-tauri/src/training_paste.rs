use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TrainingPasteIdentity {
    pub(crate) history_entry_id: i64,
    pub(crate) review_generation: u64,
}

#[derive(Clone, Eq, PartialEq)]
enum PendingState {
    AwaitingDecision,
    ReadyToPaste { paste_text: String },
    PastedNeedsDismiss,
}

impl PendingState {
    fn label(&self) -> &'static str {
        match self {
            Self::AwaitingDecision => "AwaitingDecision",
            Self::ReadyToPaste { .. } => "ReadyToPaste",
            Self::PastedNeedsDismiss => "PastedNeedsDismiss",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PendingRecord {
    identity: TrainingPasteIdentity,
    immutable_text: String,
    state: PendingState,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ConfirmPlan {
    PersistThenPaste,
    RetryPaste,
    DismissOnly,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum PersistResult {
    Transitioned,
    AlreadyPersisted,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum PasteResult {
    Transitioned,
    AlreadyPasted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureDelivery {
    ImmediatePaste,
    DeferredReview,
    Suppress,
}

pub(crate) fn capture_delivery(
    training_mode_enabled: bool,
    review_established: bool,
    processed_text_empty: bool,
) -> CaptureDelivery {
    if training_mode_enabled {
        if review_established {
            CaptureDelivery::DeferredReview
        } else {
            CaptureDelivery::Suppress
        }
    } else if processed_text_empty {
        CaptureDelivery::Suppress
    } else {
        CaptureDelivery::ImmediatePaste
    }
}

pub(crate) fn should_reject_new_capture(
    training_mode_enabled: bool,
    custom_reading_capture: bool,
    pending_review: bool,
) -> bool {
    training_mode_enabled && !custom_reading_capture && pending_review
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum TrainingPasteError {
    StaleOrMissing,
    AwaitingDecision,
    AlreadyPasted,
}

impl fmt::Display for TrainingPasteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::StaleOrMissing => "training paste identity is stale or missing",
            Self::AwaitingDecision => "training paste is awaiting persisted confirmation",
            Self::AlreadyPasted => "training paste was already completed",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for TrainingPasteError {}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TrainingPasteState {
    pending: Option<PendingRecord>,
}

impl fmt::Debug for TrainingPasteState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pending = self
            .pending
            .as_ref()
            .map(|record| (&record.identity, record.state.label()));
        formatter
            .debug_struct("TrainingPasteState")
            .field("pending_identity_and_state", &pending)
            .finish()
    }
}

impl TrainingPasteState {
    pub(crate) fn new() -> Self {
        Self { pending: None }
    }

    pub(crate) fn replace(&mut self, identity: TrainingPasteIdentity, immutable_text: String) {
        self.pending = Some(PendingRecord {
            identity,
            immutable_text,
            state: PendingState::AwaitingDecision,
        });
    }

    pub(crate) fn confirm_plan(
        &self,
        identity: TrainingPasteIdentity,
    ) -> Result<ConfirmPlan, TrainingPasteError> {
        let record = self.matching_record(identity)?;
        Ok(match &record.state {
            PendingState::AwaitingDecision => ConfirmPlan::PersistThenPaste,
            PendingState::ReadyToPaste { .. } => ConfirmPlan::RetryPaste,
            PendingState::PastedNeedsDismiss => ConfirmPlan::DismissOnly,
        })
    }

    pub(crate) fn mark_confirm_persisted(
        &mut self,
        identity: TrainingPasteIdentity,
    ) -> Result<PersistResult, TrainingPasteError> {
        let record = self.matching_record_mut(identity)?;
        match &record.state {
            PendingState::AwaitingDecision => {
                record.state = PendingState::ReadyToPaste {
                    paste_text: record.immutable_text.clone(),
                };
                Ok(PersistResult::Transitioned)
            }
            PendingState::ReadyToPaste { .. } | PendingState::PastedNeedsDismiss => {
                Ok(PersistResult::AlreadyPersisted)
            }
        }
    }

    pub(crate) fn mark_correction_persisted(
        &mut self,
        identity: TrainingPasteIdentity,
        corrected_text: String,
    ) -> Result<PersistResult, TrainingPasteError> {
        let record = self.matching_record_mut(identity)?;
        match &record.state {
            PendingState::AwaitingDecision => {
                record.state = PendingState::ReadyToPaste {
                    paste_text: corrected_text,
                };
                Ok(PersistResult::Transitioned)
            }
            PendingState::ReadyToPaste { .. } | PendingState::PastedNeedsDismiss => {
                Ok(PersistResult::AlreadyPersisted)
            }
        }
    }

    pub(crate) fn text_for_paste(
        &self,
        identity: TrainingPasteIdentity,
    ) -> Result<&str, TrainingPasteError> {
        let record = self.matching_record(identity)?;
        match &record.state {
            PendingState::AwaitingDecision => Err(TrainingPasteError::AwaitingDecision),
            PendingState::ReadyToPaste { paste_text } => Ok(paste_text.as_str()),
            PendingState::PastedNeedsDismiss => Err(TrainingPasteError::AlreadyPasted),
        }
    }

    pub(crate) fn mark_paste_succeeded(
        &mut self,
        identity: TrainingPasteIdentity,
    ) -> Result<PasteResult, TrainingPasteError> {
        let record = self.matching_record_mut(identity)?;
        match &record.state {
            PendingState::AwaitingDecision => Err(TrainingPasteError::AwaitingDecision),
            PendingState::ReadyToPaste { .. } => {
                record.state = PendingState::PastedNeedsDismiss;
                Ok(PasteResult::Transitioned)
            }
            PendingState::PastedNeedsDismiss => Ok(PasteResult::AlreadyPasted),
        }
    }

    pub(crate) fn mark_paste_failed(
        &mut self,
        identity: TrainingPasteIdentity,
    ) -> Result<(), TrainingPasteError> {
        let record = self.matching_record(identity)?;
        match &record.state {
            PendingState::AwaitingDecision => Err(TrainingPasteError::AwaitingDecision),
            PendingState::ReadyToPaste { .. } => Ok(()),
            PendingState::PastedNeedsDismiss => Err(TrainingPasteError::AlreadyPasted),
        }
    }

    pub(crate) fn mark_dismiss_succeeded(
        &mut self,
        identity: TrainingPasteIdentity,
    ) -> Result<(), TrainingPasteError> {
        let record = self.matching_record(identity)?;
        match &record.state {
            PendingState::PastedNeedsDismiss => {
                self.pending = None;
                Ok(())
            }
            PendingState::AwaitingDecision | PendingState::ReadyToPaste { .. } => {
                Err(TrainingPasteError::AwaitingDecision)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn consume_without_paste(
        &mut self,
        identity: TrainingPasteIdentity,
    ) -> Result<(), TrainingPasteError> {
        self.matching_record(identity)?;
        self.pending = None;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn discard_all(&mut self) {
        self.pending = None;
    }

    fn matching_record(
        &self,
        identity: TrainingPasteIdentity,
    ) -> Result<&PendingRecord, TrainingPasteError> {
        match self.pending.as_ref() {
            Some(record) if record.identity == identity => Ok(record),
            _ => Err(TrainingPasteError::StaleOrMissing),
        }
    }

    fn matching_record_mut(
        &mut self,
        identity: TrainingPasteIdentity,
    ) -> Result<&mut PendingRecord, TrainingPasteError> {
        match self.pending.as_mut() {
            Some(record) if record.identity == identity => Ok(record),
            _ => Err(TrainingPasteError::StaleOrMissing),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(review_generation: u64) -> TrainingPasteIdentity {
        TrainingPasteIdentity {
            history_entry_id: 41,
            review_generation,
        }
    }

    #[test]
    fn first_exact_confirmation_requires_persistence() {
        let mut state = TrainingPasteState::new();
        let id = identity(1);
        state.replace(id, " exact training text\n".to_owned());

        assert_eq!(state.confirm_plan(id), Ok(ConfirmPlan::PersistThenPaste));
        assert_eq!(
            state.text_for_paste(id),
            Err(TrainingPasteError::AwaitingDecision)
        );
        assert!(state.has_pending());
    }

    #[test]
    fn persisted_confirmation_exposes_exact_immutable_text_and_retry_no_longer_requires_persistence(
    ) {
        let mut state = TrainingPasteState::new();
        let id = identity(1);
        let text = "exact\ntraining text — unchanged";
        state.replace(id, text.to_owned());

        assert_eq!(state.confirm_plan(id), Ok(ConfirmPlan::PersistThenPaste));
        assert_eq!(
            state.mark_confirm_persisted(id),
            Ok(PersistResult::Transitioned)
        );
        assert_eq!(state.text_for_paste(id), Ok(text));
        assert_eq!(state.confirm_plan(id), Ok(ConfirmPlan::RetryPaste));
        assert_eq!(
            state.mark_confirm_persisted(id),
            Ok(PersistResult::AlreadyPersisted)
        );
        assert_eq!(state.text_for_paste(id), Ok(text));
    }

    #[test]
    fn failed_paste_retains_retry_text() {
        let mut state = TrainingPasteState::new();
        let id = identity(1);
        let text = "retry this exact text";
        state.replace(id, text.to_owned());
        assert_eq!(
            state.mark_confirm_persisted(id),
            Ok(PersistResult::Transitioned)
        );

        assert_eq!(state.mark_paste_failed(id), Ok(()));
        assert_eq!(state.confirm_plan(id), Ok(ConfirmPlan::RetryPaste));
        assert_eq!(state.text_for_paste(id), Ok(text));
        assert!(state.has_pending());
    }

    #[test]
    fn successful_paste_consumes_and_duplicate_cannot_retrieve_text() {
        let mut state = TrainingPasteState::new();
        let id = identity(1);
        state.replace(id, "paste exactly once".to_owned());
        assert_eq!(
            state.mark_confirm_persisted(id),
            Ok(PersistResult::Transitioned)
        );

        assert_eq!(
            state.mark_paste_succeeded(id),
            Ok(PasteResult::Transitioned)
        );
        assert!(state.has_pending());
        assert_eq!(
            state.text_for_paste(id),
            Err(TrainingPasteError::AlreadyPasted)
        );
        assert_eq!(state.confirm_plan(id), Ok(ConfirmPlan::DismissOnly));
        assert_eq!(
            state.mark_paste_succeeded(id),
            Ok(PasteResult::AlreadyPasted)
        );
        state.mark_dismiss_succeeded(id).unwrap();
        assert!(!state.has_pending());
    }

    #[test]
    fn stale_generation_cannot_plan_retrieve_mark_or_consume() {
        let mut state = TrainingPasteState::new();
        let current = identity(2);
        let stale = identity(1);
        state.replace(current, "current text".to_owned());

        assert_eq!(
            state.confirm_plan(stale),
            Err(TrainingPasteError::StaleOrMissing)
        );
        assert_eq!(
            state.text_for_paste(stale),
            Err(TrainingPasteError::StaleOrMissing)
        );
        assert_eq!(
            state.mark_confirm_persisted(stale),
            Err(TrainingPasteError::StaleOrMissing)
        );
        assert_eq!(
            state.mark_paste_succeeded(stale),
            Err(TrainingPasteError::StaleOrMissing)
        );
        assert_eq!(
            state.mark_paste_failed(stale),
            Err(TrainingPasteError::StaleOrMissing)
        );
        assert_eq!(
            state.consume_without_paste(stale),
            Err(TrainingPasteError::StaleOrMissing)
        );

        assert_eq!(
            state.confirm_plan(current),
            Ok(ConfirmPlan::PersistThenPaste)
        );
        assert!(state.has_pending());
    }

    #[test]
    fn replacement_invalidates_old_identity_and_preserves_new_text() {
        let mut state = TrainingPasteState::new();
        let old = identity(1);
        let new = identity(2);
        state.replace(old, "old text".to_owned());
        state.replace(new, "new exact text".to_owned());

        assert_eq!(
            state.confirm_plan(old),
            Err(TrainingPasteError::StaleOrMissing)
        );
        assert_eq!(state.confirm_plan(new), Ok(ConfirmPlan::PersistThenPaste));
        assert_eq!(
            state.mark_confirm_persisted(new),
            Ok(PersistResult::Transitioned)
        );
        assert_eq!(state.text_for_paste(new), Ok("new exact text"));
    }

    #[test]
    fn exact_no_paste_consumption_removes_pending_without_exposing_text() {
        let mut state = TrainingPasteState::new();
        let id = identity(1);
        state.replace(id, "do not expose or paste this".to_owned());

        assert_eq!(state.consume_without_paste(id), Ok(()));
        assert!(!state.has_pending());
        assert_eq!(
            state.confirm_plan(id),
            Err(TrainingPasteError::StaleOrMissing)
        );
    }

    #[test]
    fn has_pending_transitions_correctly() {
        let mut state = TrainingPasteState::new();
        let first = identity(1);
        let second = identity(2);

        assert!(!state.has_pending());
        state.replace(first, "first".to_owned());
        assert!(state.has_pending());
        state.consume_without_paste(first).unwrap();
        assert!(!state.has_pending());
        state.replace(second, "second".to_owned());
        assert!(state.has_pending());
        state.mark_confirm_persisted(second).unwrap();
        assert!(state.has_pending());
        state.mark_paste_succeeded(second).unwrap();
        assert!(state.has_pending());
        state.mark_dismiss_succeeded(second).unwrap();
        assert!(!state.has_pending());
    }

    #[test]
    fn persisted_correction_exposes_only_exact_corrected_text() {
        let mut state = TrainingPasteState::new();
        let id = identity(1);
        state.replace(id, "immutable original".to_owned());

        assert_eq!(
            state.mark_correction_persisted(id, " exact corrected text\n".to_owned()),
            Ok(PersistResult::Transitioned)
        );

        assert_eq!(state.confirm_plan(id), Ok(ConfirmPlan::RetryPaste));
        assert_eq!(state.text_for_paste(id), Ok(" exact corrected text\n"));
    }

    #[test]
    fn discard_all_removes_pending_without_exposing_text() {
        let mut state = TrainingPasteState::new();
        state.replace(identity(1), "discard this exact text".to_owned());

        state.discard_all();

        assert!(!state.has_pending());
        assert_eq!(
            state.confirm_plan(identity(1)),
            Err(TrainingPasteError::StaleOrMissing)
        );
    }

    #[test]
    fn debug_output_redacts_immutable_text() {
        let mut state = TrainingPasteState::new();
        let secret_text = "distinctive transcription must stay redacted";
        state.replace(identity(7), secret_text.to_owned());

        let debug = format!("{state:?}");

        assert!(!debug.contains(secret_text));
        assert!(debug.contains("history_entry_id"));
        assert!(debug.contains("review_generation"));
    }

    #[test]
    fn capture_delivery_defers_training_review_without_using_processed_text() {
        assert_eq!(
            capture_delivery(true, true, true),
            CaptureDelivery::DeferredReview
        );
        assert_eq!(
            capture_delivery(true, true, false),
            CaptureDelivery::DeferredReview
        );
    }

    #[test]
    fn capture_delivery_suppresses_training_output_when_review_cannot_be_established() {
        assert_eq!(
            capture_delivery(true, false, false),
            CaptureDelivery::Suppress
        );
    }

    #[test]
    fn capture_delivery_preserves_non_training_immediate_paste() {
        assert_eq!(
            capture_delivery(false, false, false),
            CaptureDelivery::ImmediatePaste
        );
        assert_eq!(
            capture_delivery(false, false, true),
            CaptureDelivery::Suppress
        );
    }

    #[test]
    fn pending_review_rejects_only_new_ordinary_training_capture() {
        assert!(should_reject_new_capture(true, false, true));
        assert!(!should_reject_new_capture(false, false, true));
        assert!(!should_reject_new_capture(true, true, true));
        assert!(!should_reject_new_capture(true, false, false));
    }
}
