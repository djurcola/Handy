use crate::input;
use crate::settings;
use crate::settings::{OverlayPosition, OverlayStyle};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize};

#[cfg(not(target_os = "macos"))]
use log::debug;

#[cfg(not(target_os = "macos"))]
use tauri::WebviewWindowBuilder;

#[cfg(target_os = "macos")]
use tauri::WebviewUrl;

#[cfg(target_os = "macos")]
use tauri_nspanel::{
    tauri_panel, CollectionBehavior, ManagerExt as _, Panel as _, PanelBuilder, PanelLevel,
    StyleMask,
};

#[cfg(target_os = "linux")]
use gtk_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

#[cfg(target_os = "linux")]
use std::env;

#[cfg(target_os = "macos")]
static MACOS_OVERLAY_KEY_ELIGIBLE: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "macos")]
tauri_panel! {
    panel!(RecordingOverlayPanel {
        config: {
            can_become_key_window: MACOS_OVERLAY_KEY_ELIGIBLE.load(Ordering::Acquire),
            is_floating_panel: true
        }
    })
}

#[cfg(any(test, target_os = "macos"))]
trait InitialPanelWindowBuilder: Sized {
    fn visible(self, visible: bool) -> Self;
    fn focused(self, focused: bool) -> Self;
    fn focusable(self, focusable: bool) -> Self;
}

#[cfg(target_os = "macos")]
impl<'a, R: tauri::Runtime, M: tauri::Manager<R>> InitialPanelWindowBuilder
    for tauri::WebviewWindowBuilder<'a, R, M>
{
    fn visible(self, visible: bool) -> Self {
        tauri::WebviewWindowBuilder::visible(self, visible)
    }

    fn focused(self, focused: bool) -> Self {
        tauri::WebviewWindowBuilder::focused(self, focused)
    }

    fn focusable(self, focusable: bool) -> Self {
        tauri::WebviewWindowBuilder::focusable(self, focusable)
    }
}

#[cfg(any(test, target_os = "macos"))]
fn apply_initial_panel_window_intent<B: InitialPanelWindowBuilder>(builder: B) -> B {
    builder.visible(false).focused(false).focusable(false)
}

// Native overlay window sizes (logical points). One window is reused for every
// state and resized in `show_overlay_state`; each size need only be at least as
// large as the card it hosts (the `--ov-*` vars in RecordingOverlay.css). The
// card is CSS-anchored flush to the screen edge, so window height doesn't move
// where the card sits — only OVERLAY_TOP_OFFSET / OVERLAY_BOTTOM_OFFSET do. Keep
// these in sync with the CSS card geometry.
//
// Compact overlay (Minimal / transcribing / processing): the 40h pill animates
// width from 172 (--ov-rest-w) to 216 (--ov-work-w) and expands from center, so
// the window must fit the widest state plus a little slack.
const OVERLAY_WIDTH: f64 = 256.0;
const OVERLAY_HEIGHT: f64 = 46.0;

// Actual is 394x118, just a little extra
const OVERLAY_STREAM_WIDTH: f64 = 400.0;
const OVERLAY_STREAM_HEIGHT: f64 = 120.0;

// Review text is intentionally given a generous fixed surface; the card itself
// scrolls so direct model output is never silently truncated.
const OVERLAY_REVIEW_WIDTH: f64 = 480.0;
const OVERLAY_REVIEW_HEIGHT: f64 = 360.0;

/// The complete provenance the non-activating review card needs. Keep this
/// deliberately narrow: it exposes no processed or corrected text.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct TrainingReviewPayload {
    pub history_entry_id: i64,
    /// Native overlay generation used to reject stale semantic commands.
    pub review_generation: u64,
    pub file_name: String,
    pub transcription_text: String,
    pub training_review_duration_seconds: u64,
}

