use anyhow::{anyhow, Result};
use chrono::{DateTime, Local, Utc};
use log::{debug, error, info};
use rusqlite::{params, Connection, OptionalExtension};
use rusqlite_migration::{Migrations, M};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::AppHandle;
use tauri_specta::Event;

/// Database migrations for transcription history.
/// Each migration is applied in order. The library tracks which migrations
/// have been applied using SQLite's user_version pragma.
///
/// Note: For users upgrading from tauri-plugin-sql, migrate_from_tauri_plugin_sql()
/// converts the old _sqlx_migrations table tracking to the user_version pragma,
/// ensuring migrations don't re-run on existing databases.
static MIGRATIONS: &[M] = &[
    M::up(
        "CREATE TABLE IF NOT EXISTS transcription_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            file_name TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            saved BOOLEAN NOT NULL DEFAULT 0,
            title TEXT NOT NULL,
            transcription_text TEXT NOT NULL
        );",
    ),
    M::up("ALTER TABLE transcription_history ADD COLUMN post_processed_text TEXT;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN post_process_prompt TEXT;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN post_process_requested BOOLEAN NOT NULL DEFAULT 0;"),
    M::up(
        "ALTER TABLE transcription_history ADD COLUMN training_candidate BOOLEAN NOT NULL DEFAULT 0;
         ALTER TABLE transcription_history ADD COLUMN review_status TEXT NOT NULL DEFAULT 'not_requested'
             CHECK (review_status IN ('not_requested', 'pending', 'timeout_assumed_correct', 'explicitly_correct', 'corrected', 'excluded'));
         ALTER TABLE transcription_history ADD COLUMN corrected_verbatim TEXT;
         ALTER TABLE transcription_history ADD COLUMN reviewed_at INTEGER;",
    ),
    M::up(
        "ALTER TABLE transcription_history ADD COLUMN source_classification TEXT;
         ALTER TABLE transcription_history ADD COLUMN transcription_model_id TEXT;",
    ),
    // Never infer provenance for records captured before clean-corpus support.
    M::up(
        "ALTER TABLE transcription_history ADD COLUMN training_capture_profile TEXT NOT NULL DEFAULT 'legacy_unclassified';
         ALTER TABLE transcription_history ADD COLUMN custom_words_mode TEXT NOT NULL DEFAULT 'unknown';
         ALTER TABLE transcription_history ADD COLUMN custom_word_adjusted_text TEXT;",
    ),
    // Custom reading needs a completed capture state in addition to the legacy
    // review states, plus an optional sentence reference on each history row.
    // Rebuild the table because SQLite cannot alter an existing CHECK constraint.
    M::up(
        "CREATE TABLE transcription_history_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            file_name TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            saved BOOLEAN NOT NULL DEFAULT 0,
            title TEXT NOT NULL,
            transcription_text TEXT NOT NULL,
            post_processed_text TEXT,
            post_process_prompt TEXT,
            post_process_requested BOOLEAN NOT NULL DEFAULT 0,
            training_candidate BOOLEAN NOT NULL DEFAULT 0,
            review_status TEXT NOT NULL DEFAULT 'not_requested'
                CHECK (review_status IN ('not_requested', 'pending', 'timeout_assumed_correct', 'explicitly_correct', 'corrected', 'excluded', 'completed')),
            corrected_verbatim TEXT,
            reviewed_at INTEGER,
            source_classification TEXT,
            transcription_model_id TEXT,
            training_capture_profile TEXT NOT NULL DEFAULT 'legacy_unclassified',
            custom_words_mode TEXT NOT NULL DEFAULT 'unknown',
            custom_word_adjusted_text TEXT,
            expected_text TEXT
        );
        INSERT INTO transcription_history_new (
            id, file_name, timestamp, saved, title, transcription_text,
            post_processed_text, post_process_prompt, post_process_requested,
            training_candidate, review_status, corrected_verbatim, reviewed_at,
            source_classification, transcription_model_id, training_capture_profile,
            custom_words_mode, custom_word_adjusted_text
        )
        SELECT id, file_name, timestamp, saved, title, transcription_text,
               post_processed_text, post_process_prompt, post_process_requested,
               training_candidate, review_status, corrected_verbatim, reviewed_at,
               source_classification, transcription_model_id, training_capture_profile,
               custom_words_mode, custom_word_adjusted_text
        FROM transcription_history;
        DROP TABLE transcription_history;
        ALTER TABLE transcription_history_new RENAME TO transcription_history;",
    ),
];

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct PaginatedHistory {
    pub entries: Vec<HistoryEntry>,
    pub has_more: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum HistoryFilter {
    All,
    Pending,
    Reviewed,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct TrainingStorageSummary {
    pub candidate_count: i64,
    /// Pending candidates that still need a reviewer decision.
    pub pending_count: i64,
    pub timeout_assumed_correct_count: i64,
    pub explicitly_correct_count: i64,
    pub corrected_count: i64,
    pub excluded_count: i64,
    /// Deliberately reviewed candidates: explicitly correct plus corrected.
    pub reviewed_count: i64,
    pub valid_audio_duration_seconds: f64,
    pub valid_audio_bytes: u64,
    pub unavailable_audio_count: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct TrainingExportSummary {
    pub output_path: String,
    pub exported_count: i64,
    pub corrected_count: i64,
    pub explicitly_correct_count: i64,
    pub timeout_assumed_correct_count: i64,
    pub duration_seconds: f64,
    pub bytes: u64,
    pub skipped_count: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
#[serde(tag = "action")]
pub enum HistoryUpdatePayload {
    #[serde(rename = "added")]
    Added { entry: HistoryEntry },
    #[serde(rename = "updated")]
    Updated { entry: HistoryEntry },
    #[serde(rename = "deleted")]
    Deleted { id: i64 },
    #[serde(rename = "toggled")]
    Toggled { id: i64 },
}

#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct CorrectionRequestPayload {
    pub history_entry_id: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum TrainingReviewStatus {
    NotRequested,
    Pending,
    TimeoutAssumedCorrect,
    ExplicitlyCorrect,
    Corrected,
    Excluded,
    Completed,
}

impl TrainingReviewStatus {
    fn parse(value: &str) -> Result<Self, &'static str> {
        match value {
            "not_requested" => Ok(Self::NotRequested),
            "pending" => Ok(Self::Pending),
            "timeout_assumed_correct" => Ok(Self::TimeoutAssumedCorrect),
            "explicitly_correct" => Ok(Self::ExplicitlyCorrect),
            "corrected" => Ok(Self::Corrected),
            "excluded" => Ok(Self::Excluded),
            "completed" => Ok(Self::Completed),
            _ => Err("invalid training review status"),
        }
    }
}

impl std::fmt::Display for TrainingReviewStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotRequested => "not_requested",
            Self::Pending => "pending",
            Self::TimeoutAssumedCorrect => "timeout_assumed_correct",
            Self::ExplicitlyCorrect => "explicitly_correct",
            Self::Corrected => "corrected",
            Self::Excluded => "excluded",
            Self::Completed => "completed",
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct HistoryEntry {
    pub id: i64,
    pub file_name: String,
    pub timestamp: i64,
    pub saved: bool,
    pub title: String,
    pub transcription_text: String,
    pub post_processed_text: Option<String>,
    pub post_process_prompt: Option<String>,
    pub post_process_requested: bool,
    pub training_candidate: bool,
    pub review_status: TrainingReviewStatus,
    pub corrected_verbatim: Option<String>,
    pub reviewed_at: Option<i64>,
    /// Sentence shown to the reader for a custom-reading capture.
    pub expected_text: Option<String>,
    /// Non-secret origin known when this recording was captured; null for legacy rows.
    pub source_classification: Option<String>,
    /// Active model identifier at capture time when known; null for legacy/unavailable rows.
    pub transcription_model_id: Option<String>,
    pub training_capture_profile: String,
    pub custom_words_mode: String,
    pub custom_word_adjusted_text: Option<String>,
}

pub struct HistoryManager {
    app_handle: AppHandle,
    recordings_dir: PathBuf,
    db_path: PathBuf,
}

impl HistoryManager {
    pub fn new(app_handle: &AppHandle) -> Result<Self> {
        // Create recordings directory in app data dir
        let app_data_dir = crate::portable::app_data_dir(app_handle)?;
        let recordings_dir = app_data_dir.join("recordings");
        let db_path = app_data_dir.join("history.db");

        // Ensure recordings directory exists
        if !recordings_dir.exists() {
            fs::create_dir_all(&recordings_dir)?;
            debug!("Created recordings directory: {:?}", recordings_dir);
        }

        let manager = Self {
            app_handle: app_handle.clone(),
            recordings_dir,
            db_path,
        };

        // Initialize database and run migrations synchronously
        manager.init_database()?;

        Ok(manager)
    }

    fn init_database(&self) -> Result<()> {
        info!("Initializing database at {:?}", self.db_path);

        let mut conn = Connection::open(&self.db_path)?;

        // Handle migration from tauri-plugin-sql to rusqlite_migration
        // tauri-plugin-sql used _sqlx_migrations table, rusqlite_migration uses user_version pragma
        self.migrate_from_tauri_plugin_sql(&conn)?;

        // Create migrations object and run to latest version
        let migrations = Migrations::new(MIGRATIONS.to_vec());

        // Validate migrations in debug builds
        #[cfg(debug_assertions)]
        migrations.validate().expect("Invalid migrations");

        // Get current version before migration
        let version_before: i32 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        debug!("Database version before migration: {}", version_before);

        // Apply any pending migrations
        migrations.to_latest(&mut conn)?;

        // Get version after migration
        let version_after: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

        if version_after > version_before {
            info!(
                "Database migrated from version {} to {}",
                version_before, version_after
            );
        } else {
            debug!("Database already at latest version {}", version_after);
        }

        Ok(())
    }

    /// Migrate from tauri-plugin-sql's migration tracking to rusqlite_migration's.
    /// tauri-plugin-sql used a _sqlx_migrations table, while rusqlite_migration uses
    /// SQLite's user_version pragma. This function checks if the old system was in use
    /// and sets the user_version accordingly so migrations don't re-run.
    fn migrate_from_tauri_plugin_sql(&self, conn: &Connection) -> Result<()> {
        // Check if the old _sqlx_migrations table exists
        let has_sqlx_migrations: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);

        if !has_sqlx_migrations {
            return Ok(());
        }

        // Check current user_version
        let current_version: i32 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

        if current_version > 0 {
            // Already migrated to rusqlite_migration system
            return Ok(());
        }

        // Get the highest version from the old migrations table
        let old_version: i32 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations WHERE success = 1",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if old_version > 0 {
            info!(
                "Migrating from tauri-plugin-sql (version {}) to rusqlite_migration",
                old_version
            );

            // Set user_version to match the old migration state
            conn.pragma_update(None, "user_version", old_version)?;

            // Optionally drop the old migrations table (keeping it doesn't hurt)
            // conn.execute("DROP TABLE IF EXISTS _sqlx_migrations", [])?;

            info!(
                "Migration tracking converted: user_version set to {}",
                old_version
            );
        }

        Ok(())
    }

    fn get_connection(&self) -> Result<Connection> {
        Ok(Connection::open(&self.db_path)?)
    }

    fn map_history_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
        Ok(HistoryEntry {
            id: row.get("id")?,
            file_name: row.get("file_name")?,
            timestamp: row.get("timestamp")?,
            saved: row.get("saved")?,
            title: row.get("title")?,
            transcription_text: row.get("transcription_text")?,
            post_processed_text: row.get("post_processed_text")?,
            post_process_prompt: row.get("post_process_prompt")?,
            post_process_requested: row.get("post_process_requested")?,
            training_candidate: row.get("training_candidate")?,
            review_status: TrainingReviewStatus::parse(&row.get::<_, String>("review_status")?)
                .map_err(|message| {
                    rusqlite::Error::FromSqlConversionFailure(
                        10,
                        rusqlite::types::Type::Text,
                        Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            message,
                        )),
                    )
                })?,
            corrected_verbatim: row.get("corrected_verbatim")?,
            reviewed_at: row.get("reviewed_at")?,
            expected_text: row.get("expected_text")?,
            source_classification: row.get("source_classification")?,
            transcription_model_id: row.get("transcription_model_id")?,
            training_capture_profile: row.get("training_capture_profile")?,
            custom_words_mode: row.get("custom_words_mode")?,
            custom_word_adjusted_text: row.get("custom_word_adjusted_text")?,
        })
    }

    pub fn recordings_dir(&self) -> &std::path::Path {
        &self.recordings_dir
    }

    /// Save a new ordinary history entry to the database.
    /// The WAV file should already have been written to the recordings directory.
    pub fn save_entry(
        &self,
        file_name: String,
        transcription_text: String,
        post_process_requested: bool,
        post_processed_text: Option<String>,
        post_process_prompt: Option<String>,
        training_candidate: bool,
        source_classification: Option<String>,
        transcription_model_id: Option<String>,
        training_capture_profile: String,
        custom_words_mode: String,
        custom_word_adjusted_text: Option<String>,
    ) -> Result<HistoryEntry> {
        self.save_entry_with_status(
            file_name,
            transcription_text,
            post_process_requested,
            post_processed_text,
            post_process_prompt,
            training_candidate,
            source_classification,
            transcription_model_id,
            training_capture_profile,
            custom_words_mode,
            custom_word_adjusted_text,
            if training_candidate {
                TrainingReviewStatus::Pending
            } else {
                TrainingReviewStatus::NotRequested
            },
            None,
        )
    }

    /// Save a verified custom-reading capture without creating a review-popup
    /// candidate. Its completed status and profile keep it distinguishable from
    /// assisted training while preserving the direct model output.
    pub fn save_custom_reading_entry(
        &self,
        file_name: String,
        transcription_text: String,
        source_classification: Option<String>,
        transcription_model_id: Option<String>,
        expected_text: String,
        custom_words_mode: String,
        custom_word_adjusted_text: Option<String>,
    ) -> Result<HistoryEntry> {
        self.save_entry_with_status(
            file_name,
            transcription_text,
            false,
            None,
            None,
            true,
            source_classification,
            transcription_model_id,
            crate::custom_reading::CUSTOM_READING_PROFILE.to_string(),
            custom_words_mode,
            custom_word_adjusted_text,
            TrainingReviewStatus::Completed,
            Some(expected_text),
        )
    }

    fn save_entry_with_status(
        &self,
        file_name: String,
        transcription_text: String,
        post_process_requested: bool,
        post_processed_text: Option<String>,
        post_process_prompt: Option<String>,
        training_candidate: bool,
        source_classification: Option<String>,
        transcription_model_id: Option<String>,
        training_capture_profile: String,
        custom_words_mode: String,
        custom_word_adjusted_text: Option<String>,
        review_status: TrainingReviewStatus,
        expected_text: Option<String>,
    ) -> Result<HistoryEntry> {
        let timestamp = Utc::now().timestamp();
        let title = self.format_timestamp_title(timestamp);

        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO transcription_history (
                file_name, timestamp, saved, title, transcription_text, post_processed_text,
                post_process_prompt, post_process_requested, training_candidate, review_status,
                corrected_verbatim, reviewed_at, source_classification, transcription_model_id,
                training_capture_profile, custom_words_mode, custom_word_adjusted_text, expected_text
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                &file_name,
                timestamp,
                false,
                &title,
                &transcription_text,
                &post_processed_text,
                &post_process_prompt,
                post_process_requested,
                training_candidate,
                review_status.to_string(),
                Option::<String>::None,
                Option::<i64>::None,
                &source_classification,
                &transcription_model_id,
                &training_capture_profile,
                &custom_words_mode,
                &custom_word_adjusted_text,
                &expected_text,
            ],
        )?;

        let entry = HistoryEntry {
            id: conn.last_insert_rowid(),
            file_name,
            timestamp,
            saved: false,
            title,
            transcription_text,
            post_processed_text,
            post_process_prompt,
            post_process_requested,
            training_candidate,
            review_status,
            corrected_verbatim: None,
            reviewed_at: None,
            expected_text,
            source_classification,
            transcription_model_id,
            training_capture_profile,
            custom_words_mode,
            custom_word_adjusted_text,
        };

        debug!("Saved history entry with id {}", entry.id);

        self.cleanup_old_entries()?;

        // Emit typed event for real-time frontend updates
        if let Err(e) = (HistoryUpdatePayload::Added {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(entry)
    }

    fn update_transcription_with_conn(
        conn: &Connection,
        id: i64,
        transcription_text: &str,
        post_processed_text: Option<&str>,
        post_process_prompt: Option<&str>,
    ) -> Result<()> {
        // `transcription_text` is the immutable direct-model provenance for a
        // training candidate. Retrying remains available for ordinary history,
        // but must not silently replace a candidate's eventual review source.
        let updated = conn.execute(
            "UPDATE transcription_history
             SET transcription_text = ?1,
                 post_processed_text = ?2,
                 post_process_prompt = ?3
             WHERE id = ?4 AND training_candidate = 0",
            params![
                transcription_text,
                post_processed_text,
                post_process_prompt,
                id
            ],
        )?;

        if updated == 0 {
            let candidate = conn
                .query_row(
                    "SELECT training_candidate FROM transcription_history WHERE id = ?1",
                    params![id],
                    |row| row.get::<_, bool>(0),
                )
                .optional()?;

            return match candidate {
                Some(true) => Err(anyhow!(
                    "History entry {} is a training candidate and cannot be retried",
                    id
                )),
                Some(false) => Err(anyhow!("History entry {} was not updated", id)),
                None => Err(anyhow!("History entry {} not found", id)),
            };
        }

        Ok(())
    }

    /// Update an existing ordinary history entry with new transcription results (used by retry).
    pub fn update_transcription(
        &self,
        id: i64,
        transcription_text: String,
        post_processed_text: Option<String>,
        post_process_prompt: Option<String>,
    ) -> Result<HistoryEntry> {
        let conn = self.get_connection()?;
        Self::update_transcription_with_conn(
            &conn,
            id,
            &transcription_text,
            post_processed_text.as_deref(),
            post_process_prompt.as_deref(),
        )?;

        let entry = conn
            .query_row(
                "SELECT id, file_name, timestamp, saved, title, transcription_text, post_processed_text, post_process_prompt, post_process_requested, training_candidate, review_status, corrected_verbatim, reviewed_at, expected_text, source_classification, transcription_model_id, training_capture_profile, custom_words_mode, custom_word_adjusted_text
                 FROM transcription_history WHERE id = ?1",
                params![id],
                Self::map_history_entry,
            )?;

        debug!("Updated transcription for history entry {}", id);

        if let Err(e) = (HistoryUpdatePayload::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(entry)
    }

    /// Marks a still-pending training candidate as assumed correct after its
    /// review notification expires. A conditional update protects later
    /// reviewer decisions from late or repeated client timeouts.
    pub fn mark_training_review_timeout(&self, id: i64) -> Result<HistoryEntry> {
        let mut conn = self.get_connection()?;
        let (entry, changed) = Self::mark_training_review_timeout_with_conn(&mut conn, id)?;
        if changed {
            if let Err(e) = (HistoryUpdatePayload::Updated {
                entry: entry.clone(),
            })
            .emit(&self.app_handle)
            {
                error!("Failed to emit history-updated event: {}", e);
            }
        }
        Ok(entry)
    }

    /// Save reviewer-entered verbatim text only while this candidate is pending.
    /// The direct model output is deliberately not part of the update.
    pub fn save_training_correction(
        &self,
        id: i64,
        corrected_verbatim: String,
    ) -> Result<HistoryEntry> {
        let mut conn = self.get_connection()?;
        let (entry, changed) = Self::transition_training_candidate_with_conn(
            &mut conn,
            id,
            "corrected",
            Some(&corrected_verbatim),
        )?;
        if changed {
            if let Err(e) = (HistoryUpdatePayload::Updated {
                entry: entry.clone(),
            })
            .emit(&self.app_handle)
            {
                error!("Failed to emit history-updated event: {}", e);
            }
        }
        Ok(entry)
    }

    pub fn save_training_correction_if_pending(
        &self,
        id: i64,
        corrected_verbatim: String,
    ) -> Result<()> {
        let mut conn = self.get_connection()?;
        let (entry, changed) = Self::transition_training_candidate_with_conn(
            &mut conn,
            id,
            "corrected",
            Some(&corrected_verbatim),
        )?;
        let entry = Self::require_pending_transition(entry, changed, "correct training review")?;
        if let Err(e) = (HistoryUpdatePayload::Updated { entry }).emit(&self.app_handle) {
            error!("Failed to emit history-updated event: {}", e);
        }
        Ok(())
    }

    /// Update the review classification and saved training label for a candidate.
    ///
    /// Unlike the short-lived overlay actions, this editor may reopen a candidate
    /// from any review status. The expected status is part of the atomic update so
    /// a stale history dialog cannot overwrite a newer classification.
    pub fn update_training_candidate_review(
        &self,
        id: i64,
        expected_status: TrainingReviewStatus,
        status: TrainingReviewStatus,
        corrected_verbatim: Option<String>,
    ) -> Result<HistoryEntry> {
        let mut conn = self.get_connection()?;
        let (entry, changed) = Self::update_training_candidate_review_with_conn(
            &mut conn,
            id,
            expected_status,
            status,
            corrected_verbatim.as_deref(),
        )?;
        if changed {
            if let Err(e) = (HistoryUpdatePayload::Updated {
                entry: entry.clone(),
            })
            .emit(&self.app_handle)
            {
                error!("Failed to emit history-updated event: {}", e);
            }
        }
        Ok(entry)
    }

    /// A reviewer may deliberately retain the immutable direct output as its label.
    pub fn explicitly_confirm_training_candidate(&self, id: i64) -> Result<HistoryEntry> {
        let mut conn = self.get_connection()?;
        let (entry, changed) = Self::transition_training_candidate_with_conn(
            &mut conn,
            id,
            "explicitly_correct",
            None,
        )?;
        if changed {
            if let Err(e) = (HistoryUpdatePayload::Updated {
                entry: entry.clone(),
            })
            .emit(&self.app_handle)
            {
                error!("Failed to emit history-updated event: {}", e);
            }
        }
        Ok(entry)
    }

    pub fn explicitly_confirm_pending_training_candidate(&self, id: i64) -> Result<()> {
        let mut conn = self.get_connection()?;
        let (entry, changed) = Self::transition_training_candidate_with_conn(
            &mut conn,
            id,
            "explicitly_correct",
            None,
        )?;
        let entry = Self::require_pending_transition(entry, changed, "confirm training review")?;
        if let Err(e) = (HistoryUpdatePayload::Updated { entry }).emit(&self.app_handle) {
            error!("Failed to emit history-updated event: {}", e);
        }
        Ok(())
    }

    /// Exclusion retains both the history row and WAV; normal retention/deletion
    /// remains responsible for eventual removal.
    pub fn exclude_training_candidate(&self, id: i64) -> Result<HistoryEntry> {
        let mut conn = self.get_connection()?;
        let (entry, changed) =
            Self::transition_training_candidate_with_conn(&mut conn, id, "excluded", None)?;
        if changed {
            if let Err(e) = (HistoryUpdatePayload::Updated {
                entry: entry.clone(),
            })
            .emit(&self.app_handle)
            {
                error!("Failed to emit history-updated event: {}", e);
            }
        }
        Ok(entry)
    }

    fn update_training_candidate_review_with_conn(
        conn: &mut Connection,
        id: i64,
        expected_status: TrainingReviewStatus,
        status: TrainingReviewStatus,
        corrected_verbatim: Option<&str>,
    ) -> Result<(HistoryEntry, bool)> {
        if !matches!(
            status,
            TrainingReviewStatus::Corrected
                | TrainingReviewStatus::ExplicitlyCorrect
                | TrainingReviewStatus::TimeoutAssumedCorrect
                | TrainingReviewStatus::Excluded
        ) {
            return Err(anyhow!("unsupported training review status: {}", status));
        }
        if status == TrainingReviewStatus::Corrected
            && corrected_verbatim.is_none_or(|text| text.trim().is_empty())
        {
            return Err(anyhow!("corrected verbatim text must not be empty"));
        }

        let corrected_verbatim = if status == TrainingReviewStatus::Corrected {
            corrected_verbatim
        } else {
            None
        };
        let transaction = conn.transaction()?;
        let changed = transaction.execute(
            "UPDATE transcription_history
             SET review_status = ?1, corrected_verbatim = ?2, reviewed_at = ?3
             WHERE id = ?4 AND training_candidate = 1 AND review_status = ?5",
            params![
                status.to_string(),
                corrected_verbatim,
                Utc::now().timestamp(),
                id,
                expected_status.to_string()
            ],
        )?;
        let entry = transaction
            .query_row(
                "SELECT id, file_name, timestamp, saved, title, transcription_text, post_processed_text, post_process_prompt, post_process_requested, training_candidate, review_status, corrected_verbatim, reviewed_at, expected_text, source_classification, transcription_model_id, training_capture_profile, custom_words_mode, custom_word_adjusted_text
                 FROM transcription_history WHERE id = ?1",
                params![id],
                Self::map_history_entry,
            )
            .optional()?
            .ok_or_else(|| anyhow!("History entry {} not found", id))?;
        if !entry.training_candidate || entry.review_status == TrainingReviewStatus::NotRequested {
            return Err(anyhow!("History entry {} is not a training candidate", id));
        }
        transaction.commit()?;
        Ok((entry, changed > 0))
    }

    fn transition_training_candidate_with_conn(
        conn: &mut Connection,
        id: i64,
        status: &str,
        corrected_verbatim: Option<&str>,
    ) -> Result<(HistoryEntry, bool)> {
        if status == "corrected" && corrected_verbatim.is_none_or(|text| text.trim().is_empty()) {
            return Err(anyhow!("corrected verbatim text must not be empty"));
        }
        let transaction = conn.transaction()?;
        let changed = transaction.execute(
            "UPDATE transcription_history
             SET review_status = ?1, corrected_verbatim = ?2, reviewed_at = ?3
             WHERE id = ?4 AND training_candidate = 1 AND review_status = 'pending'",
            params![status, corrected_verbatim, Utc::now().timestamp(), id],
        )?;
        let entry = transaction.query_row(
            "SELECT id, file_name, timestamp, saved, title, transcription_text, post_processed_text, post_process_prompt, post_process_requested, training_candidate, review_status, corrected_verbatim, reviewed_at, expected_text, source_classification, transcription_model_id, training_capture_profile, custom_words_mode, custom_word_adjusted_text
             FROM transcription_history WHERE id = ?1",
            params![id], Self::map_history_entry,
        ).optional()?.ok_or_else(|| anyhow!("History entry {} not found", id))?;
        transaction.commit()?;
        Ok((entry, changed > 0))
    }

    fn require_pending_transition(
        entry: HistoryEntry,
        changed: bool,
        action: &str,
    ) -> Result<HistoryEntry> {
        if !changed {
            return Err(anyhow!(
                "Cannot {}: training candidate {} is no longer pending ({})",
                action,
                entry.id,
                entry.review_status
            ));
        }
        Ok(entry)
    }

    fn mark_training_review_timeout_with_conn(
        conn: &mut Connection,
        id: i64,
    ) -> Result<(HistoryEntry, bool)> {
        let transaction = conn.transaction()?;
        let changed = transaction.execute(
            "UPDATE transcription_history
             SET review_status = 'timeout_assumed_correct', reviewed_at = ?1
             WHERE id = ?2 AND training_candidate = 1 AND review_status = 'pending'",
            params![Utc::now().timestamp(), id],
        )?;
        let entry = transaction
            .query_row(
                "SELECT id, file_name, timestamp, saved, title, transcription_text, post_processed_text, post_process_prompt, post_process_requested, training_candidate, review_status, corrected_verbatim, reviewed_at, expected_text, source_classification, transcription_model_id, training_capture_profile, custom_words_mode, custom_word_adjusted_text
                 FROM transcription_history WHERE id = ?1",
                params![id],
                Self::map_history_entry,
            )
            .optional()?
            .ok_or_else(|| anyhow!("History entry {} not found", id))?;
        transaction.commit()?;
        Ok((entry, changed > 0))
    }

    pub fn cleanup_old_entries(&self) -> Result<()> {
        let retention_period = crate::settings::get_recording_retention_period(&self.app_handle);

        match retention_period {
            crate::settings::RecordingRetentionPeriod::Never => {
                // Don't delete anything
                Ok(())
            }
            crate::settings::RecordingRetentionPeriod::PreserveLimit => {
                // Use the old count-based logic with history_limit
                let limit = crate::settings::get_history_limit(&self.app_handle);
                self.cleanup_by_count(limit)
            }
            _ => {
                // Use time-based logic
                self.cleanup_by_time(retention_period)
            }
        }
    }

    fn delete_entries_and_files(&self, entries: &[(i64, String)]) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }

        let conn = self.get_connection()?;
        let mut deleted_count = 0;

        for (id, file_name) in entries {
            // Delete database entry
            conn.execute(
                "DELETE FROM transcription_history WHERE id = ?1",
                params![id],
            )?;

            // Delete WAV file
            let file_path = self.recordings_dir.join(file_name);
            if file_path.exists() {
                if let Err(e) = fs::remove_file(&file_path) {
                    error!("Failed to delete WAV file {}: {}", file_name, e);
                } else {
                    debug!("Deleted old WAV file: {}", file_name);
                    deleted_count += 1;
                }
            }
        }

        Ok(deleted_count)
    }

    fn cleanup_by_count(&self, limit: usize) -> Result<()> {
        let conn = self.get_connection()?;

        // Get all entries that are not saved, ordered by timestamp desc
        let mut stmt = conn.prepare(
            "SELECT id, file_name FROM transcription_history WHERE saved = 0 AND (training_candidate = 0 OR review_status = 'excluded') ORDER BY timestamp DESC"
        )?;

        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>("id")?, row.get::<_, String>("file_name")?))
        })?;

        let mut entries: Vec<(i64, String)> = Vec::new();
        for row in rows {
            entries.push(row?);
        }

        if entries.len() > limit {
            let entries_to_delete = &entries[limit..];
            let deleted_count = self.delete_entries_and_files(entries_to_delete)?;

            if deleted_count > 0 {
                debug!("Cleaned up {} old history entries by count", deleted_count);
            }
        }

        Ok(())
    }

    fn cleanup_by_time(
        &self,
        retention_period: crate::settings::RecordingRetentionPeriod,
    ) -> Result<()> {
        let conn = self.get_connection()?;

        // Calculate cutoff timestamp (current time minus retention period)
        let now = Utc::now().timestamp();
        let cutoff_timestamp = match retention_period {
            crate::settings::RecordingRetentionPeriod::Days3 => now - (3 * 24 * 60 * 60), // 3 days in seconds
            crate::settings::RecordingRetentionPeriod::Weeks2 => now - (2 * 7 * 24 * 60 * 60), // 2 weeks in seconds
            crate::settings::RecordingRetentionPeriod::Months3 => now - (3 * 30 * 24 * 60 * 60), // 3 months in seconds (approximate)
            _ => unreachable!("Should not reach here"),
        };

        // Get all unsaved entries older than the cutoff timestamp
        let mut stmt = conn.prepare(
            "SELECT id, file_name FROM transcription_history WHERE saved = 0 AND timestamp < ?1 AND (training_candidate = 0 OR review_status = 'excluded')",
        )?;

        let rows = stmt.query_map(params![cutoff_timestamp], |row| {
            Ok((row.get::<_, i64>("id")?, row.get::<_, String>("file_name")?))
        })?;

        let mut entries_to_delete: Vec<(i64, String)> = Vec::new();
        for row in rows {
            entries_to_delete.push(row?);
        }

        let deleted_count = self.delete_entries_and_files(&entries_to_delete)?;

        if deleted_count > 0 {
            debug!(
                "Cleaned up {} old history entries based on retention period",
                deleted_count
            );
        }

        Ok(())
    }

    pub async fn get_history_entries(
        &self,
        cursor: Option<i64>,
        limit: Option<usize>,
        filter: HistoryFilter,
    ) -> Result<PaginatedHistory> {
        let conn = self.get_connection()?;
        Self::get_history_entries_with_conn(&conn, cursor, limit, filter)
    }

    fn get_history_entries_with_conn(
        conn: &Connection,
        cursor: Option<i64>,
        limit: Option<usize>,
        filter: HistoryFilter,
    ) -> Result<PaginatedHistory> {
        if cursor.is_some() && limit.is_none() {
            return Err(anyhow!("history cursor requires a page limit"));
        }
        let limit = limit.map(|value| value.min(100));
        let filter_sql = match filter {
            HistoryFilter::All => "1 = 1",
            HistoryFilter::Pending => "training_candidate = 1 AND review_status = 'pending'",
            HistoryFilter::Reviewed => {
                "training_candidate = 1 AND review_status IN ('corrected', 'explicitly_correct')"
            }
        };
        let cursor_sql = cursor.map(|_| " AND id < ?1").unwrap_or("");
        let limit_sql = match (cursor, limit) {
            (_, None) => "",
            (Some(_), Some(_)) => " LIMIT ?2",
            (None, Some(_)) => " LIMIT ?1",
        };
        let sql = format!(
            "SELECT id, file_name, timestamp, saved, title, transcription_text, post_processed_text, post_process_prompt, post_process_requested, training_candidate, review_status, corrected_verbatim, reviewed_at, expected_text, source_classification, transcription_model_id, training_capture_profile, custom_words_mode, custom_word_adjusted_text FROM transcription_history WHERE {filter_sql}{cursor_sql} ORDER BY id DESC{limit_sql}"
        );
        let fetch_count = limit.map(|value| (value + 1) as i64);
        let mut statement = conn.prepare(&sql)?;
        let entries = match (cursor, fetch_count) {
            (Some(cursor), Some(count)) => {
                statement.query_map(params![cursor, count], Self::map_history_entry)?
            }
            (None, Some(count)) => statement.query_map(params![count], Self::map_history_entry)?,
            (None, None) => statement.query_map([], Self::map_history_entry)?,
            (Some(_), None) => return Err(anyhow!("history cursor requires a page limit")),
        }
        .collect::<std::result::Result<Vec<_>, _>>()?;
        let has_more = limit.is_some_and(|value| entries.len() > value);
        let entries = if has_more {
            entries[..entries.len() - 1].to_vec()
        } else {
            entries
        };
        Ok(PaginatedHistory { entries, has_more })
    }

    fn valid_recording_path_in(recordings_dir: &Path, file_name: &str) -> Result<PathBuf> {
        let path = Path::new(file_name);
        if path.extension().and_then(|value| value.to_str()) != Some("wav")
            || path.components().count() != 1
            || !matches!(path.components().next(), Some(Component::Normal(_)))
        {
            return Err(anyhow!("unsafe recording filename"));
        }
        let recordings = fs::canonicalize(recordings_dir)?;
        let requested = recordings.join(path);
        let metadata = fs::symlink_metadata(&requested)?;
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return Err(anyhow!("recording is unavailable or unsafe"));
        }
        let recording = fs::canonicalize(requested)?;
        if !recording.starts_with(&recordings) || !recording.is_file() {
            return Err(anyhow!(
                "recording is unavailable or outside recordings directory"
            ));
        }
        Ok(recording)
    }

    fn wav_info(path: &Path) -> Result<(f64, u64)> {
        let reader = hound::WavReader::open(path)?;
        let spec = reader.spec();
        if spec.sample_rate == 0 {
            return Err(anyhow!("WAV has zero sample rate"));
        }
        Ok((
            reader.duration() as f64 / spec.sample_rate as f64,
            fs::metadata(path)?.len(),
        ))
    }

    pub fn training_storage_summary(&self) -> Result<TrainingStorageSummary> {
        let conn = self.get_connection()?;
        Self::training_storage_summary_with(&conn, &self.recordings_dir)
    }

    fn training_storage_summary_with(
        conn: &Connection,
        recordings_dir: &Path,
    ) -> Result<TrainingStorageSummary> {
        let mut statement = conn.prepare("SELECT id, file_name, timestamp, saved, title, transcription_text, post_processed_text, post_process_prompt, post_process_requested, training_candidate, review_status, corrected_verbatim, reviewed_at, expected_text, source_classification, transcription_model_id, training_capture_profile, custom_words_mode, custom_word_adjusted_text FROM transcription_history WHERE training_candidate = 1")?;
        let entries = statement
            .query_map([], Self::map_history_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut summary = TrainingStorageSummary {
            candidate_count: entries.len() as i64,
            pending_count: 0,
            timeout_assumed_correct_count: 0,
            explicitly_correct_count: 0,
            corrected_count: 0,
            excluded_count: 0,
            reviewed_count: 0,
            valid_audio_duration_seconds: 0.0,
            valid_audio_bytes: 0,
            unavailable_audio_count: 0,
        };
        for entry in entries {
            match entry.review_status {
                TrainingReviewStatus::Pending => summary.pending_count += 1,
                TrainingReviewStatus::TimeoutAssumedCorrect => {
                    summary.timeout_assumed_correct_count += 1
                }
                TrainingReviewStatus::ExplicitlyCorrect => {
                    summary.explicitly_correct_count += 1;
                    summary.reviewed_count += 1;
                }
                TrainingReviewStatus::Corrected => {
                    summary.corrected_count += 1;
                    summary.reviewed_count += 1;
                }
                TrainingReviewStatus::Excluded => summary.excluded_count += 1,
                TrainingReviewStatus::Completed | TrainingReviewStatus::NotRequested => {}
            }
            match Self::valid_recording_path_in(recordings_dir, &entry.file_name)
                .and_then(|path| Self::wav_info(&path))
            {
                Ok((duration, bytes)) => {
                    summary.valid_audio_duration_seconds += duration;
                    summary.valid_audio_bytes += bytes;
                }
                Err(_) => summary.unavailable_audio_count += 1,
            }
        }
        Ok(summary)
    }

    pub fn export_training_dataset(
        &self,
        include_timeout_assumed_correct: bool,
    ) -> Result<TrainingExportSummary> {
        let conn = self.get_connection()?;
        let export_root = self
            .recordings_dir
            .parent()
            .ok_or_else(|| anyhow!("recordings directory has no parent"))?
            .join("training-exports");
        Self::export_training_dataset_with(
            &conn,
            &self.recordings_dir,
            &export_root,
            include_timeout_assumed_correct,
        )
    }

    fn export_training_dataset_with(
        conn: &Connection,
        recordings_dir: &Path,
        export_root: &Path,
        include_timeout_assumed_correct: bool,
    ) -> Result<TrainingExportSummary> {
        let statuses = if include_timeout_assumed_correct {
            "('corrected', 'explicitly_correct', 'timeout_assumed_correct')"
        } else {
            "('corrected', 'explicitly_correct')"
        };
        let sql = format!(
            "SELECT id, file_name, timestamp, saved, title, transcription_text, post_processed_text, post_process_prompt, post_process_requested, training_candidate, review_status, corrected_verbatim, reviewed_at, expected_text, source_classification, transcription_model_id, training_capture_profile, custom_words_mode, custom_word_adjusted_text FROM transcription_history WHERE training_candidate = 1 AND training_capture_profile = 'assisted_train' AND review_status IN {statuses} ORDER BY id ASC"
        );
        let mut statement = conn.prepare(&sql)?;
        let entries = statement
            .query_map([], Self::map_history_entry)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        // Validate every selected record before creating any export content.
        let validated = entries
            .into_iter()
            .map(|entry| {
                let label = match entry.review_status {
                    TrainingReviewStatus::Corrected => entry.corrected_verbatim.clone(),
                    TrainingReviewStatus::ExplicitlyCorrect
                    | TrainingReviewStatus::TimeoutAssumedCorrect => {
                        Some(entry.transcription_text.clone())
                    }
                    _ => None,
                }
                .filter(|label| !label.trim().is_empty())
                .ok_or_else(|| anyhow!("eligible record has no label"))?;
                let path = Self::valid_recording_path_in(recordings_dir, &entry.file_name)?;
                let (duration, bytes) = Self::wav_info(&path)?;
                Ok((entry, path, duration, bytes, label))
            })
            .collect::<Result<Vec<_>>>()?;

        fs::create_dir_all(export_root)?;
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let output = export_root.join(format!("handy-training-{unique}"));
        let staging = export_root.join(format!(".handy-training-stage-{unique}"));
        if output.exists() || staging.exists() {
            return Err(anyhow!("training export destination already exists"));
        }
        fs::create_dir(&staging)?;
        let result = (|| -> Result<TrainingExportSummary> {
            fs::create_dir(staging.join("audio"))?;
            let mut records = Vec::new();
            let mut summary = TrainingExportSummary {
                output_path: output.display().to_string(),
                exported_count: 0,
                corrected_count: 0,
                explicitly_correct_count: 0,
                timeout_assumed_correct_count: 0,
                duration_seconds: 0.0,
                bytes: 0,
                skipped_count: 0,
            };
            for (entry, path, duration, bytes, label) in validated {
                let relative = format!("audio/{:020}.wav", entry.id);
                fs::copy(&path, staging.join(&relative))?;
                records.push(serde_json::json!({"history_id":entry.id,"audio_path":relative,"direct_transcription":entry.transcription_text,"custom_word_adjusted_text":entry.custom_word_adjusted_text,"corrected_text":entry.corrected_verbatim,"label":label,"postprocessed_text":entry.post_processed_text,"review_status":entry.review_status,"training_capture_profile":entry.training_capture_profile,"custom_words_mode":entry.custom_words_mode,"timestamp":entry.timestamp,"audio_duration_seconds":duration,"source_classification":entry.source_classification,"source_classification_available":entry.source_classification.is_some(),"transcription_model_id":entry.transcription_model_id,"transcription_model_id_available":entry.transcription_model_id.is_some(),"app_version":env!("CARGO_PKG_VERSION")}));
                summary.exported_count += 1;
                summary.duration_seconds += duration;
                summary.bytes += bytes;
                match entry.review_status {
                    TrainingReviewStatus::Corrected => summary.corrected_count += 1,
                    TrainingReviewStatus::ExplicitlyCorrect => {
                        summary.explicitly_correct_count += 1
                    }
                    TrainingReviewStatus::TimeoutAssumedCorrect => {
                        summary.timeout_assumed_correct_count += 1
                    }
                    _ => {}
                }
            }
            fs::write(
                staging.join("records.json"),
                serde_json::to_vec_pretty(&records)?,
            )?;
            fs::write(
                staging.join("validation-summary.json"),
                serde_json::to_vec_pretty(&summary)?,
            )?;
            fs::write(staging.join("README.txt"), "Local-only Handy training export. records.json is ordered by history_id; WAV files are copied, never moved. Null provenance was unavailable at recording time.\n")?;
            Ok(summary)
        })();
        match result {
            Ok(summary) => {
                Self::publish_staging_with(&staging, &output, |from, to| fs::rename(from, to))?;
                Ok(summary)
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&staging);
                Err(error)
            }
        }
    }

    fn publish_staging_with<F>(staging: &Path, output: &Path, rename: F) -> Result<()>
    where
        F: FnOnce(&Path, &Path) -> std::io::Result<()>,
    {
        if output.exists() {
            let _ = fs::remove_dir_all(staging);
            return Err(anyhow!("training export destination already exists"));
        }
        if let Err(error) = rename(staging, output) {
            let _ = fs::remove_dir_all(staging);
            return Err(error.into());
        }
        Ok(())
    }

    #[cfg(test)]
    fn get_latest_entry_with_conn(conn: &Connection) -> Result<Option<HistoryEntry>> {
        let mut stmt = conn.prepare(
            "SELECT
                id,
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                training_candidate,
                review_status,
                corrected_verbatim,
                reviewed_at, expected_text, source_classification, transcription_model_id,
                training_capture_profile, custom_words_mode, custom_word_adjusted_text
             FROM transcription_history
             ORDER BY timestamp DESC
             LIMIT 1",
        )?;

        let entry = stmt.query_row([], Self::map_history_entry).optional()?;
        Ok(entry)
    }

    /// Get the latest entry with non-empty transcription text.
    pub fn get_latest_completed_entry(&self) -> Result<Option<HistoryEntry>> {
        let conn = self.get_connection()?;
        Self::get_latest_completed_entry_with_conn(&conn)
    }

    fn get_latest_completed_entry_with_conn(conn: &Connection) -> Result<Option<HistoryEntry>> {
        let mut stmt = conn.prepare(
            "SELECT
                id,
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                training_candidate,
                review_status,
                corrected_verbatim,
                reviewed_at, expected_text, source_classification, transcription_model_id,
                training_capture_profile, custom_words_mode, custom_word_adjusted_text
             FROM transcription_history
             WHERE transcription_text != ''
             ORDER BY timestamp DESC
             LIMIT 1",
        )?;

        let entry = stmt.query_row([], Self::map_history_entry).optional()?;
        Ok(entry)
    }

    pub async fn toggle_saved_status(&self, id: i64) -> Result<()> {
        let conn = self.get_connection()?;

        // Get current saved status
        let current_saved: bool = conn.query_row(
            "SELECT saved FROM transcription_history WHERE id = ?1",
            params![id],
            |row| row.get("saved"),
        )?;

        let new_saved = !current_saved;

        conn.execute(
            "UPDATE transcription_history SET saved = ?1 WHERE id = ?2",
            params![new_saved, id],
        )?;

        debug!("Toggled saved status for entry {}: {}", id, new_saved);

        // Emit history updated event
        if let Err(e) = (HistoryUpdatePayload::Toggled { id }).emit(&self.app_handle) {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(())
    }

    pub fn get_audio_file_path(&self, file_name: &str) -> PathBuf {
        self.recordings_dir.join(file_name)
    }

    pub async fn get_entry_by_id(&self, id: i64) -> Result<Option<HistoryEntry>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT
                id,
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                training_candidate,
                review_status,
                corrected_verbatim,
                reviewed_at, expected_text, source_classification, transcription_model_id,
                training_capture_profile, custom_words_mode, custom_word_adjusted_text
             FROM transcription_history
             WHERE id = ?1",
        )?;

        let entry = stmt.query_row([id], Self::map_history_entry).optional()?;

        Ok(entry)
    }

    pub async fn delete_entry(&self, id: i64) -> Result<()> {
        let conn = self.get_connection()?;

        // Get the entry to find the file name
        if let Some(entry) = self.get_entry_by_id(id).await? {
            // Delete the audio file first
            let file_path = self.get_audio_file_path(&entry.file_name);
            if file_path.exists() {
                if let Err(e) = fs::remove_file(&file_path) {
                    error!("Failed to delete audio file {}: {}", entry.file_name, e);
                    // Continue with database deletion even if file deletion fails
                }
            }
        }

        // Delete from database
        conn.execute(
            "DELETE FROM transcription_history WHERE id = ?1",
            params![id],
        )?;

        debug!("Deleted history entry with id: {}", id);

        // Emit history updated event
        if let Err(e) = (HistoryUpdatePayload::Deleted { id }).emit(&self.app_handle) {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(())
    }

    fn format_timestamp_title(&self, timestamp: i64) -> String {
        if let Some(utc_datetime) = DateTime::from_timestamp(timestamp, 0) {
            // Convert UTC to local timezone
            let local_datetime = utc_datetime.with_timezone(&Local);
            local_datetime.format("%B %e, %Y - %l:%M%p").to_string()
        } else {
            format!("Recording {}", timestamp)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};

    fn setup_conn() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE transcription_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                file_name TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                saved BOOLEAN NOT NULL DEFAULT 0,
                title TEXT NOT NULL,
                transcription_text TEXT NOT NULL,
                post_processed_text TEXT,
                post_process_prompt TEXT,
                post_process_requested BOOLEAN NOT NULL DEFAULT 0,
                training_candidate BOOLEAN NOT NULL DEFAULT 0,
                review_status TEXT NOT NULL DEFAULT 'not_requested'
                    CHECK (review_status IN ('not_requested', 'pending', 'timeout_assumed_correct', 'explicitly_correct', 'corrected', 'excluded', 'completed')),
                corrected_verbatim TEXT,
                reviewed_at INTEGER,
                source_classification TEXT,
                transcription_model_id TEXT,
                training_capture_profile TEXT NOT NULL DEFAULT 'legacy_unclassified',
                custom_words_mode TEXT NOT NULL DEFAULT 'unknown',
                custom_word_adjusted_text TEXT,
                expected_text TEXT
            );",
        )
        .expect("create transcription_history table");
        conn
    }

    fn insert_entry(conn: &Connection, timestamp: i64, text: &str, post_processed: Option<&str>) {
        conn.execute(
            "INSERT INTO transcription_history (
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                training_candidate,
                review_status,
                corrected_verbatim,
                reviewed_at, source_classification, transcription_model_id
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                format!("handy-{}.wav", timestamp),
                timestamp,
                false,
                format!("Recording {}", timestamp),
                text,
                post_processed,
                Option::<String>::None,
                false,
                false,
                "not_requested",
                Option::<String>::None,
                Option::<i64>::None,
                Option::<String>::None,
                Option::<String>::None,
            ],
        )
        .expect("insert history entry");
    }

    #[test]
    fn migration_from_existing_history_preserves_rows_and_adds_valid_training_defaults() {
        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE transcription_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                file_name TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                saved BOOLEAN NOT NULL DEFAULT 0,
                title TEXT NOT NULL,
                transcription_text TEXT NOT NULL,
                post_processed_text TEXT,
                post_process_prompt TEXT,
                post_process_requested BOOLEAN NOT NULL DEFAULT 0
            );
            INSERT INTO transcription_history (
                file_name, timestamp, saved, title, transcription_text
            ) VALUES ('legacy.wav', 1, 0, 'Legacy recording', 'original output');
            PRAGMA user_version = 4;",
        )
        .expect("create version-four history database");

        Migrations::new(MIGRATIONS.to_vec())
            .to_latest(&mut conn)
            .expect("migrate history database to training schema");

        let entry = conn
            .query_row(
                "SELECT id, file_name, timestamp, saved, title, transcription_text, post_processed_text, post_process_prompt, post_process_requested, training_candidate, review_status, corrected_verbatim, reviewed_at, expected_text, source_classification, transcription_model_id, training_capture_profile, custom_words_mode, custom_word_adjusted_text
                 FROM transcription_history WHERE file_name = 'legacy.wav'",
                [],
                HistoryManager::map_history_entry,
            )
            .expect("read migrated history entry");
        assert_eq!(entry.transcription_text, "original output");
        assert_eq!(entry.training_capture_profile, "legacy_unclassified");
        assert_eq!(entry.custom_words_mode, "unknown");
        assert!(!entry.training_candidate);
        assert_eq!(entry.review_status, TrainingReviewStatus::NotRequested);
        assert_eq!(entry.corrected_verbatim, None);
        assert_eq!(entry.reviewed_at, None);
        assert_eq!(entry.expected_text, None);
        assert!(conn
            .execute(
                "UPDATE transcription_history SET review_status = 'unsafe_state' WHERE id = ?1",
                params![entry.id],
            )
            .is_err());
    }

    #[test]
    fn custom_expected_text_maps_without_replacing_direct_output() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "immutable direct output", None);
        conn.execute(
            "UPDATE transcription_history
             SET training_candidate = 1,
                 review_status = 'completed',
                 expected_text = 'The expected sentence.'
             WHERE id = 1",
            [],
        )
        .expect("save custom reading provenance");

        let entry = conn
            .query_row(
                "SELECT id, file_name, timestamp, saved, title, transcription_text,
                        post_processed_text, post_process_prompt, post_process_requested,
                        training_candidate, review_status, corrected_verbatim, reviewed_at,
                        source_classification, transcription_model_id, training_capture_profile,
                        custom_words_mode, custom_word_adjusted_text, expected_text
                 FROM transcription_history WHERE id = 1",
                [],
                HistoryManager::map_history_entry,
            )
            .expect("read custom reading provenance");
        assert_eq!(entry.transcription_text, "immutable direct output");
        assert_eq!(
            entry.expected_text.as_deref(),
            Some("The expected sentence.")
        );
        assert_eq!(entry.review_status, TrainingReviewStatus::Completed);
    }

    #[test]
    fn custom_reading_records_are_excluded_from_assisted_export() {
        let temp = tempfile::tempdir().expect("temp dir");
        let recordings = temp.path().join("recordings");
        let exports = temp.path().join("exports");
        fs::create_dir(&recordings).expect("recordings");
        let conn = setup_conn();
        let assisted = insert_training_entry(
            &conn,
            "assisted.wav",
            "assisted output",
            "explicitly_correct",
            None,
        );
        let custom = insert_training_entry(
            &conn,
            "custom.wav",
            "custom raw output",
            "explicitly_correct",
            None,
        );
        conn.execute(
            "UPDATE transcription_history
             SET training_capture_profile = 'custom_reading',
                 expected_text = 'Expected custom sentence'
             WHERE id = ?1",
            params![custom],
        )
        .expect("mark custom reading profile");
        write_wav(&recordings.join("assisted.wav"));
        write_wav(&recordings.join("custom.wav"));

        let summary =
            HistoryManager::export_training_dataset_with(&conn, &recordings, &exports, true)
                .expect("export assisted records");
        assert_eq!(summary.exported_count, 1);
        let records: Vec<serde_json::Value> = serde_json::from_slice(
            &fs::read(Path::new(&summary.output_path).join("records.json"))
                .expect("read export records"),
        )
        .expect("parse export records");
        assert_eq!(records[0]["history_id"], assisted);
        assert!(records
            .iter()
            .all(|record| { record["training_capture_profile"] != "custom_reading" }));
    }

    #[test]
    fn retry_update_preserves_training_candidate_provenance() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "original output", None);
        conn.execute(
            "UPDATE transcription_history SET training_candidate = 1, review_status = 'pending'",
            [],
        )
        .expect("mark entry as training candidate");

        let error = HistoryManager::update_transcription_with_conn(
            &conn,
            1,
            "replacement output",
            None,
            None,
        )
        .expect_err("training candidate retry must be rejected");
        assert!(error.to_string().contains("training candidate"));

        let stored: String = conn
            .query_row(
                "SELECT transcription_text FROM transcription_history WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .expect("read preserved direct output");
        assert_eq!(stored, "original output");
    }

    #[test]
    fn correction_transition_preserves_raw_provenance_and_is_stale_safe() {
        let mut conn = setup_conn();
        insert_entry(&conn, 100, "raw direct output", None);
        conn.execute(
            "UPDATE transcription_history SET training_candidate = 1, review_status = 'pending' WHERE id = 1",
            [],
        ).expect("mark pending candidate");

        let (entry, changed) = HistoryManager::transition_training_candidate_with_conn(
            &mut conn,
            1,
            "corrected",
            Some("what was spoken"),
        )
        .expect("save correction");
        assert!(changed);
        assert_eq!(entry.transcription_text, "raw direct output");
        assert_eq!(entry.corrected_verbatim.as_deref(), Some("what was spoken"));
        assert_eq!(entry.review_status, TrainingReviewStatus::Corrected);
        assert!(entry.reviewed_at.is_some());

        let (stale, changed) = HistoryManager::transition_training_candidate_with_conn(
            &mut conn,
            1,
            "corrected",
            Some("must not overwrite"),
        )
        .expect("read stale correction");
        assert!(!changed);
        assert_eq!(stale.corrected_verbatim.as_deref(), Some("what was spoken"));
    }

    #[test]
    fn previously_reviewed_candidate_can_be_edited_without_replacing_direct_output() {
        let mut conn = setup_conn();
        insert_entry(&conn, 100, "immutable direct output", None);
        conn.execute(
            "UPDATE transcription_history
             SET training_candidate = 1,
                 review_status = 'corrected',
                 corrected_verbatim = 'old saved label',
                 reviewed_at = 7
             WHERE id = 1",
            [],
        )
        .expect("mark reviewed candidate");

        let (entry, changed) = HistoryManager::update_training_candidate_review_with_conn(
            &mut conn,
            1,
            TrainingReviewStatus::Corrected,
            TrainingReviewStatus::Corrected,
            Some("new saved label"),
        )
        .expect("edit reviewed candidate");

        assert!(changed);
        assert_eq!(entry.transcription_text, "immutable direct output");
        assert_eq!(entry.review_status, TrainingReviewStatus::Corrected);
        assert_eq!(entry.corrected_verbatim.as_deref(), Some("new saved label"));
    }

    #[test]
    fn review_editor_supports_terminal_classifications_and_clears_non_corrected_labels() {
        let mut conn = setup_conn();
        insert_entry(&conn, 100, "immutable direct output", None);
        conn.execute(
            "UPDATE transcription_history
             SET training_candidate = 1,
                 review_status = 'pending',
                 corrected_verbatim = NULL,
                 reviewed_at = NULL
             WHERE id = 1",
            [],
        )
        .expect("mark pending candidate");

        let (explicit, changed) = HistoryManager::update_training_candidate_review_with_conn(
            &mut conn,
            1,
            TrainingReviewStatus::Pending,
            TrainingReviewStatus::ExplicitlyCorrect,
            Some("must be cleared for direct label"),
        )
        .expect("reclassify as explicitly correct");
        assert!(changed);
        assert_eq!(
            explicit.review_status,
            TrainingReviewStatus::ExplicitlyCorrect
        );
        assert_eq!(explicit.transcription_text, "immutable direct output");
        assert_eq!(explicit.corrected_verbatim, None);

        let (timeout, changed) = HistoryManager::update_training_candidate_review_with_conn(
            &mut conn,
            1,
            TrainingReviewStatus::ExplicitlyCorrect,
            TrainingReviewStatus::TimeoutAssumedCorrect,
            None,
        )
        .expect("reclassify as timeout assumed correct");
        assert!(changed);
        assert_eq!(
            timeout.review_status,
            TrainingReviewStatus::TimeoutAssumedCorrect
        );
        assert_eq!(timeout.corrected_verbatim, None);

        let (excluded, changed) = HistoryManager::update_training_candidate_review_with_conn(
            &mut conn,
            1,
            TrainingReviewStatus::TimeoutAssumedCorrect,
            TrainingReviewStatus::Excluded,
            None,
        )
        .expect("reclassify as excluded");
        assert!(changed);
        assert_eq!(excluded.review_status, TrainingReviewStatus::Excluded);
        assert_eq!(excluded.corrected_verbatim, None);

        let (corrected, changed) = HistoryManager::update_training_candidate_review_with_conn(
            &mut conn,
            1,
            TrainingReviewStatus::Excluded,
            TrainingReviewStatus::Corrected,
            Some("final saved label"),
        )
        .expect("reopen excluded candidate as corrected");
        assert!(changed);
        assert_eq!(corrected.review_status, TrainingReviewStatus::Corrected);
        assert_eq!(
            corrected.corrected_verbatim.as_deref(),
            Some("final saved label")
        );
        assert_eq!(corrected.transcription_text, "immutable direct output");
    }

    #[test]
    fn review_editor_rejects_blank_corrected_label_without_mutating_candidate() {
        let mut conn = setup_conn();
        insert_entry(&conn, 100, "immutable direct output", None);
        conn.execute(
            "UPDATE transcription_history
             SET training_candidate = 1,
                 review_status = 'explicitly_correct',
                 corrected_verbatim = NULL,
                 reviewed_at = 7
             WHERE id = 1",
            [],
        )
        .expect("mark reviewed candidate");

        let error = HistoryManager::update_training_candidate_review_with_conn(
            &mut conn,
            1,
            TrainingReviewStatus::ExplicitlyCorrect,
            TrainingReviewStatus::Corrected,
            Some(" \t\n"),
        )
        .expect_err("blank corrected label must be rejected");
        assert!(error.to_string().contains("must not be empty"));

        let (status, label, direct): (String, Option<String>, String) = conn
            .query_row(
                "SELECT review_status, corrected_verbatim, transcription_text
                 FROM transcription_history WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read unchanged candidate");
        assert_eq!(status, "explicitly_correct");
        assert_eq!(label, None);
        assert_eq!(direct, "immutable direct output");
    }

    #[test]
    fn stale_history_action_does_not_overwrite_a_newer_review_status() {
        let mut conn = setup_conn();
        insert_entry(&conn, 100, "immutable direct output", None);
        conn.execute(
            "UPDATE transcription_history
             SET training_candidate = 1,
                 review_status = 'corrected',
                 corrected_verbatim = 'newer saved label',
                 reviewed_at = 9
             WHERE id = 1",
            [],
        )
        .expect("mark candidate with newer review");

        let (entry, changed) = HistoryManager::update_training_candidate_review_with_conn(
            &mut conn,
            1,
            TrainingReviewStatus::Pending,
            TrainingReviewStatus::TimeoutAssumedCorrect,
            None,
        )
        .expect("read stale history action");

        assert!(!changed);
        assert_eq!(entry.review_status, TrainingReviewStatus::Corrected);
        assert_eq!(
            entry.corrected_verbatim.as_deref(),
            Some("newer saved label")
        );
        assert_eq!(entry.transcription_text, "immutable direct output");
    }

    #[test]
    fn exclusion_only_transitions_pending_candidates_and_retains_row() {
        let mut conn = setup_conn();
        insert_entry(&conn, 100, "ordinary", None);
        let (ordinary, changed) =
            HistoryManager::transition_training_candidate_with_conn(&mut conn, 1, "excluded", None)
                .expect("read non-candidate without mutation");
        assert!(!changed);
        assert_eq!(ordinary.review_status, TrainingReviewStatus::NotRequested);

        conn.execute(
            "UPDATE transcription_history SET training_candidate = 1, review_status = 'pending' WHERE id = 1", [],
        ).expect("mark pending candidate");
        let (excluded, changed) =
            HistoryManager::transition_training_candidate_with_conn(&mut conn, 1, "excluded", None)
                .expect("exclude candidate");
        assert!(changed);
        assert_eq!(excluded.review_status, TrainingReviewStatus::Excluded);
        assert!(excluded.reviewed_at.is_some());
        let retained: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM transcription_history WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .expect("read retained row");
        assert_eq!(retained, 1);
    }

    #[test]
    fn timeout_transition_only_updates_pending_training_candidates() {
        let mut conn = setup_conn();
        insert_entry(&conn, 100, "candidate", None);
        conn.execute(
            "UPDATE transcription_history SET training_candidate = 1, review_status = 'pending' WHERE id = 1",
            [],
        )
        .expect("mark pending candidate");

        let (entry, changed) = HistoryManager::mark_training_review_timeout_with_conn(&mut conn, 1)
            .expect("mark timeout");
        assert!(changed);
        assert_eq!(
            entry.review_status,
            TrainingReviewStatus::TimeoutAssumedCorrect
        );
        assert!(entry.reviewed_at.is_some());
    }

    #[test]
    fn unchanged_training_transition_cannot_authorize_paste() {
        let mut conn = setup_conn();
        insert_entry(&conn, 100, "candidate", None);
        conn.execute(
            "UPDATE transcription_history SET training_candidate = 1, review_status = 'excluded' WHERE id = 1",
            [],
        )
        .expect("exclude candidate before stale confirmation");

        let (entry, changed) = HistoryManager::transition_training_candidate_with_conn(
            &mut conn,
            1,
            "explicitly_correct",
            None,
        )
        .expect("read stale candidate");

        let error =
            HistoryManager::require_pending_transition(entry, changed, "confirm training review")
                .expect_err("unchanged transition must fail closed");
        assert!(error.to_string().contains("no longer pending"));
    }

    #[test]
    fn stale_timeout_does_not_overwrite_a_reviewer_status() {
        let mut conn = setup_conn();
        insert_entry(&conn, 100, "candidate", None);
        conn.execute(
            "UPDATE transcription_history SET training_candidate = 1, review_status = 'corrected', corrected_verbatim = 'reviewed', reviewed_at = 7 WHERE id = 1",
            [],
        )
        .expect("mark corrected candidate");

        let (entry, changed) = HistoryManager::mark_training_review_timeout_with_conn(&mut conn, 1)
            .expect("read stale timeout candidate");
        assert!(!changed);
        assert_eq!(entry.review_status, TrainingReviewStatus::Corrected);
        assert_eq!(entry.corrected_verbatim.as_deref(), Some("reviewed"));
        assert_eq!(entry.reviewed_at, Some(7));

        conn.execute(
            "UPDATE transcription_history SET review_status = 'excluded' WHERE id = 1",
            [],
        )
        .expect("exclude candidate");
        let (entry, changed) = HistoryManager::mark_training_review_timeout_with_conn(&mut conn, 1)
            .expect("read excluded candidate");
        assert!(!changed);
        assert_eq!(entry.review_status, TrainingReviewStatus::Excluded);
    }

    #[test]
    fn get_latest_entry_returns_none_when_empty() {
        let conn = setup_conn();
        let entry = HistoryManager::get_latest_entry_with_conn(&conn).expect("fetch latest entry");
        assert!(entry.is_none());
    }

    #[test]
    fn get_latest_entry_returns_newest_entry() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "first", None);
        insert_entry(&conn, 200, "second", Some("processed"));

        let entry = HistoryManager::get_latest_entry_with_conn(&conn)
            .expect("fetch latest entry")
            .expect("entry exists");

        assert_eq!(entry.timestamp, 200);
        assert_eq!(entry.transcription_text, "second");
        assert_eq!(entry.post_processed_text.as_deref(), Some("processed"));
    }

    #[test]
    fn history_provenance_maps_valid_status_and_rejects_invalid_status() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "completed", None);
        conn.execute(
            "UPDATE transcription_history SET training_candidate = 1, review_status = 'pending', corrected_verbatim = 'fixed', reviewed_at = 42",
            [],
        )
        .expect("set candidate provenance");

        let entry = HistoryManager::get_latest_entry_with_conn(&conn)
            .expect("map valid candidate")
            .expect("entry exists");
        assert!(entry.training_candidate);
        assert_eq!(entry.review_status, TrainingReviewStatus::Pending);
        assert_eq!(entry.corrected_verbatim.as_deref(), Some("fixed"));
        assert_eq!(entry.reviewed_at, Some(42));

        conn.pragma_update(None, "ignore_check_constraints", true)
            .expect("temporarily bypass database validation to exercise row mapping");
        conn.execute(
            "UPDATE transcription_history SET review_status = 'unsafe_state'",
            [],
        )
        .expect("inject invalid raw value");
        assert!(HistoryManager::get_latest_entry_with_conn(&conn).is_err());
    }

    #[test]
    fn retention_queries_protect_active_training_candidates() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "ordinary", None);
        insert_entry(&conn, 200, "candidate", None);
        conn.execute(
            "UPDATE transcription_history SET training_candidate = 1, review_status = 'pending' WHERE timestamp = 200",
            [],
        )
        .expect("mark pending candidate");

        let retained: Vec<i64> = conn
            .prepare("SELECT id FROM transcription_history WHERE saved = 0 AND (training_candidate = 0 OR review_status = 'excluded') ORDER BY timestamp")
            .expect("prepare retention query")
            .query_map([], |row| row.get(0))
            .expect("query retention candidates")
            .collect::<rusqlite::Result<_>>()
            .expect("read retention candidates");
        assert_eq!(retained.len(), 1);

        conn.execute(
            "UPDATE transcription_history SET review_status = 'excluded' WHERE timestamp = 200",
            [],
        )
        .expect("exclude candidate");
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM transcription_history WHERE saved = 0 AND (training_candidate = 0 OR review_status = 'excluded')",
                [],
                |row| row.get(0),
            )
            .expect("count retention candidates");
        assert_eq!(count, 2);
    }

    fn insert_training_entry(
        conn: &Connection,
        file_name: &str,
        text: &str,
        status: &str,
        corrected: Option<&str>,
    ) -> i64 {
        conn.execute(
            "INSERT INTO transcription_history (file_name, timestamp, saved, title, transcription_text, post_process_requested, training_candidate, review_status, corrected_verbatim, training_capture_profile, custom_words_mode) VALUES (?1, ?2, 0, 'test', ?3, 0, 1, ?4, ?5, 'assisted_train', 'off')",
            params![file_name, 1_i64, text, status, corrected],
        )
        .expect("insert training entry");
        conn.last_insert_rowid()
    }

    fn write_wav(path: &Path) {
        let mut writer = hound::WavWriter::create(
            path,
            hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .expect("create wav");
        writer.write_sample(0_i16).expect("write sample");
        writer.finalize().expect("finalize wav");
    }

    #[test]
    fn export_training_dataset_selects_labels_in_id_order_and_summarizes() {
        let temp = tempfile::tempdir().expect("create temp directory");
        let recordings = temp.path().join("recordings");
        let exports = temp.path().join("exports");
        fs::create_dir(&recordings).expect("create recordings directory");
        let conn = setup_conn();
        let corrected =
            insert_training_entry(&conn, "one.wav", "raw one", "corrected", Some("fixed one"));
        let explicit =
            insert_training_entry(&conn, "two.wav", "raw two", "explicitly_correct", None);
        insert_training_entry(&conn, "three.wav", "pending", "pending", None);
        insert_training_entry(&conn, "four.wav", "excluded", "excluded", None);
        let timeout = insert_training_entry(
            &conn,
            "five.wav",
            "raw five",
            "timeout_assumed_correct",
            None,
        );
        for name in ["one.wav", "two.wav", "three.wav", "four.wav", "five.wav"] {
            write_wav(&recordings.join(name));
        }

        let summary =
            HistoryManager::export_training_dataset_with(&conn, &recordings, &exports, false)
                .expect("export selected records");
        assert_eq!(summary.exported_count, 2);
        assert_eq!(summary.corrected_count, 1);
        assert_eq!(summary.explicitly_correct_count, 1);
        assert_eq!(summary.timeout_assumed_correct_count, 0);
        assert_eq!(summary.skipped_count, 0);
        assert_eq!(
            summary.bytes,
            fs::metadata(recordings.join("one.wav"))
                .expect("stat first wav")
                .len()
                + fs::metadata(recordings.join("two.wav"))
                    .expect("stat second wav")
                    .len()
        );
        assert_eq!(summary.duration_seconds, 2.0 / 16_000.0);
        let records: Vec<serde_json::Value> = serde_json::from_slice(
            &fs::read(Path::new(&summary.output_path).join("records.json")).expect("read records"),
        )
        .expect("parse records");
        assert_eq!(
            records
                .iter()
                .map(|record| record["history_id"].as_i64())
                .collect::<Vec<_>>(),
            vec![Some(corrected), Some(explicit)]
        );
        assert_eq!(records[0]["label"], "fixed one");
        assert_eq!(records[1]["label"], "raw two");
        assert_eq!(records[0]["training_capture_profile"], "assisted_train");
        assert_eq!(records[0]["custom_words_mode"], "off");
        assert!(records[0].get("postprocess_prompt").is_none());
        assert_eq!(
            records[0]["audio_path"],
            format!("audio/{corrected:020}.wav")
        );
        assert_eq!(
            records[1]["audio_path"],
            format!("audio/{explicit:020}.wav")
        );
        assert!(Path::new(&summary.output_path)
            .join(format!("audio/{corrected:020}.wav"))
            .is_file());
        assert!(!Path::new(&summary.output_path)
            .join(format!("audio/{timeout:020}.wav"))
            .exists());

        let timeout_summary =
            HistoryManager::export_training_dataset_with(&conn, &recordings, &exports, true)
                .expect("export timeout when opted in");
        assert_eq!(timeout_summary.exported_count, 3);
        assert_eq!(timeout_summary.timeout_assumed_correct_count, 1);
        let timeout_records: Vec<serde_json::Value> = serde_json::from_slice(
            &fs::read(Path::new(&timeout_summary.output_path).join("records.json"))
                .expect("read records"),
        )
        .expect("parse records");
        assert_eq!(timeout_records[2]["history_id"], timeout);
        assert_eq!(timeout_records[2]["label"], "raw five");
        assert_eq!(
            timeout_records[0]["source_classification"],
            serde_json::Value::Null
        );
        assert_eq!(
            timeout_records[0]["transcription_model_id"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn training_export_excludes_held_out_and_legacy_records() {
        let temp = tempfile::tempdir().expect("temp dir");
        let recordings = temp.path().join("recordings");
        let exports = temp.path().join("exports");
        fs::create_dir(&recordings).expect("recordings");
        let conn = setup_conn();
        for (name, profile) in [
            ("held.wav", "unassisted_held_out"),
            ("legacy.wav", "legacy_unclassified"),
        ] {
            insert_training_entry(&conn, name, "raw", "explicitly_correct", None);
            conn.execute("UPDATE transcription_history SET training_capture_profile = ?1 WHERE file_name = ?2", params![profile, name]).expect("profile");
            write_wav(&recordings.join(name));
        }
        let summary =
            HistoryManager::export_training_dataset_with(&conn, &recordings, &exports, true)
                .expect("export");
        assert_eq!(summary.exported_count, 0);
    }

    #[test]
    fn export_training_dataset_fails_closed_and_preserves_sources() {
        for (name, prepare, status, corrected) in [
            ("missing.wav", None, "explicitly_correct", None),
            ("malformed.wav", Some(false), "explicitly_correct", None),
            ("zero-rate.wav", Some(true), "explicitly_correct", None),
            ("../unsafe.wav", Some(false), "explicitly_correct", None),
            ("unlabeled.wav", Some(false), "corrected", None),
        ] {
            let temp = tempfile::tempdir().expect("create temp directory");
            let recordings = temp.path().join("recordings");
            let exports = temp.path().join("exports");
            fs::create_dir(&recordings).expect("create recordings directory");
            let conn = setup_conn();
            insert_training_entry(&conn, name, "raw", status, corrected);
            if let Some(zero_rate) = prepare {
                let path = recordings.join(name);
                if zero_rate {
                    write_wav(&path);
                    let mut bytes = fs::read(&path).expect("read wav");
                    bytes[24..28].copy_from_slice(&0_u32.to_le_bytes());
                    fs::write(&path, bytes).expect("write zero-rate wav");
                } else {
                    fs::write(&path, b"not a wav").expect("write malformed wav");
                }
            }
            fs::create_dir(&exports).expect("create exports directory");
            fs::write(exports.join("existing-export"), b"preserve")
                .expect("create existing export");
            assert!(
                HistoryManager::export_training_dataset_with(&conn, &recordings, &exports, false)
                    .is_err(),
                "{name} must fail"
            );
            assert_eq!(
                fs::read(exports.join("existing-export")).expect("read existing export"),
                b"preserve"
            );
            assert_eq!(fs::read_dir(&exports).expect("read exports").count(), 1);
            if name != "missing.wav" && name != "../unsafe.wav" {
                assert!(recordings.join(name).is_file());
            }
        }
    }

    #[test]
    fn training_summary_counts_valid_statuses_independently_of_audio() {
        let temp = tempfile::tempdir().expect("create temp directory");
        let recordings = temp.path().join("recordings");
        fs::create_dir(&recordings).expect("create recordings directory");
        let conn = setup_conn();
        for (name, status) in [
            ("pending.wav", "pending"),
            ("timeout.wav", "timeout_assumed_correct"),
            ("explicit.wav", "explicitly_correct"),
            ("corrected.wav", "corrected"),
            ("excluded.wav", "excluded"),
        ] {
            insert_training_entry(&conn, name, "raw", status, Some("label"));
        }
        write_wav(&recordings.join("pending.wav"));
        fs::write(recordings.join("timeout.wav"), b"corrupt").expect("write corrupt wav");

        let summary = HistoryManager::training_storage_summary_with(&conn, &recordings)
            .expect("summarize training storage");
        assert_eq!(summary.candidate_count, 5);
        assert_eq!(summary.pending_count, 1);
        assert_eq!(summary.timeout_assumed_correct_count, 1);
        assert_eq!(summary.explicitly_correct_count, 1);
        assert_eq!(summary.corrected_count, 1);
        assert_eq!(summary.excluded_count, 1);
        assert_eq!(summary.reviewed_count, 2);
        assert_eq!(summary.unavailable_audio_count, 4);
    }

    #[test]
    fn history_filters_compose_with_cursor_and_limit_plus_one() {
        let conn = setup_conn();
        for (timestamp, status) in [
            (1, "pending"),
            (2, "explicitly_correct"),
            (3, "pending"),
            (4, "corrected"),
            (5, "pending"),
        ] {
            insert_training_entry(
                &conn,
                &format!("{timestamp}.wav"),
                "raw",
                status,
                Some("label"),
            );
        }
        let pending = HistoryManager::get_history_entries_with_conn(
            &conn,
            Some(6),
            Some(2),
            HistoryFilter::Pending,
        )
        .expect("get pending page");
        assert_eq!(
            pending
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![5, 3]
        );
        assert!(pending.has_more);
        let later_pending = HistoryManager::get_history_entries_with_conn(
            &conn,
            Some(3),
            Some(2),
            HistoryFilter::Pending,
        )
        .expect("get later pending page");
        assert_eq!(
            later_pending
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert!(!later_pending.has_more);
        let reviewed = HistoryManager::get_history_entries_with_conn(
            &conn,
            Some(5),
            Some(1),
            HistoryFilter::Reviewed,
        )
        .expect("get reviewed page");
        assert_eq!(
            reviewed
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![4]
        );
        assert!(reviewed.has_more);
    }

    #[test]
    fn history_cursor_without_limit_returns_an_error() {
        let conn = setup_conn();
        assert!(HistoryManager::get_history_entries_with_conn(
            &conn,
            Some(1),
            None,
            HistoryFilter::All,
        )
        .is_err());
    }

    #[test]
    fn empty_correction_is_rejected_without_transitioning_candidate() {
        let mut conn = setup_conn();
        insert_entry(&conn, 100, "raw direct output", None);
        conn.execute(
            "UPDATE transcription_history SET training_candidate = 1, review_status = 'pending'",
            [],
        )
        .expect("mark pending candidate");
        assert!(HistoryManager::transition_training_candidate_with_conn(
            &mut conn,
            1,
            "corrected",
            Some(" \t\n "),
        )
        .is_err());
        let status: String = conn
            .query_row(
                "SELECT review_status FROM transcription_history WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .expect("read unchanged status");
        assert_eq!(status, "pending");
        assert!(HistoryManager::transition_training_candidate_with_conn(
            &mut conn,
            1,
            "corrected",
            Some("¡Hola! 你好。"),
        )
        .is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn export_rejects_actual_recording_symlink_before_publication() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("create temp directory");
        let recordings = temp.path().join("recordings");
        let exports = temp.path().join("exports");
        fs::create_dir(&recordings).expect("create recordings directory");
        fs::create_dir(&exports).expect("create exports directory");
        let outside = temp.path().join("outside.wav");
        write_wav(&outside);
        symlink(&outside, recordings.join("linked.wav")).expect("create recording symlink");
        let conn = setup_conn();
        insert_training_entry(&conn, "linked.wav", "raw", "explicitly_correct", None);

        assert!(
            HistoryManager::export_training_dataset_with(&conn, &recordings, &exports, false)
                .is_err()
        );
        assert!(outside.is_file());
        assert_eq!(fs::read_dir(&exports).expect("read exports").count(), 0);
    }

    #[test]
    fn failed_publish_removes_only_its_staging_directory() {
        let temp = tempfile::tempdir().expect("create temp directory");
        let staging = temp.path().join(".stage");
        let output = temp.path().join("output");
        let existing_output = temp.path().join("existing-output");
        fs::create_dir(&staging).expect("create staging directory");
        fs::write(staging.join("dataset"), b"staged").expect("write staged data");
        fs::create_dir(&existing_output).expect("create existing output");
        fs::write(existing_output.join("keep"), b"preserve").expect("write existing output");

        assert!(
            HistoryManager::publish_staging_with(&staging, &output, |_from, _to| {
                Err(std::io::Error::other("simulated rename failure"))
            })
            .is_err()
        );
        assert!(!staging.exists());
        assert_eq!(
            fs::read(existing_output.join("keep")).expect("read existing output"),
            b"preserve"
        );
    }

    #[test]
    fn get_latest_completed_entry_skips_empty_entries() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "completed", None);
        insert_entry(&conn, 200, "", None);

        let entry = HistoryManager::get_latest_completed_entry_with_conn(&conn)
            .expect("fetch latest completed entry")
            .expect("completed entry exists");

        assert_eq!(entry.timestamp, 100);
        assert_eq!(entry.transcription_text, "completed");
    }
}