/// Overlay window size (logical) for a given UI state.
fn overlay_dimensions(state: &str) -> (f64, f64) {
    match state {
        "streaming" => (OVERLAY_STREAM_WIDTH, OVERLAY_STREAM_HEIGHT),
        "review" => (OVERLAY_REVIEW_WIDTH, OVERLAY_REVIEW_HEIGHT),
        _ => (OVERLAY_WIDTH, OVERLAY_HEIGHT),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlayVisibleState {
    Recording,
    Streaming,
    Transcribing,
    Processing,
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayerShellKeyboardIntent {
    None,
    OnDemand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OverlayFocusIntent {
    window_focusable: bool,
    layer_shell_keyboard: LayerShellKeyboardIntent,
}

fn overlay_focus_intent(focusable: bool) -> OverlayFocusIntent {
    OverlayFocusIntent {
        window_focusable: focusable,
        layer_shell_keyboard: if focusable {
            LayerShellKeyboardIntent::OnDemand
        } else {
            LayerShellKeyboardIntent::None
        },
    }
}

#[cfg(any(test, target_os = "linux"))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum LayerShellInitialization {
    Skipped,
    Initialized,
    InitializedConfigurationFailed(String),
}

#[cfg(any(test, target_os = "linux"))]
impl LayerShellInitialization {
    fn owns_layer_surface(&self) -> bool {
        matches!(
            self,
            Self::Initialized | Self::InitializedConfigurationFailed(_)
        )
    }
}

#[cfg(any(test, target_os = "linux"))]
fn initialize_owned_layer_shell(
    initialize: impl FnOnce(),
    mark_active: impl FnOnce(),
    configure: impl FnOnce() -> Result<(), String>,
) -> LayerShellInitialization {
    initialize();
    // Layer-shell initialization is irreversible for this GTK window. Record
    // ownership before any configuration or readback can fail.
    mark_active();
    match configure() {
        Ok(()) => LayerShellInitialization::Initialized,
        Err(error) => LayerShellInitialization::InitializedConfigurationFailed(error),
    }
}

#[cfg(any(test, target_os = "linux"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GtkWindowSemantics {
    LayerShell,
    RegularWindow,
}

#[cfg(any(test, target_os = "linux"))]
fn gtk_window_semantics(layer_shell_active: bool) -> GtkWindowSemantics {
    if layer_shell_active {
        GtkWindowSemantics::LayerShell
    } else {
        GtkWindowSemantics::RegularWindow
    }
}

/// Platform-neutral intent seam used by the direct native adapters. The seam is
/// deliberately behavioral: tests assert the same focus, pointer and geometry
/// values that the production adapters consume before issuing native calls.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectNativePlatform {
    MacOsPanel,
    Gtk,
    Win32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirectPlatformIntent {
    platform: DirectNativePlatform,
    focusable: bool,
    cursor_ignored: bool,
    logical_size: (i32, i32),
}

#[cfg(test)]
impl DirectPlatformIntent {
    fn macos(focusable: bool, cursor_ignored: bool, logical_size: (i32, i32)) -> Self {
        Self {
            platform: DirectNativePlatform::MacOsPanel,
            focusable,
            cursor_ignored,
            logical_size,
        }
    }

    fn gtk(focusable: bool, cursor_ignored: bool, logical_size: (i32, i32)) -> Self {
        Self {
            platform: DirectNativePlatform::Gtk,
            focusable,
            cursor_ignored,
            logical_size,
        }
    }

    fn win32(focusable: bool, cursor_ignored: bool, logical_size: (i32, i32)) -> Self {
        Self {
            platform: DirectNativePlatform::Win32,
            focusable,
            cursor_ignored,
            logical_size,
        }
    }
}

fn direct_platform_intent(
    platform: DirectNativePlatform,
    focusable: bool,
    cursor_ignored: bool,
    state: OverlayVisibleState,
) -> DirectPlatformIntent {
    let (width, height) = overlay_dimensions(state.as_str());
    DirectPlatformIntent {
        platform,
        focusable,
        cursor_ignored,
        logical_size: (width.round() as i32, height.round() as i32),
    }
}

#[cfg(target_os = "macos")]
const DIRECT_NATIVE_PLATFORM: DirectNativePlatform = DirectNativePlatform::MacOsPanel;
#[cfg(target_os = "linux")]
const DIRECT_NATIVE_PLATFORM: DirectNativePlatform = DirectNativePlatform::Gtk;
#[cfg(target_os = "windows")]
const DIRECT_NATIVE_PLATFORM: DirectNativePlatform = DirectNativePlatform::Win32;

#[derive(Clone, Debug, PartialEq, Eq)]
enum FocusReturnToken {
    #[cfg(target_os = "macos")]
    MacOs(Option<isize>),
    #[cfg(target_os = "linux")]
    Linux(Option<gtk::gdk::Window>),
    #[cfg(target_os = "windows")]
    Windows(isize),
    #[cfg(test)]
    Test(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReviewIdentity {
    entry_id: i64,
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlayOwnerMode {
    Hidden,
    Fading,
    Visible(OverlayVisibleState),
    ReviewEdit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OverlayOwnerState {
    generation: u64,
    mode: OverlayOwnerMode,
    active_review: Option<ReviewIdentity>,
    training_paste: crate::training_paste::TrainingPasteState,
    /// Revision of the last successfully linearized native state (including a
    /// completed fail-closed cleanup state).
    applied_revision: u64,
    /// Captured before explicit Edit and retained until an exit transition has
    /// both released native focus and committed its owner state.
    focus_return: Option<FocusReturnToken>,
    /// A failed Edit cannot commit ReviewEdit, but a failed focus-release retry
    /// must still retain its captured target on the main-thread owner.
    cleanup_focus_return: Option<FocusReturnToken>,
}

impl Default for OverlayOwnerState {
    fn default() -> Self {
        Self {
            generation: 0,
            mode: OverlayOwnerMode::Hidden,
            active_review: None,
            training_paste: crate::training_paste::TrainingPasteState::new(),
            applied_revision: 0,
            focus_return: None,
            cleanup_focus_return: None,
        }
    }
}

impl OverlayVisibleState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Streaming => "streaming",
            Self::Transcribing => "transcribing",
            Self::Processing => "processing",
            Self::Review => "review",
        }
    }
}

fn owner_overlay_state(owner: &OverlayOwnerState) -> Option<OverlayVisibleState> {
    match owner.mode {
        OverlayOwnerMode::Visible(state) => Some(state),
        OverlayOwnerMode::ReviewEdit => Some(OverlayVisibleState::Review),
        OverlayOwnerMode::Hidden | OverlayOwnerMode::Fading => None,
    }
}

#[cfg(test)]
fn owner_overlay_dimensions(owner: &OverlayOwnerState) -> Option<(f64, f64)> {
    owner_overlay_state(owner).map(|state| overlay_dimensions(state.as_str()))
}

impl OverlayOwnerState {
    fn next_generation(&self) -> u64 {
        self.generation.saturating_add(1)
    }

    fn commit_visible(
        &mut self,
        state: OverlayVisibleState,
        review_entry_id: Option<i64>,
        generation: u64,
    ) {
        self.training_paste.discard_all();
        TRAINING_REVIEW_PENDING.store(false, Ordering::Release);
        self.generation = generation;
        self.mode = OverlayOwnerMode::Visible(state);
        self.active_review = if state == OverlayVisibleState::Review {
            review_entry_id.map(|entry_id| ReviewIdentity {
                entry_id,
                generation,
            })
        } else {
            None
        };
        self.focus_return = None;
        self.cleanup_focus_return = None;
    }

    fn commit_fading(&mut self, generation: u64) {
        self.training_paste.discard_all();
        TRAINING_REVIEW_PENDING.store(false, Ordering::Release);
        self.generation = generation;
        self.mode = OverlayOwnerMode::Fading;
        self.active_review = None;
        self.focus_return = None;
        self.cleanup_focus_return = None;
    }

    fn commit_terminal_hidden(&mut self, generation: u64) {
        self.training_paste.discard_all();
        TRAINING_REVIEW_PENDING.store(false, Ordering::Release);
        self.generation = generation;
        self.mode = OverlayOwnerMode::Hidden;
        self.active_review = None;
        self.focus_return = None;
        self.cleanup_focus_return = None;
    }

    fn is_current_fading_generation(&self, generation: u64) -> bool {
        self.generation == generation && self.mode == OverlayOwnerMode::Fading
    }

    fn finish_hide(&mut self, generation: u64) {
        if self.is_current_fading_generation(generation) {
            self.mode = OverlayOwnerMode::Hidden;
        }
    }

    fn set_review_edit_mode(
        &mut self,
        identity: ReviewIdentity,
        focus_return: FocusReturnToken,
    ) -> Result<(), String> {
        if !self.is_active_review(identity) {
            return Err("Training review is no longer active".to_string());
        }
        self.mode = OverlayOwnerMode::ReviewEdit;
        self.focus_return = Some(focus_return);
        self.cleanup_focus_return = None;
        Ok(())
    }

    fn set_review_display_mode(&mut self, identity: ReviewIdentity) -> Result<(), String> {
        if !self.is_active_review(identity) {
            return Err("Training review is no longer active".to_string());
        }
        self.mode = OverlayOwnerMode::Visible(OverlayVisibleState::Review);
        self.focus_return = None;
        self.cleanup_focus_return = None;
        Ok(())
    }

    fn focus_return_for_release(&self) -> Option<FocusReturnToken> {
        self.cleanup_focus_return
            .clone()
            .or_else(|| self.focus_return.clone())
    }

    fn is_active_review(&self, identity: ReviewIdentity) -> bool {
        self.active_review == Some(identity)
            && matches!(
                self.mode,
                OverlayOwnerMode::Visible(OverlayVisibleState::Review)
                    | OverlayOwnerMode::ReviewEdit
            )
    }
}

/// The only native surface operations used by the transition executor. The
/// Direct platform adapter below is deliberately thin so ordering and rollback
/// can be tested without constructing a native window.
trait OverlayNativeAdapter {
    fn set_focusable(&mut self, focusable: bool) -> Result<(), String>;
    fn set_ignore_cursor_events(&mut self, ignore: bool) -> Result<(), String>;
    fn prepare_visible(&mut self, state: OverlayVisibleState) -> Result<(), String>;
    fn show(&mut self) -> Result<(), String>;
    fn emit_overlay_state(&mut self, state: OverlayVisibleState) -> Result<(), String>;
    fn emit_review_payload(&mut self, payload: &TrainingReviewPayload) -> Result<(), String>;
    fn emit_fade(&mut self) -> Result<(), String>;
    fn hide(&mut self) -> Result<(), String>;
    fn capture_focus_return(&mut self) -> Result<FocusReturnToken, String>;
    fn release_focus(&mut self, focus_return: Option<&FocusReturnToken>) -> Result<(), String>;
    fn focus(&mut self) -> Result<(), String>;
}

const OPERATION_PENDING: u8 = 0;
const OPERATION_COMMITTED: u8 = 1;
const OPERATION_CANCELLED: u8 = 2;
const OPERATION_FINISHED_ERROR: u8 = 3;

#[derive(Debug, Default)]
struct OverlayOperationState {
    status: AtomicU8,
    revision: AtomicU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CleanupSettlementIntent {
    PreserveRetryableState,
    CommitTerminalHidden { generation: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CancellationSuccessor {
    failed_revision: u64,
    successor_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CleanupRetryGuard {
    failed_revision: u64,
    guard_revision: u64,
    settlement: CleanupSettlementIntent,
}

#[derive(Debug, Default)]
struct OverlayRevisionGate {
    next_revision: u64,
    latest_revision: u64,
    cancellation_successor: Option<CancellationSuccessor>,
    claimed_cleanup_retry: Option<CleanupRetryGuard>,
}

impl OverlayRevisionGate {
    #[cfg(test)]
    fn with_latest(latest_revision: u64) -> Self {
        Self {
            next_revision: latest_revision,
            latest_revision,
            cancellation_successor: None,
            claimed_cleanup_retry: None,
        }
    }

    fn reserve_request(&mut self) -> u64 {
        self.next_revision = self
            .next_revision
            .max(self.latest_revision)
            .saturating_add(1);
        self.latest_revision = self.next_revision;
        self.cancellation_successor = None;
        self.claimed_cleanup_retry = None;
        self.latest_revision
    }

    fn invalidate_operation(
        &mut self,
        operation: &OverlayOperationState,
    ) -> OperationCancellationOutcome {
        match operation.status.load(Ordering::Acquire) {
            OPERATION_COMMITTED => return OperationCancellationOutcome::AlreadyCommitted,
            OPERATION_CANCELLED => return OperationCancellationOutcome::AlreadyCancelled,
            OPERATION_FINISHED_ERROR => return OperationCancellationOutcome::AlreadyFinished,
            OPERATION_PENDING => {}
            _ => return OperationCancellationOutcome::AlreadyCancelled,
        }

        operation
            .status
            .store(OPERATION_CANCELLED, Ordering::Release);
        let revision = operation.revision.load(Ordering::Acquire);
        if revision == 0 || self.latest_revision != revision {
            return OperationCancellationOutcome::CancelledWithoutInvalidation;
        }

        self.next_revision = self
            .next_revision
            .max(self.latest_revision)
            .saturating_add(1);
        self.latest_revision = self.next_revision;
        let successor = CancellationSuccessor {
            failed_revision: revision,
            successor_revision: self.latest_revision,
        };
        self.cancellation_successor = Some(successor);
        self.claimed_cleanup_retry = None;
        OperationCancellationOutcome::Invalidated(successor)
    }

    fn claim_cleanup_retry(
        &mut self,
        failed_revision: u64,
        settlement: CleanupSettlementIntent,
    ) -> Option<CleanupRetryGuard> {
        let guard_revision = if self.latest_revision == failed_revision {
            failed_revision
        } else {
            let successor = self.cancellation_successor?;
            if successor.failed_revision != failed_revision
                || successor.successor_revision != self.latest_revision
            {
                return None;
            }
            successor.successor_revision
        };
        let guard = CleanupRetryGuard {
            failed_revision,
            guard_revision,
            settlement,
        };
        if self.claimed_cleanup_retry.is_some_and(|claimed| {
            claimed.failed_revision == guard.failed_revision
                && claimed.guard_revision == guard.guard_revision
        }) {
            None
        } else {
            self.claimed_cleanup_retry = Some(guard);
            Some(guard)
        }
    }

    fn cleanup_guard_is_current(&self, guard: CleanupRetryGuard) -> bool {
        if self.latest_revision != guard.guard_revision || self.claimed_cleanup_retry != Some(guard)
        {
            return false;
        }
        guard.failed_revision == guard.guard_revision
            || self.cancellation_successor
                == Some(CancellationSuccessor {
                    failed_revision: guard.failed_revision,
                    successor_revision: guard.guard_revision,
                })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OperationCancellationOutcome {
    Invalidated(CancellationSuccessor),
    CancelledWithoutInvalidation,
    AlreadyCommitted,
    AlreadyCancelled,
    AlreadyFinished,
}

fn lock_revision_gate(gate: &Mutex<OverlayRevisionGate>) -> MutexGuard<'_, OverlayRevisionGate> {
    gate.lock().unwrap_or_else(|poisoned| {
        log::error!("Overlay revision gate was poisoned; recovering protected metadata");
        poisoned.into_inner()
    })
}

#[derive(Clone, Copy)]
struct OverlayRequest<'a> {
    gate: &'a Mutex<OverlayRevisionGate>,
    revision: u64,
    operation: Option<&'a OverlayOperationState>,
}

impl<'a> OverlayRequest<'a> {
    fn new(gate: &'a Mutex<OverlayRevisionGate>, revision: u64) -> Self {
        Self {
            gate,
            revision,
            operation: None,
        }
    }

    fn semantic(
        gate: &'a Mutex<OverlayRevisionGate>,
        revision: u64,
        operation: &'a OverlayOperationState,
    ) -> Self {
        Self {
            gate,
            revision,
            operation: Some(operation),
        }
    }

    fn is_current(self) -> bool {
        let gate = lock_revision_gate(self.gate);
        gate.latest_revision == self.revision
            && self.operation.is_none_or(|operation| {
                operation.status.load(Ordering::Acquire) == OPERATION_PENDING
            })
    }

    fn check(self) -> Result<(), OverlayTransitionError> {
        if self.is_current() {
            Ok(())
        } else {
            Err(OverlayTransitionError::new(superseded_request(
                self.revision,
            )))
        }
    }

    fn commit<R>(
        self,
        owner: &mut OverlayOwnerState,
        mutation: impl FnOnce(&mut OverlayOwnerState) -> Result<R, String>,
    ) -> Result<R, OverlayTransitionError> {
        let gate = lock_revision_gate(self.gate);
        if gate.latest_revision != self.revision
            || self.operation.is_some_and(|operation| {
                operation.status.load(Ordering::Acquire) != OPERATION_PENDING
            })
        {
            return Err(OverlayTransitionError::new(superseded_request(
                self.revision,
            )));
        }

        let result = mutation(owner).map_err(OverlayTransitionError::new)?;
        owner.applied_revision = self.revision;
        if let Some(operation) = self.operation {
            operation
                .status
                .store(OPERATION_COMMITTED, Ordering::Release);
        }
        drop(gate);
        Ok(result)
    }

    /// A failed request whose fail-closed cleanup succeeded is itself a
    /// successfully applied native state. Settling that revision keeps a
    /// retryable review from being permanently mistaken for pending work.
    fn settle_failure(
        self,
        owner: &mut OverlayOwnerState,
        cleanup_succeeded: bool,
        cleanup_focus_return: Option<FocusReturnToken>,
        settlement: CleanupSettlementIntent,
    ) {
        // This token describes native focus already acquired by the failed
        // Edit, not stale owner mode. Preserve it even when a real newer
        // request superseded the Edit so that request can release the still-
        // held native focus. Successful owner commits clear this cleanup-only
        // channel; no stale revision or mode is committed here.
        if let Some(focus_return) = cleanup_focus_return {
            owner.cleanup_focus_return = Some(focus_return);
        }

        let gate = lock_revision_gate(self.gate);
        let is_current_revision = gate.latest_revision == self.revision;
        let Some(applied_revision) = (if is_current_revision {
            Some(self.revision)
        } else if let Some(successor) = gate.cancellation_successor {
            (successor.failed_revision == self.revision
                && successor.successor_revision == gate.latest_revision)
                .then_some(successor.successor_revision)
        } else {
            None
        }) else {
            // A real newer request owns the native surface now. In particular,
            // never let an old cleanup token or terminal settlement rewrite its
            // owner identity.
            return;
        };
        if !cleanup_succeeded {
            return;
        }

        if is_current_revision {
            if let CleanupSettlementIntent::CommitTerminalHidden { generation } = settlement {
                owner.commit_terminal_hidden(generation);
            }
        }
        owner.applied_revision = applied_revision;
        if let Some(operation) = self.operation {
            if operation.status.load(Ordering::Acquire) == OPERATION_PENDING {
                operation
                    .status
                    .store(OPERATION_FINISHED_ERROR, Ordering::Release);
            }
        }
    }
}

fn superseded_request(revision: u64) -> String {
    format!("Overlay request {revision} was superseded")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OverlayTransitionError {
    message: String,
    cleanup_failed: bool,
    cleanup_focus_return: Option<FocusReturnToken>,
    cleanup_settlement: CleanupSettlementIntent,
}

impl OverlayTransitionError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cleanup_failed: false,
            cleanup_focus_return: None,
            cleanup_settlement: CleanupSettlementIntent::PreserveRetryableState,
        }
    }

    fn with_cleanup_settlement(
        message: impl Into<String>,
        cleanup_settlement: CleanupSettlementIntent,
    ) -> Self {
        Self {
            message: message.into(),
            cleanup_failed: false,
            cleanup_focus_return: None,
            cleanup_settlement,
        }
    }

    fn with_cleanup_failure(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cleanup_failed: true,
            cleanup_focus_return: None,
            cleanup_settlement: CleanupSettlementIntent::PreserveRetryableState,
        }
    }

    fn with_cleanup_failure_and_settlement(
        message: impl Into<String>,
        cleanup_settlement: CleanupSettlementIntent,
    ) -> Self {
        Self {
            message: message.into(),
            cleanup_failed: true,
            cleanup_focus_return: None,
            cleanup_settlement,
        }
    }

    fn with_cleanup_failure_and_focus(
        message: impl Into<String>,
        focus_return: Option<&FocusReturnToken>,
        cleanup_settlement: CleanupSettlementIntent,
    ) -> Self {
        Self {
            message: message.into(),
            cleanup_failed: true,
            cleanup_focus_return: focus_return.cloned(),
            cleanup_settlement,
        }
    }
}

impl std::fmt::Display for OverlayTransitionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl From<String> for OverlayTransitionError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

fn check_request_revision(request: OverlayRequest<'_>) -> Result<(), OverlayTransitionError> {
    request.check()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SafetyCleanupErrors {
    focusability: Option<String>,
    focus_release: Option<String>,
    cursor_ignore: Option<String>,
    hide: Option<String>,
}

impl SafetyCleanupErrors {
    fn describe(&self) -> String {
        let mut failures = Vec::new();
        if let Some(error) = &self.focusability {
            failures.push(format!("failed to restore non-focusability: {error}"));
        }
        if let Some(error) = &self.focus_release {
            failures.push(format!("failed to release native focus: {error}"));
        }
        if let Some(error) = &self.cursor_ignore {
            failures.push(format!("failed to disable cursor input: {error}"));
        }
        if let Some(error) = &self.hide {
            failures.push(format!("failed to hide overlay: {error}"));
        }
        failures.join("; ")
    }
}

fn safe_hide_after_failure<N: OverlayNativeAdapter>(
    native: &mut N,
    focus_return: Option<&FocusReturnToken>,
) -> Result<(), SafetyCleanupErrors> {
    // Every observable operation is attempted. In particular, a failure to
    // remove keyboard eligibility must not suppress focus release, pointer
    // pass-through, or the final native hide.
    let focusability = native.set_focusable(false).err();
    let focus_release = native.release_focus(focus_return).err();
    let cursor_ignore = native.set_ignore_cursor_events(true).err();
    let hide = native.hide().err();
    let failures = SafetyCleanupErrors {
        focusability,
        focus_release,
        cursor_ignore,
        hide,
    };
    if failures == SafetyCleanupErrors::default() {
        Ok(())
    } else {
        Err(failures)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CleanupRetryOutcome {
    Completed,
    SkippedStale,
}

fn cleanup_guard_is_current(gate: &Mutex<OverlayRevisionGate>, guard: CleanupRetryGuard) -> bool {
    lock_revision_gate(gate).cleanup_guard_is_current(guard)
}

fn execute_revision_guarded_cleanup_retry<N: OverlayNativeAdapter>(
    native: &mut N,
    gate: &Mutex<OverlayRevisionGate>,
    guard: CleanupRetryGuard,
    focus_return: Option<&FocusReturnToken>,
) -> Result<CleanupRetryOutcome, SafetyCleanupErrors> {
    if !cleanup_guard_is_current(gate, guard) {
        return Ok(CleanupRetryOutcome::SkippedStale);
    }

    let focusability = native.set_focusable(false).err();
    let focus_release = native.release_focus(focus_return).err();
    let cursor_ignore = native.set_ignore_cursor_events(true).err();

    // A real request can reserve while any direct native call is in progress.
    // Recheck before hide so this retry cannot conceal its surface.
    if !cleanup_guard_is_current(gate, guard) {
        let failures = SafetyCleanupErrors {
            focusability,
            focus_release,
            cursor_ignore,
            hide: None,
        };
        return if failures == SafetyCleanupErrors::default() {
            Ok(CleanupRetryOutcome::SkippedStale)
        } else {
            Err(failures)
        };
    }

    let hide = native.hide().err();
    let failures = SafetyCleanupErrors {
        focusability,
        focus_release,
        cursor_ignore,
        hide,
    };
    if failures == SafetyCleanupErrors::default() {
        Ok(CleanupRetryOutcome::Completed)
    } else {
        Err(failures)
    }
}

fn failure_with_cleanup<N: OverlayNativeAdapter>(
    native: &mut N,
    focus_return: Option<&FocusReturnToken>,
    reason: String,
    cleanup_settlement: CleanupSettlementIntent,
) -> OverlayTransitionError {
    match safe_hide_after_failure(native, focus_return) {
        Ok(()) => OverlayTransitionError::with_cleanup_settlement(reason, cleanup_settlement),
        Err(cleanup_errors) => OverlayTransitionError::with_cleanup_failure_and_focus(
            format!(
                "{reason}; safety cleanup failed: {}",
                cleanup_errors.describe()
            ),
            focus_return,
            cleanup_settlement,
        ),
    }
}

fn restore_focus_after_failed_edit<N: OverlayNativeAdapter>(
    native: &mut N,
    focus_return: &FocusReturnToken,
    reason: impl ToString,
) -> Result<(), OverlayTransitionError> {
    let reason = reason.to_string();
    let focusability_error = native.set_focusable(false).err();
    let release_error = native.release_focus(Some(focus_return)).err();
    if focusability_error.is_none() && release_error.is_none() {
        return Err(OverlayTransitionError::new(reason));
    }

    let mut rollback_failures = Vec::new();
    if let Some(error) = focusability_error {
        rollback_failures.push(format!("failed to restore non-focusability: {error}"));
    }
    if let Some(error) = release_error {
        rollback_failures.push(format!("failed to release native focus: {error}"));
    }
    Err(failure_with_cleanup(
        native,
        Some(focus_return),
        format!("{reason}; {}", rollback_failures.join("; ")),
        CleanupSettlementIntent::PreserveRetryableState,
    ))
}

fn visible_transition_failure<T, N: OverlayNativeAdapter>(
    native: &mut N,
    focus_return: Option<&FocusReturnToken>,
    reason: impl ToString,
) -> Result<T, OverlayTransitionError> {
    Err(failure_with_cleanup(
        native,
        focus_return,
        reason.to_string(),
        CleanupSettlementIntent::PreserveRetryableState,
    ))
}

fn terminal_transition_failure<T, N: OverlayNativeAdapter>(
    native: &mut N,
    focus_return: Option<&FocusReturnToken>,
    reason: impl ToString,
    generation: u64,
) -> Result<T, OverlayTransitionError> {
    Err(failure_with_cleanup(
        native,
        focus_return,
        reason.to_string(),
        CleanupSettlementIntent::CommitTerminalHidden { generation },
    ))
}

fn settle_transition_error(
    owner: &mut OverlayOwnerState,
    request: OverlayRequest<'_>,
    error: &OverlayTransitionError,
) {
    request.settle_failure(
        owner,
        !error.cleanup_failed,
        error.cleanup_focus_return.clone(),
        error.cleanup_settlement,
    );
}

fn execute_show_transition<N: OverlayNativeAdapter>(
    owner: &mut OverlayOwnerState,
    native: &mut N,
    request: OverlayRequest<'_>,
    state: OverlayVisibleState,
    overlay_style: OverlayStyle,
) -> Result<(), OverlayTransitionError> {
    match overlay_style {
        OverlayStyle::None => execute_disabled_transition(owner, native, request),
        OverlayStyle::Minimal | OverlayStyle::Live => {
            execute_visible_transition(owner, native, request, state, None)
        }
    }
}

fn execute_disabled_transition<N: OverlayNativeAdapter>(
    owner: &mut OverlayOwnerState,
    native: &mut N,
    request: OverlayRequest<'_>,
) -> Result<(), OverlayTransitionError> {
    check_request_revision(request)?;
    let hidden_generation = owner.next_generation();
    let focus_return = owner.focus_return_for_release();

    if let Err(error) = native.set_focusable(false) {
        return terminal_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to disable recording overlay focusability: {error}"),
            hidden_generation,
        );
    }
    if let Err(error) = check_request_revision(request) {
        return terminal_transition_failure(
            native,
            focus_return.as_ref(),
            error,
            hidden_generation,
        );
    }

    if let Err(error) = native.release_focus(focus_return.as_ref()) {
        return terminal_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to release disabled recording overlay focus: {error}"),
            hidden_generation,
        );
    }
    if let Err(error) = check_request_revision(request) {
        return terminal_transition_failure(
            native,
            focus_return.as_ref(),
            error,
            hidden_generation,
        );
    }

    if let Err(error) = native.set_ignore_cursor_events(true) {
        return terminal_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to disable recording overlay cursor input: {error}"),
            hidden_generation,
        );
    }
    if let Err(error) = check_request_revision(request) {
        return terminal_transition_failure(
            native,
            focus_return.as_ref(),
            error,
            hidden_generation,
        );
    }

    if let Err(error) = native.hide() {
        return terminal_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to hide disabled recording overlay: {error}"),
            hidden_generation,
        );
    }

    match request.commit(owner, |owner| {
        owner.commit_terminal_hidden(hidden_generation);
        Ok(())
    }) {
        Ok(()) => Ok(()),
        Err(error) => {
            terminal_transition_failure(native, focus_return.as_ref(), error, hidden_generation)
        }
    }
}

fn execute_visible_transition<N: OverlayNativeAdapter>(
    owner: &mut OverlayOwnerState,
    native: &mut N,
    request: OverlayRequest<'_>,
    state: OverlayVisibleState,
    mut review_payload: Option<&mut TrainingReviewPayload>,
) -> Result<(), OverlayTransitionError> {
    check_request_revision(request)?;
    let generation = owner.next_generation();
    let review_entry_id = review_payload
        .as_ref()
        .map(|payload| payload.history_entry_id);
    let pending_review_paste = review_payload.as_ref().map(|payload| {
        (
            crate::training_paste::TrainingPasteIdentity {
                history_entry_id: payload.history_entry_id,
                review_generation: generation,
            },
            payload.transcription_text.clone(),
        )
    });
    let focus_return = owner.focus_return_for_release();

    if let Err(error) = native.set_focusable(false) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to set recording overlay non-focusability: {error}"),
        );
    }
    if let Err(error) = native.release_focus(focus_return.as_ref()) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to release recording overlay focus: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    if let Err(error) = native.set_ignore_cursor_events(false) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to accept recording overlay cursor input: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    if let Err(error) = native.prepare_visible(state) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to prepare recording overlay: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    if let Err(error) = native.show() {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to show recording overlay: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    if let Err(error) = native.emit_overlay_state(state) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to emit recording overlay state: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    if let Some(payload) = review_payload.as_deref_mut() {
        payload.review_generation = generation;
        if let Err(error) = native.emit_review_payload(payload) {
            return visible_transition_failure(
                native,
                focus_return.as_ref(),
                format!("Failed to emit training review payload: {error}"),
            );
        }
        if let Err(error) = check_request_revision(request) {
            return visible_transition_failure(native, focus_return.as_ref(), error);
        }
    }

    // The final cancellation/latest check and owner mutation share the gate.
    // No native work occurs while that short critical section is held.
    if let Err(error) = request.commit(owner, |owner| {
        owner.commit_visible(state, review_entry_id, generation);
        if let Some((identity, immutable_text)) = pending_review_paste {
            owner.training_paste.replace(identity, immutable_text);
            TRAINING_REVIEW_PENDING.store(true, Ordering::Release);
        }
        Ok(())
    }) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }
    Ok(())
}

fn execute_edit_transition<N: OverlayNativeAdapter>(
    owner: &mut OverlayOwnerState,
    native: &mut N,
    request: OverlayRequest<'_>,
    identity: ReviewIdentity,
) -> Result<(), OverlayTransitionError> {
    check_request_revision(request)?;
    if !owner.is_active_review(identity) {
        return Err(OverlayTransitionError::new(
            "Training review is no longer active",
        ));
    }
    let existing_focus_return = owner.focus_return_for_release();

    if let Err(error) = native.set_ignore_cursor_events(false) {
        return visible_transition_failure(
            native,
            existing_focus_return.as_ref(),
            format!("Failed to accept recording overlay cursor input: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, existing_focus_return.as_ref(), error);
    }

    let focus_return = match native.capture_focus_return() {
        Ok(token) => token,
        Err(error) => {
            return visible_transition_failure(
                native,
                existing_focus_return.as_ref(),
                format!("Failed to capture focus return target: {error}"),
            );
        }
    };

    if let Err(error) = native.set_focusable(true) {
        return restore_focus_after_failed_edit(
            native,
            &focus_return,
            format!("Failed to enable recording overlay focusability: {error}"),
        );
    }

    // This boundary is deliberately between keyboard eligibility and focus.
    if let Err(error) = check_request_revision(request) {
        return restore_focus_after_failed_edit(native, &focus_return, error);
    }
    if !owner.is_active_review(identity) {
        return restore_focus_after_failed_edit(
            native,
            &focus_return,
            "Training review was replaced before focus",
        );
    }

    if let Err(error) = native.focus() {
        return restore_focus_after_failed_edit(
            native,
            &focus_return,
            format!("Failed to focus recording overlay editor: {error}"),
        );
    }

    // Focus can complete just as timeout/replacement wins. Commit and the
    // cancellation/latest predicate are therefore one gate critical section.
    if let Err(error) = request.commit(owner, |owner| {
        owner.set_review_edit_mode(identity, focus_return.clone())
    }) {
        return restore_focus_after_failed_edit(native, &focus_return, error);
    }
    Ok(())
}

fn execute_restore_transition<N: OverlayNativeAdapter>(
    owner: &mut OverlayOwnerState,
    native: &mut N,
    request: OverlayRequest<'_>,
    identity: ReviewIdentity,
) -> Result<(), OverlayTransitionError> {
    check_request_revision(request)?;
    if !owner.is_active_review(identity) {
        return Err(OverlayTransitionError::new(
            "Training review is no longer active",
        ));
    }
    let focus_return = owner.focus_return_for_release();

    if let Err(error) = native.set_focusable(false) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to restore recording overlay non-focusability: {error}"),
        );
    }
    if let Err(error) = native.release_focus(focus_return.as_ref()) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to release recording overlay focus: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    if let Err(error) = native.set_ignore_cursor_events(false) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to restore recording overlay cursor input: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    // A fail-closed attempt may have hidden or resized the native window.
    if let Err(error) = native.prepare_visible(OverlayVisibleState::Review) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to prepare recording overlay review display: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    if let Err(error) = native.show() {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to show recording overlay during display restore: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    if let Err(error) = request.commit(owner, |owner| owner.set_review_display_mode(identity)) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TrainingReviewDecision {
    Confirm,
    Corrected(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TrainingReviewActionOutcome {
    Completed,
    RetryRequired,
}

fn training_review_failure_outcome(
    owner: &OverlayOwnerState,
    identity: ReviewIdentity,
) -> Option<TrainingReviewActionOutcome> {
    let paste_identity = crate::training_paste::TrainingPasteIdentity {
        history_entry_id: identity.entry_id,
        review_generation: identity.generation,
    };
    match owner.training_paste.confirm_plan(paste_identity).ok()? {
        crate::training_paste::ConfirmPlan::DismissOnly => {
            Some(TrainingReviewActionOutcome::RetryRequired)
        }
        crate::training_paste::ConfirmPlan::RetryPaste
            if owner.mode == OverlayOwnerMode::Visible(OverlayVisibleState::Review) =>
        {
            Some(TrainingReviewActionOutcome::RetryRequired)
        }
        crate::training_paste::ConfirmPlan::PersistThenPaste
        | crate::training_paste::ConfirmPlan::RetryPaste => None,
    }
}

fn execute_training_review_decision<N, Persist, Paste>(
    owner: &mut OverlayOwnerState,
    native: &mut N,
    request: OverlayRequest<'_>,
    identity: ReviewIdentity,
    decision: TrainingReviewDecision,
    persist: Persist,
    paste: Paste,
) -> Result<u64, OverlayTransitionError>
where
    N: OverlayNativeAdapter,
    Persist: FnOnce() -> Result<(), String>,
    Paste: FnOnce(String, &N) -> Result<(), String>,
{
    check_request_revision(request)?;
    if !owner.is_active_review(identity) {
        return Err(OverlayTransitionError::new(
            "Training review is no longer active",
        ));
    }
    let paste_identity = crate::training_paste::TrainingPasteIdentity {
        history_entry_id: identity.entry_id,
        review_generation: identity.generation,
    };
    let plan = owner
        .training_paste
        .confirm_plan(paste_identity)
        .map_err(|error| OverlayTransitionError::new(error.to_string()))?;

    if plan == crate::training_paste::ConfirmPlan::PersistThenPaste {
        persist().map_err(OverlayTransitionError::new)?;
        match decision {
            TrainingReviewDecision::Confirm => owner
                .training_paste
                .mark_confirm_persisted(paste_identity)
                .map_err(|error| OverlayTransitionError::new(error.to_string()))?,
            TrainingReviewDecision::Corrected(corrected_text) => owner
                .training_paste
                .mark_correction_persisted(paste_identity, corrected_text)
                .map_err(|error| OverlayTransitionError::new(error.to_string()))?,
        };
    }

    let focus_return = owner.focus_return_for_release();
    if plan != crate::training_paste::ConfirmPlan::DismissOnly {
        if let Err(error) = native.set_focusable(false) {
            return visible_transition_failure(
                native,
                focus_return.as_ref(),
                format!("Failed to restore recording overlay non-focusability: {error}"),
            );
        }
        if let Err(error) = native.release_focus(focus_return.as_ref()) {
            return visible_transition_failure(
                native,
                focus_return.as_ref(),
                format!("Failed to release recording overlay focus: {error}"),
            );
        }
        if let Err(error) = check_request_revision(request) {
            return visible_transition_failure(native, focus_return.as_ref(), error);
        }
        if let Err(error) = native.set_ignore_cursor_events(false) {
            return visible_transition_failure(
                native,
                focus_return.as_ref(),
                format!("Failed to restore recording overlay cursor input: {error}"),
            );
        }
        if let Err(error) = native.prepare_visible(OverlayVisibleState::Review) {
            return visible_transition_failure(
                native,
                focus_return.as_ref(),
                format!("Failed to prepare training review before paste: {error}"),
            );
        }
        if let Err(error) = native.show() {
            return visible_transition_failure(
                native,
                focus_return.as_ref(),
                format!("Failed to restore training review before paste: {error}"),
            );
        }
        if let Err(error) = check_request_revision(request) {
            return visible_transition_failure(native, focus_return.as_ref(), error);
        }

        let text = owner
            .training_paste
            .text_for_paste(paste_identity)
            .map_err(|error| OverlayTransitionError::new(error.to_string()))?
            .to_string();
        if let Err(error) = paste(text, native) {
            owner
                .training_paste
                .mark_paste_failed(paste_identity)
                .map_err(|state_error| OverlayTransitionError::new(state_error.to_string()))?;
            request.commit(owner, |owner| {
                if !owner.is_active_review(identity) {
                    return Err("Training review was replaced after paste failure".to_string());
                }
                owner.set_review_display_mode(identity)?;
                Ok(())
            })?;
            return Err(OverlayTransitionError::new(format!(
                "Failed to paste reviewed transcription: {error}"
            )));
        }
        owner
            .training_paste
            .mark_paste_succeeded(paste_identity)
            .map_err(|error| OverlayTransitionError::new(error.to_string()))?;
    }

    if let Err(error) = native.set_ignore_cursor_events(true) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to disable recording overlay cursor input: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }
    if let Err(error) = native.emit_fade() {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to emit recording overlay fade: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    let fading_generation = owner.next_generation();
    request.commit(owner, |owner| {
        if !owner.is_active_review(identity) {
            return Err("Training review was replaced before dismissal".to_string());
        }
        owner
            .training_paste
            .mark_dismiss_succeeded(paste_identity)
            .map_err(|error| error.to_string())?;
        owner.commit_fading(fading_generation);
        Ok(fading_generation)
    })
}

fn execute_dismiss_transition<N: OverlayNativeAdapter>(
    owner: &mut OverlayOwnerState,
    native: &mut N,
    request: OverlayRequest<'_>,
    identity: ReviewIdentity,
) -> Result<u64, OverlayTransitionError> {
    check_request_revision(request)?;
    if !owner.is_active_review(identity) {
        return Err(OverlayTransitionError::new(
            "Training review is no longer active",
        ));
    }
    let fading_generation = owner.next_generation();
    let focus_return = owner.focus_return_for_release();

    if let Err(error) = native.set_focusable(false) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to restore recording overlay non-focusability: {error}"),
        );
    }
    if let Err(error) = native.release_focus(focus_return.as_ref()) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to release recording overlay focus: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    if let Err(error) = native.set_ignore_cursor_events(true) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to disable recording overlay cursor input: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    if let Err(error) = native.emit_fade() {
        let reason = format!("Failed to emit recording overlay fade: {error}");
        if !request.is_current() {
            return visible_transition_failure(native, focus_return.as_ref(), reason);
        }
        if let Err(rollback_error) = native.set_ignore_cursor_events(false) {
            return visible_transition_failure(
                native,
                focus_return.as_ref(),
                format!("{reason}; failed to restore cursor input: {rollback_error}"),
            );
        }
        if let Err(revision_error) = check_request_revision(request) {
            return visible_transition_failure(native, focus_return.as_ref(), revision_error);
        }
        return Err(OverlayTransitionError::new(reason));
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    match request.commit(owner, |owner| {
        if !owner.is_active_review(identity) {
            return Err("Training review was replaced before dismissal".to_string());
        }
        owner.commit_fading(fading_generation);
        Ok(fading_generation)
    }) {
        Ok(generation) => Ok(generation),
        Err(error) => visible_transition_failure(native, focus_return.as_ref(), error),
    }
}

fn execute_hide_transition<N: OverlayNativeAdapter>(
    owner: &mut OverlayOwnerState,
    native: &mut N,
    request: OverlayRequest<'_>,
) -> Result<u64, OverlayTransitionError> {
    check_request_revision(request)?;
    let fading_generation = owner.next_generation();
    let focus_return = owner.focus_return_for_release();

    if let Err(error) = native.set_focusable(false) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to set recording overlay non-focusability: {error}"),
        );
    }
    if let Err(error) = native.release_focus(focus_return.as_ref()) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to release recording overlay focus: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }
    if let Err(error) = native.set_ignore_cursor_events(true) {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to disable recording overlay cursor input: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }
    if let Err(error) = native.emit_fade() {
        return visible_transition_failure(
            native,
            focus_return.as_ref(),
            format!("Failed to emit recording overlay fade: {error}"),
        );
    }
    if let Err(error) = check_request_revision(request) {
        return visible_transition_failure(native, focus_return.as_ref(), error);
    }

    match request.commit(owner, |owner| {
        owner.commit_fading(fading_generation);
        Ok(fading_generation)
    }) {
        Ok(generation) => Ok(generation),
        Err(error) => visible_transition_failure(native, focus_return.as_ref(), error),
    }
}

fn execute_delayed_hide<N: OverlayNativeAdapter>(
    owner: &mut OverlayOwnerState,
    native: &mut N,
    request: OverlayRequest<'_>,
    generation: u64,
) -> Result<(), OverlayTransitionError> {
    if !request.is_current() || !owner.is_current_fading_generation(generation) {
        return Ok(());
    }

    // Re-assert pass-through immediately before direct native hide.
    native.set_ignore_cursor_events(true).map_err(|error| {
        OverlayTransitionError::with_cleanup_failure(format!(
            "Failed to disable cursor input before hide: {error}"
        ))
    })?;
    if !request.is_current() || !owner.is_current_fading_generation(generation) {
        return Ok(());
    }

    native.hide().map_err(|error| {
        OverlayTransitionError::with_cleanup_failure(format!(
            "Failed to hide recording overlay after fade: {error}"
        ))
    })?;

    match request.commit(owner, |owner| {
        if !owner.is_current_fading_generation(generation) {
            return Err("Recording overlay fade was replaced before hide".to_string());
        }
        owner.finish_hide(generation);
        Ok(())
    }) {
        Ok(()) => Ok(()),
        // A reservation can race the direct hide, but its main-thread show
        // runs after this closure and therefore remains the final surface.
        Err(_) if !request.is_current() => Ok(()),
        Err(error) => Err(error),
    }
}

thread_local! {
    // The owner is authoritative only on the Tauri main thread. Callers reserve
    // a request revision atomically, then all owner reads and writes happen in
    // the queued transition closure on this thread-local instance.
    static OVERLAY_OWNER: RefCell<OverlayOwnerState> = RefCell::new(OverlayOwnerState::default());
}

static TRAINING_REVIEW_PENDING: AtomicBool = AtomicBool::new(false);

pub(crate) fn has_pending_training_review() -> bool {
    TRAINING_REVIEW_PENDING.load(Ordering::Acquire)
}

fn with_overlay_owner<R>(operation: impl FnOnce(&mut OverlayOwnerState) -> R) -> R {
    OVERLAY_OWNER.with(|owner| operation(&mut owner.borrow_mut()))
}

static OVERLAY_REVISION_GATE: Mutex<OverlayRevisionGate> = Mutex::new(OverlayRevisionGate {
    next_revision: 0,
    latest_revision: 0,
    cancellation_successor: None,
    claimed_cleanup_retry: None,
});

fn reserve_overlay_request_revision() -> u64 {
    lock_revision_gate(&OVERLAY_REVISION_GATE).reserve_request()
}

fn admit_semantic_revision(
    gate: &Mutex<OverlayRevisionGate>,
    owner: &OverlayOwnerState,
    identity: ReviewIdentity,
    operation: &OverlayOperationState,
) -> Result<u64, String> {
    let mut gate = lock_revision_gate(gate);
    if operation.status.load(Ordering::Acquire) != OPERATION_PENDING {
        return Err("Recording overlay operation was cancelled".to_string());
    }
    if owner.applied_revision != gate.latest_revision {
        return Err("A newer recording overlay request is pending".to_string());
    }
    if !owner.is_active_review(identity) {
        return Err("Training review is no longer active".to_string());
    }

    let revision = gate.reserve_request();
    operation.revision.store(revision, Ordering::Release);
    Ok(revision)
}

/// Validate timeout provenance against the main-thread owner immediately before
/// invoking the conditional history mutation. The revision gate is released
/// before `mutation`, so a database transaction can never hold it.
fn authorize_training_review_timeout_state<T>(
    gate: &Mutex<OverlayRevisionGate>,
    owner: &mut OverlayOwnerState,
    identity: ReviewIdentity,
    mutation: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    {
        let gate = lock_revision_gate(gate);
        if owner.applied_revision != gate.latest_revision {
            return Err("A newer recording overlay request is pending".to_string());
        }
        if !owner.is_active_review(identity) {
            return Err("Training review is no longer active".to_string());
        }
    }

    let result = mutation()?;
    owner.training_paste.discard_all();
    TRAINING_REVIEW_PENDING.store(false, Ordering::Release);
    Ok(result)
}

/// Main-thread authorization seam for timeout provenance. Callers must invoke
/// this from their `run_on_main_thread` closure and perform the DB mutation in
/// the supplied callback, without yielding between authorization and mutation.
pub fn authorize_training_review_timeout<T>(
    entry_id: i64,
    review_generation: u64,
    mutation: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let identity = ReviewIdentity {
        entry_id,
        generation: review_generation,
    };
    with_overlay_owner(|owner| {
        authorize_training_review_timeout_state(&OVERLAY_REVISION_GATE, owner, identity, mutation)
    })
}

fn cancel_overlay_operation(operation: &OverlayOperationState) -> OperationCancellationOutcome {
    lock_revision_gate(&OVERLAY_REVISION_GATE).invalidate_operation(operation)
}

fn claim_overlay_cleanup_retry(
    failed_revision: u64,
    settlement: CleanupSettlementIntent,
) -> Option<CleanupRetryGuard> {
    lock_revision_gate(&OVERLAY_REVISION_GATE).claim_cleanup_retry(failed_revision, settlement)
}

fn settle_cleanup_retry_success(
    owner: &mut OverlayOwnerState,
    gate: &Mutex<OverlayRevisionGate>,
    guard: CleanupRetryGuard,
) {
    let gate = lock_revision_gate(gate);
    if !gate.cleanup_guard_is_current(guard) {
        return;
    }

    if guard.failed_revision == guard.guard_revision {
        if let CleanupSettlementIntent::CommitTerminalHidden { generation } = guard.settlement {
            owner.commit_terminal_hidden(generation);
        }
    }
    owner.applied_revision = guard.guard_revision;
    owner.cleanup_focus_return = None;
}

struct OverlayOperationCancellation {
    operation: Arc<OverlayOperationState>,
    armed: bool,
}

impl OverlayOperationCancellation {
    fn new(operation: Arc<OverlayOperationState>) -> Self {
        Self {
            operation,
            armed: true,
        }
    }

    fn cancel(&mut self) -> OperationCancellationOutcome {
        if !self.armed {
            return OperationCancellationOutcome::AlreadyCancelled;
        }
        self.armed = false;
        cancel_overlay_operation(&self.operation)
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OverlayOperationCancellation {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.cancel();
        }
    }
}

fn overlay_visible_state(state: &str) -> OverlayVisibleState {
    match state {
        "streaming" => OverlayVisibleState::Streaming,
        "transcribing" => OverlayVisibleState::Transcribing,
        "processing" => OverlayVisibleState::Processing,
        "review" => OverlayVisibleState::Review,
        _ => OverlayVisibleState::Recording,
    }
}

static LAST_MIC_LEVEL_EMIT: AtomicU64 = AtomicU64::new(0);
const EMIT_THROTTLE_MS: u64 = 33; // ~30 FPS

#[cfg(target_os = "macos")]
const OVERLAY_TOP_OFFSET: f64 = 46.0;
#[cfg(any(target_os = "windows", target_os = "linux"))]
const OVERLAY_TOP_OFFSET: f64 = 4.0;

#[cfg(target_os = "macos")]
const OVERLAY_BOTTOM_OFFSET: f64 = 15.0;

#[cfg(any(target_os = "windows", target_os = "linux"))]
const OVERLAY_BOTTOM_OFFSET: f64 = 40.0;

/// Configures the edge and offset of a GTK layer surface. gtk-layer-shell
/// commits anchor and margin changes itself, including while the surface is
/// mapped, so changing position does not require a manual hide/show cycle.
#[cfg(target_os = "linux")]
fn configure_layer_shell_position(
    gtk_window: &gtk::ApplicationWindow,
    position: OverlayPosition,
) -> Result<(), String> {
    let (edge, opposite_edge, margin) = match position {
        OverlayPosition::Top => (Edge::Top, Edge::Bottom, OVERLAY_TOP_OFFSET),
        OverlayPosition::Bottom => (Edge::Bottom, Edge::Top, OVERLAY_BOTTOM_OFFSET),
    };
    let margin = margin.round() as i32;

    gtk_window.set_anchor(edge, true);
    gtk_window.set_anchor(opposite_edge, false);
    gtk_window.set_layer_shell_margin(edge, margin);
    gtk_window.set_layer_shell_margin(opposite_edge, 0);
    if !gtk_window.is_anchor(edge)
        || gtk_window.is_anchor(opposite_edge)
        || gtk_window.layer_shell_margin(edge) != margin
        || gtk_window.layer_shell_margin(opposite_edge) != 0
    {
        Err("layer-shell anchor or margin readback mismatch".to_string())
    } else {
        Ok(())
    }
}

/// Configures a GTK layer surface before it is shown.
///
/// Tauri's normal `set_size` path calls `gtk_window_resize`, but layer surfaces
/// derive their dimensions from GTK's size request. gtk-layer-shell documents
/// the `set_size_request` + `resize(1, 1)` sequence for forcing a new size.
#[cfg(target_os = "linux")]
fn configure_layer_shell_surface(
    gtk_window: &gtk::ApplicationWindow,
    position: OverlayPosition,
    width: f64,
    height: f64,
) -> Result<(), String> {
    use gtk::prelude::{GtkWindowExt, WidgetExt};

    configure_layer_shell_position(gtk_window, position)?;

    let requested_size = (
        width.round().max(1.0) as i32,
        height.round().max(1.0) as i32,
    );
    gtk_window.set_size_request(requested_size.0, requested_size.1);
    gtk_window.resize(1, 1);
    if gtk_window.size_request() == requested_size {
        Ok(())
    } else {
        Err("layer-shell size-request readback mismatch".to_string())
    }
}

/// Returns true when the environment variable is set to a truthy value
/// (e.g. "1", "true", "yes", "on").
/// "0", "false", "no", "off" and empty string are treated as falsy (case-insensitive).
/// Returns false when the variable is not set.
#[cfg(target_os = "linux")]
fn env_flag_enabled(name: &str) -> bool {
    match env::var(name) {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        ),
        Err(_) => false,
    }
}

/// Initializes GTK layer shell for Linux overlay window.
#[cfg(target_os = "linux")]
fn init_gtk_layer_shell(
    overlay_window: &tauri::webview::WebviewWindow,
) -> LayerShellInitialization {
    if env_flag_enabled("HANDY_NO_GTK_LAYER_SHELL") {
        debug!("Skipping GTK layer shell init (HANDY_NO_GTK_LAYER_SHELL is enabled)");
        return LayerShellInitialization::Skipped;
    }

    if !gtk_layer_shell::is_supported() {
        return LayerShellInitialization::Skipped;
    }

    let Ok(gtk_window) = overlay_window.gtk_window() else {
        return LayerShellInitialization::Skipped;
    };
    initialize_owned_layer_shell(
        || gtk_window.init_layer_shell(),
        || LAYER_SHELL_ACTIVE.store(true, Ordering::SeqCst),
        || {
            gtk_window.set_layer(Layer::Overlay);
            gtk_window.set_keyboard_mode(KeyboardMode::None);
            gtk_window.set_exclusive_zone(0);

            let overlay_position =
                settings::get_settings(overlay_window.app_handle()).overlay_position;
            configure_layer_shell_surface(
                &gtk_window,
                overlay_position,
                OVERLAY_WIDTH,
                OVERLAY_HEIGHT,
            )?;
            if !gtk_window.is_layer_window() {
                return Err("GTK window did not retain layer-shell ownership".to_string());
            }
            Ok(())
        },
    )
}

fn get_monitor_with_cursor(app_handle: &AppHandle) -> Option<tauri::Monitor> {
    if let Some(mouse_location) = input::get_cursor_position(app_handle) {
        if let Ok(monitors) = app_handle.available_monitors() {
            for monitor in monitors {
                // On Windows both the cursor (enigo -> GetCursorPos) and the
                // monitor bounds are physical pixels, so compare them directly.
                #[cfg(target_os = "windows")]
                if is_mouse_within_monitor(mouse_location, monitor.position(), monitor.size()) {
                    return Some(monitor);
                }

                // macOS/Linux: enigo returns logical coords, so scale the bounds down.
                #[cfg(not(target_os = "windows"))]
                {
                    let scale = monitor.scale_factor();
                    let pos = PhysicalPosition::new(
                        (monitor.position().x as f64 / scale) as i32,
                        (monitor.position().y as f64 / scale) as i32,
                    );
                    let size = PhysicalSize::new(
                        (monitor.size().width as f64 / scale) as u32,
                        (monitor.size().height as f64 / scale) as u32,
                    );
                    if is_mouse_within_monitor(mouse_location, &pos, &size) {
                        return Some(monitor);
                    }
                }
            }
        }
    }

    app_handle.primary_monitor().ok().flatten()
}

fn is_mouse_within_monitor(
    mouse_pos: (i32, i32),
    monitor_pos: &PhysicalPosition<i32>,
    monitor_size: &PhysicalSize<u32>,
) -> bool {
    let (mouse_x, mouse_y) = mouse_pos;
    let PhysicalPosition {
        x: monitor_x,
        y: monitor_y,
    } = *monitor_pos;
    let PhysicalSize {
        width: monitor_width,
        height: monitor_height,
    } = *monitor_size;

    mouse_x >= monitor_x
        && mouse_x < (monitor_x + monitor_width as i32)
        && mouse_y >= monitor_y
        && mouse_y < (monitor_y + monitor_height as i32)
}

/// Returns overlay position in logical coordinates (points on macOS).
///
/// The Bottom anchor uses the macOS work area (visibleFrame) so the overlay
/// tracks the Dock — above it when shown, at the screen edge when hidden.
/// This relies on tauri 2.11's work_area.position.y fix (#14655), the same
/// bug that led PR #969 to abandon work_area for full monitor bounds. Top and
/// the other platforms keep full monitor bounds plus the fixed offsets
/// (work_area is unreliable on Wayland; Windows' offset clears the taskbar).
///
/// We must use LogicalPosition (not PhysicalPosition) because Tauri/tao
/// converts PhysicalPosition using the scale factor of the monitor the window
/// is *currently* on, which is wrong when moving cross-monitor. Windows uses
/// `place_windows_overlay` instead (no single logical space across mixed DPI).
fn calculate_overlay_position(
    app_handle: &AppHandle,
    width: f64,
    height: f64,
) -> Option<(f64, f64)> {
    let monitor = get_monitor_with_cursor(app_handle)?;
    let scale = monitor.scale_factor();
    let monitor_x = monitor.position().x as f64 / scale;
    let monitor_y = monitor.position().y as f64 / scale;
    let monitor_width = monitor.size().width as f64 / scale;

    let settings = settings::get_settings(app_handle);

    let x = monitor_x + (monitor_width - width) / 2.0;
    let y = match settings.overlay_position {
        OverlayPosition::Top => monitor_y + OVERLAY_TOP_OFFSET,
        OverlayPosition::Bottom => {
            // work_area.position shares monitor.position's global coordinate
            // space, so no monitor offset is added.
            #[cfg(target_os = "macos")]
            let bottom = {
                let wa = monitor.work_area();
                (wa.position.y as f64 + wa.size.height as f64) / scale
            };
            #[cfg(not(target_os = "macos"))]
            let bottom = monitor_y + monitor.size().height as f64 / scale;

            bottom - height - OVERLAY_BOTTOM_OFFSET
        }
    };

    Some((x, y))
}

/// Overlay rectangle in the destination monitor's physical pixels, so nothing
/// is converted through the window's previous-monitor DPI.
#[cfg(target_os = "windows")]
fn windows_overlay_bounds(
    monitor_position: PhysicalPosition<i32>,
    monitor_size: PhysicalSize<u32>,
    scale: f64,
    logical_width: f64,
    logical_height: f64,
    overlay_position: OverlayPosition,
) -> (i32, i32, i32, i32) {
    let width = (logical_width * scale).round().max(1.0) as i32;
    let height = (logical_height * scale).round().max(1.0) as i32;
    let x = (monitor_position.x as f64 + (monitor_size.width as f64 - width as f64) / 2.0).round()
        as i32;
    let y = match overlay_position {
        OverlayPosition::Top => {
            (monitor_position.y as f64 + OVERLAY_TOP_OFFSET * scale).round() as i32
        }
        OverlayPosition::Bottom => (monitor_position.y as f64 + monitor_size.height as f64
            - height as f64
            - OVERLAY_BOTTOM_OFFSET * scale)
            .round() as i32,
    };

    (x, y, width, height)
}

/// Moves and sizes the overlay in one native SetWindowPos, bypassing tao's
/// current-DPI logical conversion that mislands cross-monitor moves.
#[cfg(target_os = "windows")]
fn place_windows_overlay(
    app_handle: &AppHandle,
    hwnd: windows::Win32::Foundation::HWND,
    logical_width: f64,
    logical_height: f64,
) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};

    let monitor = get_monitor_with_cursor(app_handle)
        .ok_or_else(|| "failed to determine the monitor containing the cursor".to_string())?;
    let (x, y, width, height) = windows_overlay_bounds(
        *monitor.position(),
        *monitor.size(),
        monitor.scale_factor(),
        logical_width,
        logical_height,
        settings::get_settings(app_handle).overlay_position,
    );
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
        .map_err(|error| format!("failed to set overlay bounds: {error}"))?;
    }

    log::debug!(
        "windows overlay bounds: x={} y={} width={} height={} scale={}",
        x,
        y,
        width,
        height,
        monitor.scale_factor()
    );
    Ok(())
}

/// Creates the recording overlay window and keeps it hidden by default
#[cfg(not(target_os = "macos"))]
pub fn create_recording_overlay(app_handle: &AppHandle) {
    // On Linux (Wayland), monitor detection often fails, but we don't need exact coordinates
    // for Layer Shell as we use anchors. On other platforms, we require a monitor.
    #[cfg(not(target_os = "linux"))]
    {
        let position = calculate_overlay_position(app_handle, OVERLAY_WIDTH, OVERLAY_HEIGHT);
        if position.is_none() {
            debug!("Failed to determine overlay position, not creating overlay window");
            return;
        }
    }

    // Position starts unset; the direct native adapter places the surface in
    // the main-thread visible transition before it is shown.
    let mut builder = WebviewWindowBuilder::new(
        app_handle,
        "recording_overlay",
        tauri::WebviewUrl::App("src/overlay/index.html".into()),
    )
    .title("Recording")
    .resizable(false)
    .inner_size(OVERLAY_WIDTH, OVERLAY_HEIGHT)
    .shadow(false)
    .maximizable(false)
    .minimizable(false)
    .closable(false)
    .accept_first_mouse(true)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .transparent(true)
    .focusable(false)
    .focused(false)
    .visible(false);

    if let Some(data_dir) = crate::portable::data_dir() {
        builder = builder.data_directory(data_dir.join("webview"));
    }

    #[allow(unused_variables)]
    match builder.build() {
        Ok(window) => {
            #[cfg(target_os = "linux")]
            {
                // Layer-shell initialization must precede GTK realization.
                match init_gtk_layer_shell(&window) {
                    LayerShellInitialization::Initialized => {
                        debug!("GTK layer shell initialized for overlay window");
                    }
                    ref
                    initialization @ LayerShellInitialization::InitializedConfigurationFailed(
                        ref error,
                    ) => {
                        debug_assert!(initialization.owns_layer_surface());
                        log::error!(
                            "Failed to configure GTK layer-shell overlay; layer ownership retained and regular-window fallback disabled: {error}"
                        );
                    }
                    LayerShellInitialization::Skipped => {
                        debug!("GTK layer shell not available, falling back to regular window");
                    }
                }
                if let Ok(gtk_window) = window.gtk_window() {
                    use gtk::prelude::WidgetExt;
                    gtk_window.realize();
                }
            }

            match DirectOverlayNative::new(app_handle, &window, None) {
                Ok(mut native) => {
                    if let Err(error) = native.set_focusable(false) {
                        log::error!(
                            "Failed to verify hidden recording overlay non-focusability: {error}"
                        );
                    }
                    if let Err(error) = native.set_ignore_cursor_events(true) {
                        log::error!(
                            "Failed to make the hidden recording overlay cursor-ignored: {error}"
                        );
                    }
                    if let Err(error) = native.hide() {
                        log::error!("Failed to keep the initial recording overlay hidden: {error}");
                    }
                }
                Err(error) => log::error!(
                    "Failed to access direct native recording overlay during creation: {error}"
                ),
            }

            debug!("Recording overlay window created successfully (hidden)");
        }
        Err(e) => {
            debug!("Failed to create recording overlay window: {}", e);
        }
    }
}

/// Creates the recording overlay panel and keeps it hidden by default (macOS)
#[cfg(target_os = "macos")]
pub fn create_recording_overlay(app_handle: &AppHandle) {
    if let Some((x, y)) = calculate_overlay_position(app_handle, OVERLAY_WIDTH, OVERLAY_HEIGHT) {
        // PanelBuilder creates a Tauri window then converts it to NSPanel.
        // The window remains registered, so get_webview_window() still works.
        match PanelBuilder::<_, RecordingOverlayPanel>::new(app_handle, "recording_overlay")
            .url(WebviewUrl::App("src/overlay/index.html".into()))
            .title("Recording")
            .position(tauri::Position::Logical(tauri::LogicalPosition { x, y }))
            .level(PanelLevel::Status)
            .size(tauri::Size::Logical(tauri::LogicalSize {
                width: OVERLAY_WIDTH,
                height: OVERLAY_HEIGHT,
            }))
            .has_shadow(false)
            .transparent(true)
            .no_activate(true)
            .corner_radius(0.0)
            .style_mask(StyleMask::empty().borderless().nonactivating_panel())
            .with_window(|window| {
                apply_initial_panel_window_intent(window.decorations(false).transparent(true))
            })
            .collection_behavior(
                CollectionBehavior::new()
                    .can_join_all_spaces()
                    .full_screen_auxiliary(),
            )
            .build()
        {
            Ok(panel) => {
                MACOS_OVERLAY_KEY_ELIGIBLE.store(false, Ordering::Release);
                if panel.can_become_key_window() {
                    log::error!("Hidden recording NSPanel unexpectedly remained key eligible");
                }
                panel.set_ignores_mouse_events(true);
                let ignores_mouse: bool =
                    unsafe { objc2::msg_send![panel.as_panel(), ignoresMouseEvents] };
                if !ignores_mouse {
                    log::error!("Hidden recording NSPanel mouse pass-through readback failed");
                }
                panel.hide();
                if panel.is_visible() {
                    log::error!("Recording NSPanel remained visible after initial hide");
                }
            }
            Err(e) => {
                log::error!("Failed to create recording overlay panel: {}", e);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn checked_windows_extended_style(hwnd: windows::Win32::Foundation::HWND) -> Result<isize, String> {
    use windows::Win32::Foundation::{GetLastError, SetLastError, ERROR_SUCCESS};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWL_EXSTYLE};

    unsafe {
        SetLastError(ERROR_SUCCESS);
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let error = GetLastError();
        if style == 0 && error != ERROR_SUCCESS {
            Err(format!("GetWindowLongPtrW(GWL_EXSTYLE) failed: {error:?}"))
        } else {
            Ok(style)
        }
    }
}

#[cfg(target_os = "windows")]
fn set_windows_extended_style_bits(
    hwnd: windows::Win32::Foundation::HWND,
    add: isize,
    remove: isize,
    description: &str,
) -> Result<isize, String> {
    use windows::Win32::Foundation::{GetLastError, SetLastError, ERROR_SUCCESS};
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_NOZORDER,
    };

    let previous = checked_windows_extended_style(hwnd)?;
    let expected = (previous | add) & !remove;
    unsafe {
        SetLastError(ERROR_SUCCESS);
        let replaced = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, expected);
        let error = GetLastError();
        if replaced == 0 && error != ERROR_SUCCESS {
            return Err(format!(
                "SetWindowLongPtrW for {description} failed: {error:?}"
            ));
        }
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
        )
        .map_err(|error| format!("frame refresh for {description} failed: {error}"))?;
    }
    let actual = checked_windows_extended_style(hwnd)?;
    if actual != expected {
        Err(format!(
            "{description} style readback mismatch: expected {expected:#x}, got {actual:#x}"
        ))
    } else {
        Ok(actual)
    }
}

struct DirectOverlayNative<'a> {
    app_handle: &'a AppHandle,
    overlay_window: &'a tauri::webview::WebviewWindow,
    state: Option<OverlayVisibleState>,
    #[cfg(target_os = "macos")]
    panel: tauri_nspanel::PanelHandle<tauri::Wry>,
    #[cfg(target_os = "linux")]
    gtk_window: gtk::ApplicationWindow,
    #[cfg(target_os = "windows")]
    hwnd: windows::Win32::Foundation::HWND,
}

impl<'a> DirectOverlayNative<'a> {
    fn new(
        app_handle: &'a AppHandle,
        overlay_window: &'a tauri::webview::WebviewWindow,
        state: Option<OverlayVisibleState>,
    ) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        let panel = app_handle
            .get_webview_panel("recording_overlay")
            .map_err(|_| "failed to get retained recording NSPanel".to_string())?;
        #[cfg(target_os = "linux")]
        let gtk_window = overlay_window
            .gtk_window()
            .map_err(|error| format!("failed to access GTK overlay window: {error}"))?;
        #[cfg(target_os = "windows")]
        let hwnd = overlay_window
            .hwnd()
            .map_err(|error| format!("failed to get recording overlay HWND: {error}"))?;

        Ok(Self {
            app_handle,
            overlay_window,
            state,
            #[cfg(target_os = "macos")]
            panel,
            #[cfg(target_os = "linux")]
            gtk_window,
            #[cfg(target_os = "windows")]
            hwnd,
        })
    }

    fn state(&self) -> OverlayVisibleState {
        self.state.unwrap_or(OverlayVisibleState::Recording)
    }
}

impl OverlayNativeAdapter for DirectOverlayNative<'_> {
    fn set_focusable(&mut self, focusable: bool) -> Result<(), String> {
        let platform_intent =
            direct_platform_intent(DIRECT_NATIVE_PLATFORM, focusable, false, self.state());
        let intent = overlay_focus_intent(platform_intent.focusable);

        #[cfg(target_os = "macos")]
        {
            // Never call Tao/Tauri set_focusable after class conversion: Tao
            // writes its private `focusable` ivar, which RecordingOverlayPanel
            // does not contain.
            MACOS_OVERLAY_KEY_ELIGIBLE.store(intent.window_focusable, Ordering::Release);
            let actual = self.panel.can_become_key_window();
            if actual != intent.window_focusable {
                if focusable {
                    MACOS_OVERLAY_KEY_ELIGIBLE.store(false, Ordering::Release);
                }
                return Err(format!(
                    "NSPanel key eligibility readback mismatch: expected {}, got {actual}",
                    intent.window_focusable
                ));
            }
            return Ok(());
        }

        #[cfg(target_os = "linux")]
        {
            use gtk::prelude::GtkWindowExt;

            self.gtk_window.set_accept_focus(intent.window_focusable);
            self.gtk_window.set_focus_on_map(intent.window_focusable);
            if !intent.window_focusable {
                self.gtk_window.set_focus(None::<&gtk::Widget>);
            }
            if self.gtk_window.accepts_focus() != intent.window_focusable
                || self.gtk_window.gets_focus_on_map() != intent.window_focusable
            {
                return Err("GTK focusability readback mismatch".to_string());
            }

            if gtk_window_semantics(LAYER_SHELL_ACTIVE.load(Ordering::SeqCst))
                == GtkWindowSemantics::LayerShell
            {
                let keyboard_mode = match intent.layer_shell_keyboard {
                    LayerShellKeyboardIntent::None => KeyboardMode::None,
                    LayerShellKeyboardIntent::OnDemand => KeyboardMode::OnDemand,
                };
                self.gtk_window.set_keyboard_mode(keyboard_mode);
                if self.gtk_window.keyboard_mode() != keyboard_mode {
                    return Err("layer-shell keyboard mode readback mismatch".to_string());
                }
            }
            return Ok(());
        }

        #[cfg(target_os = "windows")]
        {
            use windows::Win32::UI::WindowsAndMessaging::WS_EX_NOACTIVATE;
            let bit = WS_EX_NOACTIVATE.0 as isize;
            if intent.window_focusable {
                set_windows_extended_style_bits(self.hwnd, 0, bit, "overlay focusability")?;
            } else {
                set_windows_extended_style_bits(self.hwnd, bit, 0, "overlay focusability")?;
            }
            return Ok(());
        }

        #[allow(unreachable_code)]
        Err("unsupported recording overlay platform".to_string())
    }

    fn set_ignore_cursor_events(&mut self, ignore: bool) -> Result<(), String> {
        let intent = direct_platform_intent(DIRECT_NATIVE_PLATFORM, false, ignore, self.state());

        #[cfg(target_os = "macos")]
        {
            self.panel.set_ignores_mouse_events(intent.cursor_ignored);
            let actual: bool =
                unsafe { objc2::msg_send![self.panel.as_panel(), ignoresMouseEvents] };
            return if actual == intent.cursor_ignored {
                Ok(())
            } else {
                Err(format!(
                    "NSPanel mouse-event readback mismatch: expected {}, got {actual}",
                    intent.cursor_ignored
                ))
            };
        }

        #[cfg(target_os = "linux")]
        {
            use gtk::prelude::WidgetExt;
            let gdk_window = self
                .gtk_window
                .window()
                .ok_or_else(|| "GTK overlay has no realized GDK window".to_string())?;
            gdk_window.set_pass_through(intent.cursor_ignored);
            return if gdk_window.is_pass_through() == intent.cursor_ignored {
                Ok(())
            } else {
                Err("GDK pointer pass-through readback mismatch".to_string())
            };
        }

        #[cfg(target_os = "windows")]
        {
            use windows::Win32::UI::WindowsAndMessaging::{WS_EX_LAYERED, WS_EX_TRANSPARENT};
            let bits = (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize;
            if intent.cursor_ignored {
                set_windows_extended_style_bits(self.hwnd, bits, 0, "cursor pass-through")?;
            } else {
                set_windows_extended_style_bits(self.hwnd, 0, bits, "cursor acceptance")?;
            }
            return Ok(());
        }

        #[allow(unreachable_code)]
        Err("unsupported recording overlay platform".to_string())
    }

    fn prepare_visible(&mut self, state: OverlayVisibleState) -> Result<(), String> {
        self.state = Some(state);
        let intent = direct_platform_intent(DIRECT_NATIVE_PLATFORM, false, false, state);
        let (width, height) = (
            f64::from(intent.logical_size.0),
            f64::from(intent.logical_size.1),
        );

        #[cfg(target_os = "macos")]
        {
            let (x, y) = calculate_overlay_position(self.app_handle, width, height)
                .ok_or_else(|| "failed to determine recording overlay position".to_string())?;
            let primary = self
                .app_handle
                .primary_monitor()
                .map_err(|error| format!("failed to query primary monitor: {error}"))?
                .ok_or_else(|| "primary monitor is unavailable".to_string())?;
            let main_height = primary.size().height as f64 / primary.scale_factor();
            let top_left = objc2_foundation::NSPoint::new(x, main_height - y);

            self.panel.set_content_size(width, height);
            unsafe {
                let _: () = objc2::msg_send![self.panel.as_panel(), setFrameTopLeftPoint: top_left];
            }
            let frame: objc2_foundation::NSRect =
                unsafe { objc2::msg_send![self.panel.as_panel(), frame] };
            let actual_y = main_height - (frame.origin.y + frame.size.height);
            let close = |left: f64, right: f64| (left - right).abs() <= 1.0;
            if !close(frame.size.width, width)
                || !close(frame.size.height, height)
                || !close(frame.origin.x, x)
                || !close(actual_y, y)
            {
                return Err(format!(
                    "NSPanel geometry readback mismatch: expected ({x:.1},{y:.1},{width:.1},{height:.1}), got ({:.1},{actual_y:.1},{:.1},{:.1})",
                    frame.origin.x, frame.size.width, frame.size.height
                ));
            }
            return Ok(());
        }

        #[cfg(target_os = "linux")]
        {
            use gtk::prelude::{GtkWindowExt, WidgetExt};
            let width = width.round().max(1.0) as i32;
            let height = height.round().max(1.0) as i32;
            let position = settings::get_settings(self.app_handle).overlay_position;
            if gtk_window_semantics(LAYER_SHELL_ACTIVE.load(Ordering::SeqCst))
                == GtkWindowSemantics::LayerShell
            {
                configure_layer_shell_surface(
                    &self.gtk_window,
                    position,
                    width.into(),
                    height.into(),
                )?;
            } else {
                self.gtk_window.set_size_request(width, height);
                self.gtk_window.resize(width, height);
                let (x, y) = calculate_overlay_position(
                    self.app_handle,
                    f64::from(width),
                    f64::from(height),
                )
                .ok_or_else(|| "failed to determine recording overlay position".to_string())?;
                self.gtk_window.move_(x.round() as i32, y.round() as i32);
                let actual_position = self.gtk_window.position();
                if actual_position != (x.round() as i32, y.round() as i32) {
                    log::debug!(
                        "GTK window manager deferred overlay move: requested ({}, {}), read back ({}, {})",
                        x.round() as i32,
                        y.round() as i32,
                        actual_position.0,
                        actual_position.1
                    );
                }
            }
            if self.gtk_window.size_request() != (width, height) {
                return Err("GTK overlay size-request readback mismatch".to_string());
            }
            return Ok(());
        }

        #[cfg(target_os = "windows")]
        {
            place_windows_overlay(self.app_handle, self.hwnd, width, height)?;
            return Ok(());
        }

        #[allow(unreachable_code)]
        Err("unsupported recording overlay platform".to_string())
    }

    fn show(&mut self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            self.panel.show();
            return if self.panel.is_visible() {
                Ok(())
            } else {
                Err("NSPanel did not become visible".to_string())
            };
        }

        #[cfg(target_os = "linux")]
        {
            use gtk::prelude::WidgetExt;
            self.gtk_window.show();
            return if self.gtk_window.is_visible() {
                Ok(())
            } else {
                Err("GTK overlay did not become visible".to_string())
            };
        }

        #[cfg(target_os = "windows")]
        {
            use windows::Win32::UI::WindowsAndMessaging::{
                IsWindowVisible, SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
                SWP_NOSIZE, SWP_SHOWWINDOW,
            };
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                )
                .map_err(|error| format!("failed to show topmost overlay: {error}"))?;
                return if IsWindowVisible(self.hwnd).as_bool() {
                    Ok(())
                } else {
                    Err("Win32 overlay did not become visible".to_string())
                };
            }
        }

        #[allow(unreachable_code)]
        Err("unsupported recording overlay platform".to_string())
    }

    fn emit_overlay_state(&mut self, state: OverlayVisibleState) -> Result<(), String> {
        self.overlay_window
            .emit("show-overlay", state.as_str())
            .map_err(|error| format!("{error}"))
    }

    fn emit_review_payload(&mut self, payload: &TrainingReviewPayload) -> Result<(), String> {
        self.overlay_window
            .emit("training-review-payload", payload)
            .map_err(|error| format!("{error}"))
    }

    fn emit_fade(&mut self) -> Result<(), String> {
        self.overlay_window
            .emit("hide-overlay", ())
            .map_err(|error| format!("{error}"))
    }

    fn hide(&mut self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            self.panel.hide();
            return if self.panel.is_visible() {
                Err("NSPanel remained visible after hide".to_string())
            } else {
                Ok(())
            };
        }

        #[cfg(target_os = "linux")]
        {
            use gtk::prelude::WidgetExt;
            self.gtk_window.hide();
            return if self.gtk_window.is_visible() {
                Err("GTK overlay remained visible after hide".to_string())
            } else {
                Ok(())
            };
        }

        #[cfg(target_os = "windows")]
        {
            use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible, ShowWindow, SW_HIDE};
            unsafe {
                let _previously_visible = ShowWindow(self.hwnd, SW_HIDE);
                return if IsWindowVisible(self.hwnd).as_bool() {
                    Err("Win32 overlay remained visible after hide".to_string())
                } else {
                    Ok(())
                };
            }
        }

        #[allow(unreachable_code)]
        Err("unsupported recording overlay platform".to_string())
    }

    fn capture_focus_return(&mut self) -> Result<FocusReturnToken, String> {
        #[cfg(target_os = "macos")]
        {
            let app: *mut objc2::runtime::AnyObject =
                unsafe { objc2::msg_send![objc2::class!(NSApplication), sharedApplication] };
            let app_was_active = !app.is_null() && unsafe { objc2::msg_send![app, isActive] };
            let key_window: *mut objc2::runtime::AnyObject = if app_was_active {
                unsafe { objc2::msg_send![app, keyWindow] }
            } else {
                std::ptr::null_mut()
            };
            let panel_ptr = self.panel.as_panel() as *const _ as *mut objc2::runtime::AnyObject;
            let window_number = if key_window.is_null() || key_window == panel_ptr {
                None
            } else {
                Some(unsafe { objc2::msg_send![key_window, windowNumber] })
            };
            return Ok(FocusReturnToken::MacOs(window_number));
        }

        #[cfg(target_os = "linux")]
        {
            use gtk::prelude::WidgetExt;
            let overlay = self.gtk_window.window();
            let target = self
                .gtk_window
                .screen()
                .into_iter()
                .flat_map(|screen| screen.window_stack())
                .find(|window| {
                    overlay.as_ref() != Some(window)
                        && window.state().contains(gtk::gdk::WindowState::FOCUSED)
                });
            return Ok(FocusReturnToken::Linux(target));
        }

        #[cfg(target_os = "windows")]
        {
            use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindow};
            let foreground = unsafe { GetForegroundWindow() };
            if foreground.0.is_null() || foreground == self.hwnd {
                return Err("no valid foreground window was available before Edit".to_string());
            }
            if !unsafe { IsWindow(Some(foreground)) }.as_bool() {
                return Err("captured foreground window is no longer valid".to_string());
            }
            return Ok(FocusReturnToken::Windows(foreground.0 as isize));
        }

        #[allow(unreachable_code)]
        Err("unsupported recording overlay platform".to_string())
    }

    fn release_focus(&mut self, focus_return: Option<&FocusReturnToken>) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let window_number = match focus_return {
                Some(FocusReturnToken::MacOs(window_number)) => *window_number,
                None => None,
                #[cfg(test)]
                _ => return Err("invalid macOS focus-return token".to_string()),
            };
            let was_key: bool = unsafe { objc2::msg_send![self.panel.as_panel(), isKeyWindow] };
            let responder_cleared = self.panel.make_first_responder(None);
            if was_key && !responder_cleared {
                return Err("NSPanel refused to clear its first responder".to_string());
            }
            if was_key {
                self.panel.resign_key_window();
            }
            let is_key: bool = unsafe { objc2::msg_send![self.panel.as_panel(), isKeyWindow] };
            if is_key {
                return Err("NSPanel remained key after resignKeyWindow".to_string());
            }
            if was_key {
                if let Some(window_number) = window_number {
                    let app: *mut objc2::runtime::AnyObject = unsafe {
                        objc2::msg_send![objc2::class!(NSApplication), sharedApplication]
                    };
                    let target: *mut objc2::runtime::AnyObject =
                        unsafe { objc2::msg_send![app, windowWithWindowNumber: window_number] };
                    if !target.is_null() {
                        unsafe {
                            let _: () = objc2::msg_send![target, makeKeyWindow];
                        }
                    }
                }
            }
            return Ok(());
        }

        #[cfg(target_os = "linux")]
        {
            use gtk::prelude::GtkWindowExt;
            let target = match focus_return {
                Some(FocusReturnToken::Linux(target)) => target.as_ref(),
                None => None,
                #[cfg(test)]
                _ => return Err("invalid GTK focus-return token".to_string()),
            };
            let overlay_was_active = self.gtk_window.is_active();
            self.gtk_window.set_focus(None::<&gtk::Widget>);
            if overlay_was_active {
                if let Some(target) = target {
                    target.focus(0);
                }
            }
            if self.gtk_window.is_active() {
                log::debug!(
                    "GTK compositor has not yet acknowledged overlay focus release; physical verification remains required"
                );
            }
            return Ok(());
        }

        #[cfg(target_os = "windows")]
        {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{
                GetForegroundWindow, IsWindow, SetForegroundWindow,
            };
            let raw_target = match focus_return {
                Some(FocusReturnToken::Windows(raw_target)) => Some(*raw_target),
                None => None,
                #[cfg(test)]
                _ => return Err("invalid Win32 focus-return token".to_string()),
            };
            if unsafe { GetForegroundWindow() } != self.hwnd {
                return Ok(());
            }
            let raw_target = raw_target.ok_or_else(|| {
                "overlay held foreground focus without a captured return target".to_string()
            })?;
            let target = HWND(raw_target as *mut std::ffi::c_void);
            if !unsafe { IsWindow(Some(target)) }.as_bool() {
                return Err("captured foreground window is no longer valid".to_string());
            }
            if !unsafe { SetForegroundWindow(target) }.as_bool() {
                return Err("SetForegroundWindow failed to return focus".to_string());
            }
            return if unsafe { GetForegroundWindow() } == target {
                Ok(())
            } else {
                Err("foreground-window readback did not match focus-return target".to_string())
            };
        }

        #[allow(unreachable_code)]
        Err("unsupported recording overlay platform".to_string())
    }

    fn focus(&mut self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            if !self.panel.can_become_key_window() {
                return Err("NSPanel is not key eligible".to_string());
            }
            self.panel.make_key_window();
            let is_key: bool = unsafe { objc2::msg_send![self.panel.as_panel(), isKeyWindow] };
            return if is_key {
                Ok(())
            } else {
                Err("NSPanel did not become key".to_string())
            };
        }

        #[cfg(target_os = "linux")]
        {
            use gtk::prelude::{GtkWindowExt, WidgetExt};
            self.gtk_window.present();
            if let Some(window) = self.gtk_window.window() {
                window.focus(0);
            }
            if !self.gtk_window.is_active() {
                log::debug!(
                    "GTK compositor focus acknowledgement is asynchronous; physical Edit keyboard verification remains required"
                );
            }
            return Ok(());
        }

        #[cfg(target_os = "windows")]
        {
            use windows::Win32::UI::WindowsAndMessaging::{
                GetForegroundWindow, SetForegroundWindow,
            };
            if !unsafe { SetForegroundWindow(self.hwnd) }.as_bool() {
                return Err("SetForegroundWindow failed to activate overlay Edit".to_string());
            }
            return if unsafe { GetForegroundWindow() } == self.hwnd {
                Ok(())
            } else {
                Err("foreground-window readback did not match overlay".to_string())
            };
        }

        #[allow(unreachable_code)]
        Err("unsupported recording overlay platform".to_string())
    }
}

fn show_overlay_state(app_handle: &AppHandle, state: &str) {
    // Reserve before consulting settings: even a disabled show supersedes any
    // older queued transition or delayed hide.
    let revision = reserve_overlay_request_revision();
    let overlay_style = settings::get_settings(app_handle).overlay_style;
    queue_overlay_state_transition(app_handle, state, overlay_style, revision);
}

fn queue_overlay_state_transition(
    app_handle: &AppHandle,
    state: &str,
    overlay_style: OverlayStyle,
    revision: u64,
) {
    // Monitor/cursor queries and every native window operation are kept inside
    // this one main-thread transition closure.
    let handle = app_handle.clone();
    let state = overlay_visible_state(state);
    if let Err(error) = app_handle.run_on_main_thread(move || {
        show_overlay_state_on_main(&handle, state, overlay_style, revision);
    }) {
        log_unavailable_main_thread_fail_safe(&format!(
            "failed to queue recording overlay show: {error}"
        ));
        schedule_queued_cleanup_retry(app_handle, revision, overlay_style);
    }
}

fn show_cleanup_settlement(
    owner: &OverlayOwnerState,
    overlay_style: OverlayStyle,
) -> CleanupSettlementIntent {
    match overlay_style {
        OverlayStyle::None => CleanupSettlementIntent::CommitTerminalHidden {
            generation: owner.next_generation(),
        },
        OverlayStyle::Minimal | OverlayStyle::Live => {
            CleanupSettlementIntent::PreserveRetryableState
        }
    }
}

fn show_overlay_state_on_main(
    app_handle: &AppHandle,
    state: OverlayVisibleState,
    overlay_style: OverlayStyle,
    revision: u64,
) {
    let request = OverlayRequest::new(&OVERLAY_REVISION_GATE, revision);
    if !request.is_current() {
        return;
    }
    let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") else {
        with_overlay_owner(|owner| {
            let settlement = show_cleanup_settlement(owner, overlay_style);
            request.settle_failure(owner, true, None, settlement);
        });
        log::error!("Recording overlay window is unavailable");
        return;
    };
    let mut native = match DirectOverlayNative::new(app_handle, &overlay_window, None) {
        Ok(native) => native,
        Err(error) => {
            let transition_error = with_overlay_owner(|owner| {
                OverlayTransitionError::with_cleanup_failure_and_settlement(
                    format!("Failed to access direct native recording overlay: {error}"),
                    show_cleanup_settlement(owner, overlay_style),
                )
            });
            with_overlay_owner(|owner| settle_transition_error(owner, request, &transition_error));
            let result: Result<(), OverlayTransitionError> = Err(transition_error);
            if let Err(error) = finalize_overlay_transition(app_handle, revision, result) {
                log::error!("Failed to show recording overlay: {error}");
            }
            return;
        }
    };
    let result = with_overlay_owner(|owner| {
        let result = execute_show_transition(owner, &mut native, request, state, overlay_style);
        if let Err(error) = &result {
            settle_transition_error(owner, request, error);
        }
        result
    });
    if let Err(error) = finalize_overlay_transition(app_handle, revision, result) {
        log::error!("Failed to show recording overlay: {error}");
    }
}

/// Notify the visible recording overlay that the input stream has delivered its
/// first sample chunk. Audio feedback uses the same backend readiness signal,
/// but this targeted event is skipped when overlays are disabled.
pub fn emit_recording_ready(app_handle: &AppHandle) {
    if !OVERLAY_ENABLED.load(Ordering::Relaxed) {
        return;
    }

    // Showing the overlay is also queued onto the main thread. Queue readiness
    // there as well so a very fast always-on stream cannot overtake show-overlay
    // and then get reset back to the arming state by the frontend.
    let handle = app_handle.clone();
    let _ = app_handle.run_on_main_thread(move || {
        let _ = handle.emit_to("recording_overlay", "recording-ready", ());
    });
}

/// Applies the disabled overlay style as an immediate terminal native state.
pub fn disable_recording_overlay(app_handle: &AppHandle) {
    let revision = reserve_overlay_request_revision();
    queue_overlay_state_transition(app_handle, "recording", OverlayStyle::None, revision);
}

/// Shows the recording overlay window with fade-in animation
pub fn show_recording_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "recording");
}

/// Shows the larger streaming overlay that displays live transcription text
pub fn show_streaming_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "streaming");
}

/// Shows the transcribing overlay window
pub fn show_transcribing_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "transcribing");
}

/// Shows the processing overlay window
pub fn show_processing_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "processing");
}

/// Shows a Training Mode review notification regardless of the user's normal
/// recording-overlay preference. The window retains its native non-activating
/// configuration on every platform.
pub fn show_training_review_overlay(app_handle: &AppHandle, payload: TrainingReviewPayload) {
    let revision = reserve_overlay_request_revision();
    let handle = app_handle.clone();
    if let Err(error) = app_handle.run_on_main_thread(move || {
        let request = OverlayRequest::new(&OVERLAY_REVISION_GATE, revision);
        if !request.is_current() {
            return;
        }
        let Some(overlay_window) = handle.get_webview_window("recording_overlay") else {
            with_overlay_owner(|owner| {
                request.settle_failure(
                    owner,
                    true,
                    None,
                    CleanupSettlementIntent::PreserveRetryableState,
                )
            });
            log::error!("Recording overlay window is unavailable");
            return;
        };
        let mut native = match DirectOverlayNative::new(&handle, &overlay_window, None) {
            Ok(native) => native,
            Err(error) => {
                with_overlay_owner(|owner| {
                    request.settle_failure(
                        owner,
                        true,
                        None,
                        CleanupSettlementIntent::PreserveRetryableState,
                    )
                });
                log::error!("Failed to access direct native recording overlay: {error}");
                return;
            }
        };
        let mut payload = payload;
        let result = with_overlay_owner(|owner| {
            let result = execute_visible_transition(
                owner,
                &mut native,
                request,
                OverlayVisibleState::Review,
                Some(&mut payload),
            );
            if let Err(error) = &result {
                settle_transition_error(owner, request, error);
            }
            result
        });
        if let Err(error) = finalize_overlay_transition(&handle, revision, result) {
            log::error!("Failed to show training review overlay: {error}");
        }
    }) {
        log::error!("Failed to queue training review overlay show: {error}");
    }
}

/// Updates the overlay window position based on current settings
pub fn update_overlay_position(app_handle: &AppHandle) {
    // Positioning queries monitors/cursor (GDK/Xlib on Linux) and moves the
    // window, so it must run on the main thread — see show_overlay_state.
    let handle = app_handle.clone();
    let _ = app_handle.run_on_main_thread(move || update_overlay_position_on_main(&handle));
}

fn update_overlay_position_on_main(app_handle: &AppHandle) {
    let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") else {
        return;
    };
    let Some(state) = with_overlay_owner(|owner| owner_overlay_state(owner)) else {
        return;
    };
    match DirectOverlayNative::new(app_handle, &overlay_window, Some(state)) {
        Ok(mut native) => {
            if let Err(error) = native.prepare_visible(state) {
                log::error!("Failed to update recording overlay position: {error}");
            }
        }
        Err(error) => log::error!("Failed to access direct native recording overlay: {error}"),
    }
}

fn log_unavailable_main_thread_fail_safe(reason: &str) {
    // NSPanel and GTK objects are main-thread-only. If Tauri refuses the owner
    // closure there is no honest direct native fallback from the caller thread;
    // issuing another queued WebviewWindow mutation would recreate the bug this
    // module is designed to remove.
    log::error!("Recording overlay fail-safe could not run on the native main thread: {reason}");
}

fn execute_revision_guarded_cleanup_retry_on_main(
    app_handle: &AppHandle,
    guard: CleanupRetryGuard,
) {
    if !cleanup_guard_is_current(&OVERLAY_REVISION_GATE, guard) {
        return;
    }
    let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") else {
        log::error!("Recording overlay window is unavailable for safety cleanup retry");
        return;
    };
    let mut native = match DirectOverlayNative::new(app_handle, &overlay_window, None) {
        Ok(native) => native,
        Err(error) => {
            log::error!("Failed to access direct native overlay for safety cleanup: {error}");
            return;
        }
    };
    let focus_return = with_overlay_owner(|owner| owner.focus_return_for_release());
    match execute_revision_guarded_cleanup_retry(
        &mut native,
        &OVERLAY_REVISION_GATE,
        guard,
        focus_return.as_ref(),
    ) {
        Ok(CleanupRetryOutcome::Completed) => with_overlay_owner(|owner| {
            settle_cleanup_retry_success(owner, &OVERLAY_REVISION_GATE, guard);
        }),
        Ok(CleanupRetryOutcome::SkippedStale) => {}
        Err(cleanup_errors) => log::error!(
            "Recording overlay safety cleanup retry failed: {}",
            cleanup_errors.describe()
        ),
    }
}

fn schedule_revision_guarded_cleanup_retry(app_handle: &AppHandle, guard: CleanupRetryGuard) {
    let handle = app_handle.clone();
    let retry_thread = std::thread::Builder::new()
        .name("overlay-safety-cleanup".to_string())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let retry_handle = handle.clone();
            if let Err(error) = handle.run_on_main_thread(move || {
                execute_revision_guarded_cleanup_retry_on_main(&retry_handle, guard);
            }) {
                log_unavailable_main_thread_fail_safe(&format!(
                    "failed to queue safety cleanup retry: {error}"
                ));
            }
        });

    if let Err(error) = retry_thread {
        log_unavailable_main_thread_fail_safe(&format!(
            "failed to spawn safety cleanup retry: {error}"
        ));
    }
}

/// If the transition closure itself could not be queued, derive the terminal
/// generation on the owner thread when the guarded cleanup is finally queued.
fn schedule_queued_cleanup_retry(
    app_handle: &AppHandle,
    revision: u64,
    overlay_style: OverlayStyle,
) {
    let handle = app_handle.clone();
    let retry_thread = std::thread::Builder::new()
        .name("overlay-safety-cleanup-queue".to_string())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let retry_handle = handle.clone();
            if let Err(error) = handle.run_on_main_thread(move || {
                let request = OverlayRequest::new(&OVERLAY_REVISION_GATE, revision);
                if !request.is_current() {
                    return;
                }
                let settlement =
                    with_overlay_owner(|owner| show_cleanup_settlement(owner, overlay_style));
                let Some(guard) = claim_overlay_cleanup_retry(revision, settlement) else {
                    return;
                };
                execute_revision_guarded_cleanup_retry_on_main(&retry_handle, guard);
            }) {
                log_unavailable_main_thread_fail_safe(&format!(
                    "failed to queue safety cleanup after transition scheduling failure: {error}"
                ));
            }
        });

    if let Err(error) = retry_thread {
        log_unavailable_main_thread_fail_safe(&format!(
            "failed to spawn safety cleanup after transition scheduling failure: {error}"
        ));
    }
}

fn finalize_overlay_transition<T>(
    app_handle: &AppHandle,
    revision: u64,
    result: Result<T, OverlayTransitionError>,
) -> Result<T, String> {
    result.map_err(|error| {
        if error.cleanup_failed {
            if let Some(guard) = claim_overlay_cleanup_retry(revision, error.cleanup_settlement) {
                schedule_revision_guarded_cleanup_retry(app_handle, guard);
            }
        }
        error.to_string()
    })
}

fn schedule_generation_guarded_hide(app_handle: &AppHandle, revision: u64, generation: u64) {
    let handle = app_handle.clone();
    let spawn_result = std::thread::Builder::new()
        .name("overlay-delayed-hide".to_string())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let hide_handle = handle.clone();
            if let Err(error) = handle.run_on_main_thread(move || {
                let request = OverlayRequest::new(&OVERLAY_REVISION_GATE, revision);
                if !request.is_current() {
                    return;
                }
                let Some(overlay_window) = hide_handle.get_webview_window("recording_overlay")
                else {
                    return;
                };
                let mut native = match DirectOverlayNative::new(&hide_handle, &overlay_window, None)
                {
                    Ok(native) => native,
                    Err(error) => {
                        log::error!(
                            "Failed to access direct native overlay for delayed hide: {error}"
                        );
                        return;
                    }
                };
                let result = with_overlay_owner(|owner| {
                    let result = execute_delayed_hide(owner, &mut native, request, generation);
                    if let Err(error) = &result {
                        settle_transition_error(owner, request, error);
                    }
                    result
                });
                if let Err(error) = finalize_overlay_transition(&hide_handle, revision, result) {
                    log::error!("Failed to hide recording overlay after fade: {error}");
                }
            }) {
                log_unavailable_main_thread_fail_safe(&format!(
                    "failed to queue delayed hide: {error}"
                ));
            }
        });
    if let Err(error) = spawn_result {
        log_unavailable_main_thread_fail_safe(&format!("failed to spawn delayed hide: {error}"));
    }
}

/// Hides the recording overlay window with fade-out animation.
///
/// Cursor hit-testing is disabled before the frontend fade begins. The delayed
/// native hide is posted back to the Rust main-thread owner and checks both the
/// request revision and fading generation immediately before native hide.
pub fn hide_recording_overlay(app_handle: &AppHandle) {
    // Always hide the overlay regardless of settings - if the setting changed
    // while recording, we still need to hide it safely.
    let revision = reserve_overlay_request_revision();
    let handle = app_handle.clone();
    if let Err(error) = app_handle.run_on_main_thread(move || {
        let request = OverlayRequest::new(&OVERLAY_REVISION_GATE, revision);
        if !request.is_current() {
            return;
        }
        let Some(overlay_window) = handle.get_webview_window("recording_overlay") else {
            with_overlay_owner(|owner| {
                request.settle_failure(
                    owner,
                    true,
                    None,
                    CleanupSettlementIntent::PreserveRetryableState,
                )
            });
            log::error!("Recording overlay window is unavailable");
            return;
        };
        let mut native = match DirectOverlayNative::new(&handle, &overlay_window, None) {
            Ok(native) => native,
            Err(error) => {
                with_overlay_owner(|owner| {
                    request.settle_failure(
                        owner,
                        true,
                        None,
                        CleanupSettlementIntent::PreserveRetryableState,
                    )
                });
                log::error!("Failed to access direct native recording overlay: {error}");
                return;
            }
        };
        let result = with_overlay_owner(|owner| {
            let result = execute_hide_transition(owner, &mut native, request);
            if let Err(error) = &result {
                settle_transition_error(owner, request, error);
            }
            result
        });
        match finalize_overlay_transition(&handle, revision, result) {
            Ok(generation) => schedule_generation_guarded_hide(&handle, revision, generation),
            Err(error) => log::error!("Failed to begin recording overlay fade: {error}"),
        }
    }) {
        log_unavailable_main_thread_fail_safe(&format!("failed to queue hide: {error}"));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SemanticOverlayOperation {
    Edit,
    Restore,
    Dismiss,
}

fn execute_semantic_overlay_operation_on_main(
    app_handle: &AppHandle,
    operation_kind: SemanticOverlayOperation,
    identity: ReviewIdentity,
    operation: &OverlayOperationState,
) -> Result<(), String> {
    // Admission, including identity and pending-request checks, happens before
    // any native object is touched and before a semantic revision is reserved.
    let revision = with_overlay_owner(|owner| {
        admit_semantic_revision(&OVERLAY_REVISION_GATE, owner, identity, operation)
    })?;
    let request = OverlayRequest::semantic(&OVERLAY_REVISION_GATE, revision, operation);

    let overlay_window = match app_handle.get_webview_window("recording_overlay") {
        Some(window) => window,
        None => {
            with_overlay_owner(|owner| {
                request.settle_failure(
                    owner,
                    true,
                    None,
                    CleanupSettlementIntent::PreserveRetryableState,
                )
            });
            return Err("Recording overlay window is unavailable".to_string());
        }
    };
    let initial_state = if operation_kind == SemanticOverlayOperation::Restore {
        Some(OverlayVisibleState::Review)
    } else {
        None
    };
    let mut native = match DirectOverlayNative::new(app_handle, &overlay_window, initial_state) {
        Ok(native) => native,
        Err(error) => {
            with_overlay_owner(|owner| {
                request.settle_failure(
                    owner,
                    true,
                    None,
                    CleanupSettlementIntent::PreserveRetryableState,
                )
            });
            return Err(error);
        }
    };

    let result = with_overlay_owner(|owner| {
        let result = match operation_kind {
            SemanticOverlayOperation::Edit => {
                execute_edit_transition(owner, &mut native, request, identity).map(|()| None)
            }
            SemanticOverlayOperation::Restore => {
                execute_restore_transition(owner, &mut native, request, identity).map(|()| None)
            }
            SemanticOverlayOperation::Dismiss => {
                execute_dismiss_transition(owner, &mut native, request, identity).map(Some)
            }
        };
        if let Err(error) = &result {
            settle_transition_error(owner, request, error);
        }
        result
    });
    let fading_generation = finalize_overlay_transition(app_handle, revision, result)?;
    if let Some(generation) = fading_generation {
        schedule_generation_guarded_hide(app_handle, revision, generation);
    }
    Ok(())
}

async fn run_overlay_operation_on_main(
    app_handle: AppHandle,
    operation_kind: SemanticOverlayOperation,
    identity: ReviewIdentity,
) -> Result<(), String> {
    let operation = Arc::new(OverlayOperationState::default());
    let mut cancellation = OverlayOperationCancellation::new(operation.clone());
    let closure_operation = operation.clone();
    let handle = app_handle.clone();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    if let Err(error) = app_handle.run_on_main_thread(move || {
        let result = execute_semantic_overlay_operation_on_main(
            &handle,
            operation_kind,
            identity,
            &closure_operation,
        );
        if let Err(late_result) = sender.send(result) {
            if let Err(error) = late_result {
                log::error!(
                    "Recording overlay operation completed after caller cancellation: {error}"
                );
            }
        }
    }) {
        let _ = cancellation.cancel();
        log_unavailable_main_thread_fail_safe(&format!(
            "failed to queue semantic operation: {error}"
        ));
        return Err(format!(
            "Failed to queue recording overlay operation: {error}"
        ));
    }

    match tokio::time::timeout(Duration::from_secs(2), receiver).await {
        Ok(Ok(result)) => {
            cancellation.disarm();
            result
        }
        Ok(Err(_)) => match cancellation.cancel() {
            OperationCancellationOutcome::AlreadyCommitted => Ok(()),
            _ => Err("Recording overlay operation was cancelled".to_string()),
        },
        Err(_) => match cancellation.cancel() {
            OperationCancellationOutcome::AlreadyCommitted => Ok(()),
            _ => Err("Recording overlay operation timed out".to_string()),
        },
    }
}

fn execute_training_review_decision_on_main<Persist>(
    app_handle: &AppHandle,
    identity: ReviewIdentity,
    decision: TrainingReviewDecision,
    operation: &OverlayOperationState,
    persist: Persist,
) -> Result<TrainingReviewActionOutcome, String>
where
    Persist: FnOnce() -> Result<(), String>,
{
    let revision = with_overlay_owner(|owner| {
        admit_semantic_revision(&OVERLAY_REVISION_GATE, owner, identity, operation)
    })?;
    let request = OverlayRequest::semantic(&OVERLAY_REVISION_GATE, revision, operation);
    let overlay_window = match app_handle.get_webview_window("recording_overlay") {
        Some(window) => window,
        None => {
            with_overlay_owner(|owner| {
                request.settle_failure(
                    owner,
                    true,
                    None,
                    CleanupSettlementIntent::PreserveRetryableState,
                )
            });
            return Err("Recording overlay window is unavailable".to_string());
        }
    };
    let mut native = match DirectOverlayNative::new(
        app_handle,
        &overlay_window,
        Some(OverlayVisibleState::Review),
    ) {
        Ok(native) => native,
        Err(error) => {
            with_overlay_owner(|owner| {
                request.settle_failure(
                    owner,
                    true,
                    None,
                    CleanupSettlementIntent::PreserveRetryableState,
                )
            });
            return Err(error);
        }
    };
    let paste_handle = app_handle.clone();
    let result = with_overlay_owner(|owner| {
        let result = execute_training_review_decision(
            owner,
            &mut native,
            request,
            identity,
            decision,
            persist,
            move |text, _native| crate::utils::paste(text, paste_handle),
        );
        if let Err(error) = &result {
            settle_transition_error(owner, request, error);
        }
        result
    });
    let failure_outcome = result
        .as_ref()
        .err()
        .and_then(|_| with_overlay_owner(|owner| training_review_failure_outcome(owner, identity)));
    match finalize_overlay_transition(app_handle, revision, result) {
        Ok(fading_generation) => {
            schedule_generation_guarded_hide(app_handle, revision, fading_generation);
            Ok(TrainingReviewActionOutcome::Completed)
        }
        Err(error) => failure_outcome.ok_or(error),
    }
}

pub(crate) async fn run_training_review_decision<Persist>(
    app_handle: AppHandle,
    entry_id: i64,
    review_generation: u64,
    decision: TrainingReviewDecision,
    persist: Persist,
) -> Result<TrainingReviewActionOutcome, String>
where
    Persist: FnOnce() -> Result<(), String> + Send + 'static,
{
    let identity = ReviewIdentity {
        entry_id,
        generation: review_generation,
    };
    let operation = Arc::new(OverlayOperationState::default());
    let mut cancellation = OverlayOperationCancellation::new(operation.clone());
    let closure_operation = operation.clone();
    let handle = app_handle.clone();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    if let Err(error) = app_handle.run_on_main_thread(move || {
        let result = execute_training_review_decision_on_main(
            &handle,
            identity,
            decision,
            &closure_operation,
            persist,
        );
        if let Err(Err(error)) = sender.send(result) {
            log::error!("Training review paste completed after caller cancellation: {error}");
        }
    }) {
        let _ = cancellation.cancel();
        log_unavailable_main_thread_fail_safe(&format!(
            "failed to queue training review paste: {error}"
        ));
        return Err(format!("Failed to queue training review paste: {error}"));
    }

    match tokio::time::timeout(Duration::from_secs(2), receiver).await {
        Ok(Ok(result)) => {
            cancellation.disarm();
            result
        }
        Ok(Err(_)) => match cancellation.cancel() {
            OperationCancellationOutcome::AlreadyCommitted => {
                Ok(TrainingReviewActionOutcome::Completed)
            }
            _ => Err("Training review paste was cancelled".to_string()),
        },
        Err(_) => match cancellation.cancel() {
            OperationCancellationOutcome::AlreadyCommitted => {
                Ok(TrainingReviewActionOutcome::Completed)
            }
            _ => Err("Training review paste timed out".to_string()),
        },
    }
}

/// Activate the editor only for the currently displayed review entry.
#[tauri::command]
#[specta::specta]
pub async fn activate_training_review_editor(
    app: AppHandle,
    entry_id: i64,
    review_generation: u64,
) -> Result<(), String> {
    run_overlay_operation_on_main(
        app,
        SemanticOverlayOperation::Edit,
        ReviewIdentity {
            entry_id,
            generation: review_generation,
        },
    )
    .await
}

/// Restore the current review to its visible, pointer-interactive display mode.
#[tauri::command]
#[specta::specta]
pub async fn restore_training_review_display(
    app: AppHandle,
    entry_id: i64,
    review_generation: u64,
) -> Result<(), String> {
    run_overlay_operation_on_main(
        app,
        SemanticOverlayOperation::Restore,
        ReviewIdentity {
            entry_id,
            generation: review_generation,
        },
    )
    .await
}

/// Dismiss the current review, disabling cursor hit-testing before its fade.
#[tauri::command]
#[specta::specta]
pub async fn dismiss_training_review(
    app: AppHandle,
    entry_id: i64,
    review_generation: u64,
) -> Result<(), String> {
    run_overlay_operation_on_main(
        app,
        SemanticOverlayOperation::Dismiss,
        ReviewIdentity {
            entry_id,
            generation: review_generation,
        },
    )
    .await
}

// Cached "overlay is enabled" flag, kept in sync with overlay_style. Avoids
// reading the Tauri store on every audio callback (~24 Hz during recording).
// Defaults to false so the audio path doesn't emit until lib.rs::setup
// populates the cache from initial settings.
static OVERLAY_ENABLED: AtomicBool = AtomicBool::new(false);

/// Tracks whether gtk-layer-shell was successfully initialized (Linux only).
/// Used to skip layer-shell calls when the window is a regular fallback.
#[cfg(target_os = "linux")]
static LAYER_SHELL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Update the cached overlay-enabled flag. Called from `lib.rs` at
/// startup after settings load, and from `change_overlay_style_setting`
/// whenever the user changes whether the overlay is shown.
pub fn update_overlay_enabled_cache(enabled: bool) {
    OVERLAY_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn emit_levels(app_handle: &AppHandle, levels: &[f32]) {
    // Skip emission when the overlay is disabled. The recording_overlay
    // window is created at boot regardless of overlay_style, so without this
    // guard a hidden overlay's WebKit subprocess still
    // processes every event. Each event drives some kind of WebKit
    // C++ allocation that accumulates without bound (mechanism not
    // directly characterized; see issue #1279 for the investigation).
    // For users with `overlay_style: none` (the Linux default) this skip
    // eliminates the upstream driver of that accumulation.
    if !OVERLAY_ENABLED.load(Ordering::Relaxed) {
        return;
    }

    // Throttle to ~30 FPS. Even with the overlay enabled, the raw audio
    // callback fires far faster than the UI needs; capping emission rate
    // cuts the per-frame `eval_script`/IPC volume that drives the wry
    // memory growth in issue #1279 (upstream tauri-apps/wry#1489).
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let last = LAST_MIC_LEVEL_EMIT.load(Ordering::Relaxed);
    if now.saturating_sub(last) < EMIT_THROTTLE_MS {
        return;
    }
    LAST_MIC_LEVEL_EMIT.store(now, Ordering::Relaxed);

    // Target only the overlay window. In Tauri 2 both `AppHandle::emit`
    // and `WebviewWindow::emit` broadcast to all webviews; Tauri's
    // listener filter then skips webviews with no registered listener
    // for the event, so the settings webview never received `mic-level`.
    // But the previous dual-call pattern still produced two `eval_script`
    // calls to the overlay per audio callback (one from each .emit()).
    // `emit_to` with the overlay's window label produces a single
    // eval_script call per callback, cutting the per-callback WebKit
    // dispatch work in half.
    let _ = app_handle.emit_to("recording_overlay", "mic-level", levels);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_gate(latest_revision: u64) -> Arc<Mutex<OverlayRevisionGate>> {
        Arc::new(Mutex::new(OverlayRevisionGate::with_latest(
            latest_revision,
        )))
    }

    fn request(gate: &Mutex<OverlayRevisionGate>, revision: u64) -> OverlayRequest<'_> {
        OverlayRequest::new(gate, revision)
    }

    fn semantic_request<'a>(
        gate: &'a Mutex<OverlayRevisionGate>,
        revision: u64,
        operation: &'a OverlayOperationState,
    ) -> OverlayRequest<'a> {
        OverlayRequest::semantic(gate, revision, operation)
    }

    fn review_payload(entry_id: i64) -> TrainingReviewPayload {
        TrainingReviewPayload {
            history_entry_id: entry_id,
            review_generation: 0,
            file_name: "sample.wav".to_string(),
            transcription_text: "text".to_string(),
            training_review_duration_seconds: 1,
        }
    }

    #[derive(Debug)]
    struct TestInitialPanelWindowBuilder {
        visible: bool,
        focused: bool,
        focusable: bool,
    }

    impl Default for TestInitialPanelWindowBuilder {
        fn default() -> Self {
            Self {
                visible: true,
                focused: true,
                focusable: true,
            }
        }
    }

    impl InitialPanelWindowBuilder for TestInitialPanelWindowBuilder {
        fn visible(mut self, visible: bool) -> Self {
            self.visible = visible;
            self
        }

        fn focused(mut self, focused: bool) -> Self {
            self.focused = focused;
            self
        }

        fn focusable(mut self, focusable: bool) -> Self {
            self.focusable = focusable;
            self
        }
    }

    fn active_review_state(
        entry_id: i64,
        mode: OverlayOwnerMode,
    ) -> (OverlayOwnerState, ReviewIdentity) {
        let mut owner = OverlayOwnerState::default();
        let generation = owner.next_generation();
        owner.commit_visible(OverlayVisibleState::Review, Some(entry_id), generation);
        owner.applied_revision = 1;
        let identity = ReviewIdentity {
            entry_id,
            generation,
        };
        owner.mode = mode;
        if mode == OverlayOwnerMode::ReviewEdit {
            owner.focus_return = Some(FocusReturnToken::Test(41));
        }
        (owner, identity)
    }

    #[derive(Default)]
    struct RecordingNative {
        calls: Vec<String>,
        fail_focusable_false: bool,
        fail_pointer_accept: bool,
        fail_cursor_ignore: bool,
        fail_prepare: bool,
        fail_emit_payload: bool,
        fail_fade: bool,
        fail_hide: bool,
        fail_hide_once: bool,
        fail_focus: bool,
        fail_release_focus: bool,
        supersede_after_focusable_true: Option<Arc<Mutex<OverlayRevisionGate>>>,
        supersede_after_focus: Option<Arc<Mutex<OverlayRevisionGate>>>,
        cancel_after_show: Option<(Arc<Mutex<OverlayRevisionGate>>, Arc<OverlayOperationState>)>,
        cancel_after_focus: Option<(Arc<Mutex<OverlayRevisionGate>>, Arc<OverlayOperationState>)>,
        cancel_after_fade: Option<(Arc<Mutex<OverlayRevisionGate>>, Arc<OverlayOperationState>)>,
        focus_owned: bool,
    }

    impl OverlayNativeAdapter for RecordingNative {
        fn set_focusable(&mut self, focusable: bool) -> Result<(), String> {
            self.calls.push(format!("focusable({focusable})"));
            if !focusable && self.fail_focusable_false {
                return Err("focusability failure".to_string());
            }
            if focusable {
                if let Some(gate) = &self.supersede_after_focusable_true {
                    lock_revision_gate(gate).reserve_request();
                }
            }
            Ok(())
        }

        fn set_ignore_cursor_events(&mut self, ignore: bool) -> Result<(), String> {
            self.calls.push(format!("cursor-ignore({ignore})"));
            if !ignore && self.fail_pointer_accept {
                return Err("pointer acceptance failure".to_string());
            }
            if ignore && self.fail_cursor_ignore {
                return Err("cursor ignore failure".to_string());
            }
            Ok(())
        }

        fn prepare_visible(&mut self, state: OverlayVisibleState) -> Result<(), String> {
            self.calls.push(format!("prepare({})", state.as_str()));
            if self.fail_prepare {
                return Err("geometry failure".to_string());
            }
            Ok(())
        }

        fn show(&mut self) -> Result<(), String> {
            self.calls.push("show".to_string());
            if let Some((gate, operation)) = &self.cancel_after_show {
                lock_revision_gate(gate).invalidate_operation(operation);
            }
            Ok(())
        }

        fn emit_overlay_state(&mut self, state: OverlayVisibleState) -> Result<(), String> {
            self.calls.push(format!("emit-state({})", state.as_str()));
            Ok(())
        }

        fn emit_review_payload(&mut self, _payload: &TrainingReviewPayload) -> Result<(), String> {
            self.calls.push("emit-payload".to_string());
            if self.fail_emit_payload {
                return Err("payload emission failure".to_string());
            }
            Ok(())
        }

        fn emit_fade(&mut self) -> Result<(), String> {
            self.calls.push("fade".to_string());
            if let Some((gate, operation)) = &self.cancel_after_fade {
                lock_revision_gate(gate).invalidate_operation(operation);
            }
            if self.fail_fade {
                return Err("fade failure".to_string());
            }
            Ok(())
        }

        fn hide(&mut self) -> Result<(), String> {
            self.calls.push("hide".to_string());
            if self.fail_hide_once {
                self.fail_hide_once = false;
                return Err("hide failure".to_string());
            }
            if self.fail_hide {
                return Err("hide failure".to_string());
            }
            Ok(())
        }

        fn capture_focus_return(&mut self) -> Result<FocusReturnToken, String> {
            self.calls.push("capture-focus".to_string());
            Ok(FocusReturnToken::Test(77))
        }

        fn release_focus(&mut self, focus_return: Option<&FocusReturnToken>) -> Result<(), String> {
            let token = match focus_return {
                Some(FocusReturnToken::Test(token)) => Some(*token),
                None => None,
                _ => return Err("unexpected focus token".to_string()),
            };
            self.calls.push(match token {
                Some(token) => format!("release-focus({token})"),
                None => "release-focus(none)".to_string(),
            });
            if self.fail_release_focus {
                return Err("focus release failure".to_string());
            }
            self.focus_owned = false;
            Ok(())
        }

        fn focus(&mut self) -> Result<(), String> {
            self.calls.push("focus".to_string());
            self.focus_owned = true;
            if let Some(gate) = &self.supersede_after_focus {
                lock_revision_gate(gate).reserve_request();
            }
            if let Some((gate, operation)) = &self.cancel_after_focus {
                lock_revision_gate(gate).invalidate_operation(operation);
            }
            if self.fail_focus {
                return Err("focus failure".to_string());
            }
            Ok(())
        }
    }

    #[test]
    fn review_commit_installs_pending_paste() {
        let gate = test_gate(0);
        let revision = lock_revision_gate(&gate).reserve_request();
        let mut owner = OverlayOwnerState::default();
        let mut native = RecordingNative::default();
        let exact_text = " exact immutable model output\n";
        let mut payload = review_payload(41);
        payload.transcription_text = exact_text.to_string();

        execute_visible_transition(
            &mut owner,
            &mut native,
            request(&gate, revision),
            OverlayVisibleState::Review,
            Some(&mut payload),
        )
        .unwrap();

        let identity = crate::training_paste::TrainingPasteIdentity {
            history_entry_id: 41,
            review_generation: payload.review_generation,
        };
        assert_eq!(
            owner.training_paste.confirm_plan(identity),
            Ok(crate::training_paste::ConfirmPlan::PersistThenPaste)
        );
        owner
            .training_paste
            .mark_confirm_persisted(identity)
            .unwrap();
        assert_eq!(
            owner.training_paste.text_for_paste(identity),
            Ok(exact_text)
        );
        assert_eq!(
            owner.active_review.unwrap().generation,
            payload.review_generation
        );
    }

    #[test]
    fn failed_review_payload_emission_does_not_install_pending_paste() {
        let gate = test_gate(0);
        let revision = lock_revision_gate(&gate).reserve_request();
        let mut owner = OverlayOwnerState::default();
        let mut native = RecordingNative {
            fail_emit_payload: true,
            ..Default::default()
        };
        let mut payload = review_payload(41);

        assert!(execute_visible_transition(
            &mut owner,
            &mut native,
            request(&gate, revision),
            OverlayVisibleState::Review,
            Some(&mut payload),
        )
        .is_err());

        assert!(!owner.training_paste.has_pending());
    }

    #[test]
    fn terminal_owner_commits_discard_pending_paste() {
        for terminal in ["non-review", "fading", "hidden"] {
            let mut owner = OverlayOwnerState::default();
            let identity = crate::training_paste::TrainingPasteIdentity {
                history_entry_id: 41,
                review_generation: 1,
            };
            owner
                .training_paste
                .replace(identity, "must never survive terminal state".to_string());

            match terminal {
                "non-review" => owner.commit_visible(
                    OverlayVisibleState::Recording,
                    None,
                    owner.next_generation(),
                ),
                "fading" => owner.commit_fading(owner.next_generation()),
                "hidden" => owner.commit_terminal_hidden(owner.next_generation()),
                _ => unreachable!(),
            }

            assert!(!owner.training_paste.has_pending(), "terminal={terminal}");
        }
    }

    #[test]
    fn overlay_owner_debug_redacts_pending_transcription() {
        let mut owner = OverlayOwnerState::default();
        let distinctive = "owner debug must not contain this transcription";
        owner.training_paste.replace(
            crate::training_paste::TrainingPasteIdentity {
                history_entry_id: 41,
                review_generation: 1,
            },
            distinctive.to_string(),
        );

        assert!(!format!("{owner:?}").contains(distinctive));
    }

    #[test]
    fn confirm_persists_restores_focus_pastes_exact_text_and_dismisses() {
        let gate = test_gate(1);
        let (mut owner, review_identity) = active_review_state(41, OverlayOwnerMode::ReviewEdit);
        let paste_identity = crate::training_paste::TrainingPasteIdentity {
            history_entry_id: review_identity.entry_id,
            review_generation: review_identity.generation,
        };
        let exact_text = " exact immutable model output\n";
        owner
            .training_paste
            .replace(paste_identity, exact_text.to_string());
        let operation = OverlayOperationState::default();
        let revision = admit_semantic_revision(&gate, &owner, review_identity, &operation).unwrap();
        let request = semantic_request(&gate, revision, &operation);
        let mut native = RecordingNative {
            focus_owned: true,
            ..Default::default()
        };
        let mut persistence_calls = 0;
        let mut pasted_text = None;

        let fading_generation = execute_training_review_decision(
            &mut owner,
            &mut native,
            request,
            review_identity,
            TrainingReviewDecision::Confirm,
            || {
                persistence_calls += 1;
                Ok(())
            },
            |text, native| {
                assert!(native.calls.starts_with(&[
                    "focusable(false)".to_string(),
                    "release-focus(41)".to_string(),
                    "cursor-ignore(false)".to_string(),
                    "prepare(review)".to_string(),
                    "show".to_string(),
                ]));
                pasted_text = Some(text);
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(persistence_calls, 1);
        assert_eq!(pasted_text.as_deref(), Some(exact_text));
        assert_eq!(owner.mode, OverlayOwnerMode::Fading);
        assert_eq!(owner.generation, fading_generation);
        assert!(!owner.training_paste.has_pending());
        assert!(native
            .calls
            .ends_with(&["cursor-ignore(true)".to_string(), "fade".to_string(),]));
        assert!(!native.focus_owned);
    }

    #[test]
    fn rejected_stale_persistence_never_pastes_or_consumes_pending_text() {
        let gate = test_gate(1);
        let (mut owner, review_identity) =
            active_review_state(41, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let paste_identity = crate::training_paste::TrainingPasteIdentity {
            history_entry_id: review_identity.entry_id,
            review_generation: review_identity.generation,
        };
        owner
            .training_paste
            .replace(paste_identity, "must remain held".to_string());
        let operation = OverlayOperationState::default();
        let revision = admit_semantic_revision(&gate, &owner, review_identity, &operation).unwrap();
        let request = semantic_request(&gate, revision, &operation);
        let mut native = RecordingNative::default();
        let mut paste_calls = 0;

        let result = execute_training_review_decision(
            &mut owner,
            &mut native,
            request,
            review_identity,
            TrainingReviewDecision::Confirm,
            || Err("training candidate is no longer pending".to_string()),
            |_text, _native| {
                paste_calls += 1;
                Ok(())
            },
        );

        assert!(result.is_err());
        assert_eq!(paste_calls, 0);
        assert_eq!(
            owner.training_paste.confirm_plan(paste_identity),
            Ok(crate::training_paste::ConfirmPlan::PersistThenPaste)
        );
        assert_eq!(
            owner.mode,
            OverlayOwnerMode::Visible(OverlayVisibleState::Review)
        );
        assert!(native.calls.is_empty());
    }

    #[test]
    fn correction_persists_then_pastes_only_exact_corrected_text() {
        let gate = test_gate(1);
        let (mut owner, review_identity) = active_review_state(41, OverlayOwnerMode::ReviewEdit);
        let paste_identity = crate::training_paste::TrainingPasteIdentity {
            history_entry_id: review_identity.entry_id,
            review_generation: review_identity.generation,
        };
        let original = "immutable model output";
        let corrected = "exact corrected output\n";
        owner
            .training_paste
            .replace(paste_identity, original.to_string());
        let operation = OverlayOperationState::default();
        let revision = admit_semantic_revision(&gate, &owner, review_identity, &operation).unwrap();
        let request = semantic_request(&gate, revision, &operation);
        let mut native = RecordingNative {
            focus_owned: true,
            ..Default::default()
        };
        let mut persistence_calls = 0;
        let mut pasted_text = None;

        execute_training_review_decision(
            &mut owner,
            &mut native,
            request,
            review_identity,
            TrainingReviewDecision::Corrected(corrected.to_string()),
            || {
                persistence_calls += 1;
                Ok(())
            },
            |text, _native| {
                pasted_text = Some(text);
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(persistence_calls, 1);
        assert_eq!(pasted_text.as_deref(), Some(corrected));
        assert_ne!(pasted_text.as_deref(), Some(original));
        assert_eq!(owner.mode, OverlayOwnerMode::Fading);
        assert!(!owner.training_paste.has_pending());
    }

    #[test]
    fn failed_confirm_paste_restores_display_and_retry_skips_persistence() {
        let gate = test_gate(1);
        let (mut owner, review_identity) = active_review_state(41, OverlayOwnerMode::ReviewEdit);
        let paste_identity = crate::training_paste::TrainingPasteIdentity {
            history_entry_id: review_identity.entry_id,
            review_generation: review_identity.generation,
        };
        owner
            .training_paste
            .replace(paste_identity, "retry exact text".to_string());
        let mut persistence_calls = 0;
        let mut paste_calls = 0;

        let first_operation = OverlayOperationState::default();
        let first_revision =
            admit_semantic_revision(&gate, &owner, review_identity, &first_operation).unwrap();
        let first_request = semantic_request(&gate, first_revision, &first_operation);
        let mut first_native = RecordingNative {
            focus_owned: true,
            ..Default::default()
        };
        let first_error = execute_training_review_decision(
            &mut owner,
            &mut first_native,
            first_request,
            review_identity,
            TrainingReviewDecision::Confirm,
            || {
                persistence_calls += 1;
                Ok(())
            },
            |_text, _native| {
                paste_calls += 1;
                Err("injected paste failure".to_string())
            },
        )
        .unwrap_err();
        settle_transition_error(&mut owner, first_request, &first_error);

        assert_eq!(
            owner.mode,
            OverlayOwnerMode::Visible(OverlayVisibleState::Review)
        );
        assert_eq!(
            owner.training_paste.confirm_plan(paste_identity),
            Ok(crate::training_paste::ConfirmPlan::RetryPaste)
        );

        let retry_operation = OverlayOperationState::default();
        let retry_revision =
            admit_semantic_revision(&gate, &owner, review_identity, &retry_operation).unwrap();
        let retry_request = semantic_request(&gate, retry_revision, &retry_operation);
        let mut retry_native = RecordingNative::default();
        execute_training_review_decision(
            &mut owner,
            &mut retry_native,
            retry_request,
            review_identity,
            TrainingReviewDecision::Confirm,
            || {
                persistence_calls += 1;
                Ok(())
            },
            |text, _native| {
                paste_calls += 1;
                assert_eq!(text, "retry exact text");
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(persistence_calls, 1);
        assert_eq!(paste_calls, 2);
        assert_eq!(owner.mode, OverlayOwnerMode::Fading);
        assert!(!owner.training_paste.has_pending());
    }

    #[test]
    fn retry_outcome_requires_restored_display_or_completed_paste() {
        let (mut owner, review_identity) = active_review_state(41, OverlayOwnerMode::ReviewEdit);
        let paste_identity = crate::training_paste::TrainingPasteIdentity {
            history_entry_id: review_identity.entry_id,
            review_generation: review_identity.generation,
        };
        owner
            .training_paste
            .replace(paste_identity, "held output".to_string());

        assert_eq!(
            training_review_failure_outcome(&owner, review_identity),
            None
        );
        owner
            .training_paste
            .mark_confirm_persisted(paste_identity)
            .unwrap();
        assert_eq!(
            training_review_failure_outcome(&owner, review_identity),
            None
        );

        owner.set_review_display_mode(review_identity).unwrap();
        assert_eq!(
            training_review_failure_outcome(&owner, review_identity),
            Some(TrainingReviewActionOutcome::RetryRequired)
        );

        owner
            .training_paste
            .mark_paste_succeeded(paste_identity)
            .unwrap();
        owner.mode = OverlayOwnerMode::ReviewEdit;
        assert_eq!(
            training_review_failure_outcome(&owner, review_identity),
            Some(TrainingReviewActionOutcome::RetryRequired)
        );
    }

    #[test]
    fn final_review_disabled_show_from_review_edit_commits_terminal_hidden_state() {
        let gate = test_gate(1);
        let revision = lock_revision_gate(&gate).reserve_request();
        let (mut owner, _) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut native = RecordingNative {
            focus_owned: true,
            ..Default::default()
        };

        execute_show_transition(
            &mut owner,
            &mut native,
            request(&gate, revision),
            OverlayVisibleState::Recording,
            OverlayStyle::None,
        )
        .expect("disabled terminal transition");

        assert_eq!(
            native.calls,
            [
                "focusable(false)",
                "release-focus(41)",
                "cursor-ignore(true)",
                "hide",
            ]
        );
        assert!(!native.focus_owned);
        assert_eq!(owner.mode, OverlayOwnerMode::Hidden);
        assert_eq!(owner.active_review, None);
        assert_eq!(owner.focus_return, None);
        assert_eq!(owner.cleanup_focus_return, None);
        assert_eq!(owner.applied_revision, revision);
        assert_eq!(lock_revision_gate(&gate).latest_revision, revision);
    }

    #[test]
    fn final_review_disabled_failure_with_successful_immediate_cleanup_commits_terminal_hidden() {
        let gate = test_gate(1);
        let revision = lock_revision_gate(&gate).reserve_request();
        let (mut owner, _) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut native = RecordingNative {
            fail_hide_once: true,
            focus_owned: true,
            ..Default::default()
        };

        let request = request(&gate, revision);
        let error = execute_show_transition(
            &mut owner,
            &mut native,
            request,
            OverlayVisibleState::Recording,
            OverlayStyle::None,
        )
        .expect_err("first native hide failure");

        assert!(!error.cleanup_failed);
        assert_eq!(
            error.cleanup_settlement,
            CleanupSettlementIntent::CommitTerminalHidden { generation: 2 }
        );
        settle_transition_error(&mut owner, request, &error);
        assert_eq!(owner.mode, OverlayOwnerMode::Hidden);
        assert_eq!(owner.active_review, None);
        assert_eq!(owner.focus_return, None);
        assert_eq!(owner.cleanup_focus_return, None);
        assert_eq!(owner.applied_revision, revision);
    }

    #[test]
    fn final_review_disabled_terminal_failure_does_not_claim_success() {
        let gate = test_gate(1);
        let revision = lock_revision_gate(&gate).reserve_request();
        let (mut owner, identity) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut native = RecordingNative {
            fail_hide: true,
            focus_owned: true,
            ..Default::default()
        };

        let request = request(&gate, revision);
        let error = execute_show_transition(
            &mut owner,
            &mut native,
            request,
            OverlayVisibleState::Recording,
            OverlayStyle::None,
        )
        .expect_err("persistent native hide failure");

        assert!(error.cleanup_failed);
        assert_eq!(
            error.cleanup_settlement,
            CleanupSettlementIntent::CommitTerminalHidden { generation: 2 }
        );
        settle_transition_error(&mut owner, request, &error);
        assert_eq!(owner.mode, OverlayOwnerMode::ReviewEdit);
        assert_eq!(owner.active_review, Some(identity));
        assert_eq!(owner.applied_revision, 1);
        assert_ne!(owner.applied_revision, revision);

        let guard = lock_revision_gate(&gate)
            .claim_cleanup_retry(
                revision,
                CleanupSettlementIntent::CommitTerminalHidden { generation: 2 },
            )
            .expect("disabled failure remains eligible for guarded cleanup");
        native.fail_hide = false;
        let focus_return = owner.focus_return_for_release();
        assert_eq!(
            execute_revision_guarded_cleanup_retry(
                &mut native,
                &gate,
                guard,
                focus_return.as_ref(),
            ),
            Ok(CleanupRetryOutcome::Completed)
        );
        settle_cleanup_retry_success(&mut owner, &gate, guard);
        assert_eq!(owner.applied_revision, revision);
        assert_eq!(owner.mode, OverlayOwnerMode::Hidden);
        assert_eq!(owner.active_review, None);
        assert_eq!(owner.focus_return, None);
        assert_eq!(owner.cleanup_focus_return, None);
    }

    #[test]
    fn timeout_authorization_accepts_exact_active_review_without_pending_revision() {
        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let mut mutation_calls = 0;

        let result = authorize_training_review_timeout_state(&gate, &mut owner, identity, || {
            assert!(gate.try_lock().is_ok());
            mutation_calls += 1;
            Ok::<_, String>(())
        });

        assert_eq!(result, Ok(()));
        assert_eq!(mutation_calls, 1);
    }

    #[test]
    fn successful_timeout_authorization_consumes_pending_paste_before_dismiss() {
        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        owner.training_paste.replace(
            crate::training_paste::TrainingPasteIdentity {
                history_entry_id: identity.entry_id,
                review_generation: identity.generation,
            },
            "must never paste after timeout".to_string(),
        );
        assert!(owner.training_paste.has_pending());

        authorize_training_review_timeout_state(
            &gate,
            &mut owner,
            identity,
            || Ok::<_, String>(()),
        )
        .expect("authorize exact timeout");

        assert!(!owner.training_paste.has_pending());
    }

    #[test]
    fn failed_timeout_persistence_preserves_pending_paste_for_retry() {
        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        owner.training_paste.replace(
            crate::training_paste::TrainingPasteIdentity {
                history_entry_id: identity.entry_id,
                review_generation: identity.generation,
            },
            "retry after persistence failure".to_string(),
        );

        let result = authorize_training_review_timeout_state(&gate, &mut owner, identity, || {
            Err::<(), _>("database unavailable".to_string())
        });

        assert_eq!(result, Err("database unavailable".to_string()));
        assert!(owner.training_paste.has_pending());
    }

    #[test]
    fn timeout_authorization_rejects_stale_owner_states_without_history_mutation() {
        let cases = [
            "hidden",
            "fading",
            "replaced",
            "stale-generation",
            "pending-newer",
        ];
        for case in cases {
            let gate = test_gate(1);
            let (base_owner, identity) =
                active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
            let mut owner = base_owner;
            let identity = match case {
                "hidden" => {
                    owner.commit_terminal_hidden(owner.next_generation());
                    identity
                }
                "fading" => {
                    owner.commit_fading(owner.next_generation());
                    identity
                }
                "replaced" => {
                    let replacement_generation = owner.next_generation();
                    owner.commit_visible(
                        OverlayVisibleState::Review,
                        Some(8),
                        replacement_generation,
                    );
                    ReviewIdentity {
                        entry_id: identity.entry_id,
                        generation: identity.generation,
                    }
                }
                "stale-generation" => ReviewIdentity {
                    entry_id: identity.entry_id,
                    generation: identity.generation.saturating_add(1),
                },
                "pending-newer" => {
                    lock_revision_gate(&gate).reserve_request();
                    identity
                }
                _ => unreachable!(),
            };
            let mut mutation_calls = 0;

            let result =
                authorize_training_review_timeout_state(&gate, &mut owner, identity, || {
                    mutation_calls += 1;
                    Ok::<_, String>(())
                });

            assert!(result.is_err(), "{case} must be rejected");
            assert_eq!(mutation_calls, 0, "{case} must not mutate history");
        }
    }

    #[test]
    fn final_review_linux_post_init_failure_retains_layer_ownership() {
        let events = std::cell::RefCell::new(Vec::new());
        let active = std::cell::Cell::new(false);
        let outcome = initialize_owned_layer_shell(
            || events.borrow_mut().push("init"),
            || {
                events.borrow_mut().push("mark-active");
                active.set(true);
            },
            || {
                events.borrow_mut().push("configure");
                Err("configuration readback failure".to_string())
            },
        );

        assert_eq!(*events.borrow(), ["init", "mark-active", "configure"]);
        assert_eq!(
            outcome,
            LayerShellInitialization::InitializedConfigurationFailed(
                "configuration readback failure".to_string()
            )
        );
        assert!(outcome.owns_layer_surface());
        assert!(active.get());
        assert_eq!(
            gtk_window_semantics(active.get()),
            GtkWindowSemantics::LayerShell
        );

        let gate = test_gate(1);
        let mut owner = OverlayOwnerState::default();
        let mut native = RecordingNative {
            fail_prepare: true,
            ..Default::default()
        };
        assert!(execute_visible_transition(
            &mut owner,
            &mut native,
            request(&gate, 1),
            OverlayVisibleState::Recording,
            None,
        )
        .is_err());
        assert!(!native.calls.iter().any(|call| call == "show"));
        assert!(native.calls.contains(&"cursor-ignore(true)".to_string()));
        assert!(native.calls.contains(&"hide".to_string()));
        assert_eq!(owner.mode, OverlayOwnerMode::Hidden);
    }

    #[test]
    fn final_review_macos_initial_panel_builder_is_hidden_and_unfocused() {
        let builder = apply_initial_panel_window_intent(TestInitialPanelWindowBuilder::default());

        assert!(!builder.visible);
        assert!(!builder.focused);
        assert!(!builder.focusable);
    }

    #[test]
    fn display_and_edit_select_platform_keyboard_intents() {
        assert_eq!(
            overlay_focus_intent(false),
            OverlayFocusIntent {
                window_focusable: false,
                layer_shell_keyboard: LayerShellKeyboardIntent::None,
            }
        );
        assert_eq!(
            overlay_focus_intent(true),
            OverlayFocusIntent {
                window_focusable: true,
                layer_shell_keyboard: LayerShellKeyboardIntent::OnDemand,
            }
        );
    }

    #[test]
    fn platform_focus_pointer_and_geometry_intents_select_direct_adapters() {
        let review_size = (OVERLAY_REVIEW_WIDTH as i32, OVERLAY_REVIEW_HEIGHT as i32);
        assert_eq!(
            direct_platform_intent(
                DirectNativePlatform::MacOsPanel,
                true,
                false,
                OverlayVisibleState::Review,
            ),
            DirectPlatformIntent::macos(true, false, review_size)
        );
        assert_eq!(
            direct_platform_intent(
                DirectNativePlatform::Gtk,
                false,
                true,
                OverlayVisibleState::Review,
            ),
            DirectPlatformIntent::gtk(false, true, review_size)
        );
        assert_eq!(
            direct_platform_intent(
                DirectNativePlatform::Win32,
                false,
                true,
                OverlayVisibleState::Review,
            ),
            DirectPlatformIntent::win32(false, true, review_size)
        );
    }

    #[test]
    fn owner_state_preserves_recording_streaming_and_review_geometry() {
        let mut owner = OverlayOwnerState::default();
        owner.commit_visible(OverlayVisibleState::Recording, None, 1);
        assert_eq!(owner_overlay_dimensions(&owner), Some((256.0, 46.0)));
        owner.commit_visible(OverlayVisibleState::Streaming, None, 2);
        assert_eq!(owner_overlay_dimensions(&owner), Some((400.0, 120.0)));
        owner.commit_visible(OverlayVisibleState::Review, Some(7), 3);
        assert_eq!(owner_overlay_dimensions(&owner), Some((480.0, 360.0)));
        owner.mode = OverlayOwnerMode::ReviewEdit;
        assert_eq!(owner_overlay_dimensions(&owner), Some((480.0, 360.0)));
        owner.mode = OverlayOwnerMode::Fading;
        assert_eq!(owner_overlay_dimensions(&owner), None);
    }

    #[test]
    fn monitor_hit_test_uses_half_open_physical_bounds() {
        let position = PhysicalPosition::new(-2560, -200);
        let size = PhysicalSize::new(2560, 1440);
        assert!(is_mouse_within_monitor((-2560, -200), &position, &size));
        assert!(is_mouse_within_monitor((-1, 1239), &position, &size));
        assert!(!is_mouse_within_monitor((0, 0), &position, &size));
        assert!(!is_mouse_within_monitor((-1, 1240), &position, &size));
    }

    #[test]
    fn visible_transition_is_non_focusable_pointer_interactive_and_commits_last() {
        let gate = test_gate(1);
        let mut owner = OverlayOwnerState::default();
        let mut native = RecordingNative::default();
        execute_visible_transition(
            &mut owner,
            &mut native,
            request(&gate, 1),
            OverlayVisibleState::Recording,
            None,
        )
        .expect("visible transition");

        assert_eq!(
            native.calls,
            [
                "focusable(false)",
                "release-focus(none)",
                "cursor-ignore(false)",
                "prepare(recording)",
                "show",
                "emit-state(recording)",
            ]
        );
        assert_eq!(
            owner.mode,
            OverlayOwnerMode::Visible(OverlayVisibleState::Recording)
        );
        assert_eq!(owner.applied_revision, 1);
    }

    #[test]
    fn visible_failure_never_shows_and_fails_closed() {
        let gate = test_gate(1);
        let mut owner = OverlayOwnerState::default();
        let mut native = RecordingNative {
            fail_focusable_false: true,
            ..Default::default()
        };
        let error = execute_visible_transition(
            &mut owner,
            &mut native,
            request(&gate, 1),
            OverlayVisibleState::Recording,
            None,
        )
        .expect_err("focusability failure");

        assert!(error.cleanup_failed);
        assert!(!native.calls.iter().any(|call| call == "show"));
        assert_eq!(
            native.calls,
            [
                "focusable(false)",
                "focusable(false)",
                "release-focus(none)",
                "cursor-ignore(true)",
                "hide",
            ]
        );
        assert_eq!(owner.mode, OverlayOwnerMode::Hidden);
    }

    #[test]
    fn pending_replacement_prevents_semantic_revision_admission() {
        let gate = test_gate(2);
        let (owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = OverlayOperationState::default();

        let result = admit_semantic_revision(&gate, &owner, identity, &operation);

        assert!(result.is_err());
        assert_eq!(operation.revision.load(Ordering::SeqCst), 0);
        assert_eq!(lock_revision_gate(&gate).latest_revision, 2);
    }

    #[test]
    fn stale_identity_does_not_reserve_a_semantic_revision() {
        let gate = test_gate(1);
        let (owner, identity) =
            active_review_state(8, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = OverlayOperationState::default();
        let stale = ReviewIdentity {
            entry_id: 7,
            generation: identity.generation,
        };

        assert!(admit_semantic_revision(&gate, &owner, stale, &operation).is_err());
        assert_eq!(lock_revision_gate(&gate).latest_revision, 1);
        assert_eq!(operation.revision.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn old_card_command_cannot_suppress_pending_replacement_review() {
        let gate = test_gate(1);
        let (mut owner, old_identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let replacement_revision = lock_revision_gate(&gate).reserve_request();
        let stale_operation = OverlayOperationState::default();
        assert!(admit_semantic_revision(&gate, &owner, old_identity, &stale_operation).is_err());
        assert_eq!(
            lock_revision_gate(&gate).latest_revision,
            replacement_revision
        );

        let mut replacement = review_payload(8);
        let mut native = RecordingNative::default();
        execute_visible_transition(
            &mut owner,
            &mut native,
            request(&gate, replacement_revision),
            OverlayVisibleState::Review,
            Some(&mut replacement),
        )
        .expect("replacement remains admitted");
        assert_eq!(owner.active_review.map(|review| review.entry_id), Some(8));
        assert_eq!(owner.applied_revision, replacement_revision);
    }

    #[test]
    fn timeout_invalidation_and_final_commit_are_mutually_exclusive() {
        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = Arc::new(OverlayOperationState::default());
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let mut native = RecordingNative {
            cancel_after_focus: Some((gate.clone(), operation.clone())),
            ..Default::default()
        };

        let result = execute_edit_transition(
            &mut owner,
            &mut native,
            semantic_request(&gate, revision, &operation),
            identity,
        );
        assert!(result.is_err());
        assert_eq!(operation.status.load(Ordering::SeqCst), OPERATION_CANCELLED);
        assert_ne!(owner.mode, OverlayOwnerMode::ReviewEdit);

        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(9, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = OverlayOperationState::default();
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let mut native = RecordingNative::default();
        execute_edit_transition(
            &mut owner,
            &mut native,
            semantic_request(&gate, revision, &operation),
            identity,
        )
        .expect("commit wins");
        assert_eq!(
            lock_revision_gate(&gate).invalidate_operation(&operation),
            OperationCancellationOutcome::AlreadyCommitted
        );
        assert_eq!(operation.status.load(Ordering::SeqCst), OPERATION_COMMITTED);
        assert_eq!(owner.mode, OverlayOwnerMode::ReviewEdit);
    }

    #[test]
    fn failed_and_cancelled_edit_release_captured_focus_without_commit() {
        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = OverlayOperationState::default();
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let mut failed_native = RecordingNative {
            fail_focus: true,
            ..Default::default()
        };
        let result = execute_edit_transition(
            &mut owner,
            &mut failed_native,
            semantic_request(&gate, revision, &operation),
            identity,
        );
        assert!(result.is_err());
        assert!(!failed_native.focus_owned);
        assert!(failed_native
            .calls
            .contains(&"release-focus(77)".to_string()));
        assert_ne!(owner.mode, OverlayOwnerMode::ReviewEdit);

        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(8, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = Arc::new(OverlayOperationState::default());
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let mut cancelled_native = RecordingNative {
            cancel_after_focus: Some((gate.clone(), operation.clone())),
            ..Default::default()
        };
        assert!(execute_edit_transition(
            &mut owner,
            &mut cancelled_native,
            semantic_request(&gate, revision, &operation),
            identity,
        )
        .is_err());
        assert!(!cancelled_native.focus_owned);
        assert!(cancelled_native
            .calls
            .contains(&"release-focus(77)".to_string()));
        assert_ne!(owner.mode, OverlayOwnerMode::ReviewEdit);
    }

    #[test]
    fn failed_edit_cleanup_retains_captured_focus_for_guarded_retry() {
        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = OverlayOperationState::default();
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let request = semantic_request(&gate, revision, &operation);
        let mut native = RecordingNative {
            fail_focus: true,
            fail_release_focus: true,
            ..Default::default()
        };

        let error = execute_edit_transition(&mut owner, &mut native, request, identity)
            .expect_err("focus release fails");
        assert!(error.cleanup_failed);
        settle_transition_error(&mut owner, request, &error);
        assert_eq!(owner.cleanup_focus_return, Some(FocusReturnToken::Test(77)));

        let guard = lock_revision_gate(&gate)
            .claim_cleanup_retry(revision, CleanupSettlementIntent::PreserveRetryableState)
            .expect("guarded retry");
        native.fail_release_focus = false;
        native.fail_focus = false;
        native.calls.clear();
        native.focus_owned = true;
        let focus_return = owner.focus_return_for_release();
        assert_eq!(
            execute_revision_guarded_cleanup_retry(
                &mut native,
                &gate,
                guard,
                focus_return.as_ref(),
            ),
            Ok(CleanupRetryOutcome::Completed)
        );
        assert!(native.calls.contains(&"release-focus(77)".to_string()));
        assert!(!native.focus_owned);
        assert_ne!(owner.mode, OverlayOwnerMode::ReviewEdit);
    }

    #[test]
    fn superseded_edit_cleanup_preserves_focus_token_for_newer_transition() {
        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = OverlayOperationState::default();
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let edit_request = semantic_request(&gate, revision, &operation);
        let mut native = RecordingNative {
            supersede_after_focus: Some(gate.clone()),
            fail_release_focus: true,
            ..Default::default()
        };

        let error = execute_edit_transition(&mut owner, &mut native, edit_request, identity)
            .expect_err("newer request supersedes Edit commit and focus release fails");
        assert!(error.cleanup_failed);
        settle_transition_error(&mut owner, edit_request, &error);

        assert_eq!(owner.applied_revision, 1, "stale Edit must not commit");
        assert_ne!(owner.mode, OverlayOwnerMode::ReviewEdit);
        assert_eq!(
            owner.cleanup_focus_return,
            Some(FocusReturnToken::Test(77)),
            "newer transition still needs the captured target to release native focus"
        );

        let mut newer_native = RecordingNative {
            focus_owned: true,
            ..Default::default()
        };
        let newer_revision = lock_revision_gate(&gate).latest_revision;
        execute_visible_transition(
            &mut owner,
            &mut newer_native,
            request(&gate, newer_revision),
            OverlayVisibleState::Recording,
            None,
        )
        .expect("real newer transition consumes superseded Edit focus token");

        let release_index = newer_native
            .calls
            .iter()
            .position(|call| call == "release-focus(77)")
            .expect("newer transition releases captured focus");
        let prepare_index = newer_native
            .calls
            .iter()
            .position(|call| call == "prepare(recording)")
            .expect("newer transition prepares its own visible state");
        assert!(
            release_index < prepare_index,
            "focus release must precede native preparation and owner commit"
        );
        assert!(newer_native
            .calls
            .contains(&"release-focus(77)".to_string()));
        assert!(!newer_native.focus_owned);
        assert_eq!(
            owner.mode,
            OverlayOwnerMode::Visible(OverlayVisibleState::Recording)
        );
        assert_eq!(owner.applied_revision, newer_revision);
        assert_eq!(owner.cleanup_focus_return, None);
    }

    #[test]
    fn supersession_between_focusability_and_focus_rolls_back_without_focus() {
        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = OverlayOperationState::default();
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let mut native = RecordingNative {
            supersede_after_focusable_true: Some(gate.clone()),
            ..Default::default()
        };

        assert!(execute_edit_transition(
            &mut owner,
            &mut native,
            semantic_request(&gate, revision, &operation),
            identity,
        )
        .is_err());
        assert!(!native.calls.iter().any(|call| call == "focus"));
        assert!(native.calls.contains(&"release-focus(77)".to_string()));
        assert_ne!(owner.mode, OverlayOwnerMode::ReviewEdit);
    }

    #[test]
    fn restore_dismiss_and_replacement_release_focus_before_owner_commit() {
        let gate = test_gate(1);
        let (mut restore_owner, restore_identity) =
            active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut restore_native = RecordingNative {
            focus_owned: true,
            ..Default::default()
        };
        execute_restore_transition(
            &mut restore_owner,
            &mut restore_native,
            request(&gate, 1),
            restore_identity,
        )
        .expect("restore");
        let release = restore_native
            .calls
            .iter()
            .position(|call| call == "release-focus(41)")
            .expect("release");
        let prepare = restore_native
            .calls
            .iter()
            .position(|call| call == "prepare(review)")
            .expect("prepare");
        assert!(release < prepare);
        assert!(!restore_native.focus_owned);
        assert_eq!(
            restore_owner.mode,
            OverlayOwnerMode::Visible(OverlayVisibleState::Review)
        );
        assert_eq!(restore_owner.focus_return, None);

        let gate = test_gate(1);
        let (mut dismiss_owner, dismiss_identity) =
            active_review_state(8, OverlayOwnerMode::ReviewEdit);
        let mut dismiss_native = RecordingNative {
            focus_owned: true,
            ..Default::default()
        };
        execute_dismiss_transition(
            &mut dismiss_owner,
            &mut dismiss_native,
            request(&gate, 1),
            dismiss_identity,
        )
        .expect("dismiss");
        let release = dismiss_native
            .calls
            .iter()
            .position(|call| call == "release-focus(41)")
            .expect("release");
        let fade = dismiss_native
            .calls
            .iter()
            .position(|call| call == "fade")
            .expect("fade");
        assert!(release < fade);
        assert!(!dismiss_native.focus_owned);
        assert_eq!(dismiss_owner.mode, OverlayOwnerMode::Fading);

        let gate = test_gate(1);
        let (mut replacement_owner, _) = active_review_state(9, OverlayOwnerMode::ReviewEdit);
        let mut replacement_native = RecordingNative {
            focus_owned: true,
            ..Default::default()
        };
        let mut payload = review_payload(10);
        execute_visible_transition(
            &mut replacement_owner,
            &mut replacement_native,
            request(&gate, 1),
            OverlayVisibleState::Review,
            Some(&mut payload),
        )
        .expect("replacement");
        let release = replacement_native
            .calls
            .iter()
            .position(|call| call == "release-focus(41)")
            .expect("release");
        let payload_emit = replacement_native
            .calls
            .iter()
            .position(|call| call == "emit-payload")
            .expect("payload");
        assert!(release < payload_emit);
        assert!(!replacement_native.focus_owned);
        assert_eq!(
            replacement_owner
                .active_review
                .map(|review| review.entry_id),
            Some(10)
        );
    }

    #[test]
    fn restore_failure_retains_focus_token_and_retry_reshows() {
        let gate = test_gate(1);
        let (mut owner, identity) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut native = RecordingNative {
            fail_pointer_accept: true,
            focus_owned: true,
            ..Default::default()
        };
        let first =
            execute_restore_transition(&mut owner, &mut native, request(&gate, 1), identity);
        assert!(first.is_err());
        assert_eq!(owner.focus_return, Some(FocusReturnToken::Test(41)));
        assert!(native.calls.contains(&"hide".to_string()));

        native.fail_pointer_accept = false;
        native.calls.clear();
        let revision = lock_revision_gate(&gate).reserve_request();
        execute_restore_transition(&mut owner, &mut native, request(&gate, revision), identity)
            .expect("retry");
        assert!(native.calls.contains(&"show".to_string()));
        assert_eq!(
            owner.mode,
            OverlayOwnerMode::Visible(OverlayVisibleState::Review)
        );
        assert_eq!(owner.focus_return, None);
    }

    #[test]
    fn dismiss_failure_retains_identity_and_retry_succeeds() {
        let gate = test_gate(1);
        let (mut owner, identity) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut native = RecordingNative {
            fail_fade: true,
            focus_owned: true,
            ..Default::default()
        };
        let first =
            execute_dismiss_transition(&mut owner, &mut native, request(&gate, 1), identity);
        assert!(first.is_err());
        assert!(owner.is_active_review(identity));
        assert_eq!(owner.focus_return, Some(FocusReturnToken::Test(41)));

        native.fail_fade = false;
        let revision = lock_revision_gate(&gate).reserve_request();
        execute_dismiss_transition(&mut owner, &mut native, request(&gate, revision), identity)
            .expect("retry");
        assert_eq!(owner.mode, OverlayOwnerMode::Fading);
        assert_eq!(owner.active_review, None);
    }

    #[test]
    fn cleanup_aggregates_failures_and_guarded_retry_runs_once() {
        let gate = test_gate(7);
        let operation = OverlayOperationState::default();
        operation.revision.store(7, Ordering::SeqCst);
        let successor = match lock_revision_gate(&gate).invalidate_operation(&operation) {
            OperationCancellationOutcome::Invalidated(successor) => successor,
            outcome => panic!("unexpected cancellation outcome: {outcome:?}"),
        };
        let guard = lock_revision_gate(&gate)
            .claim_cleanup_retry(7, CleanupSettlementIntent::PreserveRetryableState)
            .expect("successor guard");
        assert_eq!(guard.guard_revision, successor.successor_revision);
        assert!(lock_revision_gate(&gate)
            .claim_cleanup_retry(7, CleanupSettlementIntent::PreserveRetryableState)
            .is_none());

        let mut failing = RecordingNative {
            fail_focusable_false: true,
            fail_cursor_ignore: true,
            fail_hide: true,
            ..Default::default()
        };
        let failures = safe_hide_after_failure(&mut failing, None).expect_err("cleanup failures");
        assert_eq!(
            failures.focusability.as_deref(),
            Some("focusability failure")
        );
        assert_eq!(
            failures.cursor_ignore.as_deref(),
            Some("cursor ignore failure")
        );
        assert_eq!(failures.hide.as_deref(), Some("hide failure"));

        let mut retry = RecordingNative::default();
        assert_eq!(
            execute_revision_guarded_cleanup_retry(&mut retry, &gate, guard, None),
            Ok(CleanupRetryOutcome::Completed)
        );
        assert_eq!(
            retry.calls,
            [
                "focusable(false)",
                "release-focus(none)",
                "cursor-ignore(true)",
                "hide",
            ]
        );
    }

    #[test]
    fn real_newer_request_suppresses_cancellation_successor_cleanup() {
        let gate = test_gate(7);
        let operation = OverlayOperationState::default();
        operation.revision.store(7, Ordering::SeqCst);
        assert!(matches!(
            lock_revision_gate(&gate).invalidate_operation(&operation),
            OperationCancellationOutcome::Invalidated(_)
        ));
        let guard = lock_revision_gate(&gate)
            .claim_cleanup_retry(7, CleanupSettlementIntent::PreserveRetryableState)
            .expect("guard");
        lock_revision_gate(&gate).reserve_request();

        let mut native = RecordingNative::default();
        assert_eq!(
            execute_revision_guarded_cleanup_retry(&mut native, &gate, guard, None),
            Ok(CleanupRetryOutcome::SkippedStale)
        );
        assert!(native.calls.is_empty());
    }

    #[test]
    fn real_newer_request_suppresses_terminal_cleanup_settlement() {
        let gate = test_gate(1);
        let revision = lock_revision_gate(&gate).reserve_request();
        let (mut owner, identity) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut native = RecordingNative {
            fail_hide: true,
            focus_owned: true,
            ..Default::default()
        };
        let request = request(&gate, revision);
        let error = execute_show_transition(
            &mut owner,
            &mut native,
            request,
            OverlayVisibleState::Recording,
            OverlayStyle::None,
        )
        .expect_err("terminal cleanup must need its guarded retry");
        settle_transition_error(&mut owner, request, &error);
        let guard = lock_revision_gate(&gate)
            .claim_cleanup_retry(revision, error.cleanup_settlement)
            .expect("terminal cleanup guard");

        lock_revision_gate(&gate).reserve_request();
        native.fail_hide = false;
        let focus_return = owner.focus_return_for_release();
        assert_eq!(
            execute_revision_guarded_cleanup_retry(
                &mut native,
                &gate,
                guard,
                focus_return.as_ref(),
            ),
            Ok(CleanupRetryOutcome::SkippedStale)
        );
        settle_cleanup_retry_success(&mut owner, &gate, guard);
        assert_eq!(owner.mode, OverlayOwnerMode::ReviewEdit);
        assert_eq!(owner.active_review, Some(identity));
        assert_eq!(owner.applied_revision, 1);
    }

    #[test]
    fn delayed_hide_is_generation_and_revision_guarded() {
        let gate = test_gate(2);
        let mut owner = OverlayOwnerState::default();
        let generation = owner.next_generation();
        owner.commit_fading(generation);
        owner.applied_revision = 2;
        let mut native = RecordingNative::default();

        execute_delayed_hide(&mut owner, &mut native, request(&gate, 1), generation)
            .expect("stale is inert");
        assert!(native.calls.is_empty());

        native.fail_hide = true;
        assert!(
            execute_delayed_hide(&mut owner, &mut native, request(&gate, 2), generation,).is_err()
        );
        assert_eq!(native.calls, ["cursor-ignore(true)", "hide"]);
    }

    #[test]
    fn queued_cancelled_semantic_operation_performs_no_native_work() {
        let gate = test_gate(1);
        let (owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = OverlayOperationState::default();
        assert_eq!(
            lock_revision_gate(&gate).invalidate_operation(&operation),
            OperationCancellationOutcome::CancelledWithoutInvalidation
        );
        let native = RecordingNative::default();

        assert!(admit_semantic_revision(&gate, &owner, identity, &operation).is_err());
        assert!(native.calls.is_empty());
        assert_eq!(lock_revision_gate(&gate).latest_revision, 1);
    }

    #[test]
    fn review_generation_is_assigned_only_by_committed_visible_transition() {
        let gate = test_gate(1);
        let mut owner = OverlayOwnerState::default();
        let mut native = RecordingNative::default();
        let mut payload = review_payload(7);
        execute_visible_transition(
            &mut owner,
            &mut native,
            request(&gate, 1),
            OverlayVisibleState::Review,
            Some(&mut payload),
        )
        .expect("review");

        assert_eq!(payload.review_generation, 1);
        assert_eq!(
            owner.active_review,
            Some(ReviewIdentity {
                entry_id: 7,
                generation: 1,
            })
        );
        assert_eq!(owner.applied_revision, 1);
    }

    #[test]
    fn every_visible_state_accepts_pointer_input_without_requesting_focus() {
        for state in [
            OverlayVisibleState::Recording,
            OverlayVisibleState::Streaming,
            OverlayVisibleState::Transcribing,
            OverlayVisibleState::Processing,
            OverlayVisibleState::Review,
        ] {
            let gate = test_gate(1);
            let mut owner = OverlayOwnerState::default();
            let mut native = RecordingNative::default();
            execute_visible_transition(&mut owner, &mut native, request(&gate, 1), state, None)
                .expect("visible state");
            assert!(native.calls.contains(&"focusable(false)".to_string()));
            assert!(native.calls.contains(&"cursor-ignore(false)".to_string()));
            assert!(!native.calls.iter().any(|call| call == "focus"));
        }
    }

    #[test]
    fn pointer_acceptance_failure_never_shows_and_fails_closed() {
        let gate = test_gate(1);
        let mut owner = OverlayOwnerState::default();
        let mut native = RecordingNative {
            fail_pointer_accept: true,
            ..Default::default()
        };
        assert!(execute_visible_transition(
            &mut owner,
            &mut native,
            request(&gate, 1),
            OverlayVisibleState::Recording,
            None,
        )
        .is_err());
        assert!(!native.calls.iter().any(|call| call == "show"));
        assert!(native.calls.contains(&"cursor-ignore(true)".to_string()));
        assert!(native.calls.contains(&"hide".to_string()));
        assert_eq!(owner.mode, OverlayOwnerMode::Hidden);
    }

    #[test]
    fn successful_edit_captures_focus_before_activation_and_commits_token() {
        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = OverlayOperationState::default();
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let mut native = RecordingNative::default();
        execute_edit_transition(
            &mut owner,
            &mut native,
            semantic_request(&gate, revision, &operation),
            identity,
        )
        .expect("Edit");
        let capture = native
            .calls
            .iter()
            .position(|call| call == "capture-focus")
            .expect("capture");
        let focusable = native
            .calls
            .iter()
            .position(|call| call == "focusable(true)")
            .expect("focusable");
        let focus = native
            .calls
            .iter()
            .position(|call| call == "focus")
            .expect("focus");
        assert!(capture < focusable && focusable < focus);
        assert_eq!(owner.mode, OverlayOwnerMode::ReviewEdit);
        assert_eq!(owner.focus_return, Some(FocusReturnToken::Test(77)));
        assert_eq!(operation.status.load(Ordering::SeqCst), OPERATION_COMMITTED);
    }

    #[test]
    fn failed_edit_focusability_rollback_fails_closed_but_releases_focus() {
        let gate = test_gate(1);
        let (mut owner, identity) =
            active_review_state(7, OverlayOwnerMode::Visible(OverlayVisibleState::Review));
        let operation = OverlayOperationState::default();
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let mut native = RecordingNative {
            fail_focus: true,
            fail_focusable_false: true,
            ..Default::default()
        };
        let error = execute_edit_transition(
            &mut owner,
            &mut native,
            semantic_request(&gate, revision, &operation),
            identity,
        )
        .expect_err("rollback failure");
        assert!(error.cleanup_failed);
        assert!(native.calls.contains(&"release-focus(77)".to_string()));
        assert!(native.calls.contains(&"cursor-ignore(true)".to_string()));
        assert!(native.calls.contains(&"hide".to_string()));
        assert!(!native.focus_owned);
        assert_ne!(owner.mode, OverlayOwnerMode::ReviewEdit);
    }

    #[test]
    fn restore_geometry_failure_retains_identity_and_never_reshows() {
        let gate = test_gate(1);
        let (mut owner, identity) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut native = RecordingNative {
            fail_prepare: true,
            focus_owned: true,
            ..Default::default()
        };
        assert!(
            execute_restore_transition(&mut owner, &mut native, request(&gate, 1), identity,)
                .is_err()
        );
        assert!(owner.is_active_review(identity));
        assert_eq!(owner.focus_return, Some(FocusReturnToken::Test(41)));
        assert!(!native.calls.iter().any(|call| call == "show"));
        assert!(native.calls.contains(&"hide".to_string()));
    }

    #[test]
    fn cancellation_after_restore_show_prevents_display_commit() {
        let gate = test_gate(1);
        let (mut owner, identity) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let operation = Arc::new(OverlayOperationState::default());
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let mut native = RecordingNative {
            cancel_after_show: Some((gate.clone(), operation.clone())),
            focus_owned: true,
            ..Default::default()
        };
        assert!(execute_restore_transition(
            &mut owner,
            &mut native,
            semantic_request(&gate, revision, &operation),
            identity,
        )
        .is_err());
        assert_eq!(owner.mode, OverlayOwnerMode::ReviewEdit);
        assert_eq!(operation.status.load(Ordering::SeqCst), OPERATION_CANCELLED);
        assert!(native.calls.contains(&"hide".to_string()));
    }

    #[test]
    fn cancellation_after_dismiss_fade_prevents_fading_commit() {
        let gate = test_gate(1);
        let (mut owner, identity) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let operation = Arc::new(OverlayOperationState::default());
        let revision =
            admit_semantic_revision(&gate, &owner, identity, &operation).expect("admitted");
        let mut native = RecordingNative {
            cancel_after_fade: Some((gate.clone(), operation.clone())),
            focus_owned: true,
            ..Default::default()
        };
        assert!(execute_dismiss_transition(
            &mut owner,
            &mut native,
            semantic_request(&gate, revision, &operation),
            identity,
        )
        .is_err());
        assert!(owner.is_active_review(identity));
        assert_ne!(owner.mode, OverlayOwnerMode::Fading);
        assert_eq!(operation.status.load(Ordering::SeqCst), OPERATION_CANCELLED);
        assert!(native.calls.contains(&"hide".to_string()));
    }

    #[test]
    fn dismissal_disables_pointer_input_before_fade() {
        let gate = test_gate(1);
        let (mut owner, identity) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut native = RecordingNative {
            focus_owned: true,
            ..Default::default()
        };
        execute_dismiss_transition(&mut owner, &mut native, request(&gate, 1), identity)
            .expect("dismiss");
        let cursor = native
            .calls
            .iter()
            .position(|call| call == "cursor-ignore(true)")
            .expect("cursor pass-through");
        let fade = native
            .calls
            .iter()
            .position(|call| call == "fade")
            .expect("fade");
        assert!(cursor < fade);
    }

    #[test]
    fn fade_failure_restores_pointer_input_and_retains_review() {
        let gate = test_gate(1);
        let (mut owner, identity) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut native = RecordingNative {
            fail_fade: true,
            focus_owned: true,
            ..Default::default()
        };
        assert!(
            execute_dismiss_transition(&mut owner, &mut native, request(&gate, 1), identity,)
                .is_err()
        );
        assert!(owner.is_active_review(identity));
        assert_eq!(
            native.calls.last().map(String::as_str),
            Some("cursor-ignore(false)")
        );
        assert!(!native.calls.iter().any(|call| call == "hide"));
    }

    #[test]
    fn replacement_focusability_failure_retains_old_review_identity() {
        let gate = test_gate(1);
        let (mut owner, old_identity) = active_review_state(7, OverlayOwnerMode::ReviewEdit);
        let mut native = RecordingNative {
            fail_focusable_false: true,
            focus_owned: true,
            ..Default::default()
        };
        let mut payload = review_payload(8);
        assert!(execute_visible_transition(
            &mut owner,
            &mut native,
            request(&gate, 1),
            OverlayVisibleState::Review,
            Some(&mut payload),
        )
        .is_err());
        assert_eq!(owner.active_review, Some(old_identity));
        assert_eq!(owner.mode, OverlayOwnerMode::ReviewEdit);
        assert!(!native.calls.iter().any(|call| call == "emit-payload"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_overlay_bounds_use_destination_monitor_scale() {
        assert_eq!(
            windows_overlay_bounds(
                PhysicalPosition::new(1920, 0),
                PhysicalSize::new(3840, 2160),
                1.5,
                OVERLAY_WIDTH,
                OVERLAY_HEIGHT,
                OverlayPosition::Bottom,
            ),
            (3648, 2031, 384, 69)
        );
        assert_eq!(
            windows_overlay_bounds(
                PhysicalPosition::new(-2560, -200),
                PhysicalSize::new(2560, 1440),
                1.25,
                OVERLAY_STREAM_WIDTH,
                OVERLAY_STREAM_HEIGHT,
                OverlayPosition::Bottom,
            ),
            (-1530, 1040, 500, 150)
        );
    }
}
