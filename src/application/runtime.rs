use crate::application::ai_memory_extraction::{
    AiMemoryExtractionStore, extract_ai_memory_candidates,
};
use crate::application::asr::{AsrPort, AsrRequest, S3AudioObjectReference};
use crate::application::auto_stop::{AutoStopSignal, AutoStopState};
use crate::application::bot::{BotCommandService, StartCommandInput, StopCommandInput};
use crate::application::command::{
    CommandError, PermissionSet, RecordStartPreflight, RecordStartRequest,
    record_start_after_preflight, validate_record_start_preconditions,
};
use crate::application::live_transcription_dispatcher::{
    DEFAULT_LIVE_TRANSCRIPTION_QUEUE_LIMIT, LiveTranscriptionDispatcher,
};
use crate::application::recording_writer::{
    BoundedRecordingWriter, ChunkWriteOutcome, DEFAULT_RECORDING_WRITER_BYTE_LIMIT,
    DEFAULT_RECORDING_WRITER_TASK_LIMIT,
};
use crate::application::recovery_runner::{RecoveryEffect, run_recovery};
use crate::application::retention_cleanup::{
    RETENTION_CLEANUP_INTERVAL, RetentionCleanupGate, apply_retention_database_cleanup,
    apply_retention_filesystem_cleanup, collect_retention_cleanup_plan,
    run_periodic_retention_cleanup, try_start_retention_cleanup_loop,
};
use crate::application::stop::StopOutcome;
use crate::application::summary::SummaryEngine;
use crate::application::worker::{
    SUMMARY_JOB_HEARTBEAT_INTERVAL, SummaryJobHeartbeatGuard, SummaryNotificationReceipt,
    SummaryStatusNotification, SummaryUrlNotification, complete_summary_job_after_notification,
    durable_s3_audio_source, enqueue_summary_job, mark_summary_meeting_failed_from_summary_state,
    spawn_summary_job_heartbeat,
};
use crate::audio::meeting_audio::{
    AudioChunkManifestEntry, ProcessedAudioChunk, build_speaker_audio_inputs,
    build_speaker_audio_inputs_excluding_processed_chunks, compute_meeting_start_ms, load_chunks,
    manifest_asr_usage_audio_paths, manifest_meeting_start_ms, prepare_manifest_asr_inputs,
    scan_chunk_manifest, scan_mixdown_chunk_manifest,
};
use crate::audio::receiver::ReceiverConfig;
use crate::audio::recording_session::{
    FlushResult, PersistedChunk, PreparedChunk, RecordingSession,
};
use crate::audio::songbird_adapter::{AdaptedVoiceFrames, SsrcTracker, adapt_voice_tick};
use crate::bootstrap::config::{AppConfig, AppRole, SummaryHarness, SummaryProvider};
use crate::domain::authz::{
    MemberRoleSource, RbacPermission, RbacSubject, UserRole, resolve_rbac_permission,
};
use crate::domain::feedback::TranscriptFeedbackStatus;
use crate::domain::person_alias::PersonAliasReviewStatus;
use crate::domain::recovery::RecoveryCandidate;
use crate::domain::speaker::SpeakerProfile;
use crate::domain::transcript::{
    MAX_DB_TIMESTAMP_MS, NormalizationConfig, TranscriptSegment, TranscriptSource,
    normalize_segments, ordered_transcript_segments, render_for_summary, sort_transcript_segments,
};
use crate::domain::usage::{
    EntitlementAction, EntitlementEvaluator, NewUsageEvent, UsageDetailJson, UsageMetric,
    UsageSnapshot, recording_minutes_from_seconds,
};
use crate::domain::{JobType, MeetingStatus, StopReason};
use crate::infrastructure::agent::{SummaryClientConfig, build_summary_client};
use crate::infrastructure::integrations::{
    CommandWhisperClient, DEFAULT_COMMAND_TIMEOUT, S3StreamingWhisperClient,
};
use crate::infrastructure::queue::{Job, JobQueue, retry_delay_seconds};
use crate::infrastructure::retry::RetryPolicy;
use crate::infrastructure::sql::{
    RECOVERY_REQUEUE_STALE_RUNNING_SUMMARY_JOB_SQL, RECOVERY_SCAN_SQL,
    RECOVERY_SUMMARY_JOB_STATUS_SQL,
};
use crate::infrastructure::sql_store::{PgSqlExecutor, SqlExecutor, SqlJobQueue, SqlMeetingStore};
use crate::infrastructure::storage::{
    EffectiveMeetingSettings, MeetingSettingsDefaults, MeetingStore, StatusMessageMetadata,
    StoreError, StoredMeeting,
};
use crate::infrastructure::storage_fs::{ChunkStorage, SavedChunk};
use crate::infrastructure::storage_s3::{
    MeetingChunkStorage, UPLOAD_RECEIPT_WAIT_TIMEOUT, UploadReceiptStatus,
};
use crate::interfaces::posting::{DISCORD_MESSAGE_LIMIT, split_discord_message};
use crate::interfaces::vc_text::{fetch_vc_text_messages, warn_and_fallback_on_vc_text_error};
use crate::interfaces::web::{
    GuildCache, PermissionCache, clear_permission_cache, invalidate_guild_cache,
    invalidate_permission_cache_for_channel, invalidate_permission_cache_for_user,
};
use chrono::{DateTime, Utc};
use serenity::all::{
    ChannelId, ChannelType, CommandDataOptionValue, CommandInteraction, CommandOptionType,
    CreateCommand, CreateCommandOption, CreateInteractionResponse,
    CreateInteractionResponseMessage, CreateThread, EditInteractionResponse, EditMessage,
    EditThread, GatewayIntents, Guild, GuildChannel, GuildId, GuildMemberUpdateEvent, Interaction,
    Member, Message, MessageId, PartialGuild, Ready, Role, RoleId, User, UserId, VoiceState,
};
use serenity::async_trait;
use serenity::http::Http;
use serenity::prelude::{Context, EventHandler};
use songbird::driver::{DecodeConfig, DecodeMode};
use songbird::{
    Config as SongbirdConfig, CoreEvent, Event, EventContext, EventHandler as SongbirdEventHandler,
    SerenityInit,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, RwLock, RwLockWriteGuard, mpsc, watch};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

pub const RECORD_START_COMMAND: &str = "record-start";
pub const RECORD_STOP_COMMAND: &str = "record-stop";
pub const SCHEDULE_CREATE_COMMAND: &str = "schedule-create";
pub const SCHEDULE_LIST_COMMAND: &str = "schedule-list";
pub const SCHEDULE_CANCEL_COMMAND: &str = "schedule-cancel";
const AUTO_STOP_GRACE_MAX_CACHE_MISS_CHECKS: u32 = 10;
const DRIVER_DISCONNECT_GRACE_MAX_CACHE_MISS_CHECKS: u32 = 10;
const RECORDING_STOP_MAX_RETRIES: u32 = 10;
const RECORDING_LOOKUP_MAX_RETRIES: u32 = 10;
const RECORDING_TERMINAL_CLEANUP_MAX_RETRIES: u32 = 3;
const RECORDING_START_CLEANUP_MAX_RETRIES: u32 = 3;
const RECORDING_START_CLEANUP_RETRY_DELAY: Duration = Duration::from_secs(1);
const SHUTDOWN_GRACE_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_VOICE_LEAVE_TIMEOUT: Duration = Duration::from_secs(5);
const RECORDING_VOICE_JOIN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandSpec {
    pub name: &'static str,
    pub description: &'static str,
}

#[derive(Clone)]
pub struct SummaryJobWakeups {
    inner: Arc<SummaryJobWakeupsInner>,
}

struct SummaryJobWakeupsInner {
    pending: Mutex<VecDeque<String>>,
    notify: Notify,
}

impl SummaryJobWakeups {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SummaryJobWakeupsInner {
                pending: Mutex::new(VecDeque::new()),
                notify: Notify::new(),
            }),
        }
    }

    pub async fn enqueue(&self, meeting_id: String) {
        self.inner.pending.lock().await.push_back(meeting_id);
        self.inner.notify.notify_one();
    }

    async fn next(&self, shutdown_token: &CancellationToken) -> Option<String> {
        loop {
            if let Some(meeting_id) = self.inner.pending.lock().await.pop_front() {
                return Some(meeting_id);
            }
            tokio::select! {
                _ = self.inner.notify.notified() => {}
                _ = shutdown_token.cancelled() => return None,
            }
        }
    }
}

impl Default for SummaryJobWakeups {
    fn default() -> Self {
        Self::new()
    }
}

pub fn slash_command_specs() -> Vec<SlashCommandSpec> {
    vec![
        SlashCommandSpec {
            name: RECORD_START_COMMAND,
            description: "Start recording in your current voice channel",
        },
        SlashCommandSpec {
            name: RECORD_STOP_COMMAND,
            description: "Stop the active recording in this guild",
        },
        SlashCommandSpec {
            name: SCHEDULE_CREATE_COMMAND,
            description: "Create a weekly voice recording schedule",
        },
        SlashCommandSpec {
            name: SCHEDULE_LIST_COMMAND,
            description: "List active recording schedules",
        },
        SlashCommandSpec {
            name: SCHEDULE_CANCEL_COMMAND,
            description: "Cancel a recording schedule",
        },
    ]
}

pub fn create_serenity_commands() -> Vec<CreateCommand> {
    slash_command_specs()
        .into_iter()
        .map(|spec| match spec.name {
            RECORD_START_COMMAND => CreateCommand::new(spec.name).description(spec.description),
            RECORD_STOP_COMMAND => CreateCommand::new(spec.name).description(spec.description),
            SCHEDULE_CREATE_COMMAND => CreateCommand::new(spec.name)
                .description(spec.description)
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::Channel,
                        "voice",
                        "Voice channel to record",
                    )
                    .required(true)
                    .channel_types(vec![ChannelType::Voice, ChannelType::Stage]),
                )
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "start_at",
                        "First start time in RFC3339 UTC, e.g. 2026-10-20T09:00:00Z",
                    )
                    .required(true),
                )
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::Integer,
                        "duration_minutes",
                        "Recording window length (1-1440 minutes)",
                    )
                    .required(true)
                    .min_int_value(1)
                    .max_int_value(1440),
                ),
            SCHEDULE_CANCEL_COMMAND => CreateCommand::new(spec.name)
                .description(spec.description)
                .add_option(
                    CreateCommandOption::new(
                        CommandOptionType::String,
                        "schedule_id",
                        "Schedule ID",
                    )
                    .required(true),
                ),
            SCHEDULE_LIST_COMMAND => CreateCommand::new(spec.name).description(spec.description),
            _ => CreateCommand::new(spec.name).description(spec.description),
        })
        .collect()
}

pub fn validate_command_guild(
    command_guild_id: Option<GuildId>,
    configured_guild_id: GuildId,
) -> Result<GuildId, String> {
    let guild_id =
        command_guild_id.ok_or_else(|| "guild_id is required for this command".to_owned())?;
    if guild_id != configured_guild_id {
        return Err("command is not configured for this guild".to_owned());
    }
    Ok(guild_id)
}

pub async fn run_guild_scoped_command<F, Fut>(
    command_guild_id: Option<GuildId>,
    configured_guild_id: GuildId,
    command_work: F,
) -> String
where
    F: FnOnce(GuildId) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let result = match validate_command_guild(command_guild_id, configured_guild_id) {
        Ok(guild_id) => command_work(guild_id).await,
        Err(err) => Err(err),
    };
    match result {
        Ok(message) => message,
        Err(err) => format!("error: {err}"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RuntimeCommandInput {
    RecordStart(Box<StartCommandInput>),
    RecordStop {
        guild_id: String,
        user_id: String,
        caller_role: UserRole,
        reason: StopReason,
    },
}

pub fn dispatch_runtime_command<S>(
    service: &mut BotCommandService<S>,
    input: RuntimeCommandInput,
) -> Result<String, CommandError>
where
    S: MeetingStore,
{
    match input {
        RuntimeCommandInput::RecordStart(value) => service.handle_record_start(*value),
        RuntimeCommandInput::RecordStop {
            guild_id,
            user_id,
            caller_role,
            reason,
        } => service.handle_record_stop(StopCommandInput {
            guild_id,
            user_id,
            caller_role,
            reason,
        }),
    }
}

fn complete_record_start_after_runtime_setup<S>(
    service: &mut BotCommandService<S>,
    input: StartCommandInput,
    preflight: RecordStartPreflight,
) -> Result<String, String>
where
    S: MeetingStore,
{
    let result = record_start_after_preflight(
        &mut service.store,
        RecordStartRequest {
            meeting_id: input.meeting_id,
            guild_id: input.guild_id,
            started_by_user_id: input.user_id,
            command_channel_id: input.command_channel_id,
            user_voice_channel_id: input.user_voice_channel_id,
            user_voice_channel_name: input.user_voice_channel_name,
            permissions: input.permissions,
            caller_role: input.caller_role,
            effective_settings: input.effective_settings,
        },
        preflight,
    )
    .map_err(|err| err.to_string())?;

    Ok(format!(
        "録音を開始しました: meeting_id={}, vc={}, report_channel={}",
        result.meeting_id, result.voice_channel_id, result.report_channel_id
    ))
}

pub fn stop_and_enqueue_summary_job<S, Q>(
    service: &mut BotCommandService<S>,
    queue: &mut Q,
    guild_id: &str,
    user_id: &str,
    caller_role: UserRole,
    expected_meeting_id: Option<&str>,
    reason: StopReason,
) -> Result<crate::application::bot::StopCommandResult, String>
where
    S: MeetingStore,
    Q: crate::infrastructure::queue::JobQueue,
{
    stop_and_enqueue_summary_job_for_teardown(
        service,
        queue,
        guild_id,
        user_id,
        caller_role,
        expected_meeting_id,
        reason,
        false,
    )
    .map(|result| result.stop_result)
    .map_err(|err| err.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordingStopTeardownResult {
    stop_result: crate::application::bot::StopCommandResult,
    summary_job_enqueued: bool,
    /// The summary job was deliberately not enqueued because the final audio
    /// flush failed; the caller must enqueue it only after the tail flush
    /// saves the pending chunks (or mark the meeting failed).
    summary_job_deferred: bool,
}

#[allow(clippy::too_many_arguments)]
fn stop_and_enqueue_summary_job_for_teardown<S, Q>(
    service: &mut BotCommandService<S>,
    queue: &mut Q,
    guild_id: &str,
    user_id: &str,
    caller_role: UserRole,
    expected_meeting_id: Option<&str>,
    reason: StopReason,
    defer_summary_enqueue: bool,
) -> Result<RecordingStopTeardownResult, TeardownStopError>
where
    S: MeetingStore,
    Q: crate::infrastructure::queue::JobQueue,
{
    if let Some(expected_meeting_id) = expected_meeting_id {
        let active = service
            .store
            .find_active_meeting_by_guild(guild_id)
            .map_err(|err| TeardownStopError::Other(err.to_string()))?
            .ok_or_else(|| {
                TeardownStopError::TargetAbsent(CommandError::NoActiveMeeting.to_string())
            })?;
        if active.id != expected_meeting_id {
            return Err(TeardownStopError::TargetAbsent(format!(
                "active meeting changed before stop: expected={expected_meeting_id}, actual={}",
                active.id
            )));
        }
    }

    let stop_result = service
        .handle_record_stop_result(StopCommandInput {
            guild_id: guild_id.to_owned(),
            user_id: user_id.to_owned(),
            caller_role,
            reason,
        })
        .map_err(|err| match err {
            CommandError::NoActiveMeeting => TeardownStopError::TargetAbsent(err.to_string()),
            err => TeardownStopError::Other(err.to_string()),
        })?;

    if stop_result.outcome == StopOutcome::Owner {
        record_recording_duration_usage(&mut service.store, &stop_result.meeting_id);
    }

    let should_enqueue = match stop_result.outcome {
        StopOutcome::Owner => true,
        StopOutcome::AlreadyHandled => service
            .store
            .get_meeting(&stop_result.meeting_id)
            .map_err(|err| TeardownStopError::Other(err.to_string()))?
            .is_some_and(|meeting| meeting.status == MeetingStatus::Stopping),
    };

    if should_enqueue {
        if service
            .store
            .get_effective_meeting_settings(&stop_result.meeting_id)
            .map_err(|err| TeardownStopError::Other(err.to_string()))?
            .is_some_and(|settings| !settings.summary_enabled)
        {
            info!(
                meeting_id = %stop_result.meeting_id,
                "summary job not enqueued because meeting snapshot disabled summaries"
            );
            service
                .store
                .set_meeting_status(
                    &stop_result.meeting_id,
                    MeetingStatus::Posted,
                    Some(MeetingStatus::Stopping),
                )
                .map_err(|err| TeardownStopError::Other(err.to_string()))?;
            service
                .store
                .set_error_message(&stop_result.meeting_id, None)
                .map_err(|err| TeardownStopError::Other(err.to_string()))?;
            return Ok(RecordingStopTeardownResult {
                stop_result,
                summary_job_enqueued: false,
                summary_job_deferred: false,
            });
        }
        let job_id = format!("summary-{}", stop_result.meeting_id);
        if defer_summary_enqueue {
            // A failed final flush leaves chunks only in memory; the job must
            // not become claimable until the post-leave tail flush saves them
            // (or the meeting is marked failed after the audio is lost).
            return Ok(RecordingStopTeardownResult {
                stop_result,
                summary_job_enqueued: false,
                summary_job_deferred: true,
            });
        }
        match enqueue_summary_job(queue, &job_id, &stop_result.meeting_id) {
            Ok(()) => {
                info!(
                    meeting_id = %stop_result.meeting_id,
                    job_id = %job_id,
                    "summary job enqueued after stop"
                );
            }
            Err(crate::application::worker::WorkerError::AlreadyExists) => {
                debug!(
                    meeting_id = %stop_result.meeting_id,
                    job_id = %job_id,
                    "summary job already exists after stop"
                );
            }
            Err(err) => return Err(TeardownStopError::Other(err.to_string())),
        }
        return Ok(RecordingStopTeardownResult {
            stop_result,
            summary_job_enqueued: true,
            summary_job_deferred: false,
        });
    }

    Ok(RecordingStopTeardownResult {
        stop_result,
        summary_job_enqueued: false,
        summary_job_deferred: false,
    })
}

fn record_recording_duration_usage<S: MeetingStore>(store: &mut S, meeting_id: &str) {
    let meeting = match store.get_meeting(meeting_id) {
        Ok(Some(meeting)) => meeting,
        Ok(None) => {
            warn!(meeting_id, "meeting missing while recording usage duration");
            return;
        }
        Err(err) => {
            warn!(
                meeting_id,
                error = %err,
                "failed to load meeting for recording usage duration"
            );
            return;
        }
    };
    let Some(duration_seconds) = recording_duration_seconds(&meeting) else {
        warn!(
            meeting_id,
            started_at = %meeting.started_at.is_some(),
            stopped_at = %meeting.stopped_at.is_some(),
            "skipping recording usage duration because timestamps are unavailable"
        );
        return;
    };
    let event = NewUsageEvent {
        id: format!("usage:recording_minutes:{meeting_id}"),
        tenant_id: None,
        guild_id: meeting.guild_id,
        meeting_id: Some(meeting_id.to_owned()),
        job_id: None,
        resource_type: Some("meeting".to_owned()),
        resource_id: Some(meeting_id.to_owned()),
        metric: UsageMetric::RecordingMinutes,
        quantity: recording_minutes_from_seconds(duration_seconds),
        detail_json: UsageDetailJson::new(serde_json::json!({
            "duration_seconds": duration_seconds
        }))
        .expect("usage detail must be a JSON object"),
        observed_at: Utc::now(),
    };
    if let Err(err) = store.append_usage_event(&event) {
        warn!(
            meeting_id,
            usage_event_id = %event.id,
            error = %err,
            "failed to append recording usage event; continuing in observe-only mode"
        );
    }
}

fn recording_duration_seconds(meeting: &StoredMeeting) -> Option<u64> {
    if let Some(duration_seconds) = meeting.duration_seconds {
        return Some(duration_seconds);
    }
    let started_at = meeting.started_at?;
    let stopped_at = meeting.stopped_at?;
    let seconds = stopped_at.signed_duration_since(started_at).num_seconds();
    Some(seconds.max(0) as u64)
}

pub fn meeting_audio_dir(
    base_dir: &str,
    guild_id: &str,
    voice_channel_id: &str,
    meeting_id: &str,
) -> PathBuf {
    crate::infrastructure::workspace::MeetingWorkspaceLayout::new(base_dir)
        .for_meeting(guild_id, voice_channel_id, meeting_id)
        .audio_dir()
}

pub fn meeting_audio_path(
    base_dir: &str,
    guild_id: &str,
    voice_channel_id: &str,
    meeting_id: &str,
) -> String {
    crate::infrastructure::workspace::MeetingWorkspaceLayout::new(base_dir)
        .for_meeting(guild_id, voice_channel_id, meeting_id)
        .mixdown_path()
        .to_string_lossy()
        .to_string()
}

pub(crate) fn has_nonempty_audio_chunk(meeting_dir: &Path) -> Result<bool, String> {
    let entries = match fs::read_dir(meeting_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "failed to read meeting dir {}: {err}",
                meeting_dir.display()
            ));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|err| format!("failed to read dir entry: {err}"))?;
        let path = entry.path();
        if path.is_dir() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase());
        let is_candidate = matches!(ext.as_deref(), Some("wav" | "opus"))
            && path.file_stem().and_then(|stem| stem.to_str()) != Some("mixdown");
        if !is_candidate {
            continue;
        }
        let size = entry
            .metadata()
            .map_err(|err| format!("failed to read metadata {}: {err}", path.display()))?
            .len();
        if size > 44 {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecoverableAudioDir {
    path: PathBuf,
    is_legacy: bool,
}

fn recoverable_audio_dir_with_legacy_fallback(
    primary_dir: PathBuf,
    legacy_dir: PathBuf,
) -> Result<Option<RecoverableAudioDir>, String> {
    let primary_error = match has_nonempty_audio_chunk(&primary_dir) {
        Ok(true) => {
            return Ok(Some(RecoverableAudioDir {
                path: primary_dir,
                is_legacy: false,
            }));
        }
        Ok(false) => None,
        Err(err) => Some(err),
    };
    match has_nonempty_audio_chunk(&legacy_dir) {
        Ok(true) => {}
        Ok(false) => {
            if let Some(err) = primary_error {
                return Err(err);
            }
            return Ok(None);
        }
        Err(legacy_err) => {
            if let Some(primary_err) = primary_error {
                return Err(format!(
                    "{primary_err}; legacy fallback also failed: {legacy_err}"
                ));
            }
            return Err(legacy_err);
        }
    }
    Ok(Some(RecoverableAudioDir {
        path: legacy_dir,
        is_legacy: true,
    }))
}

fn final_transcript_playback_dir(
    primary_dir: PathBuf,
    legacy_dir: PathBuf,
) -> Result<PathBuf, String> {
    if let Some(audio_dir) =
        recoverable_audio_dir_with_legacy_fallback(primary_dir.clone(), legacy_dir.clone())?
    {
        return Ok(audio_dir.path);
    }
    if primary_dir.join("mixdown.wav").is_file() {
        return Ok(primary_dir);
    }
    if legacy_dir.join("mixdown.wav").is_file() {
        return Ok(legacy_dir);
    }
    Err(format!(
        "no recoverable audio chunks or playback mixdown found in {} or {}",
        primary_dir.display(),
        legacy_dir.display()
    ))
}

pub(crate) fn has_recoverable_audio_with_legacy_fallback(
    primary_dir: PathBuf,
    legacy_dir: PathBuf,
) -> Result<bool, String> {
    recoverable_audio_dir_with_legacy_fallback(primary_dir, legacy_dir)
        .map(|audio_dir| audio_dir.is_some())
}

fn recovery_can_resume_from_final_transcript(status: MeetingStatus) -> bool {
    matches!(
        status,
        MeetingStatus::Stopping | MeetingStatus::Transcribing | MeetingStatus::Summarizing
    )
}

fn flush_session_for_teardown<S: ChunkStorage>(
    session: &mut RecordingSession<S>,
    guild_id: &str,
    phase: &str,
) -> Result<(), String> {
    match session.flush_all() {
        Ok(result) => {
            if let Some(err) = audio_flush_incomplete_error(&result, "final") {
                warn!(
                    guild_id = %guild_id,
                    failed = result.failed.len(),
                    cumulative_dropped_chunks = result.audio_loss.dropped_chunks,
                    cumulative_dropped_bytes = result.audio_loss.dropped_bytes,
                    phase,
                    "final audio flush incomplete; retaining session for teardown handling"
                );
                Err(err)
            } else {
                Ok(())
            }
        }
        Err(err) => {
            // Recorder errors leave in-flight recorder buffers undrained. Treat
            // them as retryable during teardown so we do not discard audio that
            // was never moved into the session's pending failed chunk buffer.
            warn!(guild_id = %guild_id, error = %err, phase, "failed to flush final audio; retaining session for retry");
            Err(err.to_string())
        }
    }
}

fn flush_removed_session_after_stop<S: ChunkStorage>(
    session: &mut RecordingSession<S>,
    _guild_id: &str,
    _phase: &str,
) -> Result<(), String> {
    match session.flush_all() {
        Ok(result) => match audio_flush_incomplete_error(&result, "tail") {
            Some(err) => Err(err),
            None => Ok(()),
        },
        Err(err) => Err(err.to_string()),
    }
}

fn audio_flush_incomplete_error(result: &FlushResult, phase: &str) -> Option<String> {
    let mut reasons = Vec::new();
    if !result.audio_loss.is_empty() {
        reasons.push(format!(
            "lost {} {phase} audio chunk(s) ({} bytes) from the pending failed audio retry buffer",
            result.audio_loss.dropped_chunks, result.audio_loss.dropped_bytes
        ));
    }
    if !result.failed.is_empty() {
        reasons.push(format!(
            "failed to persist {} {phase} audio chunk(s)",
            result.failed.len()
        ));
    }
    if reasons.is_empty() {
        None
    } else {
        Some(reasons.join("; "))
    }
}

fn warn_removed_session_flush_failure(guild_id: &str, phase: &str, err: &str) {
    warn!(
            guild_id = %guild_id,
            error = %err,
            phase,
            "failed to flush tail audio after recording stop; dropping removed session"
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GraceExpiryDecision {
    Stop,
    Cancel,
    Reschedule,
}

fn decide_auto_stop_grace_expiry(non_bot_member_count: Option<usize>) -> GraceExpiryDecision {
    match non_bot_member_count {
        None => GraceExpiryDecision::Reschedule,
        Some(0) => GraceExpiryDecision::Stop,
        Some(_) => GraceExpiryDecision::Cancel,
    }
}

/// Member count a `voice_state_update` event feeds to the auto-stop state
/// machine. A cache miss (`None`) feeds `0` — treated as possibly empty —
/// so a lost empty-channel update still arms the grace timer; the fire-time
/// re-check then decides whether to actually stop, so a miss can never stop
/// a recording by itself.
fn auto_stop_event_member_count(cached_count: Option<usize>) -> usize {
    cached_count.unwrap_or(0)
}

fn decide_driver_disconnect_grace_expiry(reconnected: Option<bool>) -> GraceExpiryDecision {
    match reconnected {
        Some(true) => GraceExpiryDecision::Cancel,
        // The bot is still disconnected after grace, so the recording cannot
        // capture anything regardless of who remains in the channel. Leaving
        // the meeting in Recording state would block every later recording
        // until a manual stop or process restart.
        Some(false) => GraceExpiryDecision::Stop,
        None => GraceExpiryDecision::Reschedule,
    }
}

fn voice_state_cache_miss_terminal_error(
    cache_misses: &mut u32,
    max_cache_miss_checks: u32,
    context: &str,
) -> Option<String> {
    *cache_misses = cache_misses.saturating_add(1);
    if *cache_misses < max_cache_miss_checks {
        return None;
    }
    Some(format!(
        "voice state cache remained unavailable after {} {context} stop check(s)",
        *cache_misses,
    ))
}

fn driver_disconnect_cache_miss_terminal_error(cache_misses: &mut u32) -> Option<String> {
    voice_state_cache_miss_terminal_error(
        cache_misses,
        DRIVER_DISCONNECT_GRACE_MAX_CACHE_MISS_CHECKS,
        "driver-disconnect",
    )
}

fn auto_stop_cache_miss_terminal_error(cache_misses: &mut u32) -> Option<String> {
    voice_state_cache_miss_terminal_error(
        cache_misses,
        AUTO_STOP_GRACE_MAX_CACHE_MISS_CHECKS,
        "auto-stop grace",
    )
}

fn recording_stop_terminal_error(
    stop_failures: &mut u32,
    phase: &str,
    err: &str,
) -> Option<String> {
    *stop_failures = stop_failures.saturating_add(1);
    if *stop_failures < RECORDING_STOP_MAX_RETRIES {
        return None;
    }
    Some(format!(
        "recording stop failed after {} {phase} attempt(s): {err}",
        *stop_failures,
    ))
}

fn recording_lookup_terminal_error(
    lookup_failures: &mut u32,
    phase: &str,
    err: &str,
) -> Option<String> {
    *lookup_failures = lookup_failures.saturating_add(1);
    if *lookup_failures < RECORDING_LOOKUP_MAX_RETRIES {
        return None;
    }
    Some(format!(
        "recording state lookup failed after {} {phase} check(s): {err}",
        *lookup_failures,
    ))
}

fn reset_recording_lookup_failures(lookup_failures: &mut u32) {
    *lookup_failures = 0;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordingStartJoinVerification {
    Active,
    AlreadyStopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceJoinRetryCleanup {
    RetryCurrentSession,
    StopAfterSessionRemoved,
    StopAfterSessionReplaced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailedRecordingStartLocalCleanup {
    StartupOnly,
    FullRuntimeState,
}

fn classify_voice_join_retry_cleanup(
    current_session_meeting_id: Option<&str>,
    expected_meeting_id: &str,
) -> VoiceJoinRetryCleanup {
    match current_session_meeting_id {
        Some(current) if current == expected_meeting_id => {
            VoiceJoinRetryCleanup::RetryCurrentSession
        }
        Some(_) => VoiceJoinRetryCleanup::StopAfterSessionReplaced,
        None => VoiceJoinRetryCleanup::StopAfterSessionRemoved,
    }
}

fn voice_join_retry_cleanup_leave_phase(cleanup: VoiceJoinRetryCleanup) -> Option<&'static str> {
    match cleanup {
        VoiceJoinRetryCleanup::RetryCurrentSession => Some("record-start retry cleanup"),
        VoiceJoinRetryCleanup::StopAfterSessionRemoved => {
            Some("record-start retry cleanup after stop")
        }
        VoiceJoinRetryCleanup::StopAfterSessionReplaced => None,
    }
}

// Join completion can race with stop or teardown exhaustion after the DB
// row/session were created but before Songbird reports success. Treat those
// downstream terminal states as benign so cleanup stays conditional on local
// session ownership instead of falling through to the generic failed-start path.
fn recording_start_join_completed_after_stop(status: MeetingStatus) -> bool {
    matches!(
        status,
        MeetingStatus::Stopping
            | MeetingStatus::Transcribing
            | MeetingStatus::Summarizing
            | MeetingStatus::Posted
            | MeetingStatus::Failed
    )
}

fn mark_recording_failed_after_teardown_exhaustion<S: MeetingStore>(
    store: &mut S,
    meeting_id: &str,
    error_message: &str,
) -> Result<(), StoreError> {
    match store.set_meeting_status(
        meeting_id,
        MeetingStatus::Failed,
        Some(MeetingStatus::Recording),
    ) {
        Ok(()) => {}
        Err(StoreError::NotFound { .. }) => {
            debug!(
                meeting_id,
                "meeting not found during teardown exhaustion; treating as already handled"
            );
            return Ok(());
        }
        Err(StoreError::CasConflict { .. }) => {
            match store.set_meeting_status(
                meeting_id,
                MeetingStatus::Failed,
                Some(MeetingStatus::Stopping),
            ) {
                Ok(()) => {}
                Err(StoreError::NotFound { .. }) => {
                    debug!(
                        meeting_id,
                        "meeting not found during teardown exhaustion; treating as already handled"
                    );
                    return Ok(());
                }
                Err(StoreError::CasConflict { .. }) => {
                    if let Some(meeting) = store.get_meeting(meeting_id)? {
                        if matches!(
                            meeting.status,
                            MeetingStatus::Recording | MeetingStatus::Stopping
                        ) {
                            warn!(
                                meeting_id,
                                status = ?meeting.status,
                                "forcing recording failure after repeated teardown status CAS conflicts"
                            );
                            store.set_meeting_status(meeting_id, MeetingStatus::Failed, None)?;
                        } else {
                            debug!(
                                meeting_id,
                                status = ?meeting.status,
                                "teardown exhaustion reached meeting that is no longer recording or stopping"
                            );
                            return Ok(());
                        }
                    } else {
                        debug!(
                            meeting_id,
                            "meeting not found during teardown exhaustion; treating as already handled"
                        );
                        return Ok(());
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Err(err) => return Err(err),
    }
    if let Err(err) = store.set_error_message(meeting_id, Some(error_message.to_owned())) {
        warn!(
            meeting_id,
            error = %err,
            "failed to persist teardown exhaustion error message after marking recording failed"
        );
    }
    Ok(())
}

fn mark_stopped_recording_failed_after_audio_loss<S: MeetingStore>(
    store: &mut S,
    meeting_id: &str,
    error_message: &str,
) -> Result<(), StoreError> {
    for expected in [
        MeetingStatus::Stopping,
        MeetingStatus::Transcribing,
        MeetingStatus::Summarizing,
        MeetingStatus::Posted,
    ] {
        match store.set_meeting_status(meeting_id, MeetingStatus::Failed, Some(expected)) {
            Ok(()) => {
                store.set_error_message(meeting_id, Some(error_message.to_owned()))?;
                return Ok(());
            }
            Err(StoreError::CasConflict { .. }) => continue,
            Err(StoreError::NotFound { .. }) => {
                debug!(
                    meeting_id,
                    "meeting not found while marking stopped recording failed after audio loss"
                );
                return Ok(());
            }
            Err(err) => return Err(err),
        }
    }

    if let Some(meeting) = store.get_meeting(meeting_id)? {
        if meeting.status == MeetingStatus::Failed {
            debug!(
                meeting_id,
                "meeting already failed while marking stopped recording failed after audio loss"
            );
        } else {
            warn!(
                meeting_id,
                status = ?meeting.status,
                "stopped recording audio loss reached meeting in unexpected status"
            );
        }
    }
    Ok(())
}

/// Outcome of the post-leave bookkeeping for a stopped recording.
#[derive(Debug)]
enum StoppedRecordingFinalize {
    /// Tail flush saved the pending chunks and any deferred job is enqueued.
    Done,
    /// Tail flush succeeded but the deferred summary job could not be enqueued.
    DeferredEnqueueFailed(String),
    /// The tail flush failed; the meeting was marked failed, or the mark
    /// failed and a background retry must record the loss.
    AudioLost {
        error_message: String,
        mark_retry_needed: bool,
    },
}

/// Persist the outcome of a stopped recording's post-leave tail flush.
/// When the summary job was deferred because the pre-leave flush failed, it is
/// enqueued only after the tail flush confirms the chunks were saved; a failed
/// tail flush marks the meeting failed instead so lost audio is never claimed
/// by a summary worker.
fn finalize_stopped_recording_after_flush<S, Q>(
    service: &mut BotCommandService<S>,
    queue: &mut Q,
    meeting_id: &str,
    summary_job_deferred: bool,
    tail_flush_error: Option<String>,
    phase: &str,
) -> StoppedRecordingFinalize
where
    S: MeetingStore,
    Q: crate::infrastructure::queue::JobQueue,
{
    match tail_flush_error {
        Some(err) => {
            let error_message = format!("tail audio flush incomplete after {phase}: {err}");
            let mark_retry_needed = mark_stopped_recording_failed_after_audio_loss(
                &mut service.store,
                meeting_id,
                &error_message,
            )
            .is_err();
            StoppedRecordingFinalize::AudioLost {
                error_message,
                mark_retry_needed,
            }
        }
        None => {
            if !summary_job_deferred {
                return StoppedRecordingFinalize::Done;
            }
            let job_id = format!("summary-{meeting_id}");
            match enqueue_summary_job(queue, &job_id, meeting_id) {
                Ok(()) => {
                    info!(
                        meeting_id = %meeting_id,
                        job_id = %job_id,
                        "summary job enqueued after tail flush"
                    );
                    StoppedRecordingFinalize::Done
                }
                Err(crate::application::worker::WorkerError::AlreadyExists) => {
                    debug!(
                        meeting_id = %meeting_id,
                        job_id = %job_id,
                        "summary job already exists after tail flush"
                    );
                    StoppedRecordingFinalize::Done
                }
                Err(err) => StoppedRecordingFinalize::DeferredEnqueueFailed(format!(
                    "failed to enqueue summary job after tail flush: {err}"
                )),
            }
        }
    }
}

fn mark_recording_start_failed_after_setup_error<S: MeetingStore>(
    store: &mut S,
    meeting_id: &str,
    error_message: &str,
) -> Result<(), StoreError> {
    match store.set_meeting_status(
        meeting_id,
        MeetingStatus::Failed,
        Some(MeetingStatus::Recording),
    ) {
        Ok(()) => {
            if let Err(err) = store.set_error_message(meeting_id, Some(error_message.to_owned())) {
                warn!(
                    meeting_id,
                    error = %err,
                    "failed to persist record-start setup error"
                );
            }
            Ok(())
        }
        Err(StoreError::CasConflict { .. } | StoreError::NotFound { .. }) => {
            debug!(
                meeting_id,
                "record-start setup cleanup found meeting already transitioned; skipping forced failure"
            );
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn best_effort_mark_recording_start_failed_after_cleanup_retry_exhaustion<S: MeetingStore>(
    store: &mut S,
    meeting_id: &str,
    error_message: &str,
) -> bool {
    match store.set_meeting_status(meeting_id, MeetingStatus::Failed, None) {
        Ok(()) => {
            if let Err(err) = store.set_error_message(meeting_id, Some(error_message.to_owned())) {
                warn!(
                    meeting_id,
                    error = %err,
                    "failed to persist record-start cleanup exhaustion error message"
                );
            }
            true
        }
        Err(err) => {
            warn!(
                meeting_id,
                error = %err,
                "failed to force record-start cleanup exhaustion status"
            );
            false
        }
    }
}

fn recording_startup_conflict(
    startups: &HashMap<String, String>,
    guild_key: &str,
) -> Option<CommandError> {
    startups
        .get(guild_key)
        .map(|meeting_id| CommandError::ActiveMeetingExists {
            meeting_id: meeting_id.clone(),
        })
}

fn clear_matching_recording_startup(
    startups: &mut HashMap<String, String>,
    guild_key: &str,
    meeting_id: &str,
) {
    if startups
        .get(guild_key)
        .is_some_and(|current| current == meeting_id)
    {
        startups.remove(guild_key);
    }
}

fn remove_auto_stop_state_for_meeting(
    states: &mut HashMap<String, AutoStopState>,
    guild_key: &str,
    meeting_id: &str,
) {
    if states
        .get(guild_key)
        .is_some_and(|state| state.should_remove_for_meeting_cleanup(meeting_id))
    {
        states.remove(guild_key);
    }
}

fn remove_auto_stop_state_for_failed_recording_start_cleanup(
    states: &mut HashMap<String, AutoStopState>,
    guild_key: &str,
    meeting_id: &str,
    cleanup_scope: FailedRecordingStartLocalCleanup,
) {
    if cleanup_scope == FailedRecordingStartLocalCleanup::FullRuntimeState {
        remove_auto_stop_state_for_meeting(states, guild_key, meeting_id);
    }
}

fn rearm_auto_stop_state_for_retry(
    states: &mut HashMap<String, AutoStopState>,
    guild_key: &str,
    expected_meeting_id: &str,
) -> bool {
    if let Some(state) = states
        .get_mut(guild_key)
        .filter(|state| state.belongs_to_meeting(expected_meeting_id))
    {
        state.retry_after_failed_stop();
        true
    } else {
        false
    }
}

fn auto_stop_retry_state_unavailable_error(failure_kind: &str, err: &str) -> String {
    format!("auto-stop timer state unavailable after {failure_kind}: {err}")
}

fn rearm_auto_stop_state_for_retry_or_terminal_error(
    states: &mut HashMap<String, AutoStopState>,
    guild_key: &str,
    expected_meeting_id: &str,
    failure_kind: &str,
    err: &str,
) -> Result<(), String> {
    rearm_auto_stop_state_for_retry(states, guild_key, expected_meeting_id)
        .then_some(())
        .ok_or_else(|| auto_stop_retry_state_unavailable_error(failure_kind, err))
}

fn remove_matching_recording_session_for_meeting<S: ChunkStorage>(
    sessions: &mut HashMap<String, RecordingSession<S>>,
    guild_key: &str,
    expected_meeting_id: &str,
) -> Option<RecordingSession<S>> {
    if sessions
        .get(guild_key)
        .is_some_and(|session| session.meeting_id == expected_meeting_id)
    {
        sessions.remove(guild_key)
    } else {
        None
    }
}

fn has_matching_local_recovery_session<S: ChunkStorage>(
    sessions: &HashMap<String, RecordingSession<S>>,
    guild_key: &str,
    expected_meeting_id: &str,
) -> bool {
    sessions
        .get(guild_key)
        .is_some_and(|session| session.meeting_id == expected_meeting_id)
}

fn startup_recovery_needs_missing_session_voice_leave(
    candidate: &RecoveryCandidate,
    effect: &RecoveryEffect,
) -> bool {
    candidate.status == MeetingStatus::Recording
        && candidate.voice_connected
        && !candidate.has_local_session
        && !matches!(effect, RecoveryEffect::Noop { .. })
}

async fn leave_startup_recovered_voice_without_local_session<
    L: RecordingVoiceLeaveDependency + Sync,
>(
    voice_leave: &L,
    guild_id: GuildId,
    candidate: &RecoveryCandidate,
    effect: &RecoveryEffect,
) -> Option<RecordingVoiceLeaveOutcome> {
    if !startup_recovery_needs_missing_session_voice_leave(candidate, effect) {
        return None;
    }
    voice_leave
        .leave_recording_voice_with_timeout(
            guild_id,
            &candidate.meeting_id,
            "startup recovery missing local session",
        )
        .await
}

fn warn_startup_recovery_voice_leave_outcome(
    guild_key: &str,
    meeting_id: &str,
    outcome: Option<RecordingVoiceLeaveOutcome>,
) {
    match outcome {
        Some(RecordingVoiceLeaveOutcome::Succeeded) => {}
        Some(outcome) => {
            warn!(
                guild_id = %guild_key,
                meeting_id,
                outcome = ?outcome,
                "startup recovery voice leave did not complete cleanly"
            );
        }
        None => {
            warn!(
                guild_id = %guild_key,
                meeting_id,
                "startup recovery could not inspect voice manager for missing local session leave"
            );
        }
    }
}

fn clear_local_recording_state_maps_after_terminal_absence(
    auto_stop_states: &mut HashMap<String, AutoStopState>,
    live_transcription_titles: &mut HashMap<String, Option<String>>,
    recording_startups: &mut HashMap<String, String>,
    guild_key: &str,
    expected_meeting_id: &str,
) {
    remove_auto_stop_state_for_meeting(auto_stop_states, guild_key, expected_meeting_id);
    live_transcription_titles.remove(expected_meeting_id);
    clear_matching_recording_startup(recording_startups, guild_key, expected_meeting_id);
}

async fn remove_local_recording_state_after_terminal_absence_with_dependencies<
    C: ChunkStorage + Send,
>(
    local: &RecordingLifecycleLocalState<'_, C>,
    guild_key: &str,
    expected_meeting_id: &str,
) -> Option<RecordingSession<C>> {
    let removed_session = {
        let _voice_event_guard = local.voice_event_gate.write().await;
        if let Some(writer) = local.recording_writer {
            writer.drain().await;
        }
        let mut sessions = local.sessions.lock().await;
        remove_matching_recording_session_for_meeting(&mut sessions, guild_key, expected_meeting_id)
    };
    {
        let mut states = local.auto_stop_states.lock().await;
        let mut titles = local.live_transcription_titles.lock().await;
        let mut startups = local.recording_startups.lock().await;
        clear_local_recording_state_maps_after_terminal_absence(
            &mut states,
            &mut titles,
            &mut startups,
            guild_key,
            expected_meeting_id,
        );
    }
    removed_session
}

fn clear_auto_stop_timer_generation_for_meeting(
    states: &mut HashMap<String, AutoStopState>,
    guild_key: &str,
    meeting_id: &str,
    timer_generation: u64,
) {
    if let Some(state) = states.get_mut(guild_key)
        && state.belongs_to_meeting(meeting_id)
    {
        state.clear_timer_active_for_generation(timer_generation);
    }
}

fn terminal_cleanup_retry_reached_limit(terminal_cleanup_failures: &mut u32) -> bool {
    *terminal_cleanup_failures = (*terminal_cleanup_failures).saturating_add(1);
    *terminal_cleanup_failures >= RECORDING_TERMINAL_CLEANUP_MAX_RETRIES
}

fn restart_terminal_cleanup_retry_window_after_persistence_failure(
    terminal_cleanup_failures: &mut u32,
) {
    *terminal_cleanup_failures = 0;
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TerminalCleanupRetryOutcome {
    attempts: u32,
    terminal_error: Option<String>,
}

fn record_terminal_cleanup_retry_failure(
    terminal_cleanup_failures: &mut u32,
    phase: &str,
    err: &str,
) -> TerminalCleanupRetryOutcome {
    let reached_limit = terminal_cleanup_retry_reached_limit(terminal_cleanup_failures);
    let terminal_error = reached_limit.then(|| {
        format!(
            "terminal recording cleanup failed after {} attempt(s) during {}: {}",
            *terminal_cleanup_failures, phase, err
        )
    });

    TerminalCleanupRetryOutcome {
        attempts: *terminal_cleanup_failures,
        terminal_error,
    }
}

fn persist_terminal_cleanup_retry_exhaustion<S: MeetingStore>(
    store: &mut S,
    expected_meeting_id: &str,
    terminal_error: &str,
) -> Result<(), StoreError> {
    mark_recording_failed_after_teardown_exhaustion(store, expected_meeting_id, terminal_error)
}

#[allow(clippy::double_must_use)]
#[async_trait]
trait RecordingVoiceGateway {
    async fn leave_recording_voice(&self, guild_id: GuildId) -> Result<(), String>;
}

#[async_trait]
impl RecordingVoiceGateway for songbird::Songbird {
    async fn leave_recording_voice(&self, guild_id: GuildId) -> Result<(), String> {
        self.leave(guild_id).await.map_err(|err| err.to_string())
    }
}

#[allow(clippy::double_must_use)]
#[async_trait]
trait RecordingVoiceLeaveDependency {
    async fn leave_recording_voice_with_timeout(
        &self,
        guild_id: GuildId,
        meeting_id: &str,
        phase: &str,
    ) -> Option<RecordingVoiceLeaveOutcome>;
}

struct ContextRecordingVoiceLeave<'a> {
    ctx: &'a Context,
}

#[async_trait]
impl RecordingVoiceLeaveDependency for ContextRecordingVoiceLeave<'_> {
    async fn leave_recording_voice_with_timeout(
        &self,
        guild_id: GuildId,
        meeting_id: &str,
        phase: &str,
    ) -> Option<RecordingVoiceLeaveOutcome> {
        let manager = songbird::get(self.ctx).await?;
        Some(leave_voice_with_timeout(manager.as_ref(), guild_id, meeting_id, phase).await)
    }
}

#[async_trait]
impl<V> RecordingVoiceLeaveDependency for Option<&V>
where
    V: RecordingVoiceGateway + Sync + ?Sized,
{
    async fn leave_recording_voice_with_timeout(
        &self,
        guild_id: GuildId,
        meeting_id: &str,
        phase: &str,
    ) -> Option<RecordingVoiceLeaveOutcome> {
        match self {
            Some(voice) => {
                Some(leave_voice_with_timeout(*voice, guild_id, meeting_id, phase).await)
            }
            None => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordingVoiceLeaveOutcome {
    Succeeded,
    Failed,
    TimedOut,
}

async fn leave_voice_with_timeout<V: RecordingVoiceGateway + Sync + ?Sized>(
    manager: &V,
    guild_id: GuildId,
    meeting_id: &str,
    phase: &str,
) -> RecordingVoiceLeaveOutcome {
    match timeout(
        SHUTDOWN_VOICE_LEAVE_TIMEOUT,
        manager.leave_recording_voice(guild_id),
    )
    .await
    {
        Ok(Ok(())) => RecordingVoiceLeaveOutcome::Succeeded,
        Ok(Err(err)) => {
            warn!(
                guild_id = %guild_id.get(),
                meeting_id,
                error = %err,
                phase,
                "failed to leave voice channel during recording lifecycle teardown"
            );
            RecordingVoiceLeaveOutcome::Failed
        }
        Err(_) => {
            warn!(
                guild_id = %guild_id.get(),
                meeting_id,
                phase,
                timeout_ms = SHUTDOWN_VOICE_LEAVE_TIMEOUT.as_millis(),
                "timed out leaving voice channel during recording lifecycle teardown"
            );
            RecordingVoiceLeaveOutcome::TimedOut
        }
    }
}

struct RecordingStopTeardownRequest<'a> {
    guild_key: &'a str,
    caller_user_id: &'a str,
    caller_role: UserRole,
    expected_meeting_id: &'a str,
    reason: StopReason,
    phase: &'a str,
}

struct RecordingLookupFailureRequest<'a> {
    guild_id: GuildId,
    guild_key: &'a str,
    expected_meeting_id: &'a str,
    terminal_error: &'a str,
    context: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveMeetingVoiceChannel {
    meeting_id: String,
    voice_channel_id: u64,
}

#[derive(Clone, Copy)]
struct TerminalCleanupRetryFailureRequest<'a> {
    guild_key: &'a str,
    expected_meeting_id: &'a str,
    phase: &'a str,
    err: &'a str,
}

struct TerminalAbsenceCleanupRequest<'a> {
    guild_id: GuildId,
    guild_key: &'a str,
    expected_meeting_id: &'a str,
    phase: &'a str,
}

struct RecordingLifecycleLocalState<'a, C: ChunkStorage> {
    sessions: &'a Arc<Mutex<HashMap<String, RecordingSession<C>>>>,
    auto_stop_states: &'a Arc<Mutex<HashMap<String, AutoStopState>>>,
    live_transcription_titles: &'a Arc<Mutex<HashMap<String, Option<String>>>>,
    recording_startups: &'a Arc<Mutex<HashMap<String, String>>>,
    voice_event_gate: &'a Arc<RwLock<()>>,
    recording_writer: Option<&'a BoundedRecordingWriter<MeetingChunkStorage>>,
    ssrc_tracker: &'a Arc<Mutex<SsrcTracker>>,
    ssrc_tracker_reset_gate: &'a Arc<Mutex<()>>,
}

enum TerminalCleanupRetryDecision<C: ChunkStorage> {
    Reschedule,
    Cleared {
        removed_session: Box<Option<RecordingSession<C>>>,
    },
}

#[must_use]
struct RecordingLifecycleWritePermit<'a> {
    _guard: RwLockWriteGuard<'a, ()>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TeardownStopError {
    TargetAbsent(String),
    Other(String),
}

impl TeardownStopError {
    fn is_target_absent(&self) -> bool {
        matches!(self, Self::TargetAbsent(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecordingTeardownError {
    Stop(TeardownStopError),
}

async fn recording_lifecycle_write_permit_for_gate(
    command_gate: &RwLock<()>,
) -> RecordingLifecycleWritePermit<'_> {
    RecordingLifecycleWritePermit {
        _guard: command_gate.write().await,
    }
}

impl Display for TeardownStopError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TargetAbsent(err) | Self::Other(err) => write!(f, "{err}"),
        }
    }
}

impl Display for RecordingTeardownError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stop(err) => write!(f, "{err}"),
        }
    }
}

async fn finish_terminal_absence_cleanup_with_dependencies<
    C: ChunkStorage + Send,
    L: RecordingVoiceLeaveDependency + Sync,
    P: Fn(&RecordingSession<C>, &SsrcTracker) + Send + Sync,
>(
    local: &RecordingLifecycleLocalState<'_, C>,
    voice_leave: &L,
    request: TerminalAbsenceCleanupRequest<'_>,
    mut removed_session: Option<RecordingSession<C>>,
    persist_ssrc_mapping: P,
) -> Option<RecordingVoiceLeaveOutcome> {
    let _reset_guard = local.ssrc_tracker_reset_gate.lock().await;
    let leave_outcome = if removed_session.is_some() {
        voice_leave
            .leave_recording_voice_with_timeout(
                request.guild_id,
                request.expected_meeting_id,
                request.phase,
            )
            .await
    } else {
        None
    };
    if let Some(session) = removed_session.as_mut()
        && let Err(err) =
            flush_removed_session_after_stop(session, request.guild_key, request.phase)
    {
        warn_removed_session_flush_failure(request.guild_key, request.phase, &err);
    }
    let latest_tracker = {
        let _voice_event_guard = local.voice_event_gate.write().await;
        let tracker = local.ssrc_tracker.lock().await;
        tracker.clone()
    };
    if let Some(session) = &removed_session {
        persist_ssrc_mapping(session, &latest_tracker);
    }
    leave_outcome
}

async fn clear_failed_recording_start_local_state_with_dependencies<
    C: ChunkStorage + Send,
    P: Fn(&RecordingSession<C>, &SsrcTracker) + Send + Sync,
>(
    local: &RecordingLifecycleLocalState<'_, C>,
    guild_key: &str,
    meeting_id: &str,
    cleanup_scope: FailedRecordingStartLocalCleanup,
    persist_ssrc_mapping: P,
) {
    {
        let mut startups = local.recording_startups.lock().await;
        clear_matching_recording_startup(&mut startups, guild_key, meeting_id);
    }
    if cleanup_scope == FailedRecordingStartLocalCleanup::StartupOnly {
        return;
    }

    let (removed_session, latest_tracker) = {
        let _voice_event_guard = local.voice_event_gate.write().await;
        if let Some(writer) = local.recording_writer {
            writer.drain().await;
        }
        let mut removed_session = {
            let mut sessions = local.sessions.lock().await;
            remove_matching_recording_session_for_meeting(&mut sessions, guild_key, meeting_id)
        };
        if let Some(session) = removed_session.as_mut()
            && let Err(err) =
                flush_removed_session_after_stop(session, guild_key, "record-start failure cleanup")
        {
            warn_removed_session_flush_failure(guild_key, "record-start failure cleanup", &err);
        }
        let tracker = local.ssrc_tracker.lock().await;
        (removed_session, tracker.clone())
    };
    if let Some(session) = &removed_session {
        persist_ssrc_mapping(session, &latest_tracker);
    }

    {
        let mut states = local.auto_stop_states.lock().await;
        remove_auto_stop_state_for_failed_recording_start_cleanup(
            &mut states,
            guild_key,
            meeting_id,
            cleanup_scope,
        );
    }
    {
        let mut titles = local.live_transcription_titles.lock().await;
        titles.remove(meeting_id);
    }
}

async fn try_cleanup_failed_recording_start_with_dependencies<S, C, P>(
    service: &Arc<Mutex<BotCommandService<S>>>,
    local: &RecordingLifecycleLocalState<'_, C>,
    guild_key: &str,
    meeting_id: &str,
    error_message: &str,
    cleanup_scope: FailedRecordingStartLocalCleanup,
    persist_ssrc_mapping: P,
) -> bool
where
    S: MeetingStore + Send,
    C: ChunkStorage + Send,
    P: Fn(&RecordingSession<C>, &SsrcTracker) + Send + Sync,
{
    {
        let mut service = service.lock().await;
        match mark_recording_start_failed_after_setup_error(
            &mut service.store,
            meeting_id,
            error_message,
        ) {
            Ok(()) => {
                debug!(meeting_id, "record-start setup failure cleanup completed");
            }
            Err(err) => {
                error!(
                    meeting_id,
                    error = %err,
                    "failed to mark meeting as failed after voice join error; preserving local recording setup state for retry"
                );
                return false;
            }
        }
    }
    clear_failed_recording_start_local_state_with_dependencies(
        local,
        guild_key,
        meeting_id,
        cleanup_scope,
        persist_ssrc_mapping,
    )
    .await;
    true
}

async fn finish_failed_recording_start_cleanup_retry_exhaustion_with_dependencies<S, C, P>(
    service: &Arc<Mutex<BotCommandService<S>>>,
    local: &RecordingLifecycleLocalState<'_, C>,
    guild_key: &str,
    meeting_id: &str,
    error_message: &str,
    cleanup_scope: FailedRecordingStartLocalCleanup,
    persist_ssrc_mapping: P,
) where
    S: MeetingStore + Send,
    C: ChunkStorage + Send,
    P: Fn(&RecordingSession<C>, &SsrcTracker) + Send + Sync,
{
    {
        let mut service = service.lock().await;
        best_effort_mark_recording_start_failed_after_cleanup_retry_exhaustion(
            &mut service.store,
            meeting_id,
            error_message,
        );
    }
    clear_failed_recording_start_local_state_with_dependencies(
        local,
        guild_key,
        meeting_id,
        cleanup_scope,
        persist_ssrc_mapping,
    )
    .await;
}

async fn handle_terminal_cleanup_retry_failure_with_dependencies<S, C>(
    service: &Arc<Mutex<BotCommandService<S>>>,
    local: &RecordingLifecycleLocalState<'_, C>,
    request: TerminalCleanupRetryFailureRequest<'_>,
    terminal_cleanup_failures: &mut u32,
) -> TerminalCleanupRetryDecision<C>
where
    S: MeetingStore + Send,
    C: ChunkStorage + Send,
{
    let outcome = record_terminal_cleanup_retry_failure(
        terminal_cleanup_failures,
        request.phase,
        request.err,
    );
    warn!(
        guild_id = %request.guild_key,
        meeting_id = request.expected_meeting_id,
        phase = request.phase,
        error = %request.err,
        attempts = outcome.attempts,
        max_attempts = RECORDING_TERMINAL_CLEANUP_MAX_RETRIES,
        "terminal recording cleanup failed; rescheduling"
    );

    let Some(terminal_error) = outcome.terminal_error else {
        return TerminalCleanupRetryDecision::Reschedule;
    };

    error!(
        guild_id = %request.guild_key,
        meeting_id = request.expected_meeting_id,
        phase = request.phase,
        error = %request.err,
        attempts = outcome.attempts,
        "terminal recording cleanup retry limit reached; marking recording failed before local cleanup"
    );
    {
        let mut service = service.lock().await;
        if let Err(err) = persist_terminal_cleanup_retry_exhaustion(
            &mut service.store,
            request.expected_meeting_id,
            &terminal_error,
        ) {
            warn!(
                guild_id = %request.guild_key,
                meeting_id = request.expected_meeting_id,
                phase = request.phase,
                error = %err,
                "terminal cleanup status update failed; preserving local state for retry"
            );
            restart_terminal_cleanup_retry_window_after_persistence_failure(
                terminal_cleanup_failures,
            );
            return TerminalCleanupRetryDecision::Reschedule;
        }
    }
    let removed_session = remove_local_recording_state_after_terminal_absence_with_dependencies(
        local,
        request.guild_key,
        request.expected_meeting_id,
    )
    .await;
    TerminalCleanupRetryDecision::Cleared {
        removed_session: Box::new(removed_session),
    }
}

async fn fail_recording_after_teardown_exhaustion_with_dependencies<
    S,
    C,
    L: RecordingVoiceLeaveDependency + Sync,
    P: Fn(&RecordingSession<C>, &SsrcTracker) + Send + Sync,
>(
    service: &Arc<Mutex<BotCommandService<S>>>,
    local: &RecordingLifecycleLocalState<'_, C>,
    voice_leave: &L,
    request: TerminalAbsenceCleanupRequest<'_>,
    error_message: &str,
    persist_ssrc_mapping: P,
) -> Result<Option<RecordingVoiceLeaveOutcome>, String>
where
    S: MeetingStore + Send,
    C: ChunkStorage + Send,
{
    let _reset_guard = local.ssrc_tracker_reset_gate.lock().await;
    {
        let mut service = service.lock().await;
        mark_recording_failed_after_teardown_exhaustion(
            &mut service.store,
            request.expected_meeting_id,
            error_message,
        )
        .map_err(|err| err.to_string())?;
    }

    // Local runtime cleanup is intentionally idempotent and happens only
    // after the terminal DB transition is known handled. If the store is
    // unavailable, callers retry with the session/startup handles intact.
    let mut removed_session = {
        let _voice_event_guard = local.voice_event_gate.write().await;
        if let Some(writer) = local.recording_writer {
            writer.drain().await;
        }
        let removed_session = {
            let mut sessions = local.sessions.lock().await;
            remove_matching_recording_session_for_meeting(
                &mut sessions,
                request.guild_key,
                request.expected_meeting_id,
            )
        };
        {
            let mut states = local.auto_stop_states.lock().await;
            remove_auto_stop_state_for_meeting(
                &mut states,
                request.guild_key,
                request.expected_meeting_id,
            );
        }
        if let Some(session) = &removed_session {
            let mut titles = local.live_transcription_titles.lock().await;
            titles.remove(&session.meeting_id);
        }
        {
            let mut startups = local.recording_startups.lock().await;
            clear_matching_recording_startup(
                &mut startups,
                request.guild_key,
                request.expected_meeting_id,
            );
        }
        removed_session
    };

    let leave_outcome = voice_leave
        .leave_recording_voice_with_timeout(
            request.guild_id,
            request.expected_meeting_id,
            request.phase,
        )
        .await;

    if let Some(session) = removed_session.as_mut()
        && let Err(err) =
            flush_removed_session_after_stop(session, request.guild_key, request.phase)
    {
        warn_removed_session_flush_failure(request.guild_key, request.phase, &err);
    }

    let latest_tracker = {
        let _voice_event_guard = local.voice_event_gate.write().await;
        let tracker = local.ssrc_tracker.lock().await;
        tracker.clone()
    };
    if let Some(session) = &removed_session {
        persist_ssrc_mapping(session, &latest_tracker);
    }

    Ok(leave_outcome)
}

fn flush_sessions_for_shutdown<S: ChunkStorage>(
    sessions: &mut HashMap<String, RecordingSession<S>>,
) -> usize {
    let mut flushed = 0usize;
    for (guild_id, session) in sessions.iter_mut() {
        match flush_session_for_teardown(session, guild_id, "shutdown") {
            Ok(()) => flushed += 1,
            Err(err) => warn!(
                guild_id = %guild_id,
                meeting_id = %session.meeting_id,
                error = %err,
                "failed to drain recording session during shutdown"
            ),
        }
    }
    flushed
}

fn summary_retry_exhausted(
    retry_status: Result<crate::domain::JobStatus, crate::infrastructure::queue::QueueError>,
    meeting_id: &str,
    job_id: &str,
    phase: &str,
) -> bool {
    match retry_status {
        Ok(crate::domain::JobStatus::Failed) => true,
        Ok(_) => false,
        Err(err @ crate::infrastructure::queue::QueueError::Backend(_)) => {
            warn!(
                meeting_id,
                job_id,
                phase,
                error = %err,
                "failed to update summary job retry state; leaving meeting status unchanged"
            );
            false
        }
        Err(err) => {
            warn!(
                meeting_id,
                job_id,
                phase,
                error = %err,
                "summary job retry ownership was not current; leaving meeting status unchanged"
            );
            false
        }
    }
}

fn retry_claimed_summary_job<Q: JobQueue>(
    queue: &mut Q,
    job: &Job,
    error_message: String,
    max_retries: u32,
    phase: &str,
) -> bool {
    let retry_status = queue.retry(job, error_message, max_retries);
    summary_retry_exhausted(retry_status, &job.meeting_id, &job.id, phase)
}

fn db_safe_transcript_timestamp_ms(
    segment_index: usize,
    field: &str,
    value: u64,
) -> Result<i32, String> {
    if value > MAX_DB_TIMESTAMP_MS {
        return Err(format!(
            "transcript segment {segment_index} {field} timestamp {value}ms exceeds database integer range"
        ));
    }
    Ok(value as i32)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TranscriptPersistError {
    Validation(String),
    Database(String),
}

impl std::fmt::Display for TranscriptPersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Validation(message) | Self::Database(message) => f.write_str(message),
        }
    }
}

fn persist_transcript_segments<E: SqlExecutor>(
    executor: &mut E,
    meeting_id: &str,
    segments: &[TranscriptSegment],
) -> Result<(), TranscriptPersistError> {
    if segments.is_empty() {
        return Ok(());
    }

    let ordered_segments = ordered_transcript_segments(segments);
    let mut params = Vec::with_capacity(ordered_segments.len() * 9);
    let mut final_row_ids = Vec::with_capacity(ordered_segments.len());
    for (i, seg) in ordered_segments.iter().enumerate() {
        let start_ms = db_safe_transcript_timestamp_ms(i, "start_ms", seg.start_ms)
            .map_err(TranscriptPersistError::Validation)?;
        let end_ms = db_safe_transcript_timestamp_ms(i, "end_ms", seg.end_ms)
            .map_err(TranscriptPersistError::Validation)?;
        let row_id = format!("{meeting_id}-t-{i}");
        final_row_ids.push(row_id.clone());
        params.push(row_id);
        params.push(meeting_id.to_owned());
        params.push(seg.speaker_id.clone());
        params.push(start_ms.to_string());
        params.push(end_ms.to_string());
        params.push(seg.text.clone());
        params.push(seg.confidence.map(|c| c.to_string()).unwrap_or_default());
        params.push(seg.is_noisy.to_string());
        params.push(seg.source.as_str().to_owned());
    }

    executor.execute("BEGIN", &[]).map(|_| ()).map_err(|err| {
        TranscriptPersistError::Database(format!(
            "failed to begin transcript persistence transaction: {err}"
        ))
    })?;

    let result = (|| {
        let sql = crate::infrastructure::sql::build_insert_transcripts_sql_with_offset(
            ordered_segments.len(),
            0,
        );
        executor.execute(&sql, &params).map_err(|err| {
            TranscriptPersistError::Database(format!(
                "failed to persist transcript segments: {err}"
            ))
        })?;

        let placeholders = (0..final_row_ids.len())
            .map(|i| format!("${}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let stale_sql = format!(
            "DELETE FROM transcripts WHERE meeting_id=$1 AND transcript_stage='final' AND id NOT IN ({placeholders})"
        );
        let mut stale_params = Vec::with_capacity(final_row_ids.len() + 1);
        stale_params.push(meeting_id.to_owned());
        stale_params.extend(final_row_ids.clone());
        executor.execute(&stale_sql, &stale_params).map_err(|err| {
            TranscriptPersistError::Database(format!(
                "failed to clear stale final transcript segments: {err}"
            ))
        })?;

        executor
            .execute(
                "DELETE FROM transcripts WHERE meeting_id=$1 AND transcript_stage='live'",
                &[meeting_id.to_owned()],
            )
            .map_err(|err| {
                TranscriptPersistError::Database(format!(
                    "failed to clear live transcript segments after final persistence: {err}"
                ))
            })?;
        Ok(())
    })();

    match result {
        Ok(()) => match executor.execute("COMMIT", &[]) {
            Ok(_) => Ok(()),
            Err(err) => {
                let _ = executor.execute("ROLLBACK", &[]);
                Err(TranscriptPersistError::Database(format!(
                    "failed to commit transcript persistence transaction: {err}"
                )))
            }
        },
        Err(err) => {
            let _ = executor.execute("ROLLBACK", &[]);
            Err(err)
        }
    }
}

fn live_chunk_id(chunk: &PersistedChunk) -> String {
    format!(
        "{}-{}-{}-{}",
        chunk.meeting_id, chunk.user_id, chunk.sequence, chunk.start_ms
    )
}

const RECOVER_INTERRUPTED_LIVE_TRANSCRIPTION_JOBS_SQL: &str = "UPDATE live_transcription_chunks SET status='queued', error_message=NULL, updated_at=NOW() WHERE status='running' AND audio_path IS NOT NULL";
const LOAD_NEXT_LIVE_TRANSCRIPTION_JOB_SQL: &str = "SELECT c.id, c.meeting_id, c.speaker_id, c.sequence, c.start_ms, COALESCE(c.timeline_base_ms, c.start_ms), c.audio_path, m.title FROM live_transcription_chunks c JOIN meetings m ON m.id=c.meeting_id WHERE c.status='queued' AND c.audio_path IS NOT NULL ORDER BY c.start_ms, c.meeting_id, c.speaker_id, c.sequence LIMIT 1";
const MAX_LIVE_OUTBOX_PERSIST_ATTEMPTS: u32 = 5;
static LIVE_TRANSCRIPTION_INFERENCE_ACTIVE: AtomicBool = AtomicBool::new(false);
static LIVE_TRANSCRIPTION_RECOVERY_NEEDED: AtomicBool = AtomicBool::new(false);

struct LiveTranscriptionInferencePermit {
    job_claimed: bool,
}

async fn with_service_lock_blocking<T, R, F>(service: &Mutex<T>, operation: F) -> R
where
    T: Send,
    R: Send,
    F: FnOnce(&mut T) -> R + Send,
{
    let mut service = service.lock().await;
    // `block_in_place` hands this worker's other tasks to Tokio's backup
    // workers. There is deliberately no await or JoinHandle wait while the
    // service guard is held, preserving the existing DB-operation ordering.
    tokio::task::block_in_place(|| operation(&mut service))
}

impl LiveTranscriptionInferencePermit {
    fn try_acquire() -> Option<Self> {
        LIVE_TRANSCRIPTION_INFERENCE_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self { job_claimed: false })
    }

    fn mark_job_claimed(&mut self) {
        self.job_claimed = true;
    }

    fn mark_job_finished(&mut self) {
        self.job_claimed = false;
    }
}

impl Drop for LiveTranscriptionInferencePermit {
    fn drop(&mut self) {
        if self.job_claimed {
            LIVE_TRANSCRIPTION_RECOVERY_NEEDED.store(true, Ordering::Release);
        }
        LIVE_TRANSCRIPTION_INFERENCE_ACTIVE.store(false, Ordering::Release);
    }
}

enum LiveOutboxDecodeError {
    Quarantine(String),
    Retry(String),
}

impl From<String> for LiveOutboxDecodeError {
    fn from(value: String) -> Self {
        Self::Quarantine(value)
    }
}

fn recover_interrupted_live_transcription_jobs<E: SqlExecutor>(
    executor: &mut E,
) -> Result<u64, String> {
    // A token refresh can start a new gateway while the prior gateway's
    // synchronous Whisper child is still draining. Do not reclaim its row;
    // the old dispatcher will requeue it when that invocation exits.
    if LIVE_TRANSCRIPTION_INFERENCE_ACTIVE.load(Ordering::Acquire) {
        return Ok(0);
    }
    recover_interrupted_live_transcription_jobs_now(executor)
}

fn recover_interrupted_live_transcription_jobs_now<E: SqlExecutor>(
    executor: &mut E,
) -> Result<u64, String> {
    executor.execute(RECOVER_INTERRUPTED_LIVE_TRANSCRIPTION_JOBS_SQL, &[])
}

fn requeue_live_transcription_chunk<E: SqlExecutor>(
    executor: &mut E,
    chunk: &PersistedChunk,
    reason: &str,
) -> Result<(), String> {
    executor
        .execute(
            "UPDATE live_transcription_chunks SET status='queued', error_message=$2, updated_at=NOW() WHERE id=$1 AND status='running'",
            &[live_chunk_id(chunk), reason.to_owned()],
        )
        .map(|_| ())
}

fn live_transcript_row_id(chunk_id: &str, segment_index: usize) -> String {
    format!("{chunk_id}-seg-{segment_index}")
}

fn build_live_insert_transcripts_sql(count: usize, param_offset: usize) -> String {
    let mut sql = String::from(
        "INSERT INTO transcripts (id, meeting_id, speaker_id, start_ms, end_ms, text, confidence, is_noisy, source, transcript_stage, live_chunk_id) VALUES ",
    );
    for i in 0..count {
        let base = i * 10 + param_offset;
        if i > 0 {
            sql.push_str(", ");
        }
        sql.push_str(&format!(
            "(${}, ${}, ${}, ${}::TEXT::INTEGER, ${}::TEXT::INTEGER, ${}, NULLIF(${},'')::TEXT::DOUBLE PRECISION, ${}::TEXT::BOOLEAN, ${}, 'live', ${})",
            base + 1,
            base + 2,
            base + 3,
            base + 4,
            base + 5,
            base + 6,
            base + 7,
            base + 8,
            base + 9,
            base + 10,
        ));
    }
    sql.push_str(
        " ON CONFLICT (id) DO UPDATE SET \
        meeting_id = EXCLUDED.meeting_id, \
        speaker_id = EXCLUDED.speaker_id, \
        start_ms = EXCLUDED.start_ms, \
        end_ms = EXCLUDED.end_ms, \
        text = EXCLUDED.text, \
        confidence = EXCLUDED.confidence, \
        is_noisy = EXCLUDED.is_noisy, \
        source = EXCLUDED.source, \
        transcript_stage = EXCLUDED.transcript_stage, \
        live_chunk_id = EXCLUDED.live_chunk_id",
    );
    sql
}

fn persist_live_transcription_chunk_queued<E: SqlExecutor>(
    executor: &mut E,
    chunk: &PersistedChunk,
    timeline_base_ms: u64,
) -> Result<(), String> {
    executor
        .execute(
            "INSERT INTO live_transcription_chunks \
             (id, meeting_id, speaker_id, sequence, start_ms, timeline_base_ms, status, audio_path, error_message, attempt_count, updated_at) \
             VALUES ($1, $2, $3, $4::TEXT::BIGINT, $5::TEXT::BIGINT, $6::TEXT::BIGINT, 'queued', $7, NULL, 0, NOW()) \
             ON CONFLICT (id) DO UPDATE SET \
             status=CASE WHEN live_transcription_chunks.status IN ('done', 'running') \
                         THEN live_transcription_chunks.status ELSE 'queued' END, \
             audio_path=EXCLUDED.audio_path, timeline_base_ms=EXCLUDED.timeline_base_ms, \
             error_message=NULL, updated_at=NOW()",
            &[
                live_chunk_id(chunk),
                chunk.meeting_id.clone(),
                chunk.user_id.clone(),
                chunk.sequence.to_string(),
                chunk.start_ms.to_string(),
                timeline_base_ms.to_string(),
                chunk.saved.path.to_string_lossy().into_owned(),
            ],
        )
        .map(|_| ())
}

fn load_next_live_transcription_job<E: SqlExecutor>(
    executor: &mut E,
    chunk_storage_dir: &str,
) -> Result<Option<LiveTranscriptionJob>, String> {
    let root = std::path::Path::new(chunk_storage_dir)
        .canonicalize()
        .map_err(|err| format!("failed to resolve live transcription audio root: {err}"))?;
    let rows = executor.query_rows(LOAD_NEXT_LIVE_TRANSCRIPTION_JOB_SQL, &[])?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let Some(chunk_id) = row.first().and_then(Clone::clone) else {
        return Err("queued live transcription row missing id".to_owned());
    };
    let decoded: Result<_, LiveOutboxDecodeError> = (|| {
        let value = |index: usize, name: &str| -> Result<String, String> {
            row.get(index)
                .and_then(|value| value.clone())
                .ok_or_else(|| format!("queued live transcription row missing {name}"))
        };
        let meeting_id = value(1, "meeting_id")?;
        let user_id = value(2, "speaker_id")?;
        let sequence = value(3, "sequence")?
            .parse::<u64>()
            .map_err(|err| format!("invalid queued live transcription sequence: {err}"))?;
        let start_ms = value(4, "start_ms")?
            .parse::<u64>()
            .map_err(|err| format!("invalid queued live transcription start: {err}"))?;
        let timeline_base_ms = value(5, "timeline_base_ms")?
            .parse::<u64>()
            .map_err(|err| format!("invalid queued live transcription timeline base: {err}"))?;
        let audio_path = std::path::PathBuf::from(value(6, "audio_path")?);
        let audio_path = audio_path.canonicalize().map_err(|err| {
            let reason = format!("failed to resolve queued live audio path: {err}");
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::NotADirectory
                    | std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::PermissionDenied
            ) {
                LiveOutboxDecodeError::Quarantine(reason)
            } else {
                LiveOutboxDecodeError::Retry(reason)
            }
        })?;
        if !audio_path.starts_with(&root) {
            return Err(LiveOutboxDecodeError::Quarantine(
                "queued live audio path is outside the configured storage root".to_owned(),
            ));
        }
        let size_bytes = std::fs::metadata(&audio_path)
            .map_err(|err| {
                let reason = format!("failed to stat queued live audio: {err}");
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::NotADirectory
                        | std::io::ErrorKind::InvalidInput
                        | std::io::ErrorKind::PermissionDenied
                ) {
                    LiveOutboxDecodeError::Quarantine(reason)
                } else {
                    LiveOutboxDecodeError::Retry(reason)
                }
            })?
            .len()
            .try_into()
            .map_err(|_| {
                LiveOutboxDecodeError::Quarantine(
                    "queued live audio file exceeds addressable size".to_owned(),
                )
            })?;
        Ok(LiveTranscriptionJob {
            chunk: PersistedChunk {
                meeting_id,
                user_id,
                sequence,
                start_ms,
                saved: SavedChunk {
                    path: audio_path,
                    size_bytes,
                },
            },
            base_start_ms: timeline_base_ms,
            meeting_title: row.get(7).and_then(Clone::clone),
        })
    })();
    let job = match decoded {
        Ok(job) => job,
        Err(LiveOutboxDecodeError::Quarantine(reason)) => {
            quarantine_live_transcription_outbox_job(executor, &chunk_id, &reason)?;
            return Ok(None);
        }
        Err(LiveOutboxDecodeError::Retry(reason)) => return Err(reason),
    };
    let updated = match executor.execute(
        "UPDATE live_transcription_chunks SET status='running', error_message=NULL, \
         attempt_count=attempt_count + 1, updated_at=NOW() WHERE id=$1 AND status='queued'",
        &[chunk_id],
    ) {
        Ok(updated) => updated,
        Err(error) => {
            LIVE_TRANSCRIPTION_RECOVERY_NEEDED.store(true, Ordering::Release);
            return Err(error);
        }
    };
    if updated == 0 {
        return Ok(None);
    }
    Ok(Some(job))
}

fn quarantine_live_transcription_outbox_job<E: SqlExecutor>(
    executor: &mut E,
    chunk_id: &str,
    reason: &str,
) -> Result<(), String> {
    executor
        .execute(
            "UPDATE live_transcription_chunks SET status='failed', error_message=$2, updated_at=NOW() WHERE id=$1 AND status='queued'",
            &[chunk_id.to_owned(), reason.to_owned()],
        )
        .map(|_| ())
}

fn persist_live_transcription_success<E: SqlExecutor>(
    executor: &mut E,
    chunk: &PersistedChunk,
    segments: &[TranscriptSegment],
) -> Result<(), TranscriptPersistError> {
    let chunk_id = live_chunk_id(chunk);
    executor.execute("BEGIN", &[]).map(|_| ()).map_err(|err| {
        TranscriptPersistError::Database(format!(
            "failed to begin live transcript transaction: {err}"
        ))
    })?;

    let result = (|| {
        executor
            .execute(
                "DELETE FROM transcripts WHERE meeting_id=$1 AND transcript_stage='live' AND live_chunk_id=$2",
                &[chunk.meeting_id.clone(), chunk_id.clone()],
            )
            .map_err(|err| {
                TranscriptPersistError::Database(format!(
                    "failed to clear old live transcript chunk rows: {err}"
                ))
            })?;

        if !segments.is_empty() {
            let sql = build_live_insert_transcripts_sql(segments.len(), 0);
            let mut params = Vec::with_capacity(segments.len() * 10);
            for (i, seg) in segments.iter().enumerate() {
                let start_ms = db_safe_transcript_timestamp_ms(i, "start_ms", seg.start_ms)
                    .map_err(TranscriptPersistError::Validation)?;
                let end_ms = db_safe_transcript_timestamp_ms(i, "end_ms", seg.end_ms)
                    .map_err(TranscriptPersistError::Validation)?;
                params.push(live_transcript_row_id(&chunk_id, i));
                params.push(chunk.meeting_id.clone());
                params.push(seg.speaker_id.clone());
                params.push(start_ms.to_string());
                params.push(end_ms.to_string());
                params.push(seg.text.clone());
                params.push(seg.confidence.map(|c| c.to_string()).unwrap_or_default());
                params.push(seg.is_noisy.to_string());
                params.push(seg.source.as_str().to_owned());
                params.push(chunk_id.clone());
            }
            executor.execute(&sql, &params).map_err(|err| {
                TranscriptPersistError::Database(format!(
                    "failed to persist live transcript segments: {err}"
                ))
            })?;
        }

        executor
            .execute(
                "UPDATE live_transcription_chunks SET status='done', error_message=NULL, updated_at=NOW() WHERE id=$1",
                &[chunk_id],
            )
            .map(|_| ())
            .map_err(|err| {
                TranscriptPersistError::Database(format!(
                    "failed to mark live transcription chunk done: {err}"
                ))
            })
    })();

    match result {
        Ok(()) => executor.execute("COMMIT", &[]).map(|_| ()).map_err(|err| {
            TranscriptPersistError::Database(format!(
                "failed to commit live transcript transaction: {err}"
            ))
        }),
        Err(err) => {
            let _ = executor.execute("ROLLBACK", &[]);
            Err(err)
        }
    }
}

fn mark_live_transcription_chunk_failed<E: SqlExecutor>(
    executor: &mut E,
    chunk: &PersistedChunk,
    timeline_base_ms: u64,
    error_message: &str,
) -> Result<(), String> {
    let chunk_id = live_chunk_id(chunk);
    executor
        .execute("BEGIN", &[])
        .map_err(|err| format!("failed to begin live failure transaction: {err}"))?;
    let result = (|| {
        executor.execute(
            "DELETE FROM transcripts WHERE meeting_id=$1 AND transcript_stage='live' AND live_chunk_id=$2",
            &[chunk.meeting_id.clone(), chunk_id.clone()],
        )?;
        executor
            .execute(
                "INSERT INTO live_transcription_chunks \
                 (id, meeting_id, speaker_id, sequence, start_ms, timeline_base_ms, status, error_message, attempt_count, updated_at) \
                 VALUES ($1, $2, $3, $4::TEXT::BIGINT, $5::TEXT::BIGINT, $6::TEXT::BIGINT, 'failed', $7, 0, NOW()) \
                 ON CONFLICT (id) DO UPDATE SET \
                 status='failed', error_message=EXCLUDED.error_message, \
                 timeline_base_ms=EXCLUDED.timeline_base_ms, updated_at=NOW()",
                &[
                    chunk_id,
                    chunk.meeting_id.clone(),
                    chunk.user_id.clone(),
                    chunk.sequence.to_string(),
                    chunk.start_ms.to_string(),
                    timeline_base_ms.to_string(),
                    error_message.to_owned(),
                ],
            )
            .map(|_| ())
    })();
    match result {
        Ok(()) => executor
            .execute("COMMIT", &[])
            .map(|_| ())
            .map_err(|err| format!("failed to commit live failure transaction: {err}")),
        Err(err) => {
            let _ = executor.execute("ROLLBACK", &[]);
            Err(err)
        }
    }
}

fn parse_transcript_row(row: &[Option<String>]) -> Result<TranscriptSegment, String> {
    let get = |index: usize, name: &str| -> Result<String, String> {
        row.get(index)
            .and_then(|value| value.clone())
            .ok_or_else(|| format!("transcript row missing {name}"))
    };
    let speaker_id = get(0, "speaker_id")?;
    let start_ms = get(1, "start_ms")?
        .parse::<u64>()
        .map_err(|err| format!("invalid transcript start_ms: {err}"))?;
    let end_ms = get(2, "end_ms")?
        .parse::<u64>()
        .map_err(|err| format!("invalid transcript end_ms: {err}"))?;
    let text = get(3, "text")?;
    let confidence = row
        .get(4)
        .and_then(|value| value.as_ref())
        .map(|value| {
            value
                .parse::<f32>()
                .map_err(|err| format!("invalid transcript confidence: {err}"))
        })
        .transpose()?;
    let is_noisy = get(5, "is_noisy")?
        .parse::<bool>()
        .map_err(|err| format!("invalid transcript is_noisy: {err}"))?;
    let source = TranscriptSource::parse_str(&get(6, "source")?)
        .ok_or_else(|| "invalid transcript source".to_owned())?;
    Ok(TranscriptSegment {
        speaker_id,
        start_ms,
        end_ms,
        text,
        confidence,
        is_noisy,
        source,
        merged_count: 1,
    })
}

fn load_live_transcript_segments<E: SqlExecutor>(
    executor: &mut E,
    meeting_id: &str,
    final_timeline_base_ms: Option<u64>,
) -> Result<Vec<TranscriptSegment>, String> {
    let rows = executor.query_rows(
        "SELECT t.speaker_id, t.start_ms, t.end_ms, t.text, t.confidence, t.is_noisy, t.source, c.timeline_base_ms \
         FROM transcripts t \
         INNER JOIN live_transcription_chunks c ON c.id = t.live_chunk_id AND c.status='done' \
         WHERE t.meeting_id=$1 AND t.transcript_stage='live' AND NOT t.is_deleted \
         ORDER BY t.start_ms, t.end_ms, t.speaker_id, t.id",
        &[meeting_id.to_owned()],
    )?;
    let mut segments = rows
        .iter()
        .map(|row| {
            let mut segment = parse_transcript_row(row)?;
            if let (Some(final_timeline_base_ms), Some(Some(base))) =
                (final_timeline_base_ms, row.get(7))
            {
                let live_base = base
                    .parse::<u64>()
                    .map_err(|err| format!("invalid live timeline_base_ms: {err}"))?;
                if live_base >= final_timeline_base_ms {
                    let delta = live_base - final_timeline_base_ms;
                    segment.start_ms = segment.start_ms.saturating_add(delta);
                    segment.end_ms = segment.end_ms.saturating_add(delta);
                } else {
                    let delta = final_timeline_base_ms - live_base;
                    segment.start_ms = segment.start_ms.saturating_sub(delta);
                    segment.end_ms = segment.end_ms.saturating_sub(delta);
                }
            }
            Ok(segment)
        })
        .collect::<Result<Vec<_>, String>>()?;
    sort_transcript_segments(&mut segments);
    Ok(segments)
}

fn load_final_transcript_segments<E: SqlExecutor>(
    executor: &mut E,
    meeting_id: &str,
) -> Result<Vec<TranscriptSegment>, String> {
    let rows = executor.query_rows(
        "SELECT speaker_id, start_ms, end_ms, text, confidence, is_noisy, source \
         FROM transcripts \
         WHERE meeting_id=$1 AND transcript_stage='final' AND NOT is_deleted \
         ORDER BY start_ms, end_ms, CASE source WHEN 'voice' THEN 0 ELSE 1 END, substring(id from '-t-([0-9]+)$')::INTEGER NULLS LAST, id",
        &[meeting_id.to_owned()],
    )?;
    let mut segments = rows
        .iter()
        .map(|row| parse_transcript_row(row))
        .collect::<Result<Vec<_>, String>>()?;
    sort_transcript_segments(&mut segments);
    Ok(segments)
}

fn final_transcript_rows_exist<E: SqlExecutor>(
    executor: &mut E,
    meeting_id: &str,
) -> Result<bool, String> {
    executor
        .query_rows(
            "SELECT 1 FROM transcripts WHERE meeting_id=$1 AND transcript_stage='final' AND NOT is_deleted LIMIT 1",
            &[meeting_id.to_owned()],
        )
        .map(|rows| !rows.is_empty())
}

fn load_completed_live_transcription_chunks<E: SqlExecutor>(
    executor: &mut E,
    meeting_id: &str,
) -> Result<Vec<ProcessedAudioChunk>, String> {
    let rows = executor.query_rows(
        "SELECT speaker_id, sequence, start_ms \
         FROM live_transcription_chunks \
         WHERE meeting_id=$1 AND status='done' \
         ORDER BY start_ms, speaker_id, sequence",
        &[meeting_id.to_owned()],
    )?;
    rows.iter()
        .map(|row| {
            let speaker_id = row
                .first()
                .and_then(|value| value.clone())
                .ok_or_else(|| "live chunk row missing speaker_id".to_owned())?;
            let sequence = row
                .get(1)
                .and_then(|value| value.clone())
                .ok_or_else(|| "live chunk row missing sequence".to_owned())?
                .parse::<u64>()
                .map_err(|err| format!("invalid live chunk sequence: {err}"))?;
            let start_ms = row
                .get(2)
                .and_then(|value| value.clone())
                .ok_or_else(|| "live chunk row missing start_ms".to_owned())?
                .parse::<u64>()
                .map_err(|err| format!("invalid live chunk start_ms: {err}"))?;
            Ok(ProcessedAudioChunk {
                speaker_id,
                sequence,
                start_ms,
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SummaryJobRunError {
    Terminal(String),
    TerminalStatusUpdated(String),
    NotClaimable(String),
    RetryScheduled {
        message: String,
        retry_after: Duration,
    },
}

struct RuntimeSummaryJobOutput {
    job: Job,
    output: crate::application::worker::ProcessMeetingOutput,
    heartbeat_guard: SummaryJobHeartbeatGuard,
}

async fn run_summary_job_completion_with_heartbeat<F, Fut, T>(
    job_output: RuntimeSummaryJobOutput,
    complete: F,
) -> T
where
    F: FnOnce(Job, crate::application::worker::ProcessMeetingOutput) -> Fut,
    Fut: Future<Output = T>,
{
    let RuntimeSummaryJobOutput {
        job,
        output,
        heartbeat_guard,
    } = job_output;
    let result = complete(job, output).await;
    heartbeat_guard.stop().await;
    result
}

impl From<String> for SummaryJobRunError {
    fn from(value: String) -> Self {
        Self::Terminal(value)
    }
}

fn summary_retry_after_for_job(job: &Job) -> Duration {
    Duration::from_secs(retry_delay_seconds(job.retry_count.saturating_add(1)))
}

fn retry_scheduled_error(job: &Job, message: String) -> SummaryJobRunError {
    SummaryJobRunError::RetryScheduled {
        message,
        retry_after: summary_retry_after_for_job(job),
    }
}

fn handle_summary_status_transition_failure<Q>(
    queue: &mut Q,
    job: &Job,
    err: StoreError,
    transition: &str,
) -> SummaryJobRunError
where
    Q: JobQueue,
{
    let err_string = err.to_string();
    if matches!(&err, StoreError::CasConflict { .. }) {
        warn!(
            meeting_id = %job.meeting_id,
            job_id = %job.id,
            transition,
            error = %err,
            "summary status transition CAS failed; failing summary job without touching meeting state"
        );
        let _ = queue.mark_failed(job, err_string.clone());
        return SummaryJobRunError::Terminal(err_string);
    }

    warn!(
        meeting_id = %job.meeting_id,
        job_id = %job.id,
        transition,
        error = %err,
        "summary status transition store error; retrying summary job without marking meeting failed"
    );
    let max_retries = job.retry_count.saturating_add(1).min(i32::MAX as u32);
    let exhausted =
        retry_claimed_summary_job(queue, job, err_string.clone(), max_retries, transition);
    if exhausted {
        warn!(
            meeting_id = %job.meeting_id,
            job_id = %job.id,
            transition,
            "summary status transition backend retry unexpectedly exhausted"
        );
        return SummaryJobRunError::NotClaimable(format!(
            "summary status transition retry unexpectedly exhausted during {transition}"
        ));
    }

    retry_scheduled_error(job, err_string)
}

fn validate_claimed_summary_job(
    job: Job,
    expected_meeting_id: &str,
) -> Result<Job, SummaryJobRunError> {
    if job.job_type != JobType::Summarize {
        warn!(
            expected_meeting_id,
            processed_meeting_id = %job.meeting_id,
            job_id = %job.id,
            claimed_job_type = %job.job_type.as_str(),
            expected_job_type = %JobType::Summarize.as_str(),
            "claimed deterministic summary job with unexpected job type"
        );
        return Err(SummaryJobRunError::NotClaimable(format!(
            "summary job claim returned unexpected job_type={} for job_id={}",
            job.job_type.as_str(),
            job.id
        )));
    }
    if job.meeting_id != expected_meeting_id {
        warn!(
            expected_meeting_id,
            processed_meeting_id = %job.meeting_id,
            job_id = %job.id,
            "processed summary job for different meeting"
        );
    }
    Ok(job)
}

fn retry_summary_job_after_posting_failure<S, Q>(
    store: &mut S,
    queue: &mut Q,
    meeting_id: &str,
    job: &Job,
    error_message: String,
    max_retries: u32,
) -> Result<bool, String>
where
    S: MeetingStore,
    Q: JobQueue,
{
    match queue.retry(job, error_message.clone(), max_retries) {
        Ok(crate::domain::JobStatus::Queued) => {
            store
                .set_meeting_status(
                    meeting_id,
                    MeetingStatus::Stopping,
                    Some(MeetingStatus::Summarizing),
                )
                .map_err(|err| {
                    format!("summary post retry queued but meeting status update failed: {err}")
                })?;
            store
                .set_error_message(meeting_id, Some(error_message))
                .map_err(|err| {
                    format!("summary post retry queued but error message update failed: {err}")
                })?;
            Ok(false)
        }
        Ok(crate::domain::JobStatus::Failed) => {
            mark_summary_meeting_failed_from_summary_state(store, meeting_id, error_message)
                .map_err(|err| {
                    format!("summary post retry exhausted but meeting failure update failed: {err}")
                })?;
            Ok(true)
        }
        Ok(status) => {
            warn!(
                meeting_id,
                job_id = %job.id,
                status = %status.as_str(),
                "unexpected summary post retry status; leaving meeting status unchanged"
            );
            Ok(false)
        }
        Err(err @ crate::infrastructure::queue::QueueError::Backend(_)) => {
            warn!(
                meeting_id,
                job_id = %job.id,
                error = %err,
                "failed to durably retry summary post failure; leaving meeting status unchanged"
            );
            let _ = store.set_error_message(meeting_id, Some(error_message));
            Ok(false)
        }
        Err(err) => {
            warn!(
                meeting_id,
                job_id = %job.id,
                error = %err,
                "summary post retry ownership was not current; leaving meeting status unchanged"
            );
            Ok(false)
        }
    }
}

fn retry_summary_job_after_transcribing_phase_failure<S, Q>(
    store: &mut S,
    queue: &mut Q,
    job: &Job,
    error_message: String,
    max_retries: u32,
    phase: &str,
    retry_from_status: MeetingStatus,
) -> Result<bool, String>
where
    S: MeetingStore,
    Q: JobQueue,
{
    let meeting_id = job.meeting_id.as_str();

    match queue.heartbeat(job) {
        Ok(()) => {}
        Err(err @ crate::infrastructure::queue::QueueError::Backend(_)) => {
            warn!(
                meeting_id,
                job_id = %job.id,
                phase,
                error = %err,
                "failed to prove summary job ownership before retry state restore; leaving meeting status unchanged"
            );
            return Ok(false);
        }
        Err(err) => {
            warn!(
                meeting_id,
                job_id = %job.id,
                phase,
                error = %err,
                "summary job ownership lost before retry state restore"
            );
            return Ok(false);
        }
    }

    match store.set_meeting_status(meeting_id, MeetingStatus::Stopping, Some(retry_from_status)) {
        Ok(()) => {}
        Err(err @ StoreError::CasConflict { .. }) => {
            warn!(
                meeting_id,
                job_id = %job.id,
                phase,
                error = %err,
                "summary job retry cannot restore meeting to retryable state; failing job without touching meeting state"
            );
            let _ = queue.mark_failed(job, error_message);
            return Ok(true);
        }
        Err(err) => {
            warn!(
                meeting_id,
                job_id = %job.id,
                phase,
                error = %err,
                "summary job retry cannot restore meeting to retryable state; marking job failed"
            );
            let _ = queue.mark_failed(job, error_message.clone());
            mark_summary_meeting_failed_from_summary_state(store, meeting_id, error_message)
                .map_err(|store_err| {
                    format!(
                        "{phase} retry status restore failed ({err}) and meeting failure update failed: {store_err}"
                    )
                })?;
            return Ok(true);
        }
    }

    match queue.retry(job, error_message.clone(), max_retries) {
        Ok(crate::domain::JobStatus::Queued) => {
            if let Err(err) = store.set_error_message(meeting_id, Some(error_message)) {
                warn!(
                    meeting_id,
                    job_id = %job.id,
                    phase,
                    error = %err,
                    "summary job retry queued but error message update failed"
                );
            }
            Ok(false)
        }
        Ok(crate::domain::JobStatus::Failed) => {
            mark_summary_meeting_failed_from_summary_state(store, meeting_id, error_message)
                .map_err(|err| {
                    format!("{phase} retry exhausted but meeting failure update failed: {err}")
                })?;
            Ok(true)
        }
        Ok(status) => {
            warn!(
                meeting_id,
                job_id = %job.id,
                phase,
                status = %status.as_str(),
                "unexpected summary job retry status; marking meeting failed"
            );
            mark_summary_meeting_failed_from_summary_state(store, meeting_id, error_message).map_err(
                |err| {
                    format!(
                        "{phase} retry returned unexpected status {status:?} and meeting failure update failed: {err}"
                    )
                },
            )?;
            Ok(true)
        }
        Err(err @ crate::infrastructure::queue::QueueError::Backend(_)) => {
            warn!(
                meeting_id,
                job_id = %job.id,
                phase,
                error = %err,
                "failed to durably retry summary job failure; leaving meeting status unchanged"
            );
            if let Err(status_err) = store.set_meeting_status(
                meeting_id,
                retry_from_status,
                Some(MeetingStatus::Stopping),
            ) {
                warn!(
                    meeting_id,
                    job_id = %job.id,
                    phase,
                    error = %status_err,
                    "failed to restore meeting status after retry backend error"
                );
            }
            let _ = store.set_error_message(meeting_id, Some(error_message));
            Ok(false)
        }
        Err(err) => {
            warn!(
                meeting_id,
                job_id = %job.id,
                phase,
                error = %err,
                "summary job retry ownership was not current after status restore; leaving meeting status unchanged"
            );
            Ok(false)
        }
    }
}

/// Best-effort removal of a persisted summary's agent workspace. Cleanup
/// failure after persistence must not change the job outcome (no retry, no
/// meeting status change): the agent can tamper with the workspace to force
/// a failure, and letting it escalate would turn cleanup into repeated LLM
/// work. Workspace roots that fail validation (e.g. the inode was replaced)
/// are left for startup retention cleanup instead of being deleted blindly.
fn cleanup_agent_workspace_after_persist(
    meeting_id: &str,
    agent_workspace: crate::infrastructure::workspace::AgentWorkspace,
) {
    if let Err(err) = agent_workspace.cleanup_once() {
        warn!(
            meeting_id = %meeting_id,
            error = %err,
            "failed to clean summary agent workspace after summary persistence; leaving stale workspace for retention cleanup"
        );
    }
}

fn persist_generated_summary<E: SqlExecutor>(
    executor: &mut E,
    meeting_id: &str,
    markdown: &str,
) -> Result<(), String> {
    let summary_id = format!("{meeting_id}-s-1");
    executor
        .execute(
            crate::infrastructure::sql::INSERT_SUMMARY_SQL,
            &[
                summary_id,
                meeting_id.to_owned(),
                markdown.to_owned(),
                crate::application::summary::SUMMARY_CONTEXT_SELECTION_VERSION.to_string(),
            ],
        )
        .map(|_| ())
        .map_err(|err| format!("failed to persist generated summary: {err}"))
}

struct SqlSummaryPersistenceAdapter<'a, E> {
    executor: &'a mut E,
}

impl<E: SqlExecutor> crate::application::summary_persistence::SummaryPersistencePort
    for SqlSummaryPersistenceAdapter<'_, E>
{
    fn persist_generated_summary(
        &mut self,
        meeting_id: &str,
        markdown: &str,
    ) -> Result<(), String> {
        persist_generated_summary(self.executor, meeting_id, markdown)
    }
}

fn recover_summary_job_for_startup<E: SqlExecutor>(
    queue: &mut SqlJobQueue<E>,
    job_id: &str,
    meeting_id: &str,
    summary_enabled: bool,
) -> RecoverySummaryJobClaimState {
    if !summary_enabled {
        info!(
            meeting_id,
            job_id, "summary job not recovered because meeting snapshot disabled summaries"
        );
        return RecoverySummaryJobClaimState::Unavailable;
    }

    if let Err(err) = queue.executor.execute(
        RECOVERY_REQUEUE_STALE_RUNNING_SUMMARY_JOB_SQL,
        &[job_id.to_owned()],
    ) {
        warn!(meeting_id, job_id, error = %err, "failed to requeue stale running summary job during recovery");
        return RecoverySummaryJobClaimState::Unavailable;
    }

    match enqueue_summary_job(queue, job_id, meeting_id) {
        Ok(()) => RecoverySummaryJobClaimState::Claimable,
        Err(crate::application::worker::WorkerError::AlreadyExists) => {
            recovery_existing_summary_job_claim_state(queue, job_id, meeting_id)
        }
        Err(err) => {
            warn!(meeting_id, job_id, error = %err, "failed to enqueue summary job during recovery");
            RecoverySummaryJobClaimState::Unavailable
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecoverySummaryJobClaimState {
    Claimable,
    Delayed { next_run_at: DateTime<Utc> },
    Busy,
    Terminal,
    Unavailable,
}

fn recovery_existing_summary_job_claim_state<E: SqlExecutor>(
    queue: &mut SqlJobQueue<E>,
    job_id: &str,
    meeting_id: &str,
) -> RecoverySummaryJobClaimState {
    match queue
        .executor
        .query_rows(RECOVERY_SUMMARY_JOB_STATUS_SQL, &[job_id.to_owned()])
    {
        Ok(rows) => {
            let Some(row) = rows.first() else {
                return RecoverySummaryJobClaimState::Unavailable;
            };
            let status = row.first().and_then(|status| status.as_deref());
            let next_run_at = match row.get(1).and_then(|due| due.as_deref()) {
                Some(value) => match DateTime::parse_from_rfc3339(value) {
                    Ok(timestamp) => Some(timestamp.with_timezone(&Utc)),
                    Err(err) => {
                        warn!(meeting_id, job_id, value, error = %err, "invalid summary job next_run_at during recovery");
                        return RecoverySummaryJobClaimState::Unavailable;
                    }
                },
                None => None,
            };
            match (status, next_run_at) {
                (Some("queued"), Some(next_run_at)) if next_run_at > Utc::now() => {
                    RecoverySummaryJobClaimState::Delayed { next_run_at }
                }
                (Some("queued"), _) => RecoverySummaryJobClaimState::Claimable,
                (Some("running"), _) => RecoverySummaryJobClaimState::Busy,
                (Some("done" | "failed" | "canceled"), _) => RecoverySummaryJobClaimState::Terminal,
                _ => RecoverySummaryJobClaimState::Unavailable,
            }
        }
        Err(err) => {
            warn!(meeting_id, job_id, error = %err, "failed to inspect existing summary job during recovery");
            RecoverySummaryJobClaimState::Unavailable
        }
    }
}

fn duration_until_utc(next_run_at: DateTime<Utc>) -> Duration {
    (next_run_at - Utc::now())
        .to_std()
        .unwrap_or(Duration::ZERO)
}

/// Place every chunk on a shared wall-clock timeline so speakers with
/// different join times (and thus independent per-user sequence numbers)
/// stay aligned in the mixdown. `meeting_start_ms` anchors t=0 of the output.
/// An overlap-connected group of chunk placements on the shared meeting
/// timeline. Mixing cluster-by-cluster keeps peak memory proportional to the
/// audio that actually overlaps, not the meeting's wall-clock span — a few
/// chunks spread across hours no longer forces a dense multi-GB `vec![0i32; span]`
/// allocation (plus the equally dense f64 resample buffer) during
/// `merge_user_chunks_to_mixdown`.
#[cfg(test)]
struct MixdownCluster<'a> {
    /// Start offset in input-rate samples, relative to the meeting start.
    start_samples: usize,
    /// End offset (exclusive) in input-rate samples.
    end_samples: usize,
    /// (offset_samples, chunk) placements belonging to this cluster.
    chunks: Vec<(usize, &'a crate::audio::meeting_audio::LoadedChunk)>,
}

#[cfg(test)]
fn mixdown_clusters(
    chunks: &[crate::audio::meeting_audio::LoadedChunk],
    sample_rate: u32,
) -> Vec<MixdownCluster<'_>> {
    use crate::audio::meeting_audio::MAX_MEETING_AUDIO_SPAN_MS;

    let meeting_start_ms = compute_meeting_start_ms(chunks);
    let cap_samples = ((MAX_MEETING_AUDIO_SPAN_MS as u128).saturating_mul(sample_rate as u128)
        / 1_000u128) as usize;

    let mut placements: Vec<(usize, usize, &crate::audio::meeting_audio::LoadedChunk)> = Vec::new();
    for chunk in chunks {
        let offset_ms = chunk.start_ms.saturating_sub(meeting_start_ms);
        if offset_ms > MAX_MEETING_AUDIO_SPAN_MS {
            warn!(
                start_ms = chunk.start_ms,
                meeting_start_ms,
                offset_ms,
                "skipping chunk with wall-clock offset beyond meeting cap"
            );
            continue;
        }
        let offset_samples =
            ((offset_ms as u128).saturating_mul(sample_rate as u128) / 1_000u128) as usize;
        let chunk_samples = chunk.pcm.len() / 2;
        let usable_samples = chunk_samples.min(cap_samples.saturating_sub(offset_samples));
        if usable_samples < chunk_samples {
            warn!(
                start_ms = chunk.start_ms,
                offset_samples,
                chunk_samples,
                usable_samples,
                capped_total_samples = cap_samples,
                "truncating chunk PCM tail beyond meeting wall-clock cap"
            );
        }
        if usable_samples == 0 {
            continue;
        }
        placements.push((offset_samples, offset_samples + usable_samples, chunk));
    }
    placements.sort_by_key(|(start, ..)| *start);

    let mut clusters: Vec<MixdownCluster> = Vec::new();
    for (start, end, chunk) in placements {
        match clusters.last_mut() {
            Some(cluster)
                if start.saturating_sub(cluster.end_samples)
                    < 2 * crate::audio::wav::RESAMPLE_FIR_TAPS =>
            {
                // Gaps shorter than the resampler's FIR reach would make a
                // per-cluster resample treat real neighbor audio as silence;
                // merging keeps the filter context identical to a single
                // continuous resample and costs only the tiny gap span.
                cluster.end_samples = cluster.end_samples.max(end);
                cluster.chunks.push((start, chunk));
            }
            _ => clusters.push(MixdownCluster {
                start_samples: start,
                end_samples: end,
                chunks: vec![(start, chunk)],
            }),
        }
    }
    clusters
}

/// Mix one cluster's chunks into i16 PCM covering
/// `[cluster.start_samples, cluster.end_samples)`. The i32 accumulation
/// buffer is only as large as the cluster's overlap span.
#[cfg(test)]
fn mix_cluster_pcm(cluster: &MixdownCluster) -> Vec<u8> {
    let span = cluster.end_samples - cluster.start_samples;
    let mut mixed = vec![0i32; span];
    for (offset_samples, chunk) in &cluster.chunks {
        let base = offset_samples - cluster.start_samples;
        let usable_samples = (cluster.end_samples - offset_samples).min(chunk.pcm.len() / 2);
        for i in 0..usable_samples {
            let sample = i16::from_le_bytes([chunk.pcm[i * 2], chunk.pcm[i * 2 + 1]]) as i32;
            mixed[base + i] = mixed[base + i].saturating_add(sample);
        }
    }

    let mut out = Vec::with_capacity(mixed.len() * 2);
    for sample in &mixed {
        let clamped = (*sample).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    out
}

#[cfg(test)]
fn mix_chunks_by_wallclock(
    chunks: &[crate::audio::meeting_audio::LoadedChunk],
    sample_rate: u32,
) -> Vec<u8> {
    // Dense test-only reassembly of the cluster mix: verifies that clusters
    // tile the same timeline the previous single-buffer implementation used.
    let clusters = mixdown_clusters(chunks, sample_rate);
    let total_samples = clusters
        .iter()
        .map(|cluster| cluster.end_samples)
        .max()
        .unwrap_or(0);
    let mut out = vec![0u8; total_samples * 2];
    for cluster in &clusters {
        let pcm = mix_cluster_pcm(cluster);
        let start = cluster.start_samples * 2;
        out[start..start + pcm.len()].copy_from_slice(&pcm);
    }
    out
}

fn mixdown_wav_header(sample_rate: u32, data_size: u32) -> [u8; 44] {
    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36u32 + data_size).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM format
    header[22..24].copy_from_slice(&1u16.to_le_bytes()); // mono
    header[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    header[28..32].copy_from_slice(&sample_rate.saturating_mul(2).to_le_bytes());
    header[32..34].copy_from_slice(&2u16.to_le_bytes()); // block align
    header[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_size.to_le_bytes());
    header
}

const MIXDOWN_SILENCE_BLOCK: [u8; 8192] = [0u8; 8192];

/// Fallback resampler for clips too short for the FIR path: decimates
/// input samples so a tiny clip is still stored at the output rate instead
/// of being mislabeled.
fn decimate_pcm_16le(pcm: &[u8], from_rate: u32, to_rate: u32) -> Vec<u8> {
    let samples = pcm.len() / 2;
    let out_samples = (samples as u64).saturating_mul(to_rate as u64) / from_rate.max(1) as u64;
    let mut out = Vec::with_capacity(out_samples as usize * 2);
    for i in 0..out_samples {
        let src = ((i * from_rate as u64) / to_rate as u64) as usize;
        if src < samples {
            out.extend_from_slice(&pcm[src * 2..src * 2 + 2]);
        }
    }
    out
}

const STREAM_MIXDOWN_WINDOW_SAMPLES: usize = 48_000;
const MIXDOWN_RESAMPLE_HALO_SAMPLES: usize = crate::audio::wav::RESAMPLE_FIR_TAPS / 2;

struct StreamMixdownCluster<'a> {
    start_samples: usize,
    end_samples: usize,
    /// (offset in meeting samples, source sample count, validated WAV metadata).
    chunks: Vec<(usize, usize, &'a AudioChunkManifestEntry)>,
}

fn stream_mixdown_clusters(
    chunks: &[AudioChunkManifestEntry],
    sample_rate: u32,
) -> Vec<StreamMixdownCluster<'_>> {
    let meeting_start_ms = manifest_meeting_start_ms(chunks);
    let cap_samples = ((crate::audio::meeting_audio::MAX_MEETING_AUDIO_SPAN_MS as u128)
        .saturating_mul(sample_rate as u128)
        / 1_000) as usize;
    let mut placements = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let offset_ms = chunk.start_ms.saturating_sub(meeting_start_ms);
        if offset_ms > crate::audio::meeting_audio::MAX_MEETING_AUDIO_SPAN_MS {
            warn!(chunk_path = %chunk.path.display(), offset_ms, "skipping chunk beyond meeting span cap");
            continue;
        }
        let offset = ((offset_ms as u128).saturating_mul(sample_rate as u128) / 1_000) as usize;
        let source_samples = chunk.pcm_data_size_bytes / 2;
        let usable_samples = usize::try_from(source_samples)
            .unwrap_or(usize::MAX)
            .min(cap_samples.saturating_sub(offset));
        if usable_samples == 0 {
            continue;
        }
        if source_samples > usable_samples as u64 {
            warn!(chunk_path = %chunk.path.display(), source_samples, usable_samples, "truncating chunk tail beyond meeting span cap");
        }
        placements.push((
            offset,
            offset.saturating_add(usable_samples),
            usable_samples,
            chunk,
        ));
    }
    placements.sort_by_key(|(start, ..)| *start);
    let mut clusters: Vec<StreamMixdownCluster<'_>> = Vec::new();
    for (start, end, samples, chunk) in placements {
        if let Some(cluster) = clusters.last_mut()
            && start.saturating_sub(cluster.end_samples) < 2 * crate::audio::wav::RESAMPLE_FIR_TAPS
        {
            cluster.end_samples = cluster.end_samples.max(end);
            cluster.chunks.push((start, samples, chunk));
        } else {
            clusters.push(StreamMixdownCluster {
                start_samples: start,
                end_samples: end,
                chunks: vec![(start, samples, chunk)],
            });
        }
    }
    clusters
}

/// Mix a bounded range relative to one cluster. WAV bodies are read with a
/// seek and a window sized read, so only one source buffer plus the fixed
/// accumulator is resident at a time.
fn mix_manifest_window(
    cluster: &StreamMixdownCluster<'_>,
    start: usize,
    end: usize,
) -> Result<Vec<u8>, String> {
    use std::io::{Read, Seek, SeekFrom};

    let count = end.saturating_sub(start);
    let mut mixed = vec![0i32; count];
    let absolute_start = cluster.start_samples.saturating_add(start);
    let absolute_end = cluster.start_samples.saturating_add(end);
    let mut source = Vec::new();
    for (offset, samples, chunk) in &cluster.chunks {
        let source_end = offset.saturating_add(*samples);
        let overlap_start = absolute_start.max(*offset);
        let overlap_end = absolute_end.min(source_end);
        if overlap_start >= overlap_end {
            continue;
        }
        let source_sample = overlap_start - offset;
        let sample_count = overlap_end - overlap_start;
        let byte_count = sample_count
            .checked_mul(2)
            .ok_or_else(|| "mixdown source window size overflow".to_owned())?;
        if crate::audio::meeting_audio::is_opus_chunk_path(&chunk.path) {
            // Ogg/Opus has no sample-addressable body: decode the (short)
            // chunk and slice the requested window out of the PCM.
            let pcm = crate::audio::meeting_audio::read_opus_pcm_cached(&chunk.path)?;
            let from = source_sample.saturating_mul(2);
            let window = pcm.get(from..from + byte_count).ok_or_else(|| {
                format!(
                    "mixdown source {} is shorter than its manifest length",
                    chunk.path.display()
                )
            })?;
            source.clear();
            source.extend_from_slice(window);
        } else {
            let mut file = fs::File::open(&chunk.path).map_err(|err| {
                format!(
                    "failed to open mixdown source {}: {err}",
                    chunk.path.display()
                )
            })?;
            file.seek(SeekFrom::Start(
                44u64.saturating_add((source_sample as u64).saturating_mul(2)),
            ))
            .map_err(|err| {
                format!(
                    "failed to seek mixdown source {}: {err}",
                    chunk.path.display()
                )
            })?;
            source.resize(byte_count, 0);
            file.read_exact(&mut source).map_err(|err| {
                format!(
                    "failed to read mixdown source {}: {err}",
                    chunk.path.display()
                )
            })?;
        }
        let target = overlap_start - absolute_start;
        for i in 0..sample_count {
            let sample = i16::from_le_bytes([source[i * 2], source[i * 2 + 1]]) as i32;
            mixed[target + i] = mixed[target + i].saturating_add(sample);
        }
    }
    let mut pcm = Vec::with_capacity(count.saturating_mul(2));
    for sample in mixed {
        pcm.extend_from_slice(
            &(sample.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes(),
        );
    }
    Ok(pcm)
}

fn write_streaming_mixdown_wav(
    path: &std::path::Path,
    chunks: &[AudioChunkManifestEntry],
    sample_rate: u32,
    resample_to_16k: bool,
) -> Result<(), String> {
    use std::io::{Seek, SeekFrom, Write};

    let (out_rate, resample) = if resample_to_16k && sample_rate == 48_000 {
        (16_000, true)
    } else {
        if resample_to_16k {
            warn!(
                sample_rate,
                "mixdown resampling skipped: unsupported sample rate (expected 48000)"
            );
        }
        (sample_rate, false)
    };
    let _opus_cache = crate::audio::meeting_audio::OpusDecodeCacheGuard;
    let clusters = stream_mixdown_clusters(chunks, sample_rate);
    let planned_samples = clusters
        .iter()
        .map(|cluster| {
            let start = (cluster.start_samples as u128).saturating_mul(out_rate as u128)
                / sample_rate as u128;
            let span = (cluster.end_samples - cluster.start_samples) as u128;
            start.saturating_add(if resample { span / 3 } else { span }) as u64
        })
        .max()
        .unwrap_or(0);
    let planned_bytes = planned_samples.saturating_mul(2);
    if planned_bytes > (u32::MAX - 36) as u64 {
        return Err(format!(
            "mixdown exceeds WAV size limit ({planned_bytes} bytes > {} bytes)",
            u32::MAX - 36
        ));
    }

    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".part");
    let tmp_path = path.with_file_name(tmp_name);
    let mut cleanup = MixdownTempGuard {
        path: tmp_path.clone(),
    };
    (|| {
        let mut file = std::io::BufWriter::new(
            fs::File::create(&tmp_path)
                .map_err(|err| format!("failed to create mixdown: {err}"))?,
        );
        file.write_all(&mixdown_wav_header(out_rate, 0))
            .map_err(|err| format!("failed to write mixdown header: {err}"))?;
        let mut out_samples_written = 0usize;
        for cluster in &clusters {
            let out_start = ((cluster.start_samples as u128).saturating_mul(out_rate as u128)
                / sample_rate as u128) as usize;
            let mut gap_bytes = out_start
                .saturating_sub(out_samples_written)
                .saturating_mul(2);
            while gap_bytes > 0 {
                let n = gap_bytes.min(MIXDOWN_SILENCE_BLOCK.len());
                file.write_all(&MIXDOWN_SILENCE_BLOCK[..n])
                    .map_err(|err| format!("failed to write mixdown silence: {err}"))?;
                gap_bytes -= n;
            }
            let span = cluster.end_samples - cluster.start_samples;
            if resample && span < 3 {
                let pcm = mix_manifest_window(cluster, 0, span)?;
                let (resampled, actual_rate) =
                    crate::audio::wav::resample_pcm_16le(&pcm, sample_rate, out_rate);
                let final_pcm = if actual_rate == out_rate {
                    resampled
                } else {
                    decimate_pcm_16le(&resampled, actual_rate, out_rate)
                };
                file.write_all(&final_pcm)
                    .map_err(|err| format!("failed to write mixdown audio: {err}"))?;
                out_samples_written = out_samples_written.max(out_start + final_pcm.len() / 2);
                continue;
            }
            let mut core_start = 0usize;
            while core_start < span {
                let core_end = core_start
                    .saturating_add(STREAM_MIXDOWN_WINDOW_SAMPLES)
                    .min(span);
                let (read_start, read_end) = if resample {
                    let start = core_start.saturating_sub(MIXDOWN_RESAMPLE_HALO_SAMPLES);
                    // Align to the cluster-local decimation grid: each
                    // resampled cluster historically starts its FIR phase at
                    // input sample zero, and every window must preserve it.
                    let start = start - start % 3;
                    let end = core_end
                        .saturating_add(MIXDOWN_RESAMPLE_HALO_SAMPLES)
                        .min(span);
                    let end = end.saturating_add(2) / 3 * 3;
                    (start, end.min(span))
                } else {
                    (core_start, core_end)
                };
                if resample {
                    debug_assert_eq!(read_start % 3, 0);
                }
                let input = mix_manifest_window(cluster, read_start, read_end)?;
                let (window_pcm, actual_rate) = if resample {
                    crate::audio::wav::resample_pcm_16le(&input, sample_rate, out_rate)
                } else {
                    (input, out_rate)
                };
                let output_pcm = if !resample {
                    window_pcm
                } else if actual_rate == out_rate {
                    let first_out = core_start.div_ceil(3);
                    let end_out = core_end.div_ceil(3).min(span / 3);
                    // With read_start aligned above, output index n maps to
                    // the input center 3*n relative to the cluster origin.
                    let read_start_out = read_start / 3;
                    let local_start = first_out.saturating_sub(read_start_out);
                    let local_end = end_out.saturating_sub(read_start_out);
                    let local_start = local_start.min(window_pcm.len() / 2);
                    let local_end = local_end.min(window_pcm.len() / 2).max(local_start);
                    window_pcm[local_start * 2..local_end * 2].to_vec()
                } else {
                    let first_out = core_start.div_ceil(3);
                    let end_out = core_end.div_ceil(3).min(span / 3);
                    let read_start_out = read_start / 3;
                    let local_start = first_out.saturating_sub(read_start_out);
                    let local_end = end_out.saturating_sub(read_start_out);
                    let local_start = local_start.min(window_pcm.len() / 2);
                    let local_end = local_end.min(window_pcm.len() / 2).max(local_start);
                    window_pcm[local_start * 2..local_end * 2].to_vec()
                };
                file.write_all(&output_pcm)
                    .map_err(|err| format!("failed to write mixdown audio: {err}"))?;
                let output_offset = if resample {
                    core_start.div_ceil(3)
                } else {
                    core_start
                };
                out_samples_written =
                    out_samples_written.max(out_start + output_offset + output_pcm.len() / 2);
                core_start = core_end;
            }
        }
        file.flush()
            .map_err(|err| format!("failed to flush mixdown: {err}"))?;
        let data_size = u64::try_from(out_samples_written.saturating_mul(2))
            .map_err(|_| "mixdown PCM size overflow".to_owned())?;
        if data_size > (u32::MAX - 36) as u64 {
            return Err(format!(
                "mixdown exceeds WAV size limit ({data_size} bytes > {} bytes)",
                u32::MAX - 36
            ));
        }
        let data_size = data_size as u32;
        let mut output = file
            .into_inner()
            .map_err(|err| format!("failed to finalize mixdown stream: {err}"))?;
        output
            .seek(SeekFrom::Start(4))
            .and_then(|_| output.write_all(&(36u32 + data_size).to_le_bytes()))
            .and_then(|_| output.seek(SeekFrom::Start(40)))
            .and_then(|_| output.write_all(&data_size.to_le_bytes()))
            .map_err(|err| format!("failed to patch mixdown header: {err}"))?;
        fs::rename(&tmp_path, path).map_err(|err| format!("failed to finalize mixdown: {err}"))?;
        cleanup.disarm();
        Ok(())
    })()
}

struct MixdownTempGuard {
    path: std::path::PathBuf,
}
impl MixdownTempGuard {
    fn disarm(&mut self) {
        self.path.clear();
    }
}
impl Drop for MixdownTempGuard {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub fn merge_user_chunks_to_mixdown(
    audio_dir: &std::path::Path,
    resample_to_16k: bool,
) -> Result<String, String> {
    let mixdown_path = audio_dir.join("mixdown.wav");

    let chunks = scan_mixdown_chunk_manifest(audio_dir)?;
    let sample_rate = chunks.first().map(|c| c.sample_rate).unwrap_or(48_000);
    if chunks.iter().any(|c| c.sample_rate != sample_rate) {
        return Err("mixed sample rates are not supported for mixdown".to_owned());
    }

    write_streaming_mixdown_wav(&mixdown_path, &chunks, sample_rate, resample_to_16k)?;

    Ok(mixdown_path.to_string_lossy().to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecoverySnapshot {
    meeting_id: String,
    status: MeetingStatus,
    voice_channel_id: Option<u64>,
}

fn parse_meeting_status(value: &str) -> Result<MeetingStatus, String> {
    MeetingStatus::parse_str(value).ok_or_else(|| format!("unknown meeting status: {value}"))
}

fn parse_u64_with_warning(meeting_id: &str, field_name: &str, value: &str) -> Option<u64> {
    match value.parse::<u64>() {
        Ok(parsed) => Some(parsed),
        Err(err) => {
            warn!(
                meeting_id = %meeting_id,
                field = %field_name,
                value = %value,
                error = %err,
                "failed to parse numeric field in recovery snapshot"
            );
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    InvalidGuildId(String),
    DatabaseConnect(String),
    DatabaseMigration(String),
    ClientInit(String),
    ClientRun(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotRunExit {
    Shutdown,
    TokenChanged,
}

impl Display for RuntimeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidGuildId(err) => write!(f, "invalid guild id: {err}"),
            Self::DatabaseConnect(err) => write!(f, "failed to connect database: {err}"),
            Self::DatabaseMigration(err) => write!(f, "failed to run migration: {err}"),
            Self::ClientInit(err) => write!(f, "failed to initialize serenity client: {err}"),
            Self::ClientRun(err) => write!(f, "failed while running serenity client: {err}"),
        }
    }
}

#[derive(Debug, Clone)]
enum StatusMessageUpdate<'a> {
    RecordingStarted {
        voice_channel_id: u64,
        report_channel_id: u64,
    },
    RecordingStopped,
    SummaryStarted,
    SummaryCompleted {
        summary_url: Option<String>,
    },
    Failed {
        phase: &'a str,
        error: &'a str,
    },
}

struct DiscordStatusMessenger<'a> {
    http: &'a Http,
}

#[allow(clippy::double_must_use)]
#[async_trait]
trait StatusMessenger {
    async fn send(&self, channel_id: u64, content: &str) -> Result<u64, String>;
    async fn edit(&self, channel_id: u64, message_id: u64, content: &str) -> Result<(), String>;
}

#[async_trait]
impl StatusMessenger for DiscordStatusMessenger<'_> {
    async fn send(&self, channel_id: u64, content: &str) -> Result<u64, String> {
        ChannelId::new(channel_id)
            .say(self.http, content)
            .await
            .map(|msg| msg.id.get())
            .map_err(|err| err.to_string())
    }

    async fn edit(&self, channel_id: u64, message_id: u64, content: &str) -> Result<(), String> {
        ChannelId::new(channel_id)
            .edit_message(self.http, message_id, EditMessage::new().content(content))
            .await
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}

fn format_status_message_content(
    meeting_id: &str,
    update: &StatusMessageUpdate<'_>,
    meeting_url: Option<&str>,
) -> String {
    let with_meeting_url = |base: String| match meeting_url {
        Some(url) if !base.contains(url) => format!("{base}\n会議ページ: {url}"),
        None => base,
        _ => base,
    };

    match update {
        StatusMessageUpdate::RecordingStarted {
            voice_channel_id,
            report_channel_id,
        } => with_meeting_url(format!(
            "🎙️ 録音を開始しました\nmeeting_id={meeting_id}\nVC: <#{}>\nレポート: <#{}>",
            voice_channel_id, report_channel_id
        )),
        StatusMessageUpdate::RecordingStopped => with_meeting_url(format!(
            "⏹️ 録音を終了しました。要約を準備しています。\nmeeting_id={meeting_id}"
        )),
        StatusMessageUpdate::SummaryStarted => with_meeting_url(format!(
            "📝 要約を開始しました (文字起こし/要約を実行中)\nmeeting_id={meeting_id}"
        )),
        StatusMessageUpdate::SummaryCompleted { summary_url } => {
            let base = format!("✅ 要約が完了しました\nmeeting_id={meeting_id}");
            with_meeting_url(
                summary_url
                    .as_deref()
                    .map_or(base.clone(), |url| format!("{base}\n詳細ページ: {url}")),
            )
        }
        StatusMessageUpdate::Failed { phase, error } => {
            let trimmed = truncate_error_for_status(error);
            with_meeting_url(format!(
                "⚠️ 処理に失敗しました ({phase})\nmeeting_id={meeting_id}\nerror={trimmed}"
            ))
        }
    }
}

fn truncate_error_for_status(error: &str) -> String {
    const LIMIT: usize = 1400;
    if error.len() <= LIMIT {
        return error.to_owned();
    }

    let mut end = 0usize;
    for (idx, ch) in error.char_indices() {
        let next = idx + ch.len_utf8();
        if next > LIMIT {
            break;
        }
        end = next;
    }

    if end == 0 {
        return error
            .chars()
            .next()
            .map(|c| format!("{c}…"))
            .unwrap_or_default();
    }

    let mut truncated = error[..end].to_owned();
    truncated.push('…');
    truncated
}

async fn upsert_status_message_via_messenger<M: StatusMessenger + Sync>(
    messenger: &M,
    meeting_id: &str,
    channel_id: u64,
    existing_message_id: Option<u64>,
    content: &str,
) -> Result<Option<u64>, String> {
    let mut edit_error = None;
    if let Some(message_id) = existing_message_id {
        match messenger.edit(channel_id, message_id, content).await {
            Ok(_) => return Ok(None),
            Err(err) => {
                edit_error = Some(err);
            }
        }
    }

    match messenger.send(channel_id, content).await {
        Ok(message_id) => {
            if let Some(err) = edit_error {
                warn!(
                    meeting_id = %meeting_id,
                    channel_id = channel_id,
                    error = %err,
                    "failed to edit status message, posted a new one instead"
                );
            }
            Ok(Some(message_id))
        }
        Err(err) => {
            if let Some(edit_err) = edit_error {
                Err(format!(
                    "status message update failed (edit failed: {edit_err}; send failed: {err})"
                ))
            } else {
                Err(err)
            }
        }
    }
}

impl std::error::Error for RuntimeError {}

pub async fn run_bot(
    config: &AppConfig,
    mut bot_token_revision: watch::Receiver<u64>,
    summary_job_wakeups: SummaryJobWakeups,
    meeting_permission_cache: Option<PermissionCache>,
    meeting_guild_cache: Option<GuildCache>,
    // Shared with the web layer so its deletes cancel our pending uploads;
    // `Some` iff `CHUNK_STORAGE_BACKEND=s3`.
    recording_objects: Option<crate::infrastructure::storage_s3::RecordingObjectStore>,
    retention_cleanup_gate: RetentionCleanupGate,
) -> Result<BotRunExit, RuntimeError> {
    let guild_id = config
        .discord_guild_id
        .parse::<u64>()
        .map(GuildId::new)
        .map_err(|err| RuntimeError::InvalidGuildId(err.to_string()))?;

    let base_executor =
        PgSqlExecutor::connect_with_ssl_mode(&config.database_url, &config.database_ssl_mode)
            .map_err(RuntimeError::DatabaseConnect)?;
    let mut migration_store = SqlMeetingStore::new(base_executor);
    migration_store
        .apply_pending_migrations()
        .map_err(RuntimeError::DatabaseMigration)?;
    let mut base_executor = migration_store.executor;
    recover_interrupted_live_transcription_jobs(&mut base_executor)
        .map_err(RuntimeError::DatabaseMigration)?;

    // `recording_objects` is shared with the web layer by the caller so a
    // delete issued through either path cancels this queue's pending uploads.

    let recording_writer = BoundedRecordingWriter::new(
        DEFAULT_RECORDING_WRITER_TASK_LIMIT,
        DEFAULT_RECORDING_WRITER_BYTE_LIMIT,
    );
    let (live_transcription_dispatcher, live_transcription_receiver) =
        LiveTranscriptionDispatcher::channel(DEFAULT_LIVE_TRANSCRIPTION_QUEUE_LIMIT);

    let handler = ScaffoldHandler {
        guild_id,
        service: Arc::new(Mutex::new(BotCommandService::new(SqlMeetingStore::new(
            base_executor,
        )))),
        queue: Arc::new(Mutex::new(SqlJobQueue::new(
            PgSqlExecutor::connect_with_ssl_mode(&config.database_url, &config.database_ssl_mode)
                .map_err(RuntimeError::DatabaseConnect)?,
        ))),
        ssrc_tracker: Arc::new(Mutex::new(SsrcTracker::new())),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        recording_writer,
        live_transcription_dispatcher,
        recording_startups: Arc::new(Mutex::new(HashMap::new())),
        recording_start_cleanup_retries: Arc::new(StdMutex::new(HashSet::new())),
        live_transcription_bases: Arc::new(Mutex::new(HashMap::new())),
        live_transcription_titles: Arc::new(Mutex::new(HashMap::new())),
        auto_stop_states: Arc::new(Mutex::new(HashMap::new())),
        command_gate: Arc::new(RwLock::new(())),
        voice_event_gate: Arc::new(RwLock::new(())),
        ssrc_tracker_reset_gate: Arc::new(Mutex::new(())),
        background_spawn_gate: Arc::new(StdMutex::new(())),
        retention_cleanup_loop_started: Arc::new(AtomicBool::new(false)),
        schedule_loop_started: Arc::new(AtomicBool::new(false)),
        retention_cleanup_gate,
        summary_job_processing_enabled: summary_job_processing_enabled_for_role(config.app_role),
        shutting_down: Arc::new(AtomicBool::new(false)),
        shutdown_token: CancellationToken::new(),
        task_tracker: TaskTracker::new(),
        chunk_storage_dir: config.chunk_storage_dir.clone(),
        recording_objects,
        auto_stop_grace_seconds: config.auto_stop_grace_seconds,
        whisper_endpoint: config.whisper_endpoint.clone(),
        summary_harness: config.summary_harness,
        summary_model: config.summary_model.clone(),
        summary_provider: config.summary_provider,
        summary_api_key: config.summary_api_key.clone(),
        summary_auth_file: config.summary_auth_file.clone(),
        discord_bot_token: config.discord_token.clone(),
        discord_guild_id: config.discord_guild_id.clone(),
        whisper_language: config.whisper_language.clone(),
        whisper_beam_size: config.whisper_beam_size,
        whisper_suppress_non_speech: config.whisper_suppress_non_speech,
        whisper_prompt: config.whisper_prompt.clone(),
        whisper_vad: config.whisper_vad,
        whisper_temperature: config.whisper_temperature,
        whisper_resample_to_16k: config.whisper_resample_to_16k,
        summary_max_retries: config.summary_max_retries,
        summary_enabled: config.summary_enabled,
        retention_policy: config.retention_policy,
        integration_retry_policy: RetryPolicy {
            max_attempts: config.integration_retry_max_attempts,
            initial_delay: std::time::Duration::from_millis(
                config.integration_retry_initial_delay_ms,
            ),
            backoff_multiplier: config.integration_retry_backoff_multiplier,
            max_delay: std::time::Duration::from_millis(config.integration_retry_max_delay_ms),
        },
        public_base_url: config.public_base_url.clone(),
        bot_admin_user_ids: config
            .discord_bot_admin_user_ids
            .iter()
            .cloned()
            .collect::<HashSet<_>>(),
        meeting_permission_cache,
        meeting_guild_cache,
    };

    let intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_VOICE_STATES
        | GatewayIntents::GUILD_MODERATION
        | GatewayIntents::GUILD_MEMBERS
        | GatewayIntents::MESSAGE_CONTENT;
    // `RECORDING_CODEC=opus` stores the received Opus packets as-is, so the
    // driver only decrypts them instead of also decoding to PCM.
    let decode_mode = if crate::infrastructure::storage_fs::recording_codec_is_opus() {
        DecodeMode::Decrypt
    } else {
        DecodeMode::Decode(DecodeConfig::default())
    };
    let songbird_config = SongbirdConfig::default().decode_mode(decode_mode);
    let voice_manager = songbird::Songbird::serenity_from_config(songbird_config);
    // Bot-originated messages must never ping: voice channel names and other
    // user-controlled text can contain @everyone/@here/user/role mention
    // syntax that a channel manager could weaponize into bot-sent pings.
    let http = serenity::http::HttpBuilder::new(&config.discord_token)
        .default_allowed_mentions(
            serenity::all::CreateAllowedMentions::new()
                .all_roles(false)
                .all_users(false)
                .everyone(false),
        )
        .build();
    let mut client = serenity::all::ClientBuilder::new_with_http(http, intents)
        .event_handler(handler.clone())
        .register_songbird_with(Arc::clone(&voice_manager))
        .await
        .map_err(|err| RuntimeError::ClientInit(err.to_string()))?;
    handler.start_live_transcription_dispatcher(live_transcription_receiver);
    let shard_manager = Arc::clone(&client.shard_manager);
    if handler.summary_job_processing_enabled {
        handler.spawn_summary_job_wakeup_listener(Arc::clone(&client.http), summary_job_wakeups);
    }

    tokio::select! {
        result = client.start() => {
            handler.shutdown(Arc::clone(&voice_manager), SHUTDOWN_GRACE_TIMEOUT).await;
            result
                .map(|_| BotRunExit::Shutdown)
                .map_err(|err| RuntimeError::ClientRun(err.to_string()))
        }
        () = shutdown_signal() => {
            info!("shutdown signal received");
            handler.shutting_down.store(true, Ordering::Release);
            shard_manager.shutdown_all().await;
            handler.shutdown(voice_manager, SHUTDOWN_GRACE_TIMEOUT).await;
            Ok(BotRunExit::Shutdown)
        }
        () = wait_for_bot_token_revision_change(&mut bot_token_revision) => {
            info!("guild bot token changed; restarting Discord gateway client");
            handler.shutting_down.store(true, Ordering::Release);
            shard_manager.shutdown_all().await;
            handler.shutdown(voice_manager, SHUTDOWN_GRACE_TIMEOUT).await;
            Ok(BotRunExit::TokenChanged)
        }
    }
}

async fn wait_for_bot_token_revision_change(revision: &mut watch::Receiver<u64>) {
    if revision.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn load_runtime_summary_context<E: SqlExecutor>(
    store: &mut SqlMeetingStore<E>,
    meeting_id: &str,
    guild_id: &str,
    effective_settings: &EffectiveMeetingSettings,
    speakers: &[SpeakerProfile],
) -> Result<
    crate::application::summary::SummaryContextInput,
    crate::application::summary::SummaryError,
> {
    // See load_summary_context in worker.rs: meeting summaries are visible to
    // viewers of the recorded voice channel, while these context records are
    // admin-tier data. Only records anchored to a meeting recorded in the
    // same voice channel may be materialized; unanchored guild-global records
    // are excluded. Domain knowledge has no meeting anchor and is only
    // materialized when an admin approved it for viewer-visible summaries
    // (`allow_summary_context`).
    let tenant = store.resolve_tenant_by_guild(guild_id).map_err(|err| {
        crate::application::summary::SummaryError::SummaryEngine(format!(
            "failed to resolve active tenant for meeting {meeting_id}: {err}"
        ))
    })?;
    if let Err(err) = crate::application::worker::upsert_vc_participant_alias_candidates_for_guild(
        store, meeting_id, guild_id, speakers,
    ) {
        warn!(
            meeting_id = %meeting_id,
            guild_id = %guild_id,
            error = %err,
            "failed to upsert VC participant alias candidates"
        );
    }
    let (domain_knowledge, ai_memory, user_feedback, person_aliases) = if let Some(tenant) =
        tenant.as_ref()
    {
        // The eligible-anchor set is resolved first so the candidate lists
        // can pre-filter by anchor in SQL; see load_summary_context in
        // worker.rs.
        let domain_knowledge = store
            .list_domain_knowledge_for_summary_context(
                guild_id,
                Some(crate::application::worker::SUMMARY_CONTEXT_LIST_LIMIT),
            )
            .map_err(|err| {
                crate::application::summary::SummaryError::SummaryEngine(format!(
                    "failed to load domain knowledge for meeting {meeting_id}: {err}"
                ))
            })?;
        let allowed_meetings = crate::application::worker::summary_context_allowed_meeting_ids(
            store, meeting_id, guild_id,
        )
        .map_err(|err| {
            crate::application::summary::SummaryError::SummaryEngine(format!(
                "failed to resolve summary context scope for meeting {meeting_id}: {err}"
            ))
        })?;
        let anchor_csv = crate::application::worker::summary_context_anchor_csv(&allowed_meetings);
        let ai_memory = store
            .list_ai_memory_notes(
                &tenant.tenant_id,
                guild_id,
                false,
                None,
                Some(&anchor_csv),
                Some(crate::application::worker::SUMMARY_CONTEXT_LIST_LIMIT),
            )
            .map_err(|err| {
                crate::application::summary::SummaryError::SummaryEngine(format!(
                    "failed to load AI memory for meeting {meeting_id}: {err}"
                ))
            })?;
        let user_feedback = store
            .list_transcript_feedback(
                &tenant.tenant_id,
                guild_id,
                Some(TranscriptFeedbackStatus::Accepted),
                None,
                Some(&anchor_csv),
                Some(crate::application::worker::SUMMARY_CONTEXT_LIST_LIMIT),
            )
            .map_err(|err| {
                crate::application::summary::SummaryError::SummaryEngine(format!(
                    "failed to load accepted user feedback for meeting {meeting_id}: {err}"
                ))
            })?;
        let person_aliases = store
            .list_person_aliases(
                &tenant.tenant_id,
                guild_id,
                false,
                Some(PersonAliasReviewStatus::Accepted),
                Some(&anchor_csv),
                Some(crate::application::worker::SUMMARY_CONTEXT_LIST_LIMIT),
            )
            .map_err(|err| {
                crate::application::summary::SummaryError::SummaryEngine(format!(
                    "failed to load person aliases for meeting {meeting_id}: {err}"
                ))
            })?;
        (
            domain_knowledge,
            ai_memory
                .into_iter()
                .filter(|note| {
                    note.source_meeting_id
                        .as_deref()
                        .is_some_and(|id| allowed_meetings.contains(id))
                })
                .collect(),
            user_feedback
                .into_iter()
                .filter(|feedback| {
                    feedback
                        .meeting_id
                        .as_deref()
                        .is_some_and(|id| allowed_meetings.contains(id))
                })
                .collect(),
            person_aliases
                .into_iter()
                .filter(|alias| {
                    alias
                        .source_meeting_id
                        .as_deref()
                        .is_some_and(|id| allowed_meetings.contains(id))
                })
                .collect(),
        )
    } else {
        (Vec::new(), Vec::new(), Vec::new(), Vec::new())
    };

    let summary_template = crate::application::worker::load_effective_summary_template(
        store,
        guild_id,
        Some(effective_settings),
    )
    .map_err(|err| {
        crate::application::summary::SummaryError::SummaryEngine(format!(
            "failed to load summary template for meeting {meeting_id}: {err}"
        ))
    })?;

    Ok(crate::application::summary::SummaryContextInput {
        speakers: Vec::new(),
        domain_knowledge,
        ai_memory,
        user_feedback,
        person_aliases,
        summary_template,
        effective_summary_template_id: effective_settings.summary_template_id.clone(),
        effective_domain_knowledge_version_id: effective_settings
            .domain_knowledge_version_id
            .clone(),
    })
}

struct LiveTranscriptionJob {
    chunk: PersistedChunk,
    base_start_ms: u64,
    meeting_title: Option<String>,
}

fn live_transcription_status_allows(status: MeetingStatus, summary_enabled: bool) -> bool {
    matches!(status, MeetingStatus::Recording | MeetingStatus::Stopping)
        || (status == MeetingStatus::Posted && !summary_enabled)
}

#[derive(Clone)]
struct ScaffoldHandler {
    guild_id: GuildId,
    service: Arc<Mutex<BotCommandService<SqlMeetingStore<PgSqlExecutor>>>>,
    queue: Arc<Mutex<SqlJobQueue<PgSqlExecutor>>>,
    ssrc_tracker: Arc<Mutex<SsrcTracker>>,
    sessions: Arc<Mutex<HashMap<String, RecordingSession<MeetingChunkStorage>>>>,
    recording_writer: BoundedRecordingWriter<MeetingChunkStorage>,
    live_transcription_dispatcher: LiveTranscriptionDispatcher<()>,
    recording_startups: Arc<Mutex<HashMap<String, String>>>,
    recording_start_cleanup_retries: Arc<StdMutex<HashSet<String>>>,
    live_transcription_bases: Arc<Mutex<HashMap<String, u64>>>,
    live_transcription_titles: Arc<Mutex<HashMap<String, Option<String>>>>,
    auto_stop_states: Arc<Mutex<HashMap<String, AutoStopState>>>,
    command_gate: Arc<RwLock<()>>,
    voice_event_gate: Arc<RwLock<()>>,
    ssrc_tracker_reset_gate: Arc<Mutex<()>>,
    background_spawn_gate: Arc<StdMutex<()>>,
    retention_cleanup_loop_started: Arc<AtomicBool>,
    schedule_loop_started: Arc<AtomicBool>,
    retention_cleanup_gate: RetentionCleanupGate,
    summary_job_processing_enabled: bool,
    shutting_down: Arc<AtomicBool>,
    shutdown_token: CancellationToken,
    task_tracker: TaskTracker,
    chunk_storage_dir: String,
    /// Present iff `CHUNK_STORAGE_BACKEND=s3`: shared handle that mirrors
    /// local workspace paths into object keys for uploads/presigning/deletes.
    recording_objects: Option<crate::infrastructure::storage_s3::RecordingObjectStore>,
    auto_stop_grace_seconds: u64,
    whisper_endpoint: String,
    summary_harness: SummaryHarness,
    summary_model: String,
    summary_provider: Option<SummaryProvider>,
    summary_api_key: Option<String>,
    summary_auth_file: Option<String>,
    discord_bot_token: String,
    discord_guild_id: String,
    whisper_language: Option<String>,
    whisper_beam_size: u32,
    whisper_suppress_non_speech: bool,
    whisper_prompt: Option<String>,
    whisper_vad: bool,
    whisper_temperature: f32,
    whisper_resample_to_16k: bool,
    summary_max_retries: u32,
    summary_enabled: bool,
    retention_policy: crate::domain::retention::RetentionPolicy,
    integration_retry_policy: RetryPolicy,
    public_base_url: Option<String>,
    bot_admin_user_ids: HashSet<String>,
    /// Shared with the in-process web server so gateway events that change
    /// channel permissions can drop stale cached positive allows
    /// immediately. `None` when run outside the web+bot process.
    meeting_permission_cache: Option<PermissionCache>,
    /// Same sharing for cached guild info (roles, channels, owner) that feeds
    /// permission evaluation; invalidated when gateway events change guild data.
    meeting_guild_cache: Option<GuildCache>,
}

fn summary_job_processing_enabled_for_role(role: AppRole) -> bool {
    role == AppRole::All
}

impl ScaffoldHandler {
    async fn run_meeting_schedule_loop(&self, ctx: Context) {
        loop {
            if self.shutdown_token.is_cancelled() {
                break;
            }
            if let Err(err) = self.evaluate_meeting_schedules(&ctx).await {
                warn!(error = %err, "meeting schedule evaluation failed");
            }
            tokio::select! {
                _ = sleep(Duration::from_secs(10)) => {},
                _ = self.shutdown_token.cancelled() => break,
            }
        }
    }

    async fn evaluate_meeting_schedules(&self, ctx: &Context) -> Result<(), String> {
        let guild_key = self.guild_id.get().to_string();
        let rows = {
            let mut service = self.service.lock().await;
            service.store.executor.execute(
                "UPDATE meeting_schedules SET next_start_at = next_start_at + ((floor(extract(epoch FROM (NOW() - (next_start_at + make_interval(secs => duration_seconds)))) / 604800)::integer + 1) * INTERVAL '7 days'), updated_at=NOW() WHERE guild_id=$1 AND active=TRUE AND next_start_at + make_interval(secs => duration_seconds) <= NOW()",
                std::slice::from_ref(&guild_key),
            )?;
            service.store.executor.query_rows(
                "SELECT id,guild_id,voice_channel_id,report_channel_id,created_by_user_id,to_char(next_start_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),duration_seconds FROM meeting_schedules WHERE guild_id=$1 AND active=TRUE AND next_start_at <= NOW() AND next_start_at + make_interval(secs => duration_seconds) > NOW() ORDER BY next_start_at LIMIT 10",
                std::slice::from_ref(&guild_key),
            )?
        };
        for row in rows {
            let value = |index: usize, name: &str| -> Result<String, String> {
                row.get(index)
                    .and_then(Clone::clone)
                    .ok_or_else(|| format!("meeting schedule row missing {name}"))
            };
            let schedule_id = value(0, "id")?;
            let row_guild_id = value(1, "guild_id")?;
            let voice_channel_id = value(2, "voice_channel_id")?
                .parse::<u64>()
                .map_err(|err| format!("invalid scheduled voice channel id: {err}"))?;
            let report_channel_id = value(3, "report_channel_id")?
                .parse::<u64>()
                .map_err(|err| format!("invalid scheduled report channel id: {err}"))?;
            let creator_id = value(4, "created_by_user_id")?
                .parse::<u64>()
                .map_err(|err| format!("invalid schedule creator id: {err}"))?;
            let start_at = DateTime::parse_from_rfc3339(&value(5, "next_start_at")?)
                .map_err(|err| format!("invalid schedule timestamp: {err}"))?
                .with_timezone(&Utc);
            let duration = value(6, "duration_seconds")?
                .parse::<i64>()
                .map_err(|err| format!("invalid schedule duration: {err}"))?;
            if row_guild_id != guild_key {
                continue;
            }
            if !scheduled_recording_channels_valid(
                ctx,
                self.guild_id,
                creator_id,
                voice_channel_id,
                report_channel_id,
            ) {
                warn!(
                    schedule_id,
                    "scheduled recording channels or permissions are no longer valid"
                );
                continue;
            }
            if count_non_bot_members_in_target_voice(ctx, self.guild_id, voice_channel_id)
                .unwrap_or(0)
                < 2
            {
                continue;
            }
            let should_skip = {
                let mut service = self.service.lock().await;
                service
                    .store
                    .find_active_meeting_by_guild(&guild_key)
                    .map_err(|err| err.to_string())?
                    .is_some()
            };
            if should_skip {
                continue;
            }
            let advanced = {
                let mut service = self.service.lock().await;
                service.store.executor.execute(
                    "UPDATE meeting_schedules SET next_start_at=next_start_at + INTERVAL '7 days', updated_at=NOW() WHERE id=$1 AND guild_id=$2 AND active=TRUE AND next_start_at=$3::timestamptz",
                    &[schedule_id.clone(), guild_key.clone(), start_at.to_rfc3339()],
                )?
            };
            if advanced == 0 {
                continue;
            }
            let meeting_id = format!("scheduled-{}", Uuid::new_v4());
            match self
                .start_recording_in_channel(
                    ctx,
                    self.guild_id,
                    creator_id,
                    report_channel_id,
                    meeting_id.clone(),
                    voice_channel_id,
                    UserRole::GuildAdmin,
                    None,
                )
                .await
            {
                Ok(_) => {
                    let handler = self.clone();
                    let ctx = ctx.clone();
                    let end_at = start_at + chrono::Duration::seconds(duration);
                    self.spawn_background(async move {
                        let remaining = (end_at - Utc::now()).to_std().unwrap_or_default();
                        tokio::select! {
                            _ = sleep(remaining) => {
                                if let Err(err) = handler.stop_recording_for_user(&ctx, handler.guild_id, creator_id.to_string(), UserRole::StartedMeeting, None, Some(meeting_id.clone()), StopReason::ScheduledEnd, "scheduled window end").await {
                                    warn!(meeting_id, error = %err, "scheduled recording end could not stop meeting");
                                }
                            }
                            _ = handler.shutdown_token.cancelled() => {}
                        }
                    });
                }
                Err(err) => {
                    // Keep this occurrence due so the next scheduler tick can retry it.
                    // The compare-and-set prevents overwriting a concurrent edit or cancellation.
                    let advanced_start_at = start_at + chrono::Duration::days(7);
                    let restored = {
                        let mut service = self.service.lock().await;
                        service.store.executor.execute(
                            "UPDATE meeting_schedules SET next_start_at=$3::timestamptz, updated_at=NOW() WHERE id=$1 AND guild_id=$2 AND active=TRUE AND next_start_at=$4::timestamptz",
                            &[
                                schedule_id.clone(),
                                guild_key.clone(),
                                start_at.to_rfc3339(),
                                advanced_start_at.to_rfc3339(),
                            ],
                        )
                    };
                    match restored {
                        Ok(1) => {
                            warn!(schedule_id, error = %err, "scheduled recording start failed; occurrence will be retried")
                        }
                        Ok(_) => {
                            warn!(schedule_id, error = %err, "scheduled recording start failed; schedule changed before retry could be restored")
                        }
                        Err(restore_err) => {
                            warn!(schedule_id, error = %err, restore_error = %restore_err, "scheduled recording start failed and retry could not be restored")
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn whisper_client(
        &self,
        settings: &EffectiveMeetingSettings,
    ) -> Result<S3StreamingWhisperClient, crate::application::asr::AsrError> {
        S3StreamingWhisperClient::new(
            CommandWhisperClient {
                endpoint: self.whisper_endpoint.clone(),
                curl_bin: "curl".to_owned(),
                retry_policy: self.integration_retry_policy,
                beam_size: settings.whisper_beam_size,
                suppress_non_speech: settings.whisper_suppress_non_speech,
                prompt: settings.whisper_prompt.clone(),
                vad: settings.whisper_vad,
                temperature: settings.whisper_temperature,
                command_timeout: DEFAULT_COMMAND_TIMEOUT,
            },
            self.recording_objects.clone(),
        )
    }

    fn meeting_settings_defaults(&self) -> MeetingSettingsDefaults {
        MeetingSettingsDefaults {
            whisper_language: self.whisper_language.clone(),
            whisper_vad: self.whisper_vad,
            whisper_beam_size: self.whisper_beam_size,
            whisper_suppress_non_speech: self.whisper_suppress_non_speech,
            whisper_prompt: self.whisper_prompt.clone(),
            whisper_temperature: self.whisper_temperature,
            whisper_resample_to_16k: self.whisper_resample_to_16k,
            auto_stop_grace_seconds: self.auto_stop_grace_seconds,
            retention_raw_audio_ttl_days: self.retention_policy.raw_audio_ttl_days.get(),
            retention_transcript_ttl_days: self.retention_policy.transcript_ttl_days.get(),
            retention_summary_ttl_days: self
                .retention_policy
                .summary_ttl_days
                .map(std::num::NonZeroU32::get),
            summary_enabled: self.summary_enabled,
        }
    }

    async fn effective_settings_for_meeting(
        &self,
        meeting_id: &str,
    ) -> Result<EffectiveMeetingSettings, String> {
        let mut service = self.service.lock().await;
        service
            .store
            .get_effective_meeting_settings(meeting_id)
            .map_err(|err| err.to_string())
            .map(|settings| {
                settings.unwrap_or_else(|| {
                    EffectiveMeetingSettings::from_defaults(&self.meeting_settings_defaults())
                })
            })
    }

    async fn auto_stop_grace_for_meeting(&self, meeting_id: Option<&str>) -> Duration {
        let seconds = match meeting_id {
            Some(meeting_id) => self
                .effective_settings_for_meeting(meeting_id)
                .await
                .map(|settings| settings.auto_stop_grace_seconds)
                .unwrap_or(self.auto_stop_grace_seconds),
            None => self.auto_stop_grace_seconds,
        };
        Duration::from_secs(seconds)
    }

    fn spawn_background<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let _spawn_guard = self
            .background_spawn_gate
            .lock()
            .expect("background spawn gate poisoned");
        if self.shutting_down.load(Ordering::Acquire) {
            debug!("spawn_background: shutdown in progress, dropping background task");
            return;
        }
        self.task_tracker.spawn(future);
    }

    fn spawn_summary_retry_after(
        &self,
        http: Arc<Http>,
        meeting_id: String,
        retry_after: Duration,
    ) {
        if !self.summary_job_processing_enabled {
            return;
        }
        let handler = self.clone();
        let shutdown_token = handler.shutdown_token.clone();
        self.spawn_background(async move {
            tokio::select! {
                _ = sleep(retry_after) => {
                    if let Err(err) =
                        run_summary_background(&handler, Arc::clone(&http), &meeting_id).await
                    {
                        warn!(
                            meeting_id = %meeting_id,
                            error = %err,
                            "summary retry background task failed"
                        );
                    }
                }
                _ = shutdown_token.cancelled() => {
                    debug!(
                        meeting_id = %meeting_id,
                        "summary retry background task deferred by shutdown"
                    );
                }
            }
        });
    }

    fn spawn_summary_retry_at(
        &self,
        http: Arc<Http>,
        meeting_id: String,
        next_run_at: DateTime<Utc>,
    ) {
        self.spawn_summary_retry_after(http, meeting_id, duration_until_utc(next_run_at));
    }

    fn spawn_summary_job_wakeup_listener(
        &self,
        http: Arc<Http>,
        summary_job_wakeups: SummaryJobWakeups,
    ) {
        let handler = self.clone();
        let shutdown_token = handler.shutdown_token.clone();
        self.spawn_background(async move {
            let mut durable_poll = tokio::time::interval(Duration::from_secs(30));
            durable_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            durable_poll.tick().await;
            loop {
                tokio::select! {
                    meeting_id = summary_job_wakeups.next(&shutdown_token) => {
                        let Some(meeting_id) = meeting_id else {
                            break;
                        };
                        handler.spawn_summary_retry_after(Arc::clone(&http), meeting_id, Duration::ZERO);
                    }
                    _ = durable_poll.tick() => {
                        handler.wake_ready_summary_jobs(Arc::clone(&http)).await;
                    }
                    _ = shutdown_token.cancelled() => break,
                }
            }
        });
    }

    async fn wake_ready_summary_jobs(&self, http: Arc<Http>) {
        let meeting_ids = {
            let mut queue = self.queue.lock().await;
            match queue.ready_summary_meeting_ids() {
                Ok(meeting_ids) => meeting_ids,
                Err(err) => {
                    warn!(
                        error = %err,
                        "failed to poll ready summary jobs"
                    );
                    return;
                }
            }
        };
        for meeting_id in meeting_ids {
            self.spawn_summary_retry_after(Arc::clone(&http), meeting_id, Duration::ZERO);
        }
    }

    fn spawn_lifecycle_cleanup_retry<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let _spawn_guard = self
            .background_spawn_gate
            .lock()
            .expect("background spawn gate poisoned");
        self.task_tracker.spawn(future);
    }

    async fn live_transcription_base(&self, meeting_id: &str, batch_base_start_ms: u64) -> u64 {
        let mut bases = self.live_transcription_bases.lock().await;
        let entry = bases
            .entry(meeting_id.to_owned())
            .or_insert(batch_base_start_ms);
        if batch_base_start_ms < *entry {
            *entry = batch_base_start_ms;
        }
        *entry
    }

    async fn live_transcription_title(&self, meeting_id: &str) -> Option<String> {
        let titles = self.live_transcription_titles.lock().await;
        titles.get(meeting_id).cloned().flatten()
    }

    async fn claim_next_live_transcription_job(
        &self,
    ) -> Option<(LiveTranscriptionJob, LiveTranscriptionInferencePermit)> {
        let mut permit = LiveTranscriptionInferencePermit::try_acquire()?;
        let result = {
            let mut service = self.service.lock().await;
            if LIVE_TRANSCRIPTION_RECOVERY_NEEDED.swap(false, Ordering::AcqRel)
                && let Err(error) =
                    recover_interrupted_live_transcription_jobs_now(&mut service.store.executor)
            {
                LIVE_TRANSCRIPTION_RECOVERY_NEEDED.store(true, Ordering::Release);
                warn!(error = %error, "failed to recover interrupted live transcription outbox rows");
                return None;
            }
            load_next_live_transcription_job(&mut service.store.executor, &self.chunk_storage_dir)
        };
        match result {
            Ok(Some(job)) => {
                permit.mark_job_claimed();
                Some((job, permit))
            }
            Ok(None) => None,
            Err(error) => {
                warn!(error = %error, "failed to claim durable live transcription outbox item");
                None
            }
        }
    }

    fn start_live_transcription_dispatcher(&self, mut receiver: mpsc::Receiver<()>) {
        let runtime = self.clone();
        self.task_tracker.spawn(async move {
            let mut retry_tick = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    biased;
                    _ = runtime.shutdown_token.cancelled() => {
                        runtime.live_transcription_dispatcher.stop_accepting();
                        receiver.close();
                        break;
                    }
                    _ = retry_tick.tick() => {
                        if let Some((job, mut permit)) = runtime.claim_next_live_transcription_job().await {
                            runtime.process_live_transcription_job(job).await;
                            permit.mark_job_finished();
                        }
                    }
                    wake = receiver.recv() => match wake {
                        Some(()) => {
                            if let Some((job, mut permit)) = runtime.claim_next_live_transcription_job().await {
                                runtime.process_live_transcription_job(job).await;
                                permit.mark_job_finished();
                            }
                        }
                        None => break,
                    }
                }
            }
        });
    }

    async fn enqueue_live_transcription_chunks(
        &self,
        chunks: Vec<PersistedChunk>,
        base_start_ms: u64,
        meeting_title: Option<String>,
    ) {
        for chunk in chunks {
            let job = LiveTranscriptionJob {
                chunk,
                base_start_ms,
                meeting_title: meeting_title.clone(),
            };
            let mut attempt = 0u32;
            let result = loop {
                let result = with_service_lock_blocking(&self.service, |service| {
                    persist_live_transcription_chunk_queued(
                        &mut service.store.executor,
                        &job.chunk,
                        job.base_start_ms,
                    )
                })
                .await;
                attempt += 1;
                if result.is_ok()
                    || attempt >= MAX_LIVE_OUTBOX_PERSIST_ATTEMPTS
                    || self.shutting_down.load(Ordering::Acquire)
                {
                    break result;
                }
                tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
            };
            if let Err(error) = result {
                error!(
                    meeting_id = %job.chunk.meeting_id,
                    speaker_id = %job.chunk.user_id,
                    sequence = job.chunk.sequence,
                    error = %error,
                    "failed to persist live transcription outbox item"
                );
                continue;
            }
            // Saturation only coalesces wakeups; the database outbox remains
            // the source of truth and the worker also polls it after restart.
            let _ = self.live_transcription_dispatcher.try_enqueue(());
        }
    }

    async fn fail_live_transcription_job(&self, job: LiveTranscriptionJob, reason: &str) {
        let result = with_service_lock_blocking(&self.service, |service| {
            mark_live_transcription_chunk_failed(
                &mut service.store.executor,
                &job.chunk,
                job.base_start_ms,
                reason,
            )
        })
        .await;
        match result {
            Ok(()) => warn!(
                meeting_id = %job.chunk.meeting_id,
                speaker_id = %job.chunk.user_id,
                sequence = job.chunk.sequence,
                reason,
                "live transcription deferred; durable audio remains available to final ASR"
            ),
            Err(error) => {
                LIVE_TRANSCRIPTION_RECOVERY_NEEDED.store(true, Ordering::Release);
                error!(
                    meeting_id = %job.chunk.meeting_id,
                    speaker_id = %job.chunk.user_id,
                    sequence = job.chunk.sequence,
                    reason,
                    error = %error,
                    "failed to durably record deferred live transcription"
                );
            }
        }
    }

    async fn retry_live_transcription_job(&self, job: &LiveTranscriptionJob, reason: &str) {
        let result = with_service_lock_blocking(&self.service, |service| {
            requeue_live_transcription_chunk(&mut service.store.executor, &job.chunk, reason)
        })
        .await;
        if let Err(error) = result {
            LIVE_TRANSCRIPTION_RECOVERY_NEEDED.store(true, Ordering::Release);
            error!(
                meeting_id = %job.chunk.meeting_id,
                speaker_id = %job.chunk.user_id,
                sequence = job.chunk.sequence,
                reason,
                error = %error,
                "failed to requeue live transcription outbox item"
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    async fn complete_recording_chunk_write(
        &self,
        guild_key: &str,
        batch_base_start_ms: u64,
        outcome: ChunkWriteOutcome,
    ) {
        match outcome {
            ChunkWriteOutcome::Persisted(chunk) => {
                let base_start_ms = self
                    .live_transcription_base(
                        &chunk.meeting_id,
                        batch_base_start_ms.min(chunk.start_ms),
                    )
                    .await;
                let meeting_title = self.live_transcription_title(&chunk.meeting_id).await;
                self.enqueue_live_transcription_chunks(vec![chunk], base_start_ms, meeting_title)
                    .await;
            }
            ChunkWriteOutcome::Failed { chunk, error } => {
                let meeting_id = chunk.meeting_id().to_owned();
                let result = {
                    let mut sessions = self.sessions.lock().await;
                    sessions
                        .get_mut(guild_key)
                        .filter(|session| session.meeting_id == meeting_id)
                        .map(|session| session.retain_failed_prepared(chunk))
                };
                match result {
                    Some(Ok(loss)) if !loss.is_empty() => warn!(
                        guild_id = %guild_key,
                        meeting_id,
                        dropped_chunks = loss.dropped_chunks,
                        dropped_bytes = loss.dropped_bytes,
                        error = %error,
                        "recording writer retry buffer evicted failed audio"
                    ),
                    Some(Ok(_)) => warn!(
                        guild_id = %guild_key,
                        meeting_id,
                        error = %error,
                        "recording chunk write failed; chunk retained for retry"
                    ),
                    Some(Err(_)) => error!(
                        guild_id = %guild_key,
                        meeting_id,
                        "recording writer returned a chunk for a different meeting"
                    ),
                    None => error!(
                        guild_id = %guild_key,
                        meeting_id,
                        error = %error,
                        "recording chunk failed after its session was removed"
                    ),
                }
            }
        }
    }

    async fn process_live_transcription_job(&self, job: LiveTranscriptionJob) {
        let LiveTranscriptionJob {
            chunk,
            base_start_ms,
            meeting_title,
        } = job;
        let job = LiveTranscriptionJob {
            chunk,
            base_start_ms,
            meeting_title,
        };
        let admission = if self.shutting_down.load(Ordering::Acquire) {
            Err("runtime is shutting down".to_owned())
        } else {
            let mut service = self.service.lock().await;
            (|| {
                let meeting = service
                    .store
                    .get_meeting(&job.chunk.meeting_id)
                    .map_err(|err| err.to_string())?;
                let status = meeting.map(|meeting| meeting.status);
                let summary_enabled = if status == Some(MeetingStatus::Posted) {
                    service
                        .store
                        .get_effective_meeting_settings(&job.chunk.meeting_id)
                        .map_err(|err| err.to_string())?
                        .map(|settings| settings.summary_enabled)
                        .unwrap_or(self.summary_enabled)
                } else {
                    true
                };
                let final_rows_exist = final_transcript_rows_exist(
                    &mut service.store.executor,
                    &job.chunk.meeting_id,
                )?;
                Ok(status.is_some_and(|status| {
                    live_transcription_status_allows(status, summary_enabled)
                }) && !final_rows_exist)
            })()
        };
        let can_start = match admission {
            Ok(allowed) => allowed,
            Err(reason) => {
                warn!(
                    meeting_id = %job.chunk.meeting_id,
                    reason = %reason,
                    "live transcription admission could not be verified; retaining outbox item for retry"
                );
                self.retry_live_transcription_job(&job, &reason).await;
                return;
            }
        };
        if !can_start {
            self.fail_live_transcription_job(
                job,
                "meeting finalization started before queued live transcription",
            )
            .await;
            return;
        }

        let LiveTranscriptionJob {
            chunk,
            base_start_ms,
            meeting_title,
        } = job;

        let effective_settings = self
            .effective_settings_for_meeting(&chunk.meeting_id)
            .await
            .unwrap_or_else(|err| {
                warn!(
                    meeting_id = %chunk.meeting_id,
                    error = %err,
                    "failed to load meeting settings snapshot for live transcription; using runtime defaults"
                );
                EffectiveMeetingSettings::from_defaults(&self.meeting_settings_defaults())
            });
        let live_job = LiveTranscriptionJob {
            chunk: chunk.clone(),
            base_start_ms,
            meeting_title: meeting_title.clone(),
        };
        let whisper = match self.whisper_client(&effective_settings) {
            Ok(whisper) => whisper,
            Err(error) => {
                self.retry_live_transcription_job(&live_job, &error.to_string())
                    .await;
                return;
            }
        };
        let language = effective_settings.whisper_language.clone();
        let prompt = crate::application::summary::build_whisper_context_prompt(
            meeting_title.as_deref(),
            Some(&chunk.user_id),
        );
        // The recording writer only enqueues the initial mirrored S3 upload.
        // Wait for a receipt for this exact chunk before Whisper reads it.
        // Ogg/Opus chunks are decoded to a WAV beside them; the ASR endpoint
        // only receives WAV.
        let asr_path = match tokio::task::block_in_place(|| {
            crate::audio::meeting_audio::asr_wav_path_for_chunk(&chunk.saved.path)
        }) {
            Ok(path) => path,
            Err(reason) => {
                // A chunk that cannot be decoded will not decode on a retry
                // either; defer it to final ASR so it cannot block the queue.
                warn!(meeting_id = %chunk.meeting_id, reason, "failed to prepare live ASR audio; deferring to final transcription");
                self.fail_live_transcription_job(live_job, &reason).await;
                return;
            }
        };
        // Decoded Opus chunks are sent from the local WAV, so no full-size WAV
        // copy is uploaded next to the compressed object.
        let s3_objects = self
            .recording_objects
            .clone()
            .filter(|_| !crate::audio::meeting_audio::is_opus_chunk_path(&chunk.saved.path));
        let request = if let Some(objects) = s3_objects {
            let path = asr_path.clone();
            let speaker_id = chunk.user_id.clone();
            let offset_ms = chunk.start_ms.saturating_sub(base_start_ms);
            let result = tokio::task::block_in_place(|| {
                let receipt = objects
                    .upload_file_with_receipt(&path, "audio/wav")
                    .map_err(|error| format!("failed to enqueue live audio S3 upload: {error}"))?
                    .ok_or_else(|| "live audio is missing from S3 storage".to_owned())?;
                match receipt.wait_timeout(Duration::from_secs(30)) {
                    Some(UploadReceiptStatus::Durable) => {}
                    Some(status) => {
                        return Err(format!(
                            "live audio S3 upload did not become durable: {status:?}"
                        ));
                    }
                    None => return Err("timed out waiting for live audio S3 durability".to_owned()),
                }
                let reference = S3AudioObjectReference::new(
                    receipt.key().to_owned(),
                    Some(speaker_id),
                    Some(offset_ms),
                )
                .map_err(|error| error.to_string())?;
                Ok(AsrRequest::s3_object(reference, language, prompt))
            });
            match result {
                Ok(request) => request,
                Err(reason) => {
                    warn!(meeting_id = %chunk.meeting_id, reason, "live audio is not durable in S3; retrying transcription");
                    self.retry_live_transcription_job(&live_job, &reason).await;
                    return;
                }
            }
        } else {
            AsrRequest::local_file(asr_path, language, prompt)
        };
        let transcription = tokio::task::block_in_place(|| whisper.infer(&request));
        let mut segments = match transcription {
            Ok(output) => {
                let offset_ms = chunk.start_ms.saturating_sub(base_start_ms);
                let mut segments = output
                    .segments
                    .into_iter()
                    .map(|mut segment| {
                        segment.speaker_id = chunk.user_id.clone();
                        segment.start_ms = segment.start_ms.saturating_add(offset_ms);
                        segment.end_ms = segment.end_ms.saturating_add(offset_ms);
                        segment
                    })
                    .collect::<Vec<_>>();
                sort_transcript_segments(&mut segments);
                normalize_segments(&segments, NormalizationConfig::default())
            }
            Err(err) => {
                if self.shutting_down.load(Ordering::Acquire) {
                    self.retry_live_transcription_job(
                        &LiveTranscriptionJob {
                            chunk: chunk.clone(),
                            base_start_ms,
                            meeting_title: meeting_title.clone(),
                        },
                        "runtime shutdown during live inference",
                    )
                    .await;
                    return;
                }
                let error_message = err.to_string();
                let mark_result = with_service_lock_blocking(&self.service, |service| {
                    mark_live_transcription_chunk_failed(
                        &mut service.store.executor,
                        &chunk,
                        base_start_ms,
                        &error_message,
                    )
                })
                .await;
                if let Err(mark_err) = mark_result {
                    LIVE_TRANSCRIPTION_RECOVERY_NEEDED.store(true, Ordering::Release);
                    warn!(
                        meeting_id = %chunk.meeting_id,
                        user_id = %chunk.user_id,
                        sequence = chunk.sequence,
                        error = %mark_err,
                        "failed to mark live transcription chunk failed"
                    );
                }
                warn!(
                    meeting_id = %chunk.meeting_id,
                    user_id = %chunk.user_id,
                    sequence = chunk.sequence,
                    error = %error_message,
                    "live transcription chunk failed; final transcription will retry this audio"
                );
                return;
            }
        };
        segments.retain(|segment| !segment.text.trim().is_empty());

        enum LiveWriteDecision {
            Persist(Result<(), TranscriptPersistError>),
            Rejected,
            Retry(String),
        }
        let write_decision = with_service_lock_blocking(&self.service, |service| {
            // Keep the finalization admission check and live row write in one
            // critical section. Final transcript persistence uses the same
            // service lock, so it cannot interleave between the status check
            // and the live insert.
            let admission = (|| {
                if self.shutting_down.load(Ordering::Acquire) {
                    return Err("runtime shutdown during live inference".to_owned());
                }
                let status = service
                    .store
                    .get_meeting(&chunk.meeting_id)
                    .map_err(|err| err.to_string())?
                    .map(|meeting| meeting.status);
                let summary_enabled = if status == Some(MeetingStatus::Posted) {
                    service
                        .store
                        .get_effective_meeting_settings(&chunk.meeting_id)
                        .map_err(|err| err.to_string())?
                        .map(|settings| settings.summary_enabled)
                        .unwrap_or(self.summary_enabled)
                } else {
                    true
                };
                let final_rows_exist =
                    final_transcript_rows_exist(&mut service.store.executor, &chunk.meeting_id)?;
                Ok(status.is_some_and(|status| {
                    live_transcription_status_allows(status, summary_enabled)
                }) && !final_rows_exist)
            })();
            match admission {
                Err(reason) => LiveWriteDecision::Retry(reason),
                Ok(false) => LiveWriteDecision::Rejected,
                Ok(true) => LiveWriteDecision::Persist(persist_live_transcription_success(
                    &mut service.store.executor,
                    &chunk,
                    &segments,
                )),
            }
        })
        .await;
        match write_decision {
            LiveWriteDecision::Retry(reason) => {
                warn!(
                    meeting_id = %chunk.meeting_id,
                    reason = %reason,
                    "live transcript write gate could not be verified; retaining outbox item for retry"
                );
                self.retry_live_transcription_job(
                    &LiveTranscriptionJob {
                        chunk,
                        base_start_ms,
                        meeting_title,
                    },
                    &reason,
                )
                .await;
            }
            LiveWriteDecision::Rejected => {
                self.fail_live_transcription_job(
                    LiveTranscriptionJob {
                        chunk,
                        base_start_ms,
                        meeting_title,
                    },
                    "live transcription finished after final transcription started",
                )
                .await;
                debug!("discarded late live transcription result");
            }
            LiveWriteDecision::Persist(Err(err)) => {
                let error_message = err.to_string();
                let mark_result = with_service_lock_blocking(&self.service, |service| {
                    mark_live_transcription_chunk_failed(
                        &mut service.store.executor,
                        &chunk,
                        base_start_ms,
                        &error_message,
                    )
                })
                .await;
                if let Err(mark_err) = mark_result {
                    LIVE_TRANSCRIPTION_RECOVERY_NEEDED.store(true, Ordering::Release);
                    warn!(
                        meeting_id = %chunk.meeting_id,
                        user_id = %chunk.user_id,
                        sequence = chunk.sequence,
                        error = %mark_err,
                        "failed to mark live transcription persist failure"
                    );
                }
                warn!(
                    meeting_id = %chunk.meeting_id,
                    user_id = %chunk.user_id,
                    sequence = chunk.sequence,
                    error = %error_message,
                    "failed to persist live transcription chunk"
                );
            }
            LiveWriteDecision::Persist(Ok(())) => {}
        }
    }

    fn reject_if_shutting_down(&self) -> Result<(), String> {
        if self.shutting_down.load(Ordering::Acquire) {
            Err("shutdown in progress; try again after restart".to_owned())
        } else {
            Ok(())
        }
    }

    async fn shutdown(&self, voice_manager: Arc<songbird::Songbird>, grace: Duration) {
        self.shutting_down.store(true, Ordering::Release);
        self.live_transcription_dispatcher.stop_accepting();
        self.shutdown_token.cancel();

        {
            let _command_guard = self.command_gate.write().await;
            let _voice_event_guard = self.voice_event_gate.write().await;
            self.recording_writer.drain().await;
            {
                let _spawn_guard = self
                    .background_spawn_gate
                    .lock()
                    .expect("background spawn gate poisoned");
                self.task_tracker.close();
            }

            match timeout(
                SHUTDOWN_VOICE_LEAVE_TIMEOUT,
                voice_manager.leave(self.guild_id),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(
                        guild_id = %self.guild_id,
                        error = %err,
                        "failed to leave voice channel during shutdown"
                    );
                }
                Err(_) => {
                    warn!(
                        guild_id = %self.guild_id,
                        timeout_secs = SHUTDOWN_VOICE_LEAVE_TIMEOUT.as_secs(),
                        "timed out leaving voice channel during shutdown"
                    );
                }
            }

            {
                let tracker = self.ssrc_tracker.lock().await.clone();
                let mut sessions = self.sessions.lock().await;
                let flushed = flush_sessions_for_shutdown(&mut sessions);
                for session in sessions.values() {
                    session.persist_ssrc_mapping(&tracker);
                }
                info!(
                    sessions = sessions.len(),
                    flushed, "recording sessions drained during shutdown"
                );
            }
            self.recording_writer.shutdown().await;
            {
                let mut states = self.auto_stop_states.lock().await;
                states.clear();
            }
        }

        match timeout(grace, self.task_tracker.wait()).await {
            Ok(()) => info!("background tasks drained during shutdown"),
            Err(_) => warn!(
                timeout_secs = grace.as_secs(),
                "timed out waiting for background tasks during shutdown"
            ),
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => Some(signal),
            Err(err) => {
                warn!(
                    error = %err,
                    "failed to register SIGTERM handler; only CTRL-C will trigger graceful shutdown"
                );
                None
            }
        };
        tokio::select! {
            _ = async {
                match tokio::signal::ctrl_c().await {
                    Ok(()) => {}
                    Err(err) => {
                        warn!(
                            error = %err,
                            "failed to register CTRL-C handler; waiting for other shutdown signals"
                        );
                        std::future::pending::<()>().await;
                    }
                }
            } => {}
            _ = async {
                if let Some(signal) = terminate.as_mut() {
                    signal.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }

    #[cfg(not(unix))]
    {
        if let Err(err) = tokio::signal::ctrl_c().await {
            warn!(
                error = %err,
                "failed to register CTRL-C handler; graceful shutdown signal disabled"
            );
            std::future::pending::<()>().await;
        }
    }
}

#[async_trait]
impl EventHandler for ScaffoldHandler {
    async fn ready(&self, ctx: Context, _data_about_bot: Ready) {
        if let Err(err) = self
            .guild_id
            .set_commands(&ctx.http, create_serenity_commands())
            .await
            .map(|_| ())
        {
            error!(error = %err, "failed to register guild commands");
        }

        if !self.schedule_loop_started.swap(true, Ordering::AcqRel) {
            let handler = self.clone();
            let schedule_ctx = ctx.clone();
            self.spawn_background(async move {
                handler.run_meeting_schedule_loop(schedule_ctx).await;
            });
        }

        if try_start_retention_cleanup_loop(&self.retention_cleanup_loop_started) {
            let retention_handler = self.clone();
            let retention_cleanup_gate = Arc::clone(&self.retention_cleanup_gate);
            let shutdown_token = self.shutdown_token.clone();
            self.spawn_background(async move {
                run_periodic_retention_cleanup(
                    shutdown_token.clone(),
                    RETENTION_CLEANUP_INTERVAL,
                    move || {
                        let retention_handler = retention_handler.clone();
                        let cleanup_gate = Arc::clone(&retention_cleanup_gate);
                        let shutdown_token = shutdown_token.clone();
                        async move {
                            let _guard = tokio::select! {
                                guard = cleanup_gate.lock() => guard,
                                _ = shutdown_token.cancelled() => return Ok(()),
                            };
                            if shutdown_token.is_cancelled() {
                                return Ok(());
                            }
                            retention_handler.run_retention_cleanup().await
                        }
                    },
                )
                .await;
            });
        } else {
            info!(
                "periodic retention cleanup loop already started; skipping duplicate ready event"
            );
        }

        let recovery_handler = self.clone();
        let recovery_ctx = ctx.clone();
        self.spawn_background(async move {
            if let Err(err) = recovery_handler.run_startup_recovery(&recovery_ctx).await {
                error!(error = %err, "startup recovery failed");
            }
        });
    }

    // Drop cached positive permission decisions as soon as the gateway reports
    // a change that can revoke channel visibility, instead of letting a stale
    // allow serve until the cache TTL expires.

    async fn channel_update(&self, _ctx: Context, _old: Option<GuildChannel>, new: GuildChannel) {
        if let Some(cache) = self.meeting_permission_cache.as_ref() {
            invalidate_permission_cache_for_channel(cache, &new.id.to_string()).await;
        }
        if let Some(cache) = self.meeting_guild_cache.as_ref() {
            invalidate_guild_cache(cache).await;
        }
    }

    async fn channel_delete(
        &self,
        _ctx: Context,
        channel: GuildChannel,
        _messages: Option<Vec<Message>>,
    ) {
        if let Some(cache) = self.meeting_permission_cache.as_ref() {
            invalidate_permission_cache_for_channel(cache, &channel.id.to_string()).await;
        }
        if let Some(cache) = self.meeting_guild_cache.as_ref() {
            invalidate_guild_cache(cache).await;
        }
    }

    async fn guild_role_update(
        &self,
        _ctx: Context,
        _old_data_if_available: Option<Role>,
        _new: Role,
    ) {
        // A role permission edit can change visibility on any channel, and the
        // cache key carries no guild/role dimension, so drop every entry.
        if let Some(cache) = self.meeting_permission_cache.as_ref() {
            clear_permission_cache(cache).await;
        }
        if let Some(cache) = self.meeting_guild_cache.as_ref() {
            invalidate_guild_cache(cache).await;
        }
    }

    async fn guild_role_delete(
        &self,
        _ctx: Context,
        _guild_id: GuildId,
        _removed_role_id: RoleId,
        _removed_role_data_if_available: Option<Role>,
    ) {
        if let Some(cache) = self.meeting_permission_cache.as_ref() {
            clear_permission_cache(cache).await;
        }
        if let Some(cache) = self.meeting_guild_cache.as_ref() {
            invalidate_guild_cache(cache).await;
        }
    }

    async fn guild_update(
        &self,
        _ctx: Context,
        _old_data_if_available: Option<Guild>,
        _new_data: PartialGuild,
    ) {
        // Guild ownership changes affect every permission evaluation.
        if let Some(cache) = self.meeting_permission_cache.as_ref() {
            clear_permission_cache(cache).await;
        }
        if let Some(cache) = self.meeting_guild_cache.as_ref() {
            invalidate_guild_cache(cache).await;
        }
    }

    async fn guild_member_removal(
        &self,
        _ctx: Context,
        _guild_id: GuildId,
        user: User,
        _member_data_if_available: Option<Member>,
    ) {
        // Only dispatched when the privileged GUILD_MEMBERS intent is enabled;
        // kept as a no-cost hook so enabling it starts invalidating kicked or
        // departed members' cached allows.
        if let Some(cache) = self.meeting_permission_cache.as_ref() {
            invalidate_permission_cache_for_user(cache, &user.id.to_string()).await;
        }
    }

    async fn guild_member_update(
        &self,
        _ctx: Context,
        _old_if_available: Option<Member>,
        _new: Option<Member>,
        event: GuildMemberUpdateEvent,
    ) {
        // Same GUILD_MEMBERS-intent caveat; covers per-member role assignments.
        if let Some(cache) = self.meeting_permission_cache.as_ref() {
            invalidate_permission_cache_for_user(cache, &event.user.id.to_string()).await;
        }
    }

    async fn guild_ban_addition(&self, _ctx: Context, _guild_id: GuildId, banned_user: User) {
        if let Some(cache) = self.meeting_permission_cache.as_ref() {
            invalidate_permission_cache_for_user(cache, &banned_user.id.to_string()).await;
        }
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        if let Interaction::Command(command) = interaction {
            // Acknowledge immediately to avoid Discord's 3-second timeout
            let guild_error = validate_command_guild(command.guild_id, self.guild_id).err();
            if let Err(err) = command
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Defer(
                        CreateInteractionResponseMessage::new().ephemeral(true),
                    ),
                )
                .await
            {
                error!(error = %err, "failed to defer interaction response");
                return;
            }

            let message = match guild_error {
                Some(err) => format!("error: {err}"),
                None if self.shutting_down.load(Ordering::Acquire) => {
                    "error: shutdown in progress; try again after restart".to_owned()
                }
                None => self.handle_command(&ctx, &command).await,
            };

            let mut delay = Duration::from_millis(200);
            let mut last_err = None;
            for attempt in 1..=3u32 {
                match command
                    .edit_response(&ctx.http, EditInteractionResponse::new().content(&message))
                    .await
                {
                    Ok(_) => {
                        last_err = None;
                        break;
                    }
                    Err(err) => {
                        error!(attempt, error = %err, "failed to edit interaction response");
                        last_err = Some(err);
                        if attempt < 3 {
                            sleep(delay).await;
                            delay *= 2;
                        }
                    }
                }
            }
            if let Some(err) = last_err {
                error!(error = %err, "all retries exhausted for edit interaction response");
            }
        }
    }

    async fn voice_state_update(&self, ctx: Context, _old: Option<VoiceState>, _new: VoiceState) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if _new.guild_id != Some(self.guild_id) {
            return;
        }
        let guild_key = self.guild_id.get().to_string();
        let active_voice_channel = match self.active_meeting_voice_channel_result().await {
            Ok(Some(active_voice_channel)) => active_voice_channel,
            Ok(None) => {
                let lifecycle_permit = self.recording_lifecycle_write_permit().await;
                match self.active_meeting_voice_channel_result().await {
                    Ok(Some(active_voice_channel)) => active_voice_channel,
                    Ok(None) => {
                        let session_meeting_id = {
                            let sessions = self.sessions.lock().await;
                            sessions
                                .get(&guild_key)
                                .map(|session| session.meeting_id.clone())
                        };
                        if let Some(meeting_id) = session_meeting_id {
                            let removed_session = self
                                .remove_local_recording_state_after_terminal_absence(
                                    &guild_key,
                                    &meeting_id,
                                )
                                .await;
                            drop(lifecycle_permit);
                            self.finish_terminal_absence_cleanup(
                                &ctx,
                                self.guild_id,
                                &guild_key,
                                &meeting_id,
                                "voice-state inactive meeting cleanup",
                                removed_session,
                            )
                            .await;
                        } else if let Some(meeting_id) = {
                            let startups = self.recording_startups.lock().await;
                            startups.get(&guild_key).cloned()
                        } {
                            drop(lifecycle_permit);
                            self.cleanup_failed_recording_start(
                                &guild_key,
                                &meeting_id,
                                "active meeting disappeared before recording setup completed",
                            )
                            .await;
                        } else {
                            let mut states = self.auto_stop_states.lock().await;
                            states.remove(&guild_key);
                        }
                        return;
                    }
                    Err(err) => {
                        warn!(
                            guild_id = %self.guild_id,
                            error = %err,
                            "failed to resolve active meeting voice channel"
                        );
                        return;
                    }
                }
            }
            Err(err) => {
                warn!(
                    guild_id = %self.guild_id,
                    error = %err,
                    "failed to resolve active meeting voice channel"
                );
                return;
            }
        };
        let target_voice_channel_id = active_voice_channel.voice_channel_id;
        // A missing voice-state cache is not proof the channel is empty, but
        // skipping evaluation entirely is unsafe too: auto-stop is
        // event-driven, so an empty-channel update lost to a cache miss
        // would leave the recording active with no grace timer ever armed
        // until another voice-state event happens to arrive. Arm the grace
        // timer instead — the fire-time re-check only stops on an observed
        // empty channel, reschedules while the cache stays unavailable, and
        // bounds the outage into a marked failure rather than a stuck
        // recording.
        let cached_non_bot =
            count_non_bot_members_in_target_voice(&ctx, self.guild_id, target_voice_channel_id);
        if cached_non_bot.is_none() {
            warn!(
                guild_id = %self.guild_id,
                target_voice_channel_id,
                "voice state cache unavailable; arming auto-stop grace timer so the fire-time check decides"
            );
        }
        let non_bot = auto_stop_event_member_count(cached_non_bot);
        let active_meeting_id = active_voice_channel.meeting_id;
        let grace = self
            .auto_stop_grace_for_meeting(Some(&active_meeting_id))
            .await;
        let (signal, timer_generation) = {
            let mut states = self.auto_stop_states.lock().await;
            let state = states.entry(guild_key.clone()).or_insert_with(|| {
                AutoStopState::new_for_meeting(grace, Some(active_meeting_id.clone()))
            });
            state.refresh_for_meeting(grace, &active_meeting_id);
            let signal = state.on_non_bot_member_count_changed(non_bot);
            (signal, state.timer_generation())
        };

        if signal == AutoStopSignal::StartTimer {
            // timer_active was already set atomically inside
            // on_non_bot_member_count_changed — no separate reservation needed.
            let handler = self.clone();
            let ctx_for_task = ctx.clone();
            let guild_for_task = guild_key;
            let expected_meeting_id = active_meeting_id;
            let grace_for_task = grace;
            let target_channel_for_task = target_voice_channel_id;
            self.spawn_background(async move {
                // Keep these counters independent: cache misses decide grace
                // rechecks, stop failures protect the DB/job transition.
                let mut grace_cache_misses = 0u32;
                let mut lookup_failures = 0u32;
                let mut stop_failures = 0u32;
                let mut terminal_cleanup_failures = 0u32;
                let stop_result = loop {
                    tokio::select! {
                        _ = sleep(grace_for_task) => {}
                        _ = handler.shutdown_token.cancelled() => {
                            return;
                        }
                    }
                    let lifecycle_permit = handler.recording_lifecycle_write_permit().await;
                    if handler.shutting_down.load(Ordering::Acquire) {
                        return;
                    }
                    let expected_meeting_id_ref = expected_meeting_id.as_str();
                    // Verify the same meeting is still active (not a new recording)
                    let current_meeting_id = match handler.active_meeting_id_result().await {
                        Ok(current_meeting_id) => current_meeting_id,
                        Err(err) => {
                            let lookup_error = err.to_string();
                            let terminal_error = recording_lookup_terminal_error(
                                &mut lookup_failures,
                                "auto-stop grace",
                                &lookup_error,
                            );
                            warn!(
                                guild_id = %guild_for_task,
                                meeting_id = expected_meeting_id_ref,
                                error = %err,
                                attempts = lookup_failures,
                                "failed to verify active meeting during auto-stop grace; rescheduling"
                            );
                            if let Some(terminal_error) = terminal_error {
                                warn!(
                                    guild_id = %guild_for_task,
                                    meeting_id = expected_meeting_id_ref,
                                    attempts = lookup_failures,
                                    "auto-stop active-meeting lookup retry limit reached; marking recording failed"
                                );
                                match handler
                                    .fail_recording_after_lookup_exhaustion(
                                        &lifecycle_permit,
                                        &ctx_for_task,
                                        ctx_for_task.http.as_ref(),
                                        &RecordingLookupFailureRequest {
                                            guild_id: handler.guild_id,
                                            guild_key: &guild_for_task,
                                            expected_meeting_id: expected_meeting_id_ref,
                                            terminal_error: &terminal_error,
                                            context: "auto-stop active-meeting lookup",
                                        },
                                    )
                                    .await
                                {
                                    Ok(()) => return,
                                    Err(mark_err) => {
                                        warn!(
                                            guild_id = %guild_for_task,
                                            meeting_id = expected_meeting_id_ref,
                                            error = %mark_err,
                                            "failed to mark recording failed after auto-stop lookup exhaustion; rescheduling"
                                        );
                                        if let TerminalCleanupRetryDecision::Cleared {
                                            removed_session,
                                        } = handler
                                            .handle_terminal_cleanup_retry_failure(
                                                TerminalCleanupRetryFailureRequest {
                                                    guild_key: &guild_for_task,
                                                    expected_meeting_id: expected_meeting_id_ref,
                                                    phase: "auto-stop active-meeting lookup",
                                                    err: &mark_err,
                                                },
                                                &mut terminal_cleanup_failures,
                                            )
                                            .await
                                        {
                                            drop(lifecycle_permit);
                                            handler
                                                .finish_terminal_absence_cleanup(
                                                    &ctx_for_task,
                                                    handler.guild_id,
                                                    &guild_for_task,
                                                    expected_meeting_id_ref,
                                                    "auto-stop active-meeting lookup",
                                                    *removed_session,
                                            )
                                            .await;
                                            return;
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                    };
                    reset_recording_lookup_failures(&mut lookup_failures);
                    if current_meeting_id.as_deref() != Some(expected_meeting_id_ref) {
                        let local = handler.lifecycle_local_state();
                        clear_failed_recording_start_local_state_with_dependencies(
                            &local,
                            &guild_for_task,
                            expected_meeting_id_ref,
                            FailedRecordingStartLocalCleanup::FullRuntimeState,
                            |session: &RecordingSession<MeetingChunkStorage>, tracker| {
                                session.persist_ssrc_mapping(tracker);
                            },
                        )
                        .await;
                        return;
                    }
                    // Re-verify the voice channel state at fire time. A prior cache-miss
                    // in voice_state_update may have skipped cancelling this timer even
                    // after members rejoined, so we must not rely solely on the state
                    // machine's stale empty_since_ms here.
                    let non_bot_at_fire = count_non_bot_members_in_target_voice(
                        &ctx_for_task,
                        handler.guild_id,
                        target_channel_for_task,
                    );
                    match decide_auto_stop_grace_expiry(non_bot_at_fire) {
                        GraceExpiryDecision::Reschedule => {
                            let terminal_error =
                                auto_stop_cache_miss_terminal_error(&mut grace_cache_misses);
                            warn!(
                                guild_id = %handler.guild_id,
                                target_voice_channel_id = target_channel_for_task,
                                cache_misses = grace_cache_misses,
                                "voice state cache unavailable at auto-stop grace expiry; rescheduling stop check"
                            );
                            if let Some(terminal_error) = terminal_error {
                                warn!(
                                    guild_id = %guild_for_task,
                                    meeting_id = expected_meeting_id_ref,
                                    cache_misses = grace_cache_misses,
                                    "auto-stop cache-miss retry limit reached; marking recording failed"
                                );
                                match handler
                                    .fail_recording_after_teardown_exhaustion(
                                        &lifecycle_permit,
                                        &ctx_for_task,
                                        handler.guild_id,
                                        &guild_for_task,
                                        expected_meeting_id_ref,
                                        &terminal_error,
                                    )
                                    .await
                                {
                                    Ok(()) => {
                                        if let Err(status_err) = handler
                                            .update_status_message(
                                                &ctx_for_task.http,
                                                expected_meeting_id_ref,
                                                StatusMessageUpdate::Failed {
                                                    phase: "Voice state cache",
                                                    error: &terminal_error,
                                                },
                                            )
                                            .await
                                        {
                                            warn!(
                                                guild_id = %guild_for_task,
                                                meeting_id = expected_meeting_id_ref,
                                                error = %status_err,
                                                "failed to notify auto-stop cache-miss exhaustion"
                                            );
                                        }
                                        return;
                                    }
                                    Err(mark_err) => {
                                        warn!(
                                            guild_id = %guild_for_task,
                                            meeting_id = expected_meeting_id_ref,
                                            error = %mark_err,
                                            "failed to mark recording failed after auto-stop cache-miss exhaustion; rescheduling"
                                        );
                                        if let TerminalCleanupRetryDecision::Cleared {
                                            removed_session,
                                        } = handler
                                            .handle_terminal_cleanup_retry_failure(
                                                TerminalCleanupRetryFailureRequest {
                                                    guild_key: &guild_for_task,
                                                    expected_meeting_id: expected_meeting_id_ref,
                                                    phase: "auto-stop cache-miss exhaustion",
                                                    err: &mark_err,
                                                },
                                                &mut terminal_cleanup_failures,
                                            )
                                            .await
                                        {
                                            drop(lifecycle_permit);
                                            handler
                                                .finish_terminal_absence_cleanup(
                                                    &ctx_for_task,
                                                    handler.guild_id,
                                                    &guild_for_task,
                                                    expected_meeting_id_ref,
                                                    "auto-stop cache-miss exhaustion",
                                                    *removed_session,
                                                )
                                                .await;
                                            return;
                                        }
                                        continue;
                                    }
                                }
                            }
                            let mut states = handler.auto_stop_states.lock().await;
                            if rearm_auto_stop_state_for_retry(
                                &mut states,
                                &guild_for_task,
                                expected_meeting_id_ref,
                            ) {
                                continue;
                            }
                            return;
                        }
                        GraceExpiryDecision::Cancel => {
                            let Some(non_bot) = non_bot_at_fire else {
                                unreachable!("Cancel decision requires a known non-bot count")
                            };
                            debug!(
                                guild_id = %handler.guild_id,
                                target_voice_channel_id = target_channel_for_task,
                                non_bot,
                                "members rejoined during grace period; cancelling auto-stop"
                            );
                            let mut states = handler.auto_stop_states.lock().await;
                            if let Some(state) = states
                                .get_mut(&guild_for_task)
                                .filter(|state| state.belongs_to_meeting(expected_meeting_id_ref))
                            {
                                let _ = state.on_non_bot_member_count_changed(non_bot);
                            }
                            return;
                        }
                        GraceExpiryDecision::Stop => {
                            // Reset only the cache-miss counter; flush/stop
                            // failure counters keep enforcing their own limits
                            // across rescheduled Stop-path iterations.
                            grace_cache_misses = 0;
                        }
                    }
                    let (trigger, clear_stale_local_state) = {
                        let mut states = handler.auto_stop_states.lock().await;
                        match states.get_mut(&guild_for_task) {
                            Some(state) if state.belongs_to_meeting(expected_meeting_id_ref) => {
                                (state.tick() == AutoStopSignal::Trigger, false)
                            }
                            Some(state) => {
                                warn!(
                                    guild_id = %guild_for_task,
                                    meeting_id = expected_meeting_id_ref,
                                    current_meeting_id = ?state.meeting_id(),
                                    "auto-stop timer state belongs to another meeting; dropping stale timer"
                                );
                                (false, true)
                            }
                            None => {
                                warn!(
                                    guild_id = %guild_for_task,
                                    meeting_id = expected_meeting_id_ref,
                                    "auto-stop timer state missing at grace expiry; continuing teardown"
                                );
                                (true, false)
                            }
                        }
                    };
                    if !trigger {
                        if clear_stale_local_state {
                            let local = handler.lifecycle_local_state();
                            clear_failed_recording_start_local_state_with_dependencies(
                                &local,
                                &guild_for_task,
                                expected_meeting_id_ref,
                                FailedRecordingStartLocalCleanup::FullRuntimeState,
                                |session: &RecordingSession<MeetingChunkStorage>, tracker| {
                                    session.persist_ssrc_mapping(tracker);
                                },
                            )
                            .await;
                        } else {
                            let mut states = handler.auto_stop_states.lock().await;
                            clear_auto_stop_timer_generation_for_meeting(
                                &mut states,
                                &guild_for_task,
                                expected_meeting_id_ref,
                                timer_generation,
                            );
                        }
                        return;
                    }
                    let teardown_request = RecordingStopTeardownRequest {
                        guild_key: &guild_for_task,
                        caller_user_id: "auto-stop",
                        caller_role: UserRole::BotAdmin,
                        expected_meeting_id: expected_meeting_id_ref,
                        reason: StopReason::AutoEmpty,
                        phase: "auto-stop",
                    };
                    match handler
                        .prepare_recording_stop_after_teardown(
                            &lifecycle_permit,
                            &teardown_request,
                        )
                        .await
                    {
                        Ok((result, removed_session)) => {
                            let reset_guard =
                                Arc::clone(&handler.ssrc_tracker_reset_gate).lock_owned().await;
                            drop(lifecycle_permit);
                            if let Err(err) = handler
                                .leave_after_recording_stop(
                                    &ctx_for_task,
                                    &guild_for_task,
                                    expected_meeting_id_ref,
                                    "auto-stop",
                                    result.summary_job_deferred,
                                    removed_session,
                                    reset_guard,
                                )
                                .await
                            {
                                warn!(
                                    guild_id = %guild_for_task,
                                    meeting_id = expected_meeting_id_ref,
                                    error = %err,
                                    "auto-stop tail audio flush incomplete; marked recording failed"
                                );
                                return;
                            }
                            break result;
                        }
                        Err(RecordingTeardownError::Stop(err)) => {
                            if err.is_target_absent() {
                                warn!(
                                    guild_id = %guild_for_task,
                                    meeting_id = expected_meeting_id_ref,
                                    error = %err,
                                    "auto-stop found no active meeting; treating as already handled"
                                );
                                let removed_session = handler
                                    .remove_local_recording_state_after_terminal_absence(
                                        &guild_for_task,
                                        expected_meeting_id_ref,
                                    )
                                    .await;
                                drop(lifecycle_permit);
                                handler
                                    .finish_terminal_absence_cleanup(
                                        &ctx_for_task,
                                        handler.guild_id,
                                        &guild_for_task,
                                        expected_meeting_id_ref,
                                        "auto-stop terminal cleanup retry",
                                        removed_session,
                                    )
                                    .await;
                                return;
                            }
                            let terminal_error =
                                recording_stop_terminal_error(
                                    &mut stop_failures,
                                    "auto-stop",
                                    &err.to_string(),
                                );
                            warn!(
                                guild_id = %guild_for_task,
                                meeting_id = expected_meeting_id_ref,
                                error = %err,
                                attempts = stop_failures,
                                "auto stop failed; rescheduling"
                            );
                            if let Some(terminal_error) = terminal_error {
                                warn!(
                                    guild_id = %guild_for_task,
                                    meeting_id = expected_meeting_id_ref,
                                    attempts = stop_failures,
                                    "auto-stop stop retry limit reached; marking recording failed"
                                );
                                match handler
                                    .fail_recording_after_teardown_exhaustion(
                                        &lifecycle_permit,
                                        &ctx_for_task,
                                        handler.guild_id,
                                        &guild_for_task,
                                        expected_meeting_id_ref,
                                        &terminal_error,
                                    )
                                    .await
                                {
                                    Ok(()) => {
                                        if let Err(status_err) = handler
                                            .update_status_message(
                                                &ctx_for_task.http,
                                                expected_meeting_id_ref,
                                                StatusMessageUpdate::Failed {
                                                    phase: "Recording stop",
                                                    error: &terminal_error,
                                                },
                                            )
                                            .await
                                        {
                                            warn!(
                                                guild_id = %guild_for_task,
                                                meeting_id = expected_meeting_id_ref,
                                                error = %status_err,
                                                "failed to notify auto-stop stop retry exhaustion"
                                            );
                                        }
                                        return;
                                    }
                                    Err(mark_err) => {
                                        warn!(
                                            guild_id = %guild_for_task,
                                            meeting_id = expected_meeting_id_ref,
                                            error = %mark_err,
                                            "failed to mark recording failed after auto-stop stop exhaustion; rescheduling"
                                        );
                                        if let TerminalCleanupRetryDecision::Cleared {
                                            removed_session,
                                        } = handler
                                            .handle_terminal_cleanup_retry_failure(
                                                TerminalCleanupRetryFailureRequest {
                                                    guild_key: &guild_for_task,
                                                    expected_meeting_id: expected_meeting_id_ref,
                                                    phase: "auto-stop stop exhaustion",
                                                    err: &mark_err,
                                                },
                                                &mut terminal_cleanup_failures,
                                            )
                                            .await
                                        {
                                            drop(lifecycle_permit);
                                            handler
                                                .finish_terminal_absence_cleanup(
                                                    &ctx_for_task,
                                                    handler.guild_id,
                                                    &guild_for_task,
                                                    expected_meeting_id_ref,
                                                    "auto-stop stop exhaustion",
                                                    *removed_session,
                                                )
                                                .await;
                                            return;
                                        }
                                        continue;
                                    }
                                }
                            }
                            let mut states = handler.auto_stop_states.lock().await;
                            let Err(terminal_error) =
                                rearm_auto_stop_state_for_retry_or_terminal_error(
                                    &mut states,
                                    &guild_for_task,
                                    expected_meeting_id_ref,
                                    "stop failure",
                                    &err.to_string(),
                                )
                            else {
                                continue;
                            };
                            drop(states);
                            warn!(
                                guild_id = %guild_for_task,
                                meeting_id = expected_meeting_id_ref,
                                error = %err,
                                "auto-stop timer state missing or changed after stop failure; marking recording failed"
                            );
                            match handler
                                .fail_recording_after_teardown_exhaustion(
                                    &lifecycle_permit,
                                    &ctx_for_task,
                                    handler.guild_id,
                                    &guild_for_task,
                                    expected_meeting_id_ref,
                                    &terminal_error,
                                )
                                .await
                            {
                                Ok(()) => {
                                    if let Err(status_err) = handler
                                        .update_status_message(
                                            &ctx_for_task.http,
                                            expected_meeting_id_ref,
                                            StatusMessageUpdate::Failed {
                                                phase: "Recording stop",
                                                error: &terminal_error,
                                            },
                                        )
                                        .await
                                    {
                                        warn!(
                                            guild_id = %guild_for_task,
                                            meeting_id = expected_meeting_id_ref,
                                            error = %status_err,
                                            "failed to notify auto-stop missing timer state after stop failure"
                                        );
                                    }
                                    return;
                                }
                                Err(mark_err) => {
                                    warn!(
                                        guild_id = %guild_for_task,
                                        meeting_id = expected_meeting_id_ref,
                                        error = %mark_err,
                                        "failed to mark recording failed after auto-stop timer state disappeared following stop failure; rescheduling"
                                    );
                                    if let TerminalCleanupRetryDecision::Cleared {
                                        removed_session,
                                    } = handler
                                        .handle_terminal_cleanup_retry_failure(
                                            TerminalCleanupRetryFailureRequest {
                                                guild_key: &guild_for_task,
                                                expected_meeting_id: expected_meeting_id_ref,
                                                phase:
                                                    "auto-stop missing timer state after stop failure",
                                                err: &mark_err,
                                            },
                                            &mut terminal_cleanup_failures,
                                        )
                                        .await
                                    {
                                        drop(lifecycle_permit);
                                        handler
                                            .finish_terminal_absence_cleanup(
                                                &ctx_for_task,
                                                handler.guild_id,
                                                &guild_for_task,
                                                expected_meeting_id_ref,
                                                "auto-stop missing timer state after stop failure",
                                                *removed_session,
                                            )
                                            .await;
                                        return;
                                    }
                                    continue;
                                }
                            }
                        }
                    }
                };
                let summary_job_enqueued = stop_result.summary_job_enqueued;
                let stop_result = stop_result.stop_result;
                if stop_result.outcome == StopOutcome::Owner
                    && let Err(err) = handler
                        .update_status_message(
                            &ctx_for_task.http,
                            &stop_result.meeting_id,
                            StatusMessageUpdate::RecordingStopped,
                        )
                        .await
                {
                    warn!(
                        guild_id = %guild_for_task,
                        meeting_id = %stop_result.meeting_id,
                        error = %err,
                        "failed to update status message after auto stop"
                    );
                }
                info!(
                    guild_id = %guild_for_task,
                    meeting_id = %stop_result.meeting_id,
                    "auto stop triggered due to empty voice channel"
                );
                if summary_job_enqueued
                    && handler.summary_job_processing_enabled
                    && let Err(err) = run_summary_background(
                        &handler,
                        Arc::clone(&ctx_for_task.http),
                        &stop_result.meeting_id,
                    )
                    .await
                {
                    warn!(
                        guild_id = %guild_for_task,
                        meeting_id = %stop_result.meeting_id,
                        error = %err,
                        "failed to process summary after auto stop"
                    );
                }
            });
        }
    }
}

impl ScaffoldHandler {
    async fn run_retention_cleanup(&self) -> Result<(), String> {
        let policy = self.retention_policy;
        let guild_id = self.guild_id.get().to_string();
        let plan = {
            let mut service = self.service.lock().await;
            collect_retention_cleanup_plan(&mut service.store.executor, &guild_id, policy)
        };
        if !plan.errors.is_empty() {
            warn!(
                errors = %plan.errors.join("; "),
                "retention cleanup plan collection had errors; continuing with partial plan"
            );
        };
        let chunk_storage_dir = self.chunk_storage_dir.clone();
        let recording_objects = self.recording_objects.clone();
        let filesystem_result = tokio::task::spawn_blocking(move || {
            let layout =
                crate::infrastructure::workspace::MeetingWorkspaceLayout::new(&chunk_storage_dir);
            apply_retention_filesystem_cleanup(&layout, &plan, recording_objects.as_ref())
        })
        .await
        .map_err(|err| format!("retention filesystem cleanup task failed: {err}"))?;
        let mut report = match filesystem_result {
            Ok(report) => report,
            Err(err) => {
                let report = *err.report;
                warn!(
                    error = %err.message,
                    "retention filesystem cleanup failed; continuing with database cleanup"
                );
                report
            }
        };
        let database_result = {
            let mut service = self.service.lock().await;
            apply_retention_database_cleanup(
                &mut service.store.executor,
                &guild_id,
                policy,
                &report.raw_workspace_cleaned_meeting_ids,
            )
        };
        let database_error = match database_result {
            Ok(database_report) => {
                report.merge(database_report);
                None
            }
            Err(err) => {
                report.merge(*err.report);
                Some(err.message)
            }
        };
        if let Some(err) = database_error {
            warn!(
                raw_workspaces_scanned = report.raw_workspaces_scanned,
                raw_audio_dirs_removed = report.raw_audio_dirs_removed,
                legacy_meetings_cleaned = report.legacy_meetings_cleaned,
                raw_workspaces_marked_cleaned = report.raw_workspaces_marked_cleaned,
                speaker_dirs_removed = report.speaker_dirs_removed,
                context_dirs_removed = report.context_dirs_removed,
                transcript_dirs_removed = report.transcript_dirs_removed,
                empty_summary_dirs_removed = report.empty_summary_dirs_removed,
                summary_dirs_removed = report.summary_dirs_removed,
                debug_dirs_removed = report.debug_dirs_removed,
                transcripts_marked_deleted = report.transcripts_marked_deleted,
                summaries_deleted = report.summaries_deleted,
                artifacts_deleted = report.artifacts_deleted,
                remote_objects_deleted = report.remote_objects_deleted,
                error = %err,
                "retention cleanup failed after partial work"
            );
            Err(format!("retention database cleanup failed: {err}"))
        } else {
            info!(
                raw_workspaces_scanned = report.raw_workspaces_scanned,
                raw_audio_dirs_removed = report.raw_audio_dirs_removed,
                legacy_meetings_cleaned = report.legacy_meetings_cleaned,
                raw_workspaces_marked_cleaned = report.raw_workspaces_marked_cleaned,
                speaker_dirs_removed = report.speaker_dirs_removed,
                context_dirs_removed = report.context_dirs_removed,
                transcript_dirs_removed = report.transcript_dirs_removed,
                empty_summary_dirs_removed = report.empty_summary_dirs_removed,
                summary_dirs_removed = report.summary_dirs_removed,
                debug_dirs_removed = report.debug_dirs_removed,
                transcripts_marked_deleted = report.transcripts_marked_deleted,
                summaries_deleted = report.summaries_deleted,
                artifacts_deleted = report.artifacts_deleted,
                remote_objects_deleted = report.remote_objects_deleted,
                "retention cleanup completed"
            );
            Ok(())
        }
    }

    async fn run_startup_recovery(&self, ctx: &Context) -> Result<(), String> {
        let snapshots: Vec<RecoverySnapshot> = {
            let mut service = self.service.lock().await;
            let rows = service.store.executor.query_rows(RECOVERY_SCAN_SQL, &[])?;
            rows.into_iter()
                .map(|row| {
                    if row.len() < 3 {
                        return Err(format!("invalid recovery row length: {}", row.len()));
                    }
                    let meeting_id = row
                        .first()
                        .and_then(|v| v.clone())
                        .ok_or_else(|| "recovery row missing meeting_id".to_owned())?;
                    let status_raw = row
                        .get(1)
                        .and_then(|v| v.clone())
                        .ok_or_else(|| "recovery row missing status".to_owned())?;
                    let voice_channel_id =
                        row.get(2).and_then(|v| v.as_deref()).and_then(|value| {
                            parse_u64_with_warning(&meeting_id, "voice_channel_id", value)
                        });
                    Ok(RecoverySnapshot {
                        meeting_id,
                        status: parse_meeting_status(&status_raw)?,
                        voice_channel_id,
                    })
                })
                .collect::<Result<Vec<_>, String>>()?
        };

        for snapshot in snapshots {
            let meeting = {
                let mut service = self.service.lock().await;
                match service.store.get_meeting(&snapshot.meeting_id) {
                    Ok(value) => value,
                    Err(err) => {
                        warn!(
                            meeting_id = %snapshot.meeting_id,
                            error = %err,
                            "failed to load meeting during startup recovery; deferring snapshot"
                        );
                        continue;
                    }
                }
            };
            let workspace = meeting.as_ref().map(|m| self.workspace_for_meeting(m));
            let layout = crate::infrastructure::workspace::MeetingWorkspaceLayout::new(
                &self.chunk_storage_dir,
            );
            let legacy_dir = layout.legacy_meeting_dir(&snapshot.meeting_id);
            let mut audio_discovery_failed = false;
            let recoverable_audio = match workspace.as_ref().map(|w| w.audio_dir()) {
                Some(primary_dir) => {
                    match recoverable_audio_dir_with_legacy_fallback(primary_dir, legacy_dir) {
                        Ok(value) => value,
                        Err(err) => {
                            audio_discovery_failed = true;
                            warn!(
                                meeting_id = %snapshot.meeting_id,
                                error = %err,
                                "failed to inspect recording files during startup recovery"
                            );
                            None
                        }
                    }
                }
                None => match has_nonempty_audio_chunk(&legacy_dir) {
                    Ok(true) => Some(RecoverableAudioDir {
                        path: legacy_dir,
                        is_legacy: true,
                    }),
                    Ok(false) => None,
                    Err(err) => {
                        audio_discovery_failed = true;
                        warn!(
                            meeting_id = %snapshot.meeting_id,
                            error = %err,
                            "failed to inspect legacy recording files during startup recovery"
                        );
                        None
                    }
                },
            };
            let has_final_transcript_rows = if recoverable_audio.is_none()
                && recovery_can_resume_from_final_transcript(snapshot.status)
            {
                let mut service = self.service.lock().await;
                match final_transcript_rows_exist(&mut service.store.executor, &snapshot.meeting_id)
                {
                    Ok(value) => value,
                    Err(err) => {
                        warn!(
                            meeting_id = %snapshot.meeting_id,
                            error = %err,
                            "failed to inspect final transcript rows during startup recovery"
                        );
                        false
                    }
                }
            } else {
                false
            };
            if audio_discovery_failed && !has_final_transcript_rows {
                warn!(
                    meeting_id = %snapshot.meeting_id,
                    "skipping startup recovery for meeting after audio discovery failure"
                );
                continue;
            }
            let has_recording_file = recoverable_audio.is_some() || has_final_transcript_rows;
            let recovery_guild_key = meeting
                .as_ref()
                .map(|meeting| meeting.guild_id.clone())
                .unwrap_or_else(|| self.guild_id.get().to_string());
            let voice_connected = snapshot
                .voice_channel_id
                .and_then(|voice_channel_id| {
                    is_bot_connected_to_voice_channel(ctx, self.guild_id, voice_channel_id)
                })
                .unwrap_or(false);
            let has_local_session = if meeting.is_some() {
                let sessions = self.sessions.lock().await;
                has_matching_local_recovery_session(
                    &sessions,
                    &recovery_guild_key,
                    &snapshot.meeting_id,
                )
            } else {
                false
            };
            let candidate = RecoveryCandidate {
                meeting_id: snapshot.meeting_id.clone(),
                status: snapshot.status,
                voice_connected,
                has_local_session,
                has_recording_file,
            };
            let startup_voice_teardown_permit = if candidate.status == MeetingStatus::Recording
                && candidate.voice_connected
                && !candidate.has_local_session
            {
                Some(self.recording_lifecycle_write_permit().await)
            } else {
                None
            };

            let effect = {
                let mut service = self.service.lock().await;
                match run_recovery(&mut service.store, &candidate) {
                    Ok(e) => e,
                    Err(err) => {
                        warn!(
                            meeting_id = %snapshot.meeting_id,
                            error = %err,
                            "run_recovery failed for meeting, skipping to next"
                        );
                        continue;
                    }
                }
            };
            if startup_voice_teardown_permit.is_some()
                && self
                    .startup_recovery_voice_leave_still_targets_meeting(
                        &recovery_guild_key,
                        &snapshot.meeting_id,
                    )
                    .await
            {
                let voice_leave = ContextRecordingVoiceLeave { ctx };
                let leave_outcome = leave_startup_recovered_voice_without_local_session(
                    &voice_leave,
                    self.guild_id,
                    &candidate,
                    &effect,
                )
                .await;
                warn_startup_recovery_voice_leave_outcome(
                    &recovery_guild_key,
                    &snapshot.meeting_id,
                    leave_outcome,
                );
            }
            drop(startup_voice_teardown_permit);

            match effect {
                RecoveryEffect::SummaryRequeued { .. }
                | RecoveryEffect::StopConfirmedClientDisconnect { .. } => {
                    let summary_enabled = self
                        .effective_settings_for_meeting(&snapshot.meeting_id)
                        .await
                        .map(|settings| settings.summary_enabled)
                        .unwrap_or(self.summary_enabled);
                    let job_id = format!("summary-{}", snapshot.meeting_id);
                    let job_recovery_state = {
                        let mut queue = self.queue.lock().await;
                        recover_summary_job_for_startup(
                            &mut queue,
                            &job_id,
                            &snapshot.meeting_id,
                            summary_enabled,
                        )
                    };
                    match job_recovery_state {
                        RecoverySummaryJobClaimState::Claimable => {}
                        RecoverySummaryJobClaimState::Delayed { next_run_at } => {
                            self.spawn_summary_retry_at(
                                Arc::clone(&ctx.http),
                                snapshot.meeting_id.clone(),
                                next_run_at,
                            );
                            continue;
                        }
                        RecoverySummaryJobClaimState::Busy
                        | RecoverySummaryJobClaimState::Terminal
                        | RecoverySummaryJobClaimState::Unavailable => {
                            continue;
                        }
                    }
                    if let Err(err) = self
                        .run_summary_and_notify(Arc::clone(&ctx.http), &snapshot.meeting_id)
                        .await
                    {
                        warn!(
                            meeting_id = %snapshot.meeting_id,
                            error = %err,
                            "failed to process summary during startup recovery"
                        );
                    }
                }
                RecoveryEffect::MarkedFailed { meeting_id } => {
                    if let Err(err) = self
                        .post_failure_for_meeting(
                            &ctx.http,
                            &meeting_id,
                            "録音ファイルが見つからず復旧に失敗しました。meeting を failed として処理しました。",
                        )
                        .await
                    {
                        warn!(
                            meeting_id = %meeting_id,
                            error = %err,
                            "failed to post recovery failure notification"
                        );
                    }
                }
                RecoveryEffect::Noop { .. } => {}
            }
        }
        Ok(())
    }

    async fn active_meeting_voice_channel_result(
        &self,
    ) -> Result<Option<ActiveMeetingVoiceChannel>, String> {
        let mut service = self.service.lock().await;
        let Some(meeting) = service
            .store
            .find_active_meeting_by_guild(&self.guild_id.get().to_string())
            .map_err(|err| err.to_string())?
        else {
            return Ok(None);
        };
        let meeting_id = meeting.id;
        let voice_channel_id = meeting.voice_channel_id.parse::<u64>().map_err(|err| {
            format!("invalid active meeting voice channel id for meeting {meeting_id}: {err}")
        })?;
        Ok(Some(ActiveMeetingVoiceChannel {
            meeting_id,
            voice_channel_id,
        }))
    }

    async fn active_meeting_id_result(&self) -> Result<Option<String>, String> {
        let mut service = self.service.lock().await;
        service
            .store
            .find_active_meeting_by_guild(&self.guild_id.get().to_string())
            .map_err(|err| err.to_string())
            .map(|meeting| meeting.map(|meeting| meeting.id))
    }

    async fn status_message_metadata(
        &self,
        meeting_id: &str,
    ) -> Result<StatusMessageMetadata, String> {
        let mut service = self.service.lock().await;
        service
            .store
            .get_status_message_metadata(meeting_id)
            .map_err(|err| err.to_string())
    }

    async fn update_status_message(
        &self,
        http: &Http,
        meeting_id: &str,
        update: StatusMessageUpdate<'_>,
    ) -> Result<(), String> {
        let messenger = DiscordStatusMessenger { http };
        self.update_status_message_with_messenger(&messenger, meeting_id, update)
            .await
    }

    async fn update_status_message_with_messenger<M: StatusMessenger + Sync>(
        &self,
        messenger: &M,
        meeting_id: &str,
        update: StatusMessageUpdate<'_>,
    ) -> Result<(), String> {
        let metadata = self.status_message_metadata(meeting_id).await?;
        let channel_id_str = metadata
            .status_message_channel_id
            .as_deref()
            .unwrap_or(&metadata.report_channel_id);
        let channel_id = channel_id_str.parse::<u64>().map_err(|err| {
            format!(
                "invalid status message channel id: meeting_id={meeting_id}, value={channel_id_str}, error={err}"
            )
        })?;
        let meeting_url = self.meeting_url(meeting_id);
        let content = format_status_message_content(meeting_id, &update, meeting_url.as_deref());

        let existing_message_id = match metadata.status_message_id {
            Some(ref message_id_str) => match message_id_str.parse::<u64>() {
                Ok(message_id) => Some(message_id),
                Err(err) => {
                    warn!(
                        meeting_id = %meeting_id,
                        message_id = message_id_str,
                        error = %err,
                        "invalid status message id, recreating status message"
                    );
                    None
                }
            },
            None => None,
        };

        let message_id = upsert_status_message_via_messenger(
            messenger,
            meeting_id,
            channel_id,
            existing_message_id,
            &content,
        )
        .await?;

        if let Some(message_id) = message_id {
            let mut service = self.service.lock().await;
            service
                .store
                .set_status_message(meeting_id, channel_id.to_string(), message_id.to_string())
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    fn meeting_url(&self, meeting_id: &str) -> Option<String> {
        self.public_base_url
            .as_ref()
            .map(|base_url| format!("{}/meetings/{}", base_url.trim_end_matches('/'), meeting_id))
    }

    async fn recording_lifecycle_write_permit(&self) -> RecordingLifecycleWritePermit<'_> {
        recording_lifecycle_write_permit_for_gate(&self.command_gate).await
    }

    fn lifecycle_local_state(&self) -> RecordingLifecycleLocalState<'_, MeetingChunkStorage> {
        RecordingLifecycleLocalState {
            sessions: &self.sessions,
            auto_stop_states: &self.auto_stop_states,
            live_transcription_titles: &self.live_transcription_titles,
            recording_startups: &self.recording_startups,
            voice_event_gate: &self.voice_event_gate,
            recording_writer: Some(&self.recording_writer),
            ssrc_tracker: &self.ssrc_tracker,
            ssrc_tracker_reset_gate: &self.ssrc_tracker_reset_gate,
        }
    }

    async fn startup_recovery_voice_leave_still_targets_meeting(
        &self,
        guild_key: &str,
        expected_meeting_id: &str,
    ) -> bool {
        {
            let sessions = self.sessions.lock().await;
            // Any session under this guild means local lifecycle ownership
            // changed after the recovery candidate was built: a matching
            // session resumed this meeting, while a different session belongs
            // to a successor recording. In both cases, startup recovery must
            // not leave the guild voice connection.
            if let Some(session) = sessions.get(guild_key) {
                warn!(
                    guild_id = %guild_key,
                    meeting_id = expected_meeting_id,
                    local_session_meeting_id = %session.meeting_id,
                    "skipping startup recovery voice leave because local session state changed"
                );
                return false;
            }
        }
        match self.active_meeting_id_result().await {
            Ok(Some(active_meeting_id)) if active_meeting_id != expected_meeting_id => {
                warn!(
                    guild_id = %guild_key,
                    meeting_id = expected_meeting_id,
                    active_meeting_id = %active_meeting_id,
                    "skipping startup recovery voice leave because a different meeting is active"
                );
                false
            }
            Ok(_) => true,
            Err(err) => {
                warn!(
                    guild_id = %guild_key,
                    meeting_id = expected_meeting_id,
                    error = %err,
                    "skipping startup recovery voice leave after active meeting revalidation failed"
                );
                false
            }
        }
    }

    async fn prepare_recording_stop_after_teardown(
        &self,
        _permit: &RecordingLifecycleWritePermit<'_>,
        request: &RecordingStopTeardownRequest<'_>,
    ) -> Result<
        (
            RecordingStopTeardownResult,
            Option<RecordingSession<MeetingChunkStorage>>,
        ),
        RecordingTeardownError,
    > {
        let mut final_flush_failed = false;
        {
            let _voice_event_guard = self.voice_event_gate.write().await;
            self.recording_writer.drain().await;
            let tracker = {
                let tracker = self.ssrc_tracker.lock().await;
                tracker.clone()
            };
            let mut sessions = self.sessions.lock().await;
            if let Some(session) = sessions
                .get_mut(request.guild_key)
                .filter(|session| session.meeting_id == request.expected_meeting_id)
            {
                // A failed final flush must not wedge the control-plane stop
                // path: the meeting still transitions out of Recording and
                // voice is released. The session keeps its retained failed
                // chunks, is removed below, and gets one tail-flush retry
                // after the leave; if that still fails the meeting is marked
                // failed with the audio loss recorded.
                if let Err(err) =
                    flush_session_for_teardown(session, request.guild_key, request.phase)
                {
                    final_flush_failed = true;
                    warn!(
                        guild_id = %request.guild_key,
                        meeting_id = %request.expected_meeting_id,
                        error = %err,
                        "final audio flush incomplete; proceeding with stop and retrying tail flush after leave"
                    );
                }
                session.persist_ssrc_mapping(&tracker);
            }
        }

        // Release voice_event_gate before DB/queue I/O. Any VoiceTick that
        // lands before session removal mutates the session below and is
        // carried into the post-leave tail flush.
        let stop_result = {
            let mut service = self.service.lock().await;
            let mut queue = self.queue.lock().await;
            stop_and_enqueue_summary_job_for_teardown(
                &mut service,
                &mut *queue,
                request.guild_key,
                request.caller_user_id,
                request.caller_role,
                Some(request.expected_meeting_id),
                request.reason,
                final_flush_failed,
            )
            .map_err(RecordingTeardownError::Stop)?
        };

        self.live_transcription_titles
            .lock()
            .await
            .remove(request.expected_meeting_id);

        let removed_session = {
            let _voice_event_guard = self.voice_event_gate.write().await;
            self.recording_writer.drain().await;
            let mut sessions = self.sessions.lock().await;
            remove_matching_recording_session_for_meeting(
                &mut sessions,
                request.guild_key,
                request.expected_meeting_id,
            )
        };
        {
            let mut states = self.auto_stop_states.lock().await;
            remove_auto_stop_state_for_meeting(
                &mut states,
                request.guild_key,
                request.expected_meeting_id,
            );
        }
        {
            let mut startups = self.recording_startups.lock().await;
            clear_matching_recording_startup(
                &mut startups,
                request.guild_key,
                request.expected_meeting_id,
            );
        }
        Ok((stop_result, removed_session))
    }

    #[allow(clippy::too_many_arguments)]
    async fn leave_after_recording_stop(
        &self,
        ctx: &Context,
        guild_key: &str,
        meeting_id: &str,
        phase: &str,
        summary_job_deferred: bool,
        mut removed_session: Option<RecordingSession<MeetingChunkStorage>>,
        _reset_guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<(), String> {
        // Stop has already won the DB transition, so leave voice even if
        // another cleanup path removed the local session first. Terminal
        // absence cleanup only leaves when it removed the matching session,
        // which avoids disturbing a later recording after local state drift.
        // The held reset guard also keeps a successor start from resetting
        // SSRCs and joining voice until this leave attempt has returned.
        if let Some(manager) = songbird::get(ctx).await {
            leave_voice_with_timeout(manager.as_ref(), self.guild_id, meeting_id, phase).await;
        }

        let tail_flush_error = if let Some(session) = removed_session.as_mut()
            && let Err(err) = flush_removed_session_after_stop(session, guild_key, phase)
        {
            warn_removed_session_flush_failure(guild_key, phase, &err);
            Some(err)
        } else {
            None
        };

        let final_tracker = {
            let _voice_event_guard = self.voice_event_gate.write().await;
            let tracker = self.ssrc_tracker.lock().await;
            tracker.clone()
        };
        if let Some(session) = &removed_session {
            session.persist_ssrc_mapping(&final_tracker);
        }

        let finalize = {
            let mut service = self.service.lock().await;
            let mut queue = self.queue.lock().await;
            finalize_stopped_recording_after_flush(
                &mut service,
                &mut *queue,
                meeting_id,
                summary_job_deferred,
                tail_flush_error,
                phase,
            )
        };
        match finalize {
            StoppedRecordingFinalize::Done => Ok(()),
            StoppedRecordingFinalize::DeferredEnqueueFailed(err) => {
                warn!(
                    guild_id = %guild_key,
                    meeting_id = %meeting_id,
                    error = %err,
                    "deferred summary job enqueue failed; retrying in background"
                );
                self.spawn_deferred_summary_job_enqueue_retry(guild_key, meeting_id, phase);
                Err(err)
            }
            StoppedRecordingFinalize::AudioLost {
                error_message,
                mark_retry_needed,
            } => {
                if mark_retry_needed {
                    warn!(
                        guild_id = %guild_key,
                        meeting_id = %meeting_id,
                        "failed to record audio loss; retrying in background"
                    );
                    self.spawn_stopped_audio_loss_mark_retry(
                        Arc::clone(&ctx.http),
                        guild_key,
                        meeting_id,
                        phase,
                        error_message.clone(),
                    );
                }
                if let Err(status_err) = self
                    .update_status_message(
                        &ctx.http,
                        meeting_id,
                        StatusMessageUpdate::Failed {
                            phase,
                            error: &error_message,
                        },
                    )
                    .await
                {
                    warn!(
                        guild_id = %guild_key,
                        meeting_id,
                        error = %status_err,
                        "failed to update status message after stopped recording audio loss"
                    );
                }
                Err(error_message)
            }
        }
    }

    /// A failed deferred enqueue would leave the meeting in Stopping with
    /// saved audio but no summary job; the 30-second ready-job poll only
    /// finds existing jobs, so retry the write in the background.
    fn spawn_deferred_summary_job_enqueue_retry(
        &self,
        guild_key: &str,
        meeting_id: &str,
        phase: &str,
    ) {
        let handler = self.clone();
        let guild_key = guild_key.to_owned();
        let meeting_id = meeting_id.to_owned();
        let phase = phase.to_owned();
        self.spawn_background(async move {
            let policy = handler.integration_retry_policy;
            let multiplier = policy.backoff_multiplier.max(1);
            let mut delay = policy.initial_delay;
            let job_id = format!("summary-{meeting_id}");
            for attempt in 1..=policy.max_attempts {
                sleep(delay).await;
                let enqueue_result = {
                    let mut queue = handler.queue.lock().await;
                    enqueue_summary_job(&mut *queue, &job_id, &meeting_id)
                };
                match enqueue_result {
                    Ok(()) | Err(crate::application::worker::WorkerError::AlreadyExists) => {
                        info!(
                            guild_id = %guild_key,
                            meeting_id = %meeting_id,
                            job_id = %job_id,
                            attempt,
                            "deferred summary job enqueued after retry"
                        );
                        return;
                    }
                    Err(err) if attempt < policy.max_attempts => {
                        warn!(
                            guild_id = %guild_key,
                            meeting_id = %meeting_id,
                            phase = %phase,
                            attempt,
                            error = %err,
                            "deferred summary job enqueue retry failed; retrying"
                        );
                    }
                    Err(err) => {
                        error!(
                            guild_id = %guild_key,
                            meeting_id = %meeting_id,
                            error = %err,
                            "deferred summary job enqueue retries exhausted"
                        );
                    }
                }
                delay = delay
                    .checked_mul(multiplier)
                    .unwrap_or(policy.max_delay)
                    .min(policy.max_delay);
            }
        });
    }

    /// The audio-loss record is the only durable trace that chunks were
    /// dropped; keep retrying it in the background so a transient store
    /// failure cannot leave the meeting stuck in Stopping with the loss
    /// unrecorded. Runs after voice leave, so no voice resources are held.
    fn spawn_stopped_audio_loss_mark_retry(
        &self,
        http: Arc<Http>,
        guild_key: &str,
        meeting_id: &str,
        phase: &str,
        error_message: String,
    ) {
        let handler = self.clone();
        let guild_key = guild_key.to_owned();
        let meeting_id = meeting_id.to_owned();
        let phase = phase.to_owned();
        self.spawn_background(async move {
            let policy = handler.integration_retry_policy;
            let multiplier = policy.backoff_multiplier.max(1);
            let mut delay = policy.initial_delay;
            for attempt in 1..=policy.max_attempts {
                sleep(delay).await;
                let mark_result = {
                    let mut service = handler.service.lock().await;
                    mark_stopped_recording_failed_after_audio_loss(
                        &mut service.store,
                        &meeting_id,
                        &error_message,
                    )
                };
                match mark_result {
                    Ok(()) => {
                        info!(
                            guild_id = %guild_key,
                            meeting_id = %meeting_id,
                            attempt,
                            "recorded audio loss after stopped-recording retry"
                        );
                        if let Err(status_err) = handler
                            .update_status_message(
                                &http,
                                &meeting_id,
                                StatusMessageUpdate::Failed {
                                    phase: &phase,
                                    error: &error_message,
                                },
                            )
                            .await
                        {
                            warn!(
                                guild_id = %guild_key,
                                meeting_id = %meeting_id,
                                error = %status_err,
                                "failed to update status message after retried audio-loss mark"
                            );
                        }
                        return;
                    }
                    Err(err) if attempt < policy.max_attempts => {
                        warn!(
                            guild_id = %guild_key,
                            meeting_id = %meeting_id,
                            attempt,
                            error = %err,
                            "audio-loss mark retry failed; retrying"
                        );
                    }
                    Err(err) => {
                        error!(
                            guild_id = %guild_key,
                            meeting_id = %meeting_id,
                            error = %err,
                            "audio-loss mark retries exhausted"
                        );
                    }
                }
                delay = delay
                    .checked_mul(multiplier)
                    .unwrap_or(policy.max_delay)
                    .min(policy.max_delay);
            }
        });
    }

    async fn remove_local_recording_state_after_terminal_absence(
        &self,
        guild_key: &str,
        expected_meeting_id: &str,
    ) -> Option<RecordingSession<MeetingChunkStorage>> {
        let local = self.lifecycle_local_state();
        remove_local_recording_state_after_terminal_absence_with_dependencies(
            &local,
            guild_key,
            expected_meeting_id,
        )
        .await
    }

    async fn finish_terminal_absence_cleanup(
        &self,
        ctx: &Context,
        guild_id: GuildId,
        guild_key: &str,
        expected_meeting_id: &str,
        phase: &str,
        removed_session: Option<RecordingSession<MeetingChunkStorage>>,
    ) {
        let local = self.lifecycle_local_state();
        let voice_leave = ContextRecordingVoiceLeave { ctx };
        finish_terminal_absence_cleanup_with_dependencies(
            &local,
            &voice_leave,
            TerminalAbsenceCleanupRequest {
                guild_id,
                guild_key,
                expected_meeting_id,
                phase,
            },
            removed_session,
            |session: &RecordingSession<MeetingChunkStorage>, tracker| {
                session.persist_ssrc_mapping(tracker);
            },
        )
        .await;
    }

    async fn handle_terminal_cleanup_retry_failure(
        &self,
        request: TerminalCleanupRetryFailureRequest<'_>,
        terminal_cleanup_failures: &mut u32,
    ) -> TerminalCleanupRetryDecision<MeetingChunkStorage> {
        let local = self.lifecycle_local_state();
        handle_terminal_cleanup_retry_failure_with_dependencies(
            &self.service,
            &local,
            request,
            terminal_cleanup_failures,
        )
        .await
    }

    async fn fail_recording_after_lookup_exhaustion(
        &self,
        permit: &RecordingLifecycleWritePermit<'_>,
        ctx: &Context,
        http: &Http,
        request: &RecordingLookupFailureRequest<'_>,
    ) -> Result<(), String> {
        self.fail_recording_after_teardown_exhaustion(
            permit,
            ctx,
            request.guild_id,
            request.guild_key,
            request.expected_meeting_id,
            request.terminal_error,
        )
        .await?;

        if let Err(status_err) = self
            .update_status_message(
                http,
                request.expected_meeting_id,
                StatusMessageUpdate::Failed {
                    phase: "Recording lookup",
                    error: request.terminal_error,
                },
            )
            .await
        {
            warn!(
                guild_id = %request.guild_key,
                meeting_id = request.expected_meeting_id,
                error = %status_err,
                context = request.context,
                "failed to notify recording lookup exhaustion"
            );
        }

        Ok(())
    }

    async fn fail_recording_after_teardown_exhaustion(
        &self,
        _permit: &RecordingLifecycleWritePermit<'_>,
        ctx: &Context,
        guild_id: GuildId,
        guild_key: &str,
        expected_meeting_id: &str,
        error_message: &str,
    ) -> Result<(), String> {
        let local = self.lifecycle_local_state();
        let voice_leave = ContextRecordingVoiceLeave { ctx };
        fail_recording_after_teardown_exhaustion_with_dependencies(
            &self.service,
            &local,
            &voice_leave,
            TerminalAbsenceCleanupRequest {
                guild_id,
                guild_key,
                expected_meeting_id,
                phase: "teardown exhaustion",
            },
            error_message,
            |session: &RecordingSession<MeetingChunkStorage>, tracker| {
                session.persist_ssrc_mapping(tracker);
            },
        )
        .await?;
        Ok(())
    }

    async fn cleanup_failed_recording_start(
        &self,
        guild_key: &str,
        meeting_id: &str,
        error_message: &str,
    ) {
        let _command_guard = self.command_gate.write().await;
        self.cleanup_failed_recording_start_locked(guild_key, meeting_id, error_message)
            .await;
    }

    async fn cleanup_failed_recording_start_locked(
        &self,
        guild_key: &str,
        meeting_id: &str,
        error_message: &str,
    ) {
        self.cleanup_failed_recording_start_locked_with_scope(
            guild_key,
            meeting_id,
            error_message,
            FailedRecordingStartLocalCleanup::FullRuntimeState,
        )
        .await;
    }

    async fn cleanup_failed_recording_start_before_session_locked(
        &self,
        guild_key: &str,
        meeting_id: &str,
        error_message: &str,
    ) {
        self.cleanup_failed_recording_start_locked_with_scope(
            guild_key,
            meeting_id,
            error_message,
            FailedRecordingStartLocalCleanup::StartupOnly,
        )
        .await;
    }

    async fn cleanup_failed_recording_start_locked_with_scope(
        &self,
        guild_key: &str,
        meeting_id: &str,
        error_message: &str,
        cleanup_scope: FailedRecordingStartLocalCleanup,
    ) {
        if !self
            .try_cleanup_failed_recording_start_locked(
                guild_key,
                meeting_id,
                error_message,
                cleanup_scope,
            )
            .await
        {
            if self.shutting_down.load(Ordering::Acquire) {
                self.retry_failed_recording_start_cleanup_locked_inline(
                    guild_key,
                    meeting_id,
                    error_message,
                    cleanup_scope,
                )
                .await;
            } else {
                self.spawn_failed_recording_start_cleanup_retry(
                    guild_key.to_owned(),
                    meeting_id.to_owned(),
                    error_message.to_owned(),
                    cleanup_scope,
                );
            }
        }
    }

    async fn try_cleanup_failed_recording_start_locked(
        &self,
        guild_key: &str,
        meeting_id: &str,
        error_message: &str,
        cleanup_scope: FailedRecordingStartLocalCleanup,
    ) -> bool {
        let local = self.lifecycle_local_state();
        try_cleanup_failed_recording_start_with_dependencies(
            &self.service,
            &local,
            guild_key,
            meeting_id,
            error_message,
            cleanup_scope,
            |session: &RecordingSession<MeetingChunkStorage>, tracker| {
                session.persist_ssrc_mapping(tracker);
            },
        )
        .await
    }

    fn spawn_failed_recording_start_cleanup_retry(
        &self,
        guild_key: String,
        meeting_id: String,
        error_message: String,
        cleanup_scope: FailedRecordingStartLocalCleanup,
    ) {
        let retry_key = format!("{guild_key}:{meeting_id}");
        {
            let mut retries = self
                .recording_start_cleanup_retries
                .lock()
                .expect("recording start cleanup retry set poisoned");
            if !retries.insert(retry_key.clone()) {
                debug!(
                    guild_id = %guild_key,
                    meeting_id = %meeting_id,
                    "record-start setup failure cleanup retry already scheduled"
                );
                return;
            }
        }

        let handler = self.clone();
        self.spawn_lifecycle_cleanup_retry(async move {
            let retry_key = retry_key;
            for attempt in 1..=RECORDING_START_CLEANUP_MAX_RETRIES {
                tokio::select! {
                    _ = handler.shutdown_token.cancelled() => {
                        debug!(
                            guild_id = %guild_key,
                            meeting_id = %meeting_id,
                            "record-start setup failure cleanup retry cancelled during shutdown"
                        );
                        handler.clear_recording_start_cleanup_retry(&retry_key);
                        return;
                    }
                    _ = sleep(RECORDING_START_CLEANUP_RETRY_DELAY) => {}
                }
                let _command_guard = tokio::select! {
                    guard = handler.command_gate.write() => guard,
                    _ = handler.shutdown_token.cancelled() => {
                        debug!(
                            guild_id = %guild_key,
                            meeting_id = %meeting_id,
                            "record-start setup failure cleanup retry skipped command gate during shutdown"
                        );
                        handler.clear_recording_start_cleanup_retry(&retry_key);
                        return;
                    }
                };
                if handler
                    .try_cleanup_failed_recording_start_locked(
                        &guild_key,
                        &meeting_id,
                        &error_message,
                        cleanup_scope,
                    )
                    .await
                {
                    info!(
                        guild_id = %guild_key,
                        meeting_id = %meeting_id,
                        attempt,
                        "record-start setup failure cleanup retry completed"
                    );
                    handler.clear_recording_start_cleanup_retry(&retry_key);
                    return;
                }
            }

            error!(
                guild_id = %guild_key,
                meeting_id = %meeting_id,
                attempts = RECORDING_START_CLEANUP_MAX_RETRIES,
                "record-start setup failure cleanup retries exhausted; force-marking failed before releasing startup reservation"
            );
            let _command_guard = tokio::select! {
                guard = handler.command_gate.write() => guard,
                _ = handler.shutdown_token.cancelled() => {
                    debug!(
                        guild_id = %guild_key,
                        meeting_id = %meeting_id,
                        "record-start setup failure cleanup exhaustion skipped command gate during shutdown"
                    );
                    handler.clear_recording_start_cleanup_retry(&retry_key);
                    return;
                }
            };
            let local = handler.lifecycle_local_state();
            finish_failed_recording_start_cleanup_retry_exhaustion_with_dependencies(
                &handler.service,
                &local,
                &guild_key,
                &meeting_id,
                &error_message,
                cleanup_scope,
                |session: &RecordingSession<MeetingChunkStorage>, tracker| {
                    session.persist_ssrc_mapping(tracker);
                },
            )
            .await;
            handler.clear_recording_start_cleanup_retry(&retry_key);
        });
    }

    async fn retry_failed_recording_start_cleanup_locked_inline(
        &self,
        guild_key: &str,
        meeting_id: &str,
        error_message: &str,
        cleanup_scope: FailedRecordingStartLocalCleanup,
    ) {
        for attempt in 1..=RECORDING_START_CLEANUP_MAX_RETRIES {
            if self
                .try_cleanup_failed_recording_start_locked(
                    guild_key,
                    meeting_id,
                    error_message,
                    cleanup_scope,
                )
                .await
            {
                info!(
                    guild_id = %guild_key,
                    meeting_id = %meeting_id,
                    attempt,
                    "record-start setup failure cleanup retry completed during shutdown"
                );
                return;
            }
        }

        error!(
            guild_id = %guild_key,
            meeting_id = %meeting_id,
            attempts = RECORDING_START_CLEANUP_MAX_RETRIES,
            "record-start setup failure cleanup retries exhausted during shutdown; force-marking failed before releasing startup reservation"
        );
        let local = self.lifecycle_local_state();
        finish_failed_recording_start_cleanup_retry_exhaustion_with_dependencies(
            &self.service,
            &local,
            guild_key,
            meeting_id,
            error_message,
            cleanup_scope,
            |session: &RecordingSession<MeetingChunkStorage>, tracker| {
                session.persist_ssrc_mapping(tracker);
            },
        )
        .await;
    }

    fn clear_recording_start_cleanup_retry(&self, retry_key: &str) {
        let mut retries = self
            .recording_start_cleanup_retries
            .lock()
            .expect("recording start cleanup retry set poisoned");
        retries.remove(retry_key);
    }

    async fn cleanup_voice_join_retry_after_failed_attempt(
        &self,
        manager: &songbird::Songbird,
        guild_id: GuildId,
        guild_key: &str,
        meeting_id: &str,
    ) -> VoiceJoinRetryCleanup {
        let _command_guard = self.command_gate.write().await;
        let current_session_meeting_id = {
            let sessions = self.sessions.lock().await;
            sessions
                .get(guild_key)
                .map(|session| session.meeting_id.clone())
        };
        let cleanup =
            classify_voice_join_retry_cleanup(current_session_meeting_id.as_deref(), meeting_id);

        if let Some(phase) = voice_join_retry_cleanup_leave_phase(cleanup) {
            leave_voice_with_timeout(manager, guild_id, meeting_id, phase).await;
        }
        if matches!(
            cleanup,
            VoiceJoinRetryCleanup::StopAfterSessionRemoved
                | VoiceJoinRetryCleanup::StopAfterSessionReplaced
        ) {
            self.cleanup_failed_recording_start_locked(
                guild_key,
                meeting_id,
                "recording session changed during voice join retry cleanup",
            )
            .await;
        }

        cleanup
    }

    async fn verify_recording_start_after_join(
        &self,
        manager: &songbird::Songbird,
        guild_id: GuildId,
        guild_key: &str,
        meeting_id: &str,
    ) -> Result<RecordingStartJoinVerification, String> {
        let error_message = {
            let _command_guard = self.command_gate.write().await;
            let shutdown_error = self.reject_if_shutting_down().err();
            let (active_matches, meeting_status, lookup_error) = {
                let mut service = self.service.lock().await;
                let (active_matches, mut lookup_error) =
                    match service.store.find_active_meeting_by_guild(guild_key) {
                        Ok(active) => (
                            active.is_some_and(|meeting| {
                                meeting.id == meeting_id
                                    && meeting.status == MeetingStatus::Recording
                            }),
                            None,
                        ),
                        Err(err) => (false, Some(err.to_string())),
                    };
                let meeting_status = match service.store.get_meeting(meeting_id) {
                    Ok(meeting) => meeting.map(|meeting| meeting.status),
                    Err(err) => {
                        if lookup_error.is_none() {
                            lookup_error = Some(err.to_string());
                        }
                        None
                    }
                };
                (active_matches, meeting_status, lookup_error)
            };
            let session_matches = {
                let sessions = self.sessions.lock().await;
                sessions
                    .get(guild_key)
                    .is_some_and(|session| session.meeting_id == meeting_id)
            };

            if shutdown_error.is_none() && active_matches && session_matches {
                let mut startups = self.recording_startups.lock().await;
                clear_matching_recording_startup(&mut startups, guild_key, meeting_id);
                return Ok(RecordingStartJoinVerification::Active);
            }
            if shutdown_error.is_none()
                && meeting_status.is_some_and(recording_start_join_completed_after_stop)
            {
                info!(
                    guild_id = %guild_key,
                    meeting_id,
                    status = ?meeting_status,
                    "recording was stopped before voice join verification completed"
                );
                let mut removed_session = {
                    let _voice_event_guard = self.voice_event_gate.write().await;
                    self.recording_writer.drain().await;
                    let mut sessions = self.sessions.lock().await;
                    if sessions
                        .get(guild_key)
                        .is_some_and(|session| session.meeting_id == meeting_id)
                    {
                        sessions.remove(guild_key)
                    } else {
                        None
                    }
                };
                // Only leave if this startup still owned the local session. If
                // the stop path already removed it and issued its own leave, a
                // second leave could disconnect a successor recording that joined
                // while this startup was in the join retry loop.
                if removed_session.is_some() {
                    leave_voice_with_timeout(
                        manager,
                        guild_id,
                        meeting_id,
                        "already-stopped record-start",
                    )
                    .await;
                }
                if let Some(session) = removed_session.as_mut()
                    && let Err(err) = flush_removed_session_after_stop(
                        session,
                        guild_key,
                        "already-stopped record-start",
                    )
                {
                    warn_removed_session_flush_failure(
                        guild_key,
                        "already-stopped record-start",
                        &err,
                    );
                }
                let latest_tracker = {
                    let _voice_event_guard = self.voice_event_gate.write().await;
                    let tracker = self.ssrc_tracker.lock().await;
                    tracker.clone()
                };
                if let Some(session) = &removed_session {
                    session.persist_ssrc_mapping(&latest_tracker);
                }
                {
                    let mut states = self.auto_stop_states.lock().await;
                    remove_auto_stop_state_for_meeting(&mut states, guild_key, meeting_id);
                }
                {
                    let mut titles = self.live_transcription_titles.lock().await;
                    titles.remove(meeting_id);
                }
                let mut startups = self.recording_startups.lock().await;
                clear_matching_recording_startup(&mut startups, guild_key, meeting_id);
                return Ok(RecordingStartJoinVerification::AlreadyStopped);
            }
            if shutdown_error.is_none() && lookup_error.is_some() && session_matches {
                warn!(
                    guild_id = %guild_key,
                    meeting_id,
                    error = %lookup_error.as_deref().unwrap_or("unknown store error"),
                    "could not verify active recording after voice join; keeping joined recording because session still matches"
                );
                // Keep the startup reservation while the DB cannot confirm
                // the row. Stop/cleanup paths still use it as a local handle.
                return Ok(RecordingStartJoinVerification::Active);
            }

            let error_message = shutdown_error
                .or(lookup_error)
                .unwrap_or_else(|| "recording changed before voice join completed".to_owned());

            // Keep the lifecycle gate held until this leave and cleanup
            // complete so a follow-up start cannot join and then be kicked by
            // this cleanup.
            leave_voice_with_timeout(manager, guild_id, meeting_id, "record-start verification")
                .await;
            self.cleanup_failed_recording_start_locked(guild_key, meeting_id, &error_message)
                .await;
            error_message
        };

        Err(error_message)
    }

    async fn handle_command(&self, ctx: &Context, command: &CommandInteraction) -> String {
        run_guild_scoped_command(command.guild_id, self.guild_id, |_| async {
            self.reject_if_shutting_down()?;
            match command.data.name.as_str() {
                RECORD_START_COMMAND => self.handle_record_start(ctx, command).await,
                RECORD_STOP_COMMAND => self.handle_record_stop(ctx, command).await,
                SCHEDULE_CREATE_COMMAND => self.handle_schedule_create(ctx, command).await,
                SCHEDULE_LIST_COMMAND => self.handle_schedule_list(ctx, command).await,
                SCHEDULE_CANCEL_COMMAND => self.handle_schedule_cancel(ctx, command).await,
                _ => Err("unsupported command".to_owned()),
            }
        })
        .await
    }

    async fn handle_schedule_create(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
    ) -> Result<String, String> {
        self.reject_if_shutting_down()?;
        let get = |name: &str| {
            command
                .data
                .options
                .iter()
                .find(|option| option.name == name)
                .map(|option| &option.value)
        };
        let voice_channel_id = match get("voice") {
            Some(CommandDataOptionValue::Channel(id)) => id.get(),
            _ => return Err("voice channel is required".to_owned()),
        };
        let start_at = match get("start_at") {
            Some(CommandDataOptionValue::String(value)) => {
                chrono::DateTime::parse_from_rfc3339(value)
                    .map_err(|_| "start_at must be RFC3339".to_owned())?
                    .with_timezone(&Utc)
            }
            _ => return Err("start_at is required".to_owned()),
        };
        let duration = match get("duration_minutes") {
            Some(CommandDataOptionValue::Integer(value)) if (1..=1440).contains(value) => {
                (*value as u32) * 60
            }
            _ => return Err("duration_minutes must be between 1 and 1440".to_owned()),
        };
        let user_id = command.user.id.get();
        let guild_key = self.guild_id.get().to_string();
        let caller_role = resolve_command_user_role(
            ctx,
            self.guild_id,
            command.user.id,
            command.member.as_deref(),
            &self.bot_admin_user_ids,
        );
        let member_roles = resolve_command_member_roles(
            ctx,
            self.guild_id,
            command.user.id,
            command.member.as_deref(),
        );
        let permissions = resolve_bot_permissions(
            ctx,
            self.guild_id,
            Some(voice_channel_id),
            Some(command.channel_id.get()),
        );
        if !permissions.can_connect_voice || !permissions.can_send_messages {
            return Err("bot needs connect permission in the voice channel and send-message permission in the report channel".to_owned());
        }
        let next_start = start_at.to_rfc3339();
        let schedule_id = Uuid::new_v4().to_string();
        let local_time = start_at.format("%H:%M").to_string();
        crate::domain::schedule::validate_schedule_window(
            "UTC",
            &local_time,
            start_at,
            duration,
            Utc::now(),
        )
        .map_err(str::to_owned)?;
        let duration = i32::try_from(duration).map_err(|_| "invalid duration".to_owned())?;
        let mut service = self.service.lock().await;
        let grants = match member_roles.as_ref() {
            Some(roles) => service
                .store
                .list_rbac_role_grants_for_member_roles(&guild_key, roles)
                .map_err(|err| err.to_string())?,
            None => Vec::new(),
        };
        authorize_runtime_rbac_permission(
            RbacPermission::RecordingStart,
            &guild_key,
            caller_role,
            member_roles.as_deref(),
            &grants,
            false,
        )
        .map_err(|err| err.to_string())?;
        let inserted = service.store.executor.query_rows_with_advisory_xact_lock(
            &guild_key,
            "WITH overlaps AS (SELECT EXISTS (SELECT 1 FROM meeting_schedules s WHERE s.guild_id=$2 AND s.active=TRUE AND (((mod(extract(epoch FROM $8::timestamptz)::bigint - extract(epoch FROM s.next_start_at)::bigint,604800)+604800)%604800 < s.duration_seconds) OR ((mod(extract(epoch FROM s.next_start_at)::bigint - extract(epoch FROM $8::timestamptz)::bigint,604800)+604800)%604800 < $7))) AS found) INSERT INTO meeting_schedules(id,guild_id,voice_channel_id,report_channel_id,created_by_user_id,timezone,local_start_time,duration_seconds,next_start_at) SELECT $1,$2,$3,$4,$5,'UTC',$6::time,$7,$8 FROM overlaps WHERE NOT overlaps.found RETURNING id",
            &[schedule_id.clone(), guild_key.clone(), voice_channel_id.to_string(), command.channel_id.get().to_string(), user_id.to_string(), local_time, duration.to_string(), next_start.clone()],
        )?;
        if inserted.is_empty() {
            return Err("another schedule overlaps this weekly time window".to_owned());
        }
        Ok(format!(
            "毎週の予約を作成しました: id={schedule_id}, start={next_start}, channel={voice_channel_id}"
        ))
    }

    async fn handle_schedule_list(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
    ) -> Result<String, String> {
        let guild_key = self.guild_id.get().to_string();
        let user_role = resolve_command_user_role(
            ctx,
            self.guild_id,
            command.user.id,
            command.member.as_deref(),
            &self.bot_admin_user_ids,
        );
        if !matches!(user_role, UserRole::GuildAdmin | UserRole::BotAdmin) {
            return Err("schedule list requires guild admin access".to_owned());
        }
        let mut service = self.service.lock().await;
        let rows = service.store.executor.query_rows(
            "SELECT id,voice_channel_id,to_char(next_start_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),duration_seconds FROM meeting_schedules WHERE guild_id=$1 AND active=TRUE ORDER BY next_start_at LIMIT 20",
            &[guild_key],
        )?;
        if rows.is_empty() {
            return Ok("有効な予約はありません。".to_owned());
        }
        let lines = rows
            .iter()
            .map(|row| {
                format!(
                    "{}: {}, VC {}, {}分",
                    row[0].as_deref().unwrap_or("?"),
                    row[2].as_deref().unwrap_or("?"),
                    row[1].as_deref().unwrap_or("?"),
                    row[3].as_deref().unwrap_or("?").parse::<i64>().unwrap_or(0) / 60
                )
            })
            .collect::<Vec<_>>();
        Ok(lines.join("\n"))
    }

    async fn handle_schedule_cancel(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
    ) -> Result<String, String> {
        let Some(CommandDataOptionValue::String(schedule_id)) = command
            .data
            .options
            .iter()
            .find(|option| option.name == "schedule_id")
            .map(|option| &option.value)
        else {
            return Err("schedule_id is required".to_owned());
        };
        let guild_key = self.guild_id.get().to_string();
        let user_id = command.user.id.get().to_string();
        let caller_role = resolve_command_user_role(
            ctx,
            self.guild_id,
            command.user.id,
            command.member.as_deref(),
            &self.bot_admin_user_ids,
        );
        let mut service = self.service.lock().await;
        let changed = service.store.executor.execute(
            "UPDATE meeting_schedules SET active=FALSE,updated_at=NOW() WHERE id=$1 AND guild_id=$2 AND active=TRUE AND (created_by_user_id=$3 OR $4 IN ('guild_admin','bot_admin'))",
            &[schedule_id.clone(), guild_key, user_id, (match caller_role { UserRole::GuildAdmin => "guild_admin", UserRole::BotAdmin => "bot_admin", _ => "member" }).to_owned()],
        )?;
        if changed == 0 {
            return Err("schedule not found or you cannot cancel it".to_owned());
        }
        Ok(format!("予約を取り消しました: {schedule_id}"))
    }

    /// Register voice event handlers on the Call for this guild.
    /// Uses `remove_all_global_events` first to ensure a clean slate
    /// (avoids handler accumulation across consecutive recordings).
    async fn register_voice_handlers(
        &self,
        manager: &songbird::Songbird,
        ctx: &Context,
        guild_id: GuildId,
    ) {
        let call = manager.get_or_insert(guild_id);
        let mut lock = call.lock().await;
        lock.remove_all_global_events();
        let voice_handler = VoiceReceiveHandler {
            tracker: Arc::clone(&self.ssrc_tracker),
            sessions: Arc::clone(&self.sessions),
            guild_id: guild_id.get().to_string(),
            runtime: self.clone(),
            http: Arc::clone(&ctx.http),
            ctx: ctx.clone(),
        };
        lock.add_global_event(
            Event::Core(CoreEvent::SpeakingStateUpdate),
            voice_handler.clone(),
        );
        lock.add_global_event(Event::Core(CoreEvent::VoiceTick), voice_handler.clone());
        lock.add_global_event(Event::Core(CoreEvent::DriverDisconnect), voice_handler);
    }

    async fn handle_record_start(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
    ) -> Result<String, String> {
        self.reject_if_shutting_down()?;
        let guild_id = validate_command_guild(command.guild_id, self.guild_id)?;
        let voice_channel_id_u64 = resolve_user_voice_channel_id(ctx, guild_id, command.user.id);
        let caller_role = resolve_command_user_role(
            ctx,
            guild_id,
            command.user.id,
            command.member.as_deref(),
            &self.bot_admin_user_ids,
        );
        let member_roles =
            resolve_command_member_roles(ctx, guild_id, command.user.id, command.member.as_deref());
        let voice_channel_id_u64 =
            voice_channel_id_u64.ok_or_else(|| CommandError::UserNotInVoice.to_string())?;
        self.start_recording_in_channel(
            ctx,
            guild_id,
            command.user.id.get(),
            command.channel_id.get(),
            format!("{}-{}", guild_id.get(), command.id.get()),
            voice_channel_id_u64,
            caller_role,
            member_roles,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_recording_in_channel(
        &self,
        ctx: &Context,
        guild_id: GuildId,
        starter_user_id: u64,
        report_channel_id: u64,
        meeting_id: String,
        voice_channel_id_u64: u64,
        caller_role: UserRole,
        member_roles: Option<Vec<String>>,
    ) -> Result<String, String> {
        self.reject_if_shutting_down()?;
        let guild_key = guild_id.get().to_string();
        let voice_channel_name = resolve_voice_channel_name(ctx, guild_id, voice_channel_id_u64);
        let permissions = resolve_bot_permissions(
            ctx,
            guild_id,
            Some(voice_channel_id_u64),
            Some(report_channel_id),
        );

        let command_guard = self.command_gate.write().await;
        self.reject_if_shutting_down()?;
        {
            let startups = self.recording_startups.lock().await;
            if let Some(err) = recording_startup_conflict(&startups, &guild_key) {
                return Err(err.to_string());
            }
        }
        let manager = songbird::get(ctx)
            .await
            .ok_or_else(|| "songbird not initialized".to_owned())?;
        let response = {
            let mut service = self.service.lock().await;
            let role_grants = match member_roles.as_ref() {
                Some(member_roles) => service
                    .store
                    .list_rbac_role_grants_for_member_roles(&guild_key, member_roles)
                    .map_err(|err| format!("failed to authorize command: {err}"))?,
                None => Vec::new(),
            };
            authorize_runtime_rbac_permission(
                RbacPermission::RecordingStart,
                &guild_key,
                caller_role,
                member_roles.as_deref(),
                &role_grants,
                false,
            )
            .map_err(|err| err.to_string())?;
            let internal_caller_role = match caller_role {
                UserRole::BotAdmin | UserRole::GuildAdmin => caller_role,
                UserRole::StartedMeeting | UserRole::Member => UserRole::GuildAdmin,
            };
            let preflight = validate_record_start_preconditions(
                &mut service.store,
                &RecordStartRequest {
                    meeting_id: meeting_id.clone(),
                    guild_id: guild_key.clone(),
                    started_by_user_id: starter_user_id.to_string(),
                    command_channel_id: report_channel_id.to_string(),
                    user_voice_channel_id: Some(voice_channel_id_u64.to_string()),
                    user_voice_channel_name: voice_channel_name.clone(),
                    permissions,
                    caller_role: internal_caller_role,
                    effective_settings: None,
                },
            )
            .map_err(|err| err.to_string())?;
            let defaults = self.meeting_settings_defaults();
            let guild_settings = service
                .store
                .get_guild_settings_for_meeting_snapshot(&guild_key)
                .map_err(|err| err.to_string())?;
            let effective_settings =
                EffectiveMeetingSettings::resolve(&defaults, guild_settings.as_ref());
            complete_record_start_after_runtime_setup(
                &mut service,
                StartCommandInput {
                    meeting_id: meeting_id.clone(),
                    guild_id: guild_key.clone(),
                    user_id: starter_user_id.to_string(),
                    command_channel_id: report_channel_id.to_string(),
                    user_voice_channel_id: Some(voice_channel_id_u64.to_string()),
                    user_voice_channel_name: voice_channel_name,
                    permissions,
                    caller_role: internal_caller_role,
                    effective_settings: Some(effective_settings),
                },
                preflight,
            )?
        };
        {
            let mut startups = self.recording_startups.lock().await;
            startups.insert(guild_key.clone(), meeting_id.clone());
        }
        let layout =
            crate::infrastructure::workspace::MeetingWorkspaceLayout::new(&self.chunk_storage_dir);
        let workspace =
            layout.for_meeting(&guild_key, &voice_channel_id_u64.to_string(), &meeting_id);
        drop(command_guard);
        if let Err(err) = workspace.ensure_base_dirs() {
            let _command_guard = self.command_gate.write().await;
            if let Err(err_msg) = self.reject_if_shutting_down() {
                self.cleanup_failed_recording_start_before_session_locked(
                    &guild_key,
                    &meeting_id,
                    &err_msg,
                )
                .await;
                return Err(err_msg);
            }
            let err_msg = format!("failed to prepare workspace: {err}");
            // Only the DB row and startup reservation exist here; cleanup
            // terminalizes the row and clears that reservation.
            self.cleanup_failed_recording_start_before_session_locked(
                &guild_key,
                &meeting_id,
                &err_msg,
            )
            .await;
            return Err(err_msg);
        }

        let meeting_title = {
            let mut service = self.service.lock().await;
            match service.store.get_meeting(&meeting_id) {
                Ok(Some(meeting)) => meeting.title,
                Ok(None) => None,
                Err(err) => {
                    warn!(
                        meeting_id = %meeting_id,
                        error = %err,
                        "failed to cache meeting title for live transcription prompt"
                    );
                    None
                }
            }
        };

        let command_guard = self.command_gate.write().await;
        if let Err(err_msg) = self.reject_if_shutting_down() {
            self.cleanup_failed_recording_start_before_session_locked(
                &guild_key,
                &meeting_id,
                &err_msg,
            )
            .await;
            return Err(err_msg);
        }
        let setup_still_recording = {
            let mut service = self.service.lock().await;
            match service.store.find_active_meeting_by_guild(&guild_key) {
                Ok(Some(meeting)) => {
                    Ok(meeting.id == meeting_id && meeting.status == MeetingStatus::Recording)
                }
                Ok(None) => Ok(false),
                Err(err) => Err(format!(
                    "failed to verify recording after audio setup wait: {err}"
                )),
            }
        };
        let setup_still_recording = match setup_still_recording {
            Ok(setup_still_recording) => setup_still_recording,
            Err(err_msg) => {
                self.cleanup_failed_recording_start_before_session_locked(
                    &guild_key,
                    &meeting_id,
                    &err_msg,
                )
                .await;
                return Err(err_msg);
            }
        };
        if !setup_still_recording {
            self.cleanup_failed_recording_start_before_session_locked(
                &guild_key,
                &meeting_id,
                "recording no longer active after audio setup",
            )
            .await;
            return Ok(
                "参加準備中に停止処理が始まりました。停止処理の完了を待っています。".to_owned(),
            );
        }
        // The startup reservation cannot change here: command_guard is held,
        // and every clearer for this guild also takes command_gate.write().

        // Reset SSRC tracker so stale mappings from previous recordings
        // cannot mis-attribute audio when Discord reuses an SSRC value.
        {
            let _reset_guard = Arc::clone(&self.ssrc_tracker_reset_gate).lock_owned().await;
            let _voice_event_guard = self.voice_event_gate.write().await;
            let mut tracker = self.ssrc_tracker.lock().await;
            *tracker = SsrcTracker::new();
        }
        self.spawn_record_start_entitlement_observation(guild_key.clone());

        {
            let mut bases = self.live_transcription_bases.lock().await;
            bases.remove(&meeting_id);
        }
        // Insert session BEFORE joining VC so voice events aren't dropped
        {
            let mut sessions = self.sessions.lock().await;
            sessions.insert(
                guild_key.clone(),
                RecordingSession::new(
                    meeting_id.clone(),
                    MeetingChunkStorage::new(
                        workspace.clone(),
                        meeting_id.clone(),
                        self.recording_objects.clone(),
                    ),
                    ReceiverConfig::default(),
                    48_000,
                ),
            );
        }
        {
            let mut titles = self.live_transcription_titles.lock().await;
            titles.insert(meeting_id.clone(), meeting_title);
        }

        // Keep the SSRC reset gate scoped to the tracker reset only. Handler
        // registration awaits Songbird work and should not hold the reset
        // gate across that I/O; command_guard continues to serialize the
        // recording lifecycle until session/handler setup is complete. This
        // intentionally blocks concurrent stop/teardown while the local session
        // is becoming visible, but it can also wait behind Songbird's Call mutex
        // if a voice event is in flight.
        // Register handlers BEFORE voice WS connects to capture initial SSRC
        // mappings (SpeakingStateUpdate for users already speaking).
        self.register_voice_handlers(manager.as_ref(), ctx, guild_id)
            .await;
        drop(command_guard);

        let _call = {
            let channel_id = ChannelId::new(voice_channel_id_u64);
            let mut join_delay = Duration::from_millis(500);
            let mut last_err = None;
            let mut result = None;
            for attempt in 1..=3u32 {
                match timeout(
                    RECORDING_VOICE_JOIN_TIMEOUT,
                    manager.join(guild_id, channel_id),
                )
                .await
                {
                    Ok(Ok(call)) => {
                        result = Some(call);
                        break;
                    }
                    Ok(Err(err)) => {
                        let err_msg = format!("{err}");
                        warn!(
                            attempt,
                            guild_id = %guild_id.get(),
                            meeting_id = %meeting_id,
                            error = %err,
                            error_debug = ?err,
                            "voice join attempt failed"
                        );
                        last_err = Some(err_msg);
                        // Clean up partial gateway state before retrying.
                        if self
                            .cleanup_voice_join_retry_after_failed_attempt(
                                manager.as_ref(),
                                guild_id,
                                &guild_key,
                                &meeting_id,
                            )
                            .await
                            != VoiceJoinRetryCleanup::RetryCurrentSession
                        {
                            return Ok(
                                "参加再試行中に停止処理が始まりました。停止処理の完了を待っています。".to_owned(),
                            );
                        }
                        // Re-register after leave in case it cleared the Call's
                        // event handlers (defensive: Songbird docs say handlers
                        // survive leave(), but guard against implementation drift).
                        self.register_voice_handlers(manager.as_ref(), ctx, guild_id)
                            .await;
                        if attempt < 3 {
                            sleep(join_delay).await;
                            join_delay *= 2;
                        }
                    }
                    Err(_) => {
                        let err_msg = format!(
                            "timed out joining voice channel after {}ms",
                            RECORDING_VOICE_JOIN_TIMEOUT.as_millis()
                        );
                        warn!(
                            attempt,
                            guild_id = %guild_id.get(),
                            meeting_id = %meeting_id,
                            timeout_ms = RECORDING_VOICE_JOIN_TIMEOUT.as_millis(),
                            "voice join attempt timed out"
                        );
                        last_err = Some(err_msg);
                        // Clean up partial gateway state before retrying.
                        if self
                            .cleanup_voice_join_retry_after_failed_attempt(
                                manager.as_ref(),
                                guild_id,
                                &guild_key,
                                &meeting_id,
                            )
                            .await
                            != VoiceJoinRetryCleanup::RetryCurrentSession
                        {
                            return Ok(
                                "参加再試行中に停止処理が始まりました。停止処理の完了を待っています。".to_owned(),
                            );
                        }
                        // Re-register after leave in case it cleared the Call's
                        // event handlers (defensive: Songbird docs say handlers
                        // survive leave(), but guard against implementation drift).
                        self.register_voice_handlers(manager.as_ref(), ctx, guild_id)
                            .await;
                        if attempt < 3 {
                            sleep(join_delay).await;
                            join_delay *= 2;
                        }
                    }
                }
            }
            match result {
                Some(call) => call,
                None => {
                    let err_msg = last_err.expect("last_err must be set when all attempts fail");
                    error!(
                        guild_id = %guild_id.get(),
                        meeting_id = %meeting_id,
                        error = %err_msg,
                        "failed to join voice channel after 3 attempts"
                    );
                    // manager.leave() already called in the retry loop above
                    self.cleanup_failed_recording_start(&guild_key, &meeting_id, &err_msg)
                        .await;
                    return Err(err_msg);
                }
            }
        };
        let join_verification = self
            .verify_recording_start_after_join(manager.as_ref(), guild_id, &guild_key, &meeting_id)
            .await?;
        if join_verification == RecordingStartJoinVerification::AlreadyStopped {
            return Ok(
                "参加完了前に停止処理が始まりました。停止処理の完了を待っています。".to_owned(),
            );
        }

        info!(
            guild_id = %guild_id.get(),
            meeting_id = %meeting_id,
            "recording started"
        );

        let status_update = self
            .update_status_message(
                &ctx.http,
                &meeting_id,
                StatusMessageUpdate::RecordingStarted {
                    voice_channel_id: voice_channel_id_u64,
                    report_channel_id,
                },
            )
            .await;
        if let Err(err) = status_update {
            warn!(
                guild_id = %guild_id.get(),
                meeting_id = %meeting_id,
                error = %err,
                "failed to post or update status message after record start"
            );
            Ok(format!(
                "{response}\n(ステータスメッセージ更新に失敗しました: {err})"
            ))
        } else {
            Ok(response)
        }
    }

    async fn handle_record_stop(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
    ) -> Result<String, String> {
        self.reject_if_shutting_down()?;
        let guild_id = validate_command_guild(command.guild_id, self.guild_id)?;
        let caller_role = resolve_command_user_role(
            ctx,
            guild_id,
            command.user.id,
            command.member.as_deref(),
            &self.bot_admin_user_ids,
        );
        let member_roles =
            resolve_command_member_roles(ctx, guild_id, command.user.id, command.member.as_deref());
        self.stop_recording_for_user(
            ctx,
            guild_id,
            command.user.id.get().to_string(),
            caller_role,
            member_roles,
            None,
            StopReason::Manual,
            "manual stop",
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn stop_recording_for_user(
        &self,
        ctx: &Context,
        guild_id: GuildId,
        caller_user_id: String,
        caller_role: UserRole,
        member_roles: Option<Vec<String>>,
        expected_meeting_id: Option<String>,
        reason: StopReason,
        phase: &'static str,
    ) -> Result<String, String> {
        self.reject_if_shutting_down()?;
        let guild_key = guild_id.get().to_string();

        let (
            stop_result,
            summary_job_enqueued,
            summary_job_deferred,
            removed_session,
            authorized_meeting_id,
            reset_guard,
        ) = {
            let lifecycle_permit = self.recording_lifecycle_write_permit().await;
            self.reject_if_shutting_down()?;
            let mut service = self.service.lock().await;
            let meeting = service
                .store
                .find_active_meeting_by_guild(&guild_key)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| CommandError::NoActiveMeeting.to_string())?;
            if expected_meeting_id
                .as_deref()
                .is_some_and(|expected| expected != meeting.id)
            {
                return Err(CommandError::NoActiveMeeting.to_string());
            }
            let role_grants = match member_roles.as_ref() {
                Some(member_roles) => service
                    .store
                    .list_rbac_role_grants_for_member_roles(&guild_key, member_roles)
                    .map_err(|err| format!("failed to authorize command: {err}"))?,
                None => Vec::new(),
            };
            let is_meeting_starter = meeting.started_by_user_id == caller_user_id;
            authorize_runtime_rbac_permission(
                RbacPermission::RecordingStop,
                &guild_key,
                caller_role,
                member_roles.as_deref(),
                &role_grants,
                is_meeting_starter,
            )
            .map_err(|err| err.to_string())?;
            let internal_caller_role = match caller_role {
                UserRole::BotAdmin | UserRole::GuildAdmin => caller_role,
                UserRole::StartedMeeting | UserRole::Member => UserRole::StartedMeeting,
            };
            let authorized_meeting_id = meeting.id;
            drop(service);

            let request = RecordingStopTeardownRequest {
                guild_key: &guild_key,
                caller_user_id: &caller_user_id,
                caller_role: internal_caller_role,
                expected_meeting_id: &authorized_meeting_id,
                reason,
                phase,
            };
            let (stop_result, removed_session) = self
                .prepare_recording_stop_after_teardown(&lifecycle_permit, &request)
                .await
                .map_err(|err| err.to_string())?;
            let reset_guard = Arc::clone(&self.ssrc_tracker_reset_gate).lock_owned().await;
            let summary_job_enqueued = stop_result.summary_job_enqueued;
            let summary_job_deferred = stop_result.summary_job_deferred;
            let stop_result = stop_result.stop_result;
            (
                stop_result,
                summary_job_enqueued,
                summary_job_deferred,
                removed_session,
                authorized_meeting_id,
                reset_guard,
            )
        };
        self.leave_after_recording_stop(
            ctx,
            &guild_key,
            &authorized_meeting_id,
            phase,
            summary_job_deferred,
            removed_session,
            reset_guard,
        )
        .await?;

        {
            let result = stop_result;
            let meeting_id = result.meeting_id.clone();
            let outcome = result.outcome;

            if outcome == StopOutcome::Owner {
                if let Err(err) = self
                    .update_status_message(
                        &ctx.http,
                        &meeting_id,
                        StatusMessageUpdate::RecordingStopped,
                    )
                    .await
                {
                    warn!(
                        guild_id = %guild_key,
                        meeting_id = %meeting_id,
                        error = %err,
                        "failed to update status message after manual stop"
                    );
                }
                if summary_job_enqueued && self.summary_job_processing_enabled {
                    // Spawn summary processing in background — transcription and
                    // AI summarization can take minutes, far beyond the interaction
                    // response window, and should not block the command reply.
                    let handler = self.clone();
                    let http = Arc::clone(&ctx.http);
                    let shutdown_token = handler.shutdown_token.clone();
                    self.spawn_background(async move {
                        tokio::select! {
                            result = run_summary_background(&handler, Arc::clone(&http), &meeting_id) => {
                                if let Err(err) = result {
                                    error!(meeting_id = %meeting_id, error = %err, "summary background task failed");
                                }
                            }
                            _ = shutdown_token.cancelled() => {
                                debug!(meeting_id = %meeting_id, "summary background task deferred by shutdown");
                            }
                        }
                    });
                }
            }

            info!(
                guild_id = %guild_key,
                meeting_id = %result.meeting_id,
                outcome = ?outcome,
                "recording stop handled"
            );
            Ok(result.message)
        }
    }

    async fn run_summary_and_notify(
        &self,
        http: Arc<Http>,
        meeting_id: &str,
    ) -> Result<(), String> {
        let report_channel_id = match self.report_channel_id_for_meeting(meeting_id).await {
            Ok(value) => value,
            Err(err) => {
                let mut service = self.service.lock().await;
                let _ = mark_summary_meeting_failed_from_summary_state(
                    &mut service.store,
                    meeting_id,
                    err.clone(),
                );
                return Err(err);
            }
        };
        match self.process_enqueued_summary_job(&http, meeting_id).await {
            Ok(job_output) => {
                let summary_usage =
                    run_summary_job_completion_with_heartbeat(job_output, |job, output| async move {
                    self.refresh_summary_job_ownership(&job, "summary_post")
                        .await
                        .map_err(|err| match err {
                            SummaryJobRunError::Terminal(message)
                            | SummaryJobRunError::TerminalStatusUpdated(message)
                            | SummaryJobRunError::NotClaimable(message)
                            | SummaryJobRunError::RetryScheduled { message, .. } => message,
                        })?;
                    let summary_url = self.meeting_url(meeting_id);
                    let chunks = if output.chunks.iter().all(|c| c.trim().is_empty()) {
                        vec!["会議が終了しました。要約内容がありません。".to_owned()]
                    } else {
                        output.chunks
                    };
                    let chunks = match self.load_meeting(meeting_id).await {
                        Ok(meeting) => summary_chunks_with_voice_channel_metadata(&meeting, chunks),
                        Err(err) => {
                            warn!(
                                meeting_id = %meeting_id,
                                error = %err,
                                "failed to load meeting voice channel metadata for summary post"
                            );
                            chunks
                        }
                    };
                    let target_channel = self.summary_post_channel(&http, meeting_id, report_channel_id).await;
                    let post_result = match &target_channel {
                        Ok(channel_id) => post_summary_to_channel(&http, *channel_id, &chunks).await,
                        Err(err) => Err(err.clone()),
                    };
                    if let Err(err) = post_result
                    {
                        let error_message = format!("summary posting failed: {err}");
                        let exhausted = {
                            let mut service = self.service.lock().await;
                            let mut queue = self.queue.lock().await;
                            retry_summary_job_after_posting_failure(
                                &mut service.store,
                                &mut *queue,
                                meeting_id,
                                &job,
                                error_message,
                                self.summary_max_retries,
                            )
                        };
                        let exhausted =
                            exhausted.map_err(|state_err| format!("{err}; {state_err}"))?;
                        if let Err(status_err) = self
                            .update_status_message(
                                &http,
                                meeting_id,
                                StatusMessageUpdate::Failed {
                                    phase: "summary_post",
                                    error: &err,
                                },
                            )
                            .await
                        {
                            warn!(
                                meeting_id = %meeting_id,
                                error = %status_err,
                                "failed to update status message after summary posting failure"
                            );
                        }
                        if !exhausted {
                            self.spawn_summary_retry_after(
                                Arc::clone(&http),
                                meeting_id.to_owned(),
                                summary_retry_after_for_job(&job),
                            );
                        }
                        if exhausted
                            && self
                                .meeting_status_is(meeting_id, MeetingStatus::Failed)
                                .await
                        {
                            let _ = post_failure_to_report_channel(
                                &http,
                                report_channel_id,
                                meeting_id,
                                &err,
                            )
                            .await;
                        }
                        return Err(err);
                    }
                    self.refresh_summary_job_ownership(&job, "summary_post_success")
                        .await
                        .map_err(|err| match err {
                            SummaryJobRunError::Terminal(message)
                            | SummaryJobRunError::TerminalStatusUpdated(message)
                            | SummaryJobRunError::NotClaimable(message)
                            | SummaryJobRunError::RetryScheduled { message, .. } => message,
                    })?;
                    // Post meeting URL if PUBLIC_BASE_URL is configured
                    let url_notification = if let Some(ref url) = summary_url {
                        let url_msg = format!("詳細はこちら: {url}");
                        if let Err(err) = match &target_channel {
                            Ok(channel_id) => post_summary_to_channel(&http, *channel_id, &[url_msg]).await,
                            Err(err) => Err(err.clone()),
                        }
                        {
                            warn!(meeting_id = %meeting_id, error = %err, "failed to post meeting URL");
                            SummaryUrlNotification::FailedBestEffort
                        } else {
                            SummaryUrlNotification::Posted
                        }
                    } else {
                        SummaryUrlNotification::NotConfigured
                    };
                    self.refresh_summary_job_ownership(&job, "summary_post_finalize")
                        .await
                        .map_err(|err| match err {
                            SummaryJobRunError::Terminal(message)
                            | SummaryJobRunError::TerminalStatusUpdated(message)
                            | SummaryJobRunError::NotClaimable(message)
                            | SummaryJobRunError::RetryScheduled { message, .. } => message,
                        })?;
                    let status_notification = if let Err(err) = self
                        .update_status_message(
                            &http,
                            meeting_id,
                            StatusMessageUpdate::SummaryCompleted {
                                summary_url: summary_url.clone(),
                            },
                        )
                        .await
                    {
                        warn!(
                            meeting_id = %meeting_id,
                            error = %err,
                            "failed to update status message after summary completion"
                        );
                        SummaryStatusNotification::FailedBestEffort
                    } else {
                        SummaryStatusNotification::Updated
                    };
                    self.refresh_summary_job_ownership(&job, "summary_status_finalize")
                        .await
                        .map_err(|err| match err {
                            SummaryJobRunError::Terminal(message)
                            | SummaryJobRunError::TerminalStatusUpdated(message)
                            | SummaryJobRunError::NotClaimable(message)
                            | SummaryJobRunError::RetryScheduled { message, .. } => message,
                        })?;
                    // Mark meeting as Posted and job as Done only after successful posting.
                    // This order prevents data loss: if posting fails, the job stays
                    // Running and can be recovered on restart.
                    // Trade-off: if a concurrent recovery resets the status between
                    // posting and this CAS, the CAS will fail and the summary may be
                    // posted again on the next recovery cycle. Idempotent double-post
                    // is preferred over losing the summary entirely.
                    let job_id = job.id.clone();
                    let receipt = SummaryNotificationReceipt::new(
                        chunks.len(),
                        url_notification,
                        status_notification,
                    )
                    .map_err(|err| err.to_string())?;
                    let summary_job_done = {
                        let mut service = self.service.lock().await;
                        let mut queue = self.queue.lock().await;
                        complete_summary_job_after_notification(
                            &mut service.store,
                            &mut *queue,
                            &job,
                            receipt,
                        )
                        .map_err(|err| err.to_string())?
                    };
                    Ok(summary_job_done.then_some((job_id, chunks.len())))
                })
                .await?;
                if let Some((job_id, chunk_count)) = summary_usage {
                    self.record_summary_run_usage(meeting_id, &job_id, chunk_count)
                        .await;
                }
                Ok(())
            }
            Err(SummaryJobRunError::RetryScheduled {
                message,
                retry_after,
            }) => {
                self.spawn_summary_retry_after(
                    Arc::clone(&http),
                    meeting_id.to_owned(),
                    retry_after,
                );
                Err(message)
            }
            Err(SummaryJobRunError::NotClaimable(err)) => Err(err),
            Err(SummaryJobRunError::TerminalStatusUpdated(err)) => {
                if self
                    .meeting_status_is(meeting_id, MeetingStatus::Failed)
                    .await
                {
                    let _ =
                        post_failure_to_report_channel(&http, report_channel_id, meeting_id, &err)
                            .await;
                }
                Err(err)
            }
            Err(SummaryJobRunError::Terminal(err)) => {
                // process_enqueued_summary_job already handles Failed/retry status.
                // Also update the status message so users see the failure.
                if self
                    .meeting_status_is(meeting_id, MeetingStatus::Failed)
                    .await
                {
                    if let Err(status_err) = self
                        .update_status_message(
                            &http,
                            meeting_id,
                            StatusMessageUpdate::Failed {
                                phase: "summary",
                                error: &err,
                            },
                        )
                        .await
                    {
                        warn!(
                            meeting_id = %meeting_id,
                            error = %status_err,
                            "failed to update status message after summary failure"
                        );
                    }
                    let _ =
                        post_failure_to_report_channel(&http, report_channel_id, meeting_id, &err)
                            .await;
                } else {
                    debug!(
                        meeting_id = %meeting_id,
                        error = %err,
                        "summary terminal error skipped failure notification because meeting is no longer failed"
                    );
                }
                Err(err)
            }
        }
    }

    async fn post_failure_for_meeting(
        &self,
        http: &Http,
        meeting_id: &str,
        error_message: &str,
    ) -> Result<(), String> {
        let report_channel_id = self.report_channel_id_for_meeting(meeting_id).await?;
        if let Err(status_err) = self
            .update_status_message(
                http,
                meeting_id,
                StatusMessageUpdate::Failed {
                    phase: "summary",
                    error: error_message,
                },
            )
            .await
        {
            warn!(
                meeting_id = %meeting_id,
                error = %status_err,
                "failed to update status message while posting failure"
            );
        }
        post_failure_to_report_channel(http, report_channel_id, meeting_id, error_message).await
    }

    async fn record_summary_run_usage(&self, meeting_id: &str, job_id: &str, chunk_count: usize) {
        let guild_id = {
            let mut service = self.service.lock().await;
            let meeting = match service.store.get_meeting(meeting_id) {
                Ok(Some(meeting)) => meeting,
                Ok(None) => {
                    warn!(meeting_id, "meeting missing while recording summary usage");
                    return;
                }
                Err(err) => {
                    warn!(
                        meeting_id,
                        error = %err,
                        "failed to load meeting for summary usage"
                    );
                    return;
                }
            };
            let guild_id = meeting.guild_id.clone();
            let event = NewUsageEvent {
                id: format!("usage:summary_runs:{meeting_id}"),
                tenant_id: None,
                guild_id: guild_id.clone(),
                meeting_id: Some(meeting_id.to_owned()),
                job_id: Some(job_id.to_owned()),
                resource_type: Some("meeting".to_owned()),
                resource_id: Some(meeting_id.to_owned()),
                metric: UsageMetric::SummaryRuns,
                quantity: 1,
                detail_json: UsageDetailJson::new(serde_json::json!({
                    "chunk_count": chunk_count,
                    "surface": "runtime_post_success"
                }))
                .expect("usage detail must be a JSON object"),
                observed_at: Utc::now(),
            };
            if let Err(err) = service.store.append_usage_event(&event) {
                warn!(
                    meeting_id,
                    usage_event_id = %event.id,
                    error = %err,
                    "failed to append summary usage event; continuing in observe-only mode"
                );
            }
            guild_id
        };
        // Observe-only entitlement checks are intentionally asynchronous here:
        // they must not add an aggregate query to the just-finished usage write path.
        self.spawn_worker_completion_entitlement_observation(guild_id);
    }

    fn spawn_worker_completion_entitlement_observation(&self, guild_id: String) {
        let service = Arc::clone(&self.service);
        tokio::spawn(async move {
            let mut service = service.lock().await;
            crate::application::worker::observe_worker_completion_entitlement(
                &mut service.store,
                &guild_id,
            );
        });
    }

    fn spawn_record_start_entitlement_observation(&self, guild_id: String) {
        let service = Arc::clone(&self.service);
        tokio::spawn(async move {
            let mut service = service.lock().await;
            let aggregates =
                match service
                    .store
                    .aggregate_recent_usage(None, Some(&guild_id), 30 * 24 * 60 * 60)
                {
                    Ok(aggregates) => aggregates,
                    Err(err) => {
                        warn!(
                            guild_id,
                            error = %err,
                            "usage entitlement observation failed before recording start"
                        );
                        return;
                    }
                };
            let snapshot = UsageSnapshot::from_aggregates(aggregates);
            let decision = EntitlementEvaluator::observe_only()
                .evaluate(EntitlementAction::StartRecording, &snapshot);
            if decision
                .observations
                .iter()
                .any(|observation| observation.exceeded)
            {
                warn!(
                    guild_id,
                    observations = ?decision.observations,
                    "usage entitlement would exceed policy; observe-only mode allows recording"
                );
            }
        });
    }

    async fn record_asr_seconds_usage(
        &self,
        guild_id: &str,
        meeting_id: &str,
        job_id: &str,
        audio_path: &str,
        audio_input_paths: Option<Vec<String>>,
        transcription: &crate::application::summary::TranscriptionOutput,
    ) {
        let audio_path_for_read = audio_path.to_owned();
        let quantity = match tokio::task::spawn_blocking(move || {
            if let Some(paths) = audio_input_paths {
                crate::application::worker::asr_seconds_from_audio_paths(
                    paths.iter().map(String::as_str),
                )
            } else {
                crate::application::worker::asr_seconds_from_audio_path(&audio_path_for_read)
            }
        })
        .await
        {
            Ok(Ok(quantity)) => quantity,
            Ok(Err(err)) => {
                warn!(
                    meeting_id,
                    audio_path,
                    error = %err,
                    "skipping ASR usage event because audio duration is unavailable"
                );
                return;
            }
            Err(err) => {
                warn!(
                    meeting_id,
                    audio_path,
                    error = %err,
                    "skipping ASR usage event because audio duration task failed"
                );
                return;
            }
        };
        let event = NewUsageEvent {
            id: format!("usage:asr_seconds:{meeting_id}"),
            tenant_id: None,
            guild_id: guild_id.to_owned(),
            meeting_id: Some(meeting_id.to_owned()),
            job_id: Some(job_id.to_owned()),
            resource_type: Some("meeting".to_owned()),
            resource_id: Some(meeting_id.to_owned()),
            metric: UsageMetric::AsrSeconds,
            quantity,
            detail_json: UsageDetailJson::new(serde_json::json!({
                "source": "audio_duration",
                "whisper_segment_count": transcription.segments.len(),
                "surface": "runtime_transcription_success"
            }))
            .expect("usage detail must be a JSON object"),
            observed_at: Utc::now(),
        };
        let mut service = self.service.lock().await;
        if let Err(err) = service.store.append_usage_event(&event) {
            warn!(
                meeting_id,
                usage_event_id = %event.id,
                error = %err,
                "failed to append ASR usage event; continuing in observe-only mode"
            );
        }
    }

    async fn report_channel_id_for_meeting(&self, meeting_id: &str) -> Result<u64, String> {
        let metadata = self.status_message_metadata(meeting_id).await?;
        metadata.report_channel_id.parse::<u64>().map_err(|err| {
            format!(
                "invalid report channel id: meeting_id={meeting_id}, value={}, error={err}",
                metadata.report_channel_id
            )
        })
    }

    async fn summary_post_channel(
        &self,
        http: &Http,
        meeting_id: &str,
        fallback_channel_id: u64,
    ) -> Result<u64, String> {
        let mut service = self.service.lock().await;
        let meeting = service.store.get_meeting(meeting_id).ok().flatten();
        let Some(meeting) = meeting else {
            return Ok(fallback_channel_id);
        };
        let enabled = service
            .store
            .get_guild_settings_for_meeting_snapshot(&meeting.guild_id)
            .ok()
            .flatten()
            .and_then(|settings| settings.summary_in_status_thread)
            .unwrap_or(false);
        if !enabled {
            return Ok(fallback_channel_id);
        }
        let Ok(metadata) = service.store.get_status_message_metadata(meeting_id) else {
            return Ok(fallback_channel_id);
        };
        let existing_thread_id = metadata.summary_thread_id;
        let (Some(status_channel), Some(status_message)) = (
            metadata.status_message_channel_id,
            metadata.status_message_id,
        ) else {
            return Ok(fallback_channel_id);
        };
        drop(service);
        let thread_id = match ensure_summary_thread(
            http,
            &status_channel,
            &status_message,
            meeting_id,
            existing_thread_id,
        )
        .await
        {
            Ok(thread_id) => thread_id,
            Err(err) => {
                warn!(meeting_id, error = %err, "failed to create summary thread; posting to report channel");
                return Ok(fallback_channel_id);
            }
        };
        let mut service = self.service.lock().await;
        if let Err(err) = service
            .store
            .set_summary_thread_id(meeting_id, thread_id.to_string())
        {
            warn!(meeting_id, error = %err, "failed to save summary thread id; reusing created thread");
        }
        Ok(thread_id)
    }

    async fn load_meeting(&self, meeting_id: &str) -> Result<StoredMeeting, String> {
        let mut service = self.service.lock().await;
        service
            .store
            .get_meeting(meeting_id)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("meeting not found: meeting_id={meeting_id}"))
    }

    async fn meeting_status_is(&self, meeting_id: &str, status: MeetingStatus) -> bool {
        let mut service = self.service.lock().await;
        service
            .store
            .get_meeting(meeting_id)
            .ok()
            .flatten()
            .is_some_and(|meeting| meeting.status == status)
    }

    async fn refresh_summary_job_ownership(
        &self,
        job: &Job,
        phase: &str,
    ) -> Result<(), SummaryJobRunError> {
        let mut queue = self.queue.lock().await;
        match queue.heartbeat(job) {
            Ok(()) => Ok(()),
            Err(err @ crate::infrastructure::queue::QueueError::Backend(_)) => {
                warn!(
                    job_id = %job.id,
                    meeting_id = %job.meeting_id,
                    phase,
                    error = %err,
                    "summary job ownership heartbeat failed due to backend error"
                );
                Err(SummaryJobRunError::Terminal(err.to_string()))
            }
            Err(err) => {
                warn!(
                    job_id = %job.id,
                    meeting_id = %job.meeting_id,
                    phase,
                    error = %err,
                    "summary job ownership lost"
                );
                Err(SummaryJobRunError::NotClaimable(format!(
                    "summary job ownership lost during {phase}: {err}"
                )))
            }
        }
    }

    fn workspace_for_meeting(
        &self,
        meeting: &StoredMeeting,
    ) -> crate::infrastructure::workspace::MeetingWorkspacePaths {
        crate::infrastructure::workspace::MeetingWorkspaceLayout::new(&self.chunk_storage_dir)
            .for_meeting(&meeting.guild_id, &meeting.voice_channel_id, &meeting.id)
    }

    async fn process_enqueued_summary_job(
        &self,
        http: &Http,
        meeting_id: &str,
    ) -> Result<RuntimeSummaryJobOutput, SummaryJobRunError> {
        let effective_settings = self.effective_settings_for_meeting(meeting_id).await?;
        let whisper = self
            .whisper_client(&effective_settings)
            .map_err(|err| SummaryJobRunError::Terminal(err.to_string()))?;
        let summary_client = build_summary_client(SummaryClientConfig {
            harness: self.summary_harness,
            model: self.summary_model.clone(),
            provider: self.summary_provider,
            api_key: self.summary_api_key.clone(),
            auth_file: self.summary_auth_file.clone().map(std::path::PathBuf::from),
            retry_policy: self.integration_retry_policy,
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
            discord_bot_token: Some(self.discord_bot_token.clone()),
            discord_guild_id: Some(self.discord_guild_id.clone()),
        })
        .map_err(|err| SummaryJobRunError::Terminal(err.to_string()))?;
        let job_id = format!("summary-{meeting_id}");
        let meeting = self.load_meeting(meeting_id).await?;
        let workspace = self.workspace_for_meeting(&meeting);
        workspace
            .ensure_base_dirs()
            .map_err(|err| format!("failed to prepare workspace: {err}"))?;
        let claimed_job = {
            let mut queue = self.queue.lock().await;
            let claimed_job = queue.claim_by_id(&job_id).map_err(|err| err.to_string())?;
            if claimed_job.is_none() {
                match recovery_existing_summary_job_claim_state(&mut queue, &job_id, meeting_id) {
                    RecoverySummaryJobClaimState::Delayed { next_run_at } => {
                        return Err(SummaryJobRunError::RetryScheduled {
                            message: format!("summary job is not due yet for job_id={job_id}"),
                            retry_after: duration_until_utc(next_run_at),
                        });
                    }
                    RecoverySummaryJobClaimState::Busy | RecoverySummaryJobClaimState::Terminal => {
                        return Err(SummaryJobRunError::NotClaimable(format!(
                            "summary job is already owned or terminal for job_id={job_id}"
                        )));
                    }
                    RecoverySummaryJobClaimState::Claimable
                    | RecoverySummaryJobClaimState::Unavailable => {}
                }
            }
            claimed_job
        };
        let Some(claimed_job) = claimed_job else {
            return Err(SummaryJobRunError::Terminal(format!(
                "summary job was not available for job_id={job_id}"
            )));
        };
        let claimed_job = validate_claimed_summary_job(claimed_job, meeting_id)?;

        let heartbeat_guard = spawn_summary_job_heartbeat(
            &claimed_job,
            Arc::clone(&self.queue),
            self.shutdown_token.clone(),
            SUMMARY_JOB_HEARTBEAT_INTERVAL,
        );

        let final_segments = {
            let mut service = self.service.lock().await;
            match load_final_transcript_segments(&mut service.store.executor, &meeting.id) {
                Ok(value) => value,
                Err(err) => {
                    warn!(
                        meeting_id = %meeting.id,
                        error = %err,
                        "failed to load existing final transcript segments; final transcription will rebuild from audio or live rows"
                    );
                    Vec::new()
                }
            }
        };
        let recovered_from_final_segments = !final_segments.is_empty();
        enum SummaryInputSource {
            FinalTranscript,
            Audio {
                meeting_dir: PathBuf,
                completed_live_chunks: Vec<ProcessedAudioChunk>,
                s3_manifest: Option<Vec<AudioChunkManifestEntry>>,
            },
        }
        let (audio_path, live_segments, summary_input_source) = if recovered_from_final_segments {
            (
                workspace
                    .audio_dir()
                    .join("mixdown.wav")
                    .to_string_lossy()
                    .to_string(),
                Vec::new(),
                SummaryInputSource::FinalTranscript,
            )
        } else {
            let primary_dir = workspace.audio_dir();
            let legacy_dir = crate::infrastructure::workspace::MeetingWorkspaceLayout::new(
                &self.chunk_storage_dir,
            )
            .legacy_meeting_dir(&meeting.id);
            let audio_dir = match recoverable_audio_dir_with_legacy_fallback(
                primary_dir.clone(),
                legacy_dir.clone(),
            ) {
                Ok(Some(audio_dir)) => audio_dir,
                Ok(None) => {
                    let err_string = format!(
                        "no non-empty audio chunks found for meeting {} in {} or {}",
                        meeting.id,
                        primary_dir.display(),
                        legacy_dir.display()
                    );
                    let mut queue = self.queue.lock().await;
                    let exhausted = retry_claimed_summary_job(
                        &mut *queue,
                        &claimed_job,
                        err_string.clone(),
                        self.summary_max_retries,
                        "audio_discovery",
                    );
                    drop(queue);
                    if exhausted {
                        let mut service = self.service.lock().await;
                        let _ = mark_summary_meeting_failed_from_summary_state(
                            &mut service.store,
                            &claimed_job.meeting_id,
                            err_string.clone(),
                        );
                        return Err(SummaryJobRunError::Terminal(err_string));
                    }
                    return Err(retry_scheduled_error(&claimed_job, err_string));
                }
                Err(err) => {
                    let err_string = format!("audio discovery failed: {err}");
                    let mut queue = self.queue.lock().await;
                    let exhausted = retry_claimed_summary_job(
                        &mut *queue,
                        &claimed_job,
                        err_string.clone(),
                        self.summary_max_retries,
                        "audio_discovery",
                    );
                    drop(queue);
                    if exhausted {
                        let mut service = self.service.lock().await;
                        let _ = mark_summary_meeting_failed_from_summary_state(
                            &mut service.store,
                            &claimed_job.meeting_id,
                            err_string.clone(),
                        );
                        return Err(SummaryJobRunError::Terminal(err_string));
                    }
                    return Err(retry_scheduled_error(&claimed_job, err_string));
                }
            };
            let meeting_dir = audio_dir.path;
            if audio_dir.is_legacy {
                warn!(
                    meeting_id = %meeting.id,
                    path = %meeting_dir.display(),
                    "falling back to legacy mixdown path"
                );
            }
            // Keep final-ASR inputs bounded by preparing one staged WAV at a
            // time. The S3 scanner also enforces the aggregate object-store
            // upload budget; local ASR only needs the per-chunk and span caps.
            let s3_manifest = if self.recording_objects.is_some() {
                match scan_chunk_manifest(&meeting_dir) {
                    Ok(manifest) => Some(manifest),
                    Err(err) => {
                        let err_string = format!("S3 manifest failed: {err}");
                        let mut queue = self.queue.lock().await;
                        let exhausted = retry_claimed_summary_job(
                            &mut *queue,
                            &claimed_job,
                            err_string.clone(),
                            self.summary_max_retries,
                            "transcription_manifest",
                        );
                        drop(queue);
                        if exhausted {
                            let mut service = self.service.lock().await;
                            let _ = mark_summary_meeting_failed_from_summary_state(
                                &mut service.store,
                                &claimed_job.meeting_id,
                                err_string.clone(),
                            );
                            return Err(SummaryJobRunError::Terminal(err_string));
                        }
                        return Err(retry_scheduled_error(&claimed_job, err_string));
                    }
                }
            } else {
                match scan_mixdown_chunk_manifest(&meeting_dir) {
                    Ok(manifest) => Some(manifest),
                    Err(err) => {
                        let err_string = format!("audio manifest failed: {err}");
                        let mut queue = self.queue.lock().await;
                        let exhausted = retry_claimed_summary_job(
                            &mut *queue,
                            &claimed_job,
                            err_string.clone(),
                            self.summary_max_retries,
                            "transcription_manifest",
                        );
                        drop(queue);
                        if exhausted {
                            let mut service = self.service.lock().await;
                            let _ = mark_summary_meeting_failed_from_summary_state(
                                &mut service.store,
                                &claimed_job.meeting_id,
                                err_string.clone(),
                            );
                            return Err(SummaryJobRunError::Terminal(err_string));
                        }
                        return Err(retry_scheduled_error(&claimed_job, err_string));
                    }
                }
            };
            // This artifact remains available for playback; S3 final ASR uses
            // the manifest-built per-chunk inputs below, never this mixdown.
            let audio_path = if self.recording_objects.is_some() {
                meeting_dir
                    .join("mixdown.wav")
                    .to_string_lossy()
                    .to_string()
            } else {
                match merge_user_chunks_to_mixdown(
                    &meeting_dir,
                    effective_settings.whisper_resample_to_16k,
                ) {
                    Ok(path) => path,
                    Err(err) => {
                        let err_string = format!("merge failed: {err}");
                        let mut queue = self.queue.lock().await;
                        let exhausted = retry_claimed_summary_job(
                            &mut *queue,
                            &claimed_job,
                            err_string.clone(),
                            self.summary_max_retries,
                            "merge",
                        );
                        drop(queue);
                        if exhausted {
                            let mut service = self.service.lock().await;
                            let _ = mark_summary_meeting_failed_from_summary_state(
                                &mut service.store,
                                &claimed_job.meeting_id,
                                err_string.clone(),
                            );
                            return Err(SummaryJobRunError::Terminal(err_string));
                        }
                        return Err(retry_scheduled_error(&claimed_job, err_string));
                    }
                }
            };

            let final_timeline_base_ms = match &s3_manifest {
                Some(chunks) => Some(manifest_meeting_start_ms(chunks)),
                None => match load_chunks(&meeting_dir) {
                    Ok(chunks) => Some(compute_meeting_start_ms(&chunks)),
                    Err(err) => {
                        warn!(
                            meeting_id = %meeting.id,
                            error = %err,
                            "failed to compute final transcript timeline base; live transcript rows will not be timeline-adjusted"
                        );
                        None
                    }
                },
            };

            let (live_segments, completed_live_chunks) = {
                let mut service = self.service.lock().await;
                let mut live_segments = match load_live_transcript_segments(
                    &mut service.store.executor,
                    &meeting.id,
                    final_timeline_base_ms,
                ) {
                    Ok(value) => value,
                    Err(err) => {
                        warn!(
                            meeting_id = %meeting.id,
                            error = %err,
                            "failed to load live transcript segments; final transcription will process all audio"
                        );
                        Vec::new()
                    }
                };
                let completed_live_chunks = if live_segments.is_empty() {
                    Vec::new()
                } else {
                    match load_completed_live_transcription_chunks(
                        &mut service.store.executor,
                        &meeting.id,
                    ) {
                        Ok(value) => value,
                        Err(err) => {
                            warn!(
                                meeting_id = %meeting.id,
                                error = %err,
                                "failed to load completed live chunks; final transcription will process all audio"
                            );
                            live_segments.clear();
                            Vec::new()
                        }
                    }
                };
                (live_segments, completed_live_chunks)
            };

            (
                audio_path,
                live_segments,
                SummaryInputSource::Audio {
                    meeting_dir,
                    completed_live_chunks,
                    s3_manifest,
                },
            )
        };

        if recovered_from_final_segments {
            debug!(
                meeting_id = %claimed_job.meeting_id,
                "recovered final transcript rows before audio merge"
            );
        }

        let speaker_audio = match match &summary_input_source {
            SummaryInputSource::FinalTranscript => Ok(Vec::new()),
            SummaryInputSource::Audio {
                meeting_dir: _,
                completed_live_chunks,
                s3_manifest: Some(manifest),
            } => {
                let manifest = manifest.clone();
                let completed_live_chunks = completed_live_chunks.clone();
                let resample = effective_settings.whisper_resample_to_16k;
                match tokio::task::spawn_blocking(move || {
                    prepare_manifest_asr_inputs(&manifest, &completed_live_chunks, resample)
                })
                .await
                {
                    Ok(result) => result,
                    Err(err) => Err(format!("manifest ASR input task failed: {err}")),
                }
            }
            SummaryInputSource::Audio {
                meeting_dir,
                completed_live_chunks,
                s3_manifest: None,
            } if completed_live_chunks.is_empty() => {
                let meeting_dir = meeting_dir.clone();
                let resample = effective_settings.whisper_resample_to_16k;
                match tokio::task::spawn_blocking(move || {
                    build_speaker_audio_inputs(&meeting_dir, resample)
                })
                .await
                {
                    Ok(result) => result,
                    Err(err) => Err(format!("speaker audio input task failed: {err}")),
                }
            }
            SummaryInputSource::Audio {
                meeting_dir,
                completed_live_chunks,
                s3_manifest: None,
            } => {
                let meeting_dir = meeting_dir.clone();
                let completed_live_chunks = completed_live_chunks.clone();
                let resample = effective_settings.whisper_resample_to_16k;
                match tokio::task::spawn_blocking(move || {
                    build_speaker_audio_inputs_excluding_processed_chunks(
                        &meeting_dir,
                        resample,
                        &completed_live_chunks,
                    )
                })
                .await
                {
                    Ok(result) => result,
                    Err(err) => Err(format!("speaker audio input task failed: {err}")),
                }
            }
        } {
            Ok(value) => value,
            Err(err) => {
                let mut queue = self.queue.lock().await;
                let exhausted = retry_claimed_summary_job(
                    &mut *queue,
                    &claimed_job,
                    err.to_string(),
                    self.summary_max_retries,
                    "transcription_input",
                );
                drop(queue);
                if exhausted {
                    let mut service = self.service.lock().await;
                    let _ = mark_summary_meeting_failed_from_summary_state(
                        &mut service.store,
                        &claimed_job.meeting_id,
                        err.to_string(),
                    );
                    drop(service);
                    if let Err(status_err) = self
                        .update_status_message(
                            http,
                            &claimed_job.meeting_id,
                            StatusMessageUpdate::Failed {
                                phase: "transcription_input",
                                error: &err,
                            },
                        )
                        .await
                    {
                        warn!(
                            meeting_id = %claimed_job.meeting_id,
                            error = %status_err,
                            "failed to update status message after speaker audio error"
                        );
                    }
                    return Err(SummaryJobRunError::Terminal(err));
                }
                return Err(retry_scheduled_error(&claimed_job, err.to_string()));
            }
        };

        // Transcription inputs may exclude chunks live transcription already
        // handled (written under `transcription_speakers/`), but playback —
        // local speakers/ serving and the object store alike — needs the
        // complete per-speaker set. Build it separately so partial audio
        // never lands under `speakers/`.
        let playback_speaker_dir: Option<PathBuf> = match &summary_input_source {
            SummaryInputSource::Audio {
                s3_manifest: Some(_),
                ..
            } if self.recording_objects.is_some() => None,
            SummaryInputSource::Audio {
                completed_live_chunks,
                ..
            } if completed_live_chunks.is_empty() => None,
            SummaryInputSource::Audio { meeting_dir, .. } => Some(meeting_dir.clone()),
            SummaryInputSource::FinalTranscript => {
                // Recovered meetings may still have their chunk staging dir;
                // build playback files from whatever remains.
                Some(workspace.audio_dir())
            }
        };
        let playback_speaker_paths: Vec<PathBuf> =
            match (&summary_input_source, playback_speaker_dir) {
                (
                    SummaryInputSource::Audio {
                        s3_manifest: Some(_),
                        ..
                    },
                    _,
                ) if self.recording_objects.is_some() => Vec::new(),
                (_, None) => speaker_audio
                    .iter()
                    .map(|input| PathBuf::from(&input.audio_path))
                    .collect(),
                (_, Some(meeting_dir)) => match build_speaker_audio_inputs(
                    &meeting_dir,
                    effective_settings.whisper_resample_to_16k,
                ) {
                    Ok(outputs) => outputs
                        .iter()
                        .map(|input| PathBuf::from(&input.audio_path))
                        .collect(),
                    Err(err) => {
                        warn!(
                            meeting_id = %claimed_job.meeting_id,
                            error = %err,
                            "failed to build complete speaker playback files"
                        );
                        Vec::new()
                    }
                },
            };

        let mut upload_receipts = HashMap::new();
        // Under the s3 backend, mirror the playback artifacts (mixdown +
        // per-speaker wavs) to the object store. Uploads are queued in the
        // background; a missing local file or enqueue failure only warns —
        // the local copy is still authoritative for this run.
        if let Some(objects) = &self.recording_objects {
            let artifact_paths = std::iter::once(std::path::Path::new(&audio_path))
                .filter(|path| path.is_file())
                .chain(playback_speaker_paths.iter().map(|path| path.as_path()));
            for path in artifact_paths {
                match objects
                    .upload_file_with_receipt_async(path, "audio/wav")
                    .await
                {
                    Ok(Some(receipt)) => {
                        upload_receipts.insert(path.to_path_buf(), receipt);
                    }
                    Ok(None) => warn!(
                        meeting_id = %claimed_job.meeting_id,
                        path = %path.display(),
                        "recording artifact missing locally; skipping object upload"
                    ),
                    Err(err) => warn!(
                        meeting_id = %claimed_job.meeting_id,
                        path = %path.display(),
                        error = %err,
                        "failed to queue recording artifact upload"
                    ),
                }
            }
        }

        let request = crate::application::summary::SummaryRequest {
            meeting_id: claimed_job.meeting_id.clone(),
            guild_id: meeting.guild_id.clone(),
            report_channel_id: meeting.report_channel_id.clone(),
            voice_channel_id: meeting.voice_channel_id.clone(),
            voice_channel_name: meeting.voice_channel_name.clone(),
            title: meeting.title.clone(),
            started_at: meeting.started_at,
            stopped_at: meeting.stopped_at,
            duration_seconds: meeting.duration_seconds,
            speaker_audio,
            audio_path,
            language: effective_settings.whisper_language.clone(),
            workspace: workspace.clone(),
        };

        // Phase 1: Transcription (mutex held only for status update)
        self.refresh_summary_job_ownership(&claimed_job, "transcription_start")
            .await?;
        if let Err(cas_err) = {
            let mut service = self.service.lock().await;
            service.store.set_meeting_status(
                &claimed_job.meeting_id,
                MeetingStatus::Transcribing,
                Some(MeetingStatus::Stopping),
            )
        } {
            let mut queue = self.queue.lock().await;
            return Err(handle_summary_status_transition_failure(
                &mut *queue,
                &claimed_job,
                cas_err,
                "Stopping->Transcribing",
            ));
        }

        if let Err(err) = self
            .update_status_message(
                http,
                &claimed_job.meeting_id,
                StatusMessageUpdate::SummaryStarted,
            )
            .await
        {
            warn!(
                meeting_id = %claimed_job.meeting_id,
                error = %err,
                "failed to update status message at summary start"
            );
        }

        let has_completed_live_chunks = matches!(
            &summary_input_source,
            SummaryInputSource::Audio {
                completed_live_chunks,
                ..
            } if !completed_live_chunks.is_empty()
        );
        let require_s3_chunk_sources = self.recording_objects.is_some()
            && matches!(
                &summary_input_source,
                SummaryInputSource::Audio {
                    s3_manifest: Some(_),
                    ..
                }
            );
        let transcription = if matches!(&summary_input_source, SummaryInputSource::FinalTranscript)
        {
            crate::application::summary::build_transcription_output(final_segments.clone())
        } else if request.speaker_audio.is_empty() && has_completed_live_chunks {
            crate::application::summary::build_transcription_output(live_segments.clone())
        } else {
            tokio::task::block_in_place(|| {
                let s3_sources = if let Some(objects) = &self.recording_objects {
                    (|| {
                        let mut sources = HashMap::new();
                        if request.speaker_audio.is_empty()
                            && let Some(source) = durable_s3_audio_source(
                                objects,
                                Path::new(&request.audio_path),
                                None,
                                None,
                                upload_receipts.remove(Path::new(&request.audio_path)),
                                false,
                                false,
                            )
                            .map_err(|err| {
                                crate::application::summary::SummaryError::SummaryEngine(
                                    err.to_string(),
                                )
                            })?
                        {
                            sources.insert(PathBuf::from(&request.audio_path), source);
                        }
                        for speaker in &request.speaker_audio {
                            let source = durable_s3_audio_source(
                                objects,
                                Path::new(&speaker.audio_path),
                                Some(speaker.speaker_id.clone()),
                                Some(speaker.offset_ms),
                                upload_receipts.remove(Path::new(&speaker.audio_path)),
                                Path::new(&speaker.audio_path)
                                    .parent()
                                    .and_then(Path::file_name)
                                    .is_none_or(|name| name != "transcription_chunks"),
                                require_s3_chunk_sources,
                            )
                            .map_err(|err| {
                                crate::application::summary::SummaryError::SummaryEngine(
                                    err.to_string(),
                                )
                            })?;
                            if require_s3_chunk_sources && source.is_none() {
                                return Err(
                                    crate::application::summary::SummaryError::SummaryEngine(
                                        format!(
                                            "S3 final ASR chunk is not durable: {}",
                                            speaker.audio_path
                                        ),
                                    ),
                                );
                            }
                            if let Some(source) = source {
                                sources.insert(PathBuf::from(&speaker.audio_path), source);
                            }
                        }
                        Ok::<_, crate::application::summary::SummaryError>(sources)
                    })()
                } else {
                    Ok(HashMap::new())
                };
                s3_sources.and_then(|sources| {
                    crate::application::summary::run_transcription_with_s3_sources(
                        &whisper, &request, &sources,
                    )
                })
            })
            .and_then(|mut output| {
                if live_segments.is_empty() {
                    return Ok(output);
                }
                output.segments.extend(live_segments.clone());
                sort_transcript_segments(&mut output.segments);
                crate::application::summary::build_transcription_output(output.segments)
            })
        };

        let mut transcription = match transcription {
            Ok(t) => t,
            Err(err) => {
                let err_string = err.to_string();
                let retry_result = {
                    let mut service = self.service.lock().await;
                    let mut queue = self.queue.lock().await;
                    retry_summary_job_after_transcribing_phase_failure(
                        &mut service.store,
                        &mut *queue,
                        &claimed_job,
                        err_string.clone(),
                        self.summary_max_retries,
                        "transcription",
                        MeetingStatus::Transcribing,
                    )
                };
                let exhausted = match retry_result {
                    Ok(exhausted) => exhausted,
                    Err(retry_err) => {
                        warn!(
                            meeting_id = %claimed_job.meeting_id,
                            error = %retry_err,
                            "failed to update transcription retry state"
                        );
                        true
                    }
                };
                if exhausted
                    && self
                        .meeting_status_is(&claimed_job.meeting_id, MeetingStatus::Failed)
                        .await
                    && let Err(status_err) = self
                        .update_status_message(
                            http,
                            &claimed_job.meeting_id,
                            StatusMessageUpdate::Failed {
                                phase: "transcription",
                                error: &err_string,
                            },
                        )
                        .await
                {
                    warn!(
                        meeting_id = %claimed_job.meeting_id,
                        error = %status_err,
                        "failed to update status message after transcription failure"
                    );
                }
                if exhausted {
                    return Err(SummaryJobRunError::TerminalStatusUpdated(err_string));
                }
                return Err(retry_scheduled_error(&claimed_job, err_string));
            }
        };

        if !recovered_from_final_segments {
            let audio_input_paths = match &summary_input_source {
                SummaryInputSource::Audio {
                    s3_manifest: Some(manifest),
                    completed_live_chunks,
                    ..
                } => Some(manifest_asr_usage_audio_paths(
                    manifest,
                    completed_live_chunks,
                    &request.speaker_audio,
                )),
                _ => None,
            };
            self.record_asr_seconds_usage(
                &meeting.guild_id,
                &claimed_job.meeting_id,
                &claimed_job.id,
                &request.audio_path,
                audio_input_paths,
                &transcription,
            )
            .await;
        }

        if recovered_from_final_segments {
            debug!(
                meeting_id = %claimed_job.meeting_id,
                "skipping VC text enrichment because final transcript rows were recovered for retry"
            );
        } else if let (Some(started_at), Some(stopped_at)) =
            (meeting.started_at, meeting.stopped_at)
        {
            match fetch_vc_text_messages(http, &meeting.voice_channel_id, started_at, stopped_at)
                .await
            {
                Ok(messages) => {
                    let started_at_ms = started_at.timestamp_millis();
                    let mut vc_segments = Vec::with_capacity(messages.len());
                    for msg in messages {
                        let delta_ms = msg.timestamp_ms.saturating_sub(started_at_ms);
                        let start_ms = delta_ms.max(0) as u64;
                        vc_segments.push(TranscriptSegment {
                            speaker_id: msg.speaker_id,
                            start_ms,
                            end_ms: start_ms.saturating_add(1),
                            text: msg.text,
                            confidence: None,
                            is_noisy: false,
                            source: TranscriptSource::VcText,
                            merged_count: 1,
                        });
                    }
                    if !vc_segments.is_empty() {
                        transcription.segments.extend(vc_segments);
                        sort_transcript_segments(&mut transcription.segments);
                        transcription.segments = normalize_segments(
                            &transcription.segments,
                            NormalizationConfig::default(),
                        );
                        let masked = crate::domain::privacy::mask_pii(&render_for_summary(
                            &transcription.segments,
                            None,
                        ));
                        transcription.transcript_for_summary = masked.text;
                        transcription.masking_stats = masked.stats;
                    }
                }
                Err(err) => warn_and_fallback_on_vc_text_error(&claimed_job.meeting_id, &err),
            }
        } else {
            warn!(
                meeting_id = %claimed_job.meeting_id,
                started_at = %meeting.started_at.is_some(),
                stopped_at = %meeting.stopped_at.is_some(),
                "skipping VC text fetch: meeting timestamps unavailable"
            );
        }

        self.refresh_summary_job_ownership(&claimed_job, "transcript_persist")
            .await?;
        if let Err(err) = {
            let mut service = self.service.lock().await;
            persist_transcript_segments(
                &mut service.store.executor,
                &claimed_job.meeting_id,
                &transcription.segments,
            )
        } {
            let err = match err {
                TranscriptPersistError::Validation(message) => {
                    warn!(
                        meeting_id = %claimed_job.meeting_id,
                        error = %message,
                        "invalid transcript segment timestamps; failing summary job without retry"
                    );
                    {
                        let mut service = self.service.lock().await;
                        let mut queue = self.queue.lock().await;
                        let _ = queue.mark_failed(&claimed_job, message.clone());
                        let _ = mark_summary_meeting_failed_from_summary_state(
                            &mut service.store,
                            &claimed_job.meeting_id,
                            message.clone(),
                        );
                    }
                    if let Err(status_err) = self
                        .update_status_message(
                            http,
                            &claimed_job.meeting_id,
                            StatusMessageUpdate::Failed {
                                phase: "transcript_persist",
                                error: &message,
                            },
                        )
                        .await
                    {
                        warn!(
                            meeting_id = %claimed_job.meeting_id,
                            error = %status_err,
                            "failed to update status message after transcript validation failure"
                        );
                    }
                    return Err(SummaryJobRunError::TerminalStatusUpdated(message));
                }
                TranscriptPersistError::Database(message) => message,
            };
            warn!(
                meeting_id = %claimed_job.meeting_id,
                error = %err,
                "failed to persist transcript segments"
            );
            let retry_result = {
                let mut service = self.service.lock().await;
                let mut queue = self.queue.lock().await;
                retry_summary_job_after_transcribing_phase_failure(
                    &mut service.store,
                    &mut *queue,
                    &claimed_job,
                    err.clone(),
                    self.summary_max_retries,
                    "transcript_persist",
                    MeetingStatus::Transcribing,
                )
            };
            let exhausted = match retry_result {
                Ok(exhausted) => exhausted,
                Err(retry_err) => {
                    warn!(
                        meeting_id = %claimed_job.meeting_id,
                        error = %retry_err,
                        "failed to update transcript persist retry state"
                    );
                    true
                }
            };
            if exhausted
                && self
                    .meeting_status_is(&claimed_job.meeting_id, MeetingStatus::Failed)
                    .await
                && let Err(status_err) = self
                    .update_status_message(
                        http,
                        &claimed_job.meeting_id,
                        StatusMessageUpdate::Failed {
                            phase: "transcript_persist",
                            error: &err,
                        },
                    )
                    .await
            {
                warn!(
                    meeting_id = %claimed_job.meeting_id,
                    error = %status_err,
                    "failed to update status message after transcript persist failure"
                );
            }
            if exhausted {
                return Err(SummaryJobRunError::TerminalStatusUpdated(err));
            }
            return Err(retry_scheduled_error(&claimed_job, err));
        }

        // The final transcript is durable, so ASR-only derived audio can go;
        // a retry regenerates it from the recorded chunks. Best-effort. A
        // recovered run (final transcript already stored) also sweeps the
        // primary and legacy directories left by an interrupted earlier run.
        let cleanup_dirs: Vec<PathBuf> = match &summary_input_source {
            SummaryInputSource::Audio { meeting_dir, .. } => vec![meeting_dir.clone()],
            SummaryInputSource::FinalTranscript => vec![
                workspace.audio_dir(),
                crate::infrastructure::workspace::MeetingWorkspaceLayout::new(
                    &self.chunk_storage_dir,
                )
                .legacy_meeting_dir(&meeting.id),
            ],
        };
        let cleanup_meeting_id = claimed_job.meeting_id.clone();
        let cleanup_objects = self.recording_objects.clone();
        match tokio::task::spawn_blocking(move || {
            for dir in cleanup_dirs {
                // The ASR-ready WAVs were mirrored to the object store for the
                // endpoint to read; drop those copies along with the local ones.
                if let Some(objects) = &cleanup_objects
                    && let Some(prefix) = objects.object_prefix(&dir.join("transcription_chunks"))
                    && let Err(err) = objects.delete_objects_under(&prefix)
                {
                    warn!(
                        meeting_id = %cleanup_meeting_id,
                        error = %err,
                        "failed to remove ASR intermediate objects"
                    );
                }
                if let Err(err) = crate::audio::meeting_audio::remove_asr_intermediates(&dir) {
                    warn!(
                        meeting_id = %cleanup_meeting_id,
                        error = %err,
                        "failed to remove ASR intermediate audio"
                    );
                }
            }
        })
        .await
        {
            Ok(()) => {}
            Err(err) => warn!(
                meeting_id = %claimed_job.meeting_id,
                error = %err,
                "ASR intermediate cleanup task failed"
            ),
        }

        // Persist successful ASR before rebuilding playback-only PCM artifacts.
        // Large S3-backed meetings can exhaust memory while mixing down, so a
        // retry must be able to recover the completed transcript without
        // repeating Whisper inference. Recovery re-discovers the audio source
        // because the resolved primary/legacy path is not stored with transcript rows.
        if let Some(objects) = &self.recording_objects {
            let (playback_dir, primary_dir, legacy_dir) = match &summary_input_source {
                SummaryInputSource::Audio { meeting_dir, .. } => {
                    (Some(meeting_dir.clone()), None, None)
                }
                SummaryInputSource::FinalTranscript => (
                    None,
                    Some(workspace.audio_dir()),
                    Some(
                        crate::infrastructure::workspace::MeetingWorkspaceLayout::new(
                            &self.chunk_storage_dir,
                        )
                        .legacy_meeting_dir(&meeting.id),
                    ),
                ),
            };
            let resample = effective_settings.whisper_resample_to_16k;
            let artifacts = tokio::task::spawn_blocking(move || {
                let playback_dir = match playback_dir {
                    Some(playback_dir) => playback_dir,
                    None => final_transcript_playback_dir(
                        primary_dir.expect("recovered transcript has primary workspace"),
                        legacy_dir.expect("recovered transcript has legacy workspace"),
                    )?,
                };
                let has_chunks = has_nonempty_audio_chunk(&playback_dir)?;
                let mixdown = if has_chunks {
                    PathBuf::from(merge_user_chunks_to_mixdown(&playback_dir, resample)?)
                } else {
                    let mixdown = playback_dir.join("mixdown.wav");
                    if !mixdown.is_file() {
                        return Err(format!(
                            "no audio chunks or playback mixdown found in {}",
                            playback_dir.display()
                        ));
                    }
                    mixdown
                };
                let speakers = if has_chunks {
                    build_speaker_audio_inputs(&playback_dir, resample)?
                        .into_iter()
                        .map(|speaker| PathBuf::from(speaker.audio_path))
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                Ok::<_, String>(std::iter::once(mixdown).chain(speakers).collect::<Vec<_>>())
            })
            .await
            .map_err(|err| format!("playback artifact task failed: {err}"))
            .and_then(|result| result);

            let artifact_error = match artifacts {
                Ok(paths) => {
                    let mut upload_error = None;
                    for path in paths {
                        match objects
                            .upload_file_with_receipt_async(&path, "audio/wav")
                            .await
                        {
                            Ok(Some(receipt)) => {
                                let status = tokio::task::spawn_blocking(move || {
                                    receipt.wait_timeout(UPLOAD_RECEIPT_WAIT_TIMEOUT)
                                })
                                .await
                                .map_err(|err| {
                                    format!("playback artifact upload task failed: {err}")
                                });
                                match status {
                                    Ok(Some(UploadReceiptStatus::Durable)) => {}
                                    Ok(Some(status)) => {
                                        upload_error = Some(format!(
                                            "playback artifact upload did not become durable for {}: {status:?}",
                                            path.display()
                                        ));
                                        break;
                                    }
                                    Ok(None) => {
                                        upload_error = Some(format!(
                                            "playback artifact upload is still pending for {}",
                                            path.display()
                                        ));
                                        break;
                                    }
                                    Err(err) => {
                                        upload_error = Some(err);
                                        break;
                                    }
                                }
                            }
                            Ok(None) => {
                                upload_error = Some(format!(
                                    "playback artifact was missing during upload: {}",
                                    path.display()
                                ));
                                break;
                            }
                            Err(err) => {
                                upload_error = Some(format!(
                                    "failed to queue playback artifact upload for {}: {err}",
                                    path.display()
                                ));
                                break;
                            }
                        }
                    }
                    upload_error
                }
                Err(err) => Some(err),
            };

            if let Some(err) = artifact_error {
                warn!(
                    meeting_id = %claimed_job.meeting_id,
                    error = %err,
                    "playback artifacts are not ready; retrying after final transcript persistence"
                );
                self.refresh_summary_job_ownership(&claimed_job, "playback_artifacts")
                    .await?;
                let retry_result = {
                    let mut service = self.service.lock().await;
                    let mut queue = self.queue.lock().await;
                    retry_summary_job_after_transcribing_phase_failure(
                        &mut service.store,
                        &mut *queue,
                        &claimed_job,
                        err.clone(),
                        self.summary_max_retries,
                        "playback_artifacts",
                        MeetingStatus::Transcribing,
                    )
                };
                let exhausted = match retry_result {
                    Ok(exhausted) => exhausted,
                    Err(retry_err) => {
                        warn!(
                            meeting_id = %claimed_job.meeting_id,
                            error = %retry_err,
                            "failed to update playback artifact retry state"
                        );
                        true
                    }
                };
                if exhausted {
                    return Err(SummaryJobRunError::TerminalStatusUpdated(err));
                }
                return Err(retry_scheduled_error(&claimed_job, err));
            }
        }

        // Resolve speaker labels for summarization and snapshot to DB (best-effort)
        let mut summary_transcript = transcription.transcript_for_summary.clone();
        let mut summary_masking_stats = transcription.masking_stats;
        let mut summary_context_speakers = HashMap::new();
        if !transcription.segments.is_empty() {
            summary_context_speakers = self
                .resolve_and_upsert_speakers(http, &claimed_job.meeting_id, &transcription.segments)
                .await;
            for segment in &transcription.segments {
                summary_context_speakers
                    .entry(segment.speaker_id.clone())
                    .or_insert_with(|| SpeakerProfile {
                        speaker_id: segment.speaker_id.clone(),
                        username: None,
                        nickname: None,
                        display_name: None,
                    });
            }
            let rendered = crate::domain::transcript::render_for_summary(
                &transcription.segments,
                Some(&summary_context_speakers),
            );
            let masked = crate::domain::privacy::mask_pii(&rendered);
            summary_transcript = masked.text;
            summary_masking_stats = masked.stats;
        }

        // The pre-correction transcript is accurate regardless of whether the
        // optional GEC step runs, so it is always persisted.
        self.refresh_summary_job_ownership(&claimed_job, "pre_correction_artifact")
            .await?;
        crate::application::summary::persist_pre_correction_transcript_debug_artifact(
            &request.workspace,
            &summary_transcript,
        );
        let summary_context = tokio::task::block_in_place(|| {
            let mut service = self.service.blocking_lock();
            let speakers = summary_context_speakers
                .values()
                .cloned()
                .collect::<Vec<_>>();
            load_runtime_summary_context(
                &mut service.store,
                &claimed_job.meeting_id,
                &meeting.guild_id,
                &effective_settings,
                &speakers,
            )
        });
        let mut retained_summary_context = None;
        let context_manifest_result = match summary_context {
            Ok(mut summary_context) => {
                let mut speaker_ids = summary_context_speakers.keys().collect::<Vec<_>>();
                speaker_ids.sort();
                summary_context.speakers = speaker_ids
                    .into_iter()
                    .filter_map(|speaker_id| summary_context_speakers.get(speaker_id).cloned())
                    .collect();
                self.refresh_summary_job_ownership(&claimed_job, "summary_context_artifact")
                    .await?;
                let manifest_result = tokio::task::block_in_place(|| {
                    crate::application::summary::materialize_or_load_summary_context(
                        &request,
                        &summary_context,
                        Some(&summary_transcript),
                    )
                });
                // Keep the raw context for the post-summary verbatim-leak
                // check; the agent can read materialized context files, so
                // the check compares output against the source bodies, not
                // the (agent-tamperable) files on disk.
                retained_summary_context = Some(summary_context);
                manifest_result
            }
            Err(err) => Err(err),
        };
        let context_manifest = match context_manifest_result {
            Ok(value) => value,
            Err(err) => {
                let err = err.to_string();
                warn!(meeting_id = %claimed_job.meeting_id, error = %err, "summary context materialization failed");
                let retry_result = {
                    let mut service = self.service.lock().await;
                    let mut queue = self.queue.lock().await;
                    retry_summary_job_after_transcribing_phase_failure(
                        &mut service.store,
                        &mut *queue,
                        &claimed_job,
                        err.clone(),
                        self.summary_max_retries,
                        "summary_context",
                        MeetingStatus::Transcribing,
                    )
                };
                let exhausted = match retry_result {
                    Ok(exhausted) => exhausted,
                    Err(retry_err) => {
                        warn!(
                            meeting_id = %claimed_job.meeting_id,
                            error = %retry_err,
                            "failed to update summary context retry state"
                        );
                        true
                    }
                };
                if exhausted
                    && self
                        .meeting_status_is(&claimed_job.meeting_id, MeetingStatus::Failed)
                        .await
                    && let Err(status_err) = self
                        .update_status_message(
                            http,
                            &claimed_job.meeting_id,
                            StatusMessageUpdate::Failed {
                                phase: "summary_context",
                                error: &err,
                            },
                        )
                        .await
                {
                    warn!(
                        meeting_id = %claimed_job.meeting_id,
                        error = %status_err,
                        "failed to update status message after summary context failure"
                    );
                }
                if exhausted {
                    return Err(SummaryJobRunError::TerminalStatusUpdated(err));
                }
                return Err(retry_scheduled_error(&claimed_job, err));
            }
        };

        // Transcript correction still uses a free-form text response rather
        // than the native agent's file output contract, so it remains disabled.
        let corrected_transcript = if !summary_client.can_run_llm_transcript_correction() {
            info!(
                meeting_id = %claimed_job.meeting_id,
                "skipping LLM transcript correction (native output contract is not defined for correction)"
            );
            summary_transcript
        } else {
            // Persist the correction prompt only when the GEC step is actually
            // about to run; otherwise the artifact would falsely imply the
            // correction step executed. Reuse the built prompt for the
            // correction call to avoid building it twice.
            self.refresh_summary_job_ownership(&claimed_job, "correction_prompt")
                .await?;
            let correction_prompt =
                crate::application::summary::persist_correction_prompt_debug_artifact(
                    &request.workspace,
                    &summary_transcript,
                    effective_settings.whisper_language.as_deref(),
                    Some(&context_manifest),
                )
                .unwrap_or_else(|| {
                    crate::application::summary::build_correction_prompt_with_context(
                        &summary_transcript,
                        effective_settings.whisper_language.as_deref(),
                        Some(&context_manifest),
                    )
                });
            match crate::application::summary::append_correction_context_from_workspace(
                &correction_prompt,
                &request.workspace,
            )
            .and_then(|correction_prompt| {
                crate::application::summary::persist_enriched_correction_prompt_debug_artifact(
                    &request.workspace,
                    &correction_prompt,
                );
                let protected_bodies = retained_summary_context
                    .as_ref()
                    .map(|context| {
                        crate::application::summary::summary_context_leak_bodies_for_workspace(
                            &request.workspace,
                            context,
                        )
                    })
                    .unwrap_or_default();
                tokio::task::block_in_place(|| {
                    crate::application::summary::correct_transcript_with_discord_context(
                        &summary_client,
                        &summary_transcript,
                        &correction_prompt,
                        None,
                        Some(&request.report_channel_id),
                        &protected_bodies,
                    )
                })
            }) {
                Ok(corrected) => corrected,
                Err(err) => {
                    warn!(meeting_id = %claimed_job.meeting_id, error = %err, "transcript correction failed, using original");
                    summary_transcript
                }
            }
        };

        // Phase 2: Summarization (mutex held only for status update)
        let transcription_for_summary = crate::application::summary::TranscriptionOutput {
            transcript_for_summary: corrected_transcript,
            masking_stats: summary_masking_stats,
            ..transcription.clone()
        };
        self.refresh_summary_job_ownership(&claimed_job, "summary_start")
            .await?;
        if let Err(cas_err) = {
            let mut service = self.service.lock().await;
            service.store.set_meeting_status(
                &claimed_job.meeting_id,
                MeetingStatus::Summarizing,
                Some(MeetingStatus::Transcribing),
            )
        } {
            let mut queue = self.queue.lock().await;
            return Err(handle_summary_status_transition_failure(
                &mut *queue,
                &claimed_job,
                cas_err,
                "Transcribing->Summarizing",
            ));
        }

        macro_rules! return_summary_retry {
            ($err:expr) => {{
                let err_string = ($err).to_string();
                let retry_result = {
                    let mut service = self.service.lock().await;
                    let mut queue = self.queue.lock().await;
                    retry_summary_job_after_transcribing_phase_failure(
                        &mut service.store,
                        &mut *queue,
                        &claimed_job,
                        err_string.clone(),
                        self.summary_max_retries,
                        "summary",
                        MeetingStatus::Summarizing,
                    )
                };
                let exhausted = match retry_result {
                    Ok(exhausted) => exhausted,
                    Err(retry_err) => {
                        warn!(
                            meeting_id = %claimed_job.meeting_id,
                            error = %retry_err,
                            "failed to update summary retry state"
                        );
                        true
                    }
                };
                if exhausted
                    && self
                        .meeting_status_is(&claimed_job.meeting_id, MeetingStatus::Failed)
                        .await
                    && let Err(status_err) = self
                        .update_status_message(
                            http,
                            &claimed_job.meeting_id,
                            StatusMessageUpdate::Failed {
                                phase: "summary",
                                error: &err_string,
                            },
                        )
                        .await
                {
                    warn!(
                        meeting_id = %claimed_job.meeting_id,
                        error = %status_err,
                        "failed to update status message after summary failure"
                    );
                }
                if exhausted {
                    return Err(SummaryJobRunError::TerminalStatusUpdated(err_string));
                }
                return Err(retry_scheduled_error(&claimed_job, err_string));
            }};
        }

        self.refresh_summary_job_ownership(&claimed_job, "summary_transcript_artifacts")
            .await?;
        let manifest = match tokio::task::block_in_place(|| {
            crate::application::summary::write_transcript_files(
                &request,
                &transcription_for_summary,
            )
        }) {
            Ok(manifest) => manifest,
            Err(err) => return_summary_retry!(err),
        };
        let prompt = crate::application::summary::build_summary_prompt_with_context(
            &request,
            &manifest,
            Some(&context_manifest),
        );
        self.refresh_summary_job_ownership(&claimed_job, "summary_prompt_artifact")
            .await?;
        crate::application::summary::persist_summary_prompt_debug_artifact(
            &request.workspace,
            &prompt,
        );
        self.refresh_summary_job_ownership(&claimed_job, "summary_agent_workspace")
            .await?;
        let agent_workspace = match tokio::task::block_in_place(|| {
            crate::application::summary::materialize_new_summary_agent_workspace(&request)
        }) {
            Ok(agent_workspace) => agent_workspace,
            Err(err) => return_summary_retry!(err),
        };
        self.refresh_summary_job_ownership(&claimed_job, "summary_agent_run")
            .await?;
        let mut agent_workspace = Some(agent_workspace);
        let markdown = match tokio::task::block_in_place(|| {
            let workspace = agent_workspace
                .as_ref()
                .expect("summary agent workspace should exist before summarization");
            match summary_client.summarize(&prompt, Some(workspace.root())) {
                Ok(markdown) => Ok(markdown),
                Err(err) => {
                    if let Some(workspace) = agent_workspace.take()
                        && let Err(cleanup_err) = workspace.cleanup_once()
                    {
                        warn!(
                            meeting_id = %claimed_job.meeting_id,
                            error = %cleanup_err,
                            "failed to clean summary agent workspace after summary failure"
                        );
                    }
                    Err(err)
                }
            }
        }) {
            Ok(markdown) => markdown,
            Err(err) => return_summary_retry!(err),
        };
        if let Some(context) = retained_summary_context.as_ref()
            && let Some(leaked_kind) =
                crate::application::summary::summary_output_verbatim_leak_in_bodies(
                    &markdown,
                    // Compare the bodies materialized for this attempt (the
                    // manifest snapshot), not the freshly loaded context —
                    // retries can reuse older context files after edits.
                    &crate::application::summary::summary_context_leak_bodies_for_workspace(
                        &request.workspace,
                        context,
                    ),
                )
        {
            return_summary_retry!(crate::application::summary::SummaryError::SummaryEngine(
                format!("summary output quoted materialized {leaked_kind} verbatim")
            ));
        }
        let agent_workspace =
            agent_workspace.expect("summary agent workspace should remain after success");

        // Persist summary markdown before removing the per-run agent workspace
        // or allowing the caller to post and complete the job.
        self.refresh_summary_job_ownership(&claimed_job, "summary_persist")
            .await?;
        let persist_result = {
            let mut service = self.service.lock().await;
            let mut persistence = SqlSummaryPersistenceAdapter {
                executor: &mut service.store.executor,
            };
            crate::application::summary_persistence::persist_summary(
                &mut persistence,
                &claimed_job.meeting_id,
                &markdown,
                agent_workspace,
            )
        };
        match persist_result {
            crate::application::summary_persistence::SummaryPersistenceOutcome::Persisted(
                workspace,
            ) => cleanup_agent_workspace_after_persist(&claimed_job.meeting_id, workspace),
            crate::application::summary_persistence::SummaryPersistenceOutcome::Retry {
                context: workspace,
                error: err,
            } => {
                workspace.retain_for_retry();
                warn!(
                    meeting_id = %claimed_job.meeting_id,
                    error = %err,
                    "failed to persist summary; scheduling retry before cleanup or notification"
                );
                return_summary_retry!(crate::application::summary::SummaryError::SummaryEngine(
                    err
                ));
            }
        }

        let ai_memory_extraction_supported = {
            let service = self.service.lock().await;
            service.store.supports_ai_memory_extraction()
        };
        if ai_memory_extraction_supported {
            self.refresh_summary_job_ownership(&claimed_job, "ai_memory_extraction")
                .await?;
            match tokio::task::block_in_place(|| {
                extract_ai_memory_candidates(
                    &summary_client,
                    &request,
                    &transcription_for_summary.transcript_for_summary,
                    &markdown,
                    &context_manifest,
                )
            }) {
                Ok(candidates) => {
                    self.refresh_summary_job_ownership(&claimed_job, "ai_memory_persist")
                        .await?;
                    let persist_result = {
                        let mut service = self.service.lock().await;
                        service.store.persist_ai_memory_extraction_candidates(
                            &claimed_job.meeting_id,
                            &meeting.guild_id,
                            &candidates,
                        )
                    };
                    match persist_result {
                        Ok(saved) => info!(
                            meeting_id = %claimed_job.meeting_id,
                            proposed = candidates.len(),
                            saved,
                            "AI memory extraction completed"
                        ),
                        Err(err) => warn!(
                            meeting_id = %claimed_job.meeting_id,
                            error = %err,
                            "failed to persist AI memory extraction candidates; keeping summary completion successful"
                        ),
                    }
                }
                Err(err) => warn!(
                    meeting_id = %claimed_job.meeting_id,
                    error = %err,
                    "AI memory extraction failed; keeping summary completion successful"
                ),
            }
        }

        let title = crate::application::worker::derive_meeting_title(
            meeting.title.as_deref(),
            &markdown,
            meeting.voice_channel_name.as_deref(),
            &meeting.voice_channel_id,
            &claimed_job.meeting_id,
            context_manifest.summary_template_path.is_none(),
        );
        self.refresh_summary_job_ownership(&claimed_job, "title_persistence")
            .await?;
        {
            let mut service = self.service.lock().await;
            if let Err(err) = service
                .store
                .set_meeting_title(&claimed_job.meeting_id, title.clone())
            {
                let err_string = format!("failed to persist meeting title: {err}");
                drop(service);
                let retry_result = {
                    let mut service = self.service.lock().await;
                    let mut queue = self.queue.lock().await;
                    retry_summary_job_after_transcribing_phase_failure(
                        &mut service.store,
                        &mut *queue,
                        &claimed_job,
                        err_string.clone(),
                        self.summary_max_retries,
                        "title_persistence",
                        MeetingStatus::Summarizing,
                    )
                };
                let exhausted = match retry_result {
                    Ok(exhausted) => exhausted,
                    Err(retry_err) => {
                        warn!(
                            meeting_id = %claimed_job.meeting_id,
                            error = %retry_err,
                            "failed to update title persistence retry state"
                        );
                        true
                    }
                };
                if exhausted
                    && self
                        .meeting_status_is(&claimed_job.meeting_id, MeetingStatus::Failed)
                        .await
                    && let Err(status_err) = self
                        .update_status_message(
                            http,
                            &claimed_job.meeting_id,
                            StatusMessageUpdate::Failed {
                                phase: "title_persistence",
                                error: &err_string,
                            },
                        )
                        .await
                {
                    warn!(
                        meeting_id = %claimed_job.meeting_id,
                        error = %status_err,
                        "failed to update status message after title persistence failure"
                    );
                }
                if exhausted {
                    return Err(SummaryJobRunError::TerminalStatusUpdated(err_string));
                }
                return Err(retry_scheduled_error(&claimed_job, err_string));
            }
        }
        self.refresh_summary_job_ownership(&claimed_job, "title_artifact")
            .await?;
        crate::application::summary::persist_meeting_title_debug_artifact(
            &request.workspace,
            &title,
        );
        let post_markdown = crate::application::worker::markdown_with_title_for_post(
            &title,
            &markdown,
            context_manifest.summary_template_path.is_some(),
        );
        let chunks = split_discord_message(&post_markdown, DISCORD_MESSAGE_LIMIT);

        // NOTE: mark_done is NOT called here. The caller (run_summary_and_notify)
        // must call it after the Discord posting succeeds. This prevents data loss
        // if posting fails -- the job stays Running and can be recovered on restart.
        self.refresh_summary_job_ownership(&claimed_job, "summary_complete")
            .await?;

        Ok(RuntimeSummaryJobOutput {
            output: crate::application::worker::ProcessMeetingOutput {
                meeting_id: claimed_job.meeting_id.clone(),
                title,
                markdown,
                chunks,
            },
            job: claimed_job,
            heartbeat_guard,
        })
    }

    async fn resolve_and_upsert_speakers(
        &self,
        http: &Http,
        meeting_id: &str,
        segments: &[crate::domain::transcript::TranscriptSegment],
    ) -> HashMap<String, SpeakerProfile> {
        let speaker_ids: HashSet<String> =
            segments.iter().map(|seg| seg.speaker_id.clone()).collect();
        if speaker_ids.is_empty() {
            return HashMap::new();
        }

        let (guild_id, mut profiles) = self.load_guild_and_speakers(meeting_id).await;

        let Some(guild_id) = guild_id else {
            warn!(
                meeting_id = %meeting_id,
                "meeting not found while resolving speakers"
            );
            return profiles;
        };
        let guild_id_u64 = match guild_id.parse::<u64>() {
            Ok(value) => value,
            Err(err) => {
                warn!(
                    meeting_id = %meeting_id,
                    guild_id = %guild_id,
                    error = %err,
                    "failed to parse guild_id while resolving speakers"
                );
                return profiles;
            }
        };

        let mut newly_resolved = Vec::new();
        for speaker_id in speaker_ids {
            if let Some(existing) = profiles.get(&speaker_id) {
                let has_profile_data = existing.nickname.is_some()
                    || existing.display_name.is_some()
                    || existing.username.is_some();
                if has_profile_data {
                    continue;
                }
            }
            if speaker_id.trim().is_empty() {
                continue;
            }
            let user_id_u64 = match speaker_id.parse::<u64>() {
                Ok(value) => value,
                Err(err) => {
                    if SsrcTracker::parse_ssrc_fallback(&speaker_id).is_some() {
                        debug!(
                            meeting_id = %meeting_id,
                            speaker_id = %speaker_id,
                            "skipping SSRC-based speaker (mapping was unavailable)"
                        );
                    } else {
                        warn!(
                            meeting_id = %meeting_id,
                            speaker_id = %speaker_id,
                            error = %err,
                            "failed to parse speaker_id while resolving speakers"
                        );
                    }
                    continue;
                }
            };

            match http
                .get_member(GuildId::new(guild_id_u64), UserId::new(user_id_u64))
                .await
            {
                Ok(member) => {
                    let profile = SpeakerProfile {
                        speaker_id: speaker_id.clone(),
                        username: Some(member.user.name.clone()),
                        nickname: member.nick.clone(),
                        display_name: member.user.global_name.clone(),
                    };
                    profiles.insert(speaker_id, profile.clone());
                    newly_resolved.push(profile);
                }
                Err(err) => {
                    warn!(
                        meeting_id = %meeting_id,
                        speaker_id = %speaker_id,
                        error = %err,
                        "failed to fetch member while resolving speakers"
                    );
                }
            }
        }

        if !newly_resolved.is_empty() {
            let mut service = self.service.lock().await;
            for profile in &newly_resolved {
                if let Err(err) = service.store.executor.execute(
                    crate::infrastructure::sql::UPSERT_MEETING_SPEAKER_SQL,
                    &[
                        meeting_id.to_owned(),
                        profile.speaker_id.clone(),
                        profile.username.clone().unwrap_or_default(),
                        profile.nickname.clone().unwrap_or_default(),
                        profile.display_name.clone().unwrap_or_default(),
                    ],
                ) {
                    warn!(
                        meeting_id = %meeting_id,
                        speaker_id = %profile.speaker_id,
                        error = %err,
                        "failed to upsert meeting speaker snapshot"
                    );
                }
            }
        }

        profiles
    }

    async fn resolve_and_upsert_live_speaker(
        &self,
        http: Arc<Http>,
        meeting_id: String,
        speaker_id: String,
    ) {
        let Ok(user_id) = speaker_id.parse::<u64>() else {
            return;
        };
        let member = match http.get_member(self.guild_id, UserId::new(user_id)).await {
            Ok(member) => member,
            Err(err) => {
                warn!(
                    meeting_id = %meeting_id,
                    speaker_id = %speaker_id,
                    error = %err,
                    "failed to fetch member while resolving live speaker"
                );
                return;
            }
        };
        let mut service = self.service.lock().await;
        if let Err(err) = service.store.executor.execute(
            crate::infrastructure::sql::UPSERT_MEETING_SPEAKER_SQL,
            &[
                meeting_id.clone(),
                speaker_id.clone(),
                member.user.name,
                member.nick.unwrap_or_default(),
                member.user.global_name.unwrap_or_default(),
            ],
        ) {
            warn!(
                meeting_id = %meeting_id,
                speaker_id = %speaker_id,
                error = %err,
                "failed to upsert live meeting speaker snapshot"
            );
        }
    }

    async fn load_guild_and_speakers(
        &self,
        meeting_id: &str,
    ) -> (Option<String>, HashMap<String, SpeakerProfile>) {
        let (guild_row, speaker_rows) = {
            let mut service = self.service.lock().await;
            let guild_row = match service.store.executor.query_rows(
                "SELECT guild_id FROM meetings WHERE id=$1 LIMIT 1",
                &[meeting_id.to_owned()],
            ) {
                Ok(rows) => rows,
                Err(err) => {
                    warn!(
                        meeting_id = %meeting_id,
                        error = %err,
                        "failed to load guild_id while resolving speakers"
                    );
                    Vec::new()
                }
            };
            let speaker_rows = match service.store.executor.query_rows(
                "SELECT speaker_id, username, nickname, display_name \
                     FROM meeting_speakers WHERE meeting_id=$1",
                &[meeting_id.to_owned()],
            ) {
                Ok(rows) => rows,
                Err(err) => {
                    warn!(
                        meeting_id = %meeting_id,
                        error = %err,
                        "failed to load existing meeting speakers"
                    );
                    Vec::new()
                }
            };
            (guild_row, speaker_rows)
        };

        let guild_id = guild_row
            .into_iter()
            .next()
            .and_then(|row| row.first().cloned().flatten());

        let mut profiles = HashMap::new();
        for row in speaker_rows {
            if row.len() < 4 {
                continue;
            }
            let Some(speaker_id) = row.first().and_then(|v| v.clone()) else {
                continue;
            };
            let profile = SpeakerProfile {
                speaker_id: speaker_id.clone(),
                username: row.get(1).and_then(|v| v.clone()),
                nickname: row.get(2).and_then(|v| v.clone()),
                display_name: row.get(3).and_then(|v| v.clone()),
            };
            profiles.insert(profile.speaker_id.clone(), profile);
        }

        (guild_id, profiles)
    }
}

#[derive(Clone)]
struct VoiceReceiveHandler {
    tracker: Arc<Mutex<SsrcTracker>>,
    sessions: Arc<Mutex<HashMap<String, RecordingSession<MeetingChunkStorage>>>>,
    guild_id: String,
    runtime: ScaffoldHandler,
    http: Arc<Http>,
    ctx: Context,
}

#[serenity::async_trait]
impl SongbirdEventHandler for VoiceReceiveHandler {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if self.runtime.shutting_down.load(Ordering::Acquire) {
            return None;
        }
        let _voice_event_guard = self.runtime.voice_event_gate.read().await;
        if self.runtime.shutting_down.load(Ordering::Acquire) {
            return None;
        }
        match ctx {
            EventContext::SpeakingStateUpdate(evt) => {
                if let Some(user_id) = evt.user_id {
                    let user_id_u64 = user_id.0;
                    let user_id_str = user_id_u64.to_string();
                    let (should_persist_mapping, snapshot_tracker) = {
                        let mut tracker = self.tracker.lock().await;
                        let previous_user = tracker.resolve_user(evt.ssrc).map(ToOwned::to_owned);
                        tracker.update_mapping(evt.ssrc, user_id_u64);
                        let changed = previous_user != Some(user_id_str.clone());
                        (changed, tracker.clone())
                    };

                    // Re-key any in-memory frames buffered under the SSRC fallback ID
                    // `should_persist_mapping` can be false for repeated updates
                    // when the mapping already points to this user. In that case,
                    // frames are expected to already be keyed to the user ID for
                    // the current session, so no re-key/persist is needed.
                    let ssrc_key = SsrcTracker::fallback_key(evt.ssrc);
                    if should_persist_mapping {
                        let mut sessions = self.sessions.lock().await;
                        if let Some(session) = sessions.get_mut(&self.guild_id) {
                            let moved = session.rekey_user(&ssrc_key, &user_id_str);
                            if moved > 0 {
                                info!(
                                    ssrc = evt.ssrc,
                                    user_id = user_id_u64,
                                    frames_moved = moved,
                                    "re-keyed in-memory audio frames from SSRC fallback to user ID"
                                );
                            }
                            session.persist_ssrc_mapping(&snapshot_tracker);
                            let meeting_id = session.meeting_id.clone();
                            drop(sessions);
                            let runtime = self.runtime.clone();
                            let http = Arc::clone(&self.http);
                            self.runtime.task_tracker.spawn(async move {
                                runtime
                                    .resolve_and_upsert_live_speaker(http, meeting_id, user_id_str)
                                    .await;
                            });
                        }
                    }
                }
            }
            EventContext::VoiceTick(tick) => {
                let ts = now_ms();
                let tracker = self.tracker.lock().await;
                let adapted = adapt_voice_tick(tick, ts, &tracker);
                drop(tracker);
                let mut write_receipts = Vec::new();
                {
                    let mut sessions = self.sessions.lock().await;
                    if let Some(session) = sessions.get_mut(&self.guild_id) {
                        for (user_id, frame) in &adapted.per_user {
                            session.ingest_frame(user_id, frame.clone());
                        }
                        match session.prepare_due(Instant::now()) {
                            Ok(chunks) => {
                                let batch_base_start_ms =
                                    chunks.iter().map(PreparedChunk::start_ms).min();
                                let storage = session.storage_handle();
                                for chunk in chunks {
                                    match self
                                        .runtime
                                        .recording_writer
                                        .try_enqueue(chunk, storage.clone())
                                    {
                                        Ok(receipt) => {
                                            write_receipts.push((receipt, batch_base_start_ms));
                                        }
                                        Err(chunk) => {
                                            let sequence = chunk.sequence();
                                            match session.retain_failed_prepared(chunk) {
                                                Ok(loss) if !loss.is_empty() => error!(
                                                    guild_id = %self.guild_id,
                                                    sequence,
                                                    dropped_chunks = loss.dropped_chunks,
                                                    dropped_bytes = loss.dropped_bytes,
                                                    "recording writer is full and retry retention evicted audio"
                                                ),
                                                Ok(_) => warn!(
                                                    guild_id = %self.guild_id,
                                                    sequence,
                                                    "recording writer is full; prepared chunk retained for a later tick"
                                                ),
                                                Err(_) => error!(
                                                    guild_id = %self.guild_id,
                                                    sequence,
                                                    "recording writer rejected a chunk for a different meeting"
                                                ),
                                            }
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(guild_id = %self.guild_id, error = %err, "failed to prepare voice tick audio");
                            }
                        }
                    }
                }
                for (receipt, batch_base_start_ms) in write_receipts {
                    let runtime = self.runtime.clone();
                    let guild_key = self.guild_id.clone();
                    let batch_base_start_ms = batch_base_start_ms.unwrap_or(0);
                    self.runtime.task_tracker.spawn(async move {
                        let completion = receipt.wait().await;
                        completion
                            .process(|outcome| async move {
                                runtime
                                    .complete_recording_chunk_write(
                                        &guild_key,
                                        batch_base_start_ms,
                                        outcome,
                                    )
                                    .await;
                            })
                            .await;
                    });
                }
            }
            EventContext::DriverDisconnect(data) => {
                warn!(
                    guild_id = %self.guild_id,
                    channel_id = data.channel_id.0.get(),
                    kind = ?data.kind,
                    reason = ?data.reason,
                    "bot voice driver disconnected"
                );
                {
                    let runtime = self.runtime.clone();
                    let guild_key = self.guild_id.clone();
                    let http = Arc::clone(&self.http);
                    let ctx_for_task = self.ctx.clone();
                    let disconnected_channel_id = data.channel_id.0.get();
                    let expected_meeting_id = match runtime
                        .active_meeting_voice_channel_result()
                        .await
                    {
                        Ok(Some(active_voice_channel))
                            if active_voice_channel.voice_channel_id == disconnected_channel_id =>
                        {
                            Some(active_voice_channel.meeting_id)
                        }
                        Ok(Some(active_voice_channel)) => {
                            warn!(
                                guild_id = %self.guild_id,
                                active_meeting_id = %active_voice_channel.meeting_id,
                                active_voice_channel_id = active_voice_channel.voice_channel_id,
                                disconnected_channel_id,
                                "driver-disconnect channel no longer matches the active recording; skipping targeted teardown"
                            );
                            None
                        }
                        Ok(None) => None,
                        Err(err) => {
                            warn!(
                                guild_id = %self.guild_id,
                                error = %err,
                                disconnected_channel_id,
                                "failed to resolve active meeting for driver disconnect; will retry without local-session fallback"
                            );
                            None
                        }
                    };
                    let grace = runtime
                        .auto_stop_grace_for_meeting(expected_meeting_id.as_deref())
                        .await;
                    self.runtime.spawn_background(async move {
                        // Driver-disconnect has no timer state to consult after
                        // grace expiry, so the counters below bound only their
                        // own failure classes before terminal cleanup is tried.
                        let mut grace_cache_misses = 0u32;
                        let mut lookup_failures = 0u32;
                        let mut stop_failures = 0u32;
                        let mut terminal_cleanup_failures = 0u32;
                        let stop_result = loop {
                            tokio::select! {
                                _ = sleep(grace) => {}
                                _ = runtime.shutdown_token.cancelled() => {
                                    return;
                                }
                            }
                            let lifecycle_permit =
                                runtime.recording_lifecycle_write_permit().await;
                            if runtime.shutting_down.load(Ordering::Acquire) {
                                return;
                            }
                            if expected_meeting_id.is_none() {
                                match runtime.active_meeting_voice_channel_result().await {
                                    Ok(Some(active_voice_channel))
                                        if active_voice_channel.voice_channel_id
                                            == disconnected_channel_id =>
                                    {
                                        warn!(
                                            guild_id = %guild_key,
                                            meeting_id = %active_voice_channel.meeting_id,
                                            disconnected_channel_id,
                                            "driver-disconnect target was unavailable at disconnect time; skipping teardown to avoid stopping a later recording"
                                        );
                                    }
                                    Ok(Some(active_voice_channel)) => {
                                        warn!(
                                            guild_id = %guild_key,
                                            active_meeting_id = %active_voice_channel.meeting_id,
                                            active_voice_channel_id = active_voice_channel.voice_channel_id,
                                            disconnected_channel_id,
                                            "driver-disconnect retry found a different active voice channel; skipping teardown"
                                        );
                                    }
                                    Ok(None) => {}
                                    Err(err) => {
                                        let lookup_error = err.to_string();
                                        let terminal_error = recording_lookup_terminal_error(
                                            &mut lookup_failures,
                                            "driver-disconnect initial target",
                                            &lookup_error,
                                        );
                                        warn!(
                                            guild_id = %guild_key,
                                            disconnected_channel_id,
                                            error = %err,
                                            attempts = lookup_failures,
                                            "failed to resolve driver-disconnect target after grace; rescheduling"
                                        );
                                        if terminal_error.is_none() {
                                            continue;
                                        }
                                        let terminal_error = terminal_error
                                            .expect("checked terminal error presence above");
                                        warn!(
                                            guild_id = %guild_key,
                                            disconnected_channel_id,
                                            attempts = lookup_failures,
                                            "driver-disconnect target lookup retry limit reached; resolving active meeting for terminal cleanup"
                                        );
                                        match runtime.active_meeting_id_result().await {
                                            Ok(Some(active_meeting_id)) => {
                                                match runtime
                                                    .fail_recording_after_lookup_exhaustion(
                                                        &lifecycle_permit,
                                                        &ctx_for_task,
                                                        http.as_ref(),
                                                        &RecordingLookupFailureRequest {
                                                            guild_id: runtime.guild_id,
                                                            guild_key: &guild_key,
                                                            expected_meeting_id: &active_meeting_id,
                                                            terminal_error: &terminal_error,
                                                            context:
                                                                "driver-disconnect initial target",
                                                        },
                                                    )
                                                    .await
                                                {
                                                    Ok(()) => return,
                                                    Err(mark_err) => {
                                                        warn!(
                                                            guild_id = %guild_key,
                                                            meeting_id = %active_meeting_id,
                                                            error = %mark_err,
                                                            "failed to mark recording failed after driver-disconnect initial target exhaustion; rescheduling"
                                                        );
                                                        if let TerminalCleanupRetryDecision::Cleared {
                                                            removed_session,
                                                        } = runtime
                                                            .handle_terminal_cleanup_retry_failure(
                                                                TerminalCleanupRetryFailureRequest {
                                                                    guild_key: &guild_key,
                                                                    expected_meeting_id:
                                                                        &active_meeting_id,
                                                                    phase:
                                                                        "driver-disconnect initial target",
                                                                    err: &mark_err,
                                                                },
                                                                &mut terminal_cleanup_failures,
                                                            )
                                                            .await
                                                        {
                                                            drop(lifecycle_permit);
                                                            runtime
                                                                .finish_terminal_absence_cleanup(
                                                                    &ctx_for_task,
                                                                    runtime.guild_id,
                                                                    &guild_key,
                                                                    &active_meeting_id,
                                                                    "driver-disconnect initial target",
                                                                    *removed_session,
                                                                )
                                                                .await;
                                                            return;
                                                        }
                                                        continue;
                                                    }
                                                }
                                            }
                                            Ok(None) => {
                                                warn!(
                                                    guild_id = %guild_key,
                                                    disconnected_channel_id,
                                                    "driver-disconnect initial target retry limit reached with no active meeting"
                                                );
                                            }
                                            Err(err) => {
                                                warn!(
                                                    guild_id = %guild_key,
                                                    disconnected_channel_id,
                                                    error = %err,
                                                    "failed to resolve active meeting after driver-disconnect initial target retry limit"
                                                );
                                            }
                                        }
                                    }
                                }
                                return;
                            }
                            let Some(expected_meeting_id_ref) = expected_meeting_id.as_deref()
                            else {
                                return;
                            };
                            let current_meeting_id = match runtime.active_meeting_id_result().await
                            {
                                Ok(current_meeting_id) => current_meeting_id,
                                Err(err) => {
                                    let lookup_error = err.to_string();
                                    let terminal_error = recording_lookup_terminal_error(
                                        &mut lookup_failures,
                                        "driver-disconnect grace",
                                        &lookup_error,
                                    );
                                    warn!(
                                        guild_id = %guild_key,
                                        meeting_id = expected_meeting_id_ref,
                                        error = %err,
                                        attempts = lookup_failures,
                                        "failed to verify active meeting during driver-disconnect grace; rescheduling"
                                    );
                                    if let Some(terminal_error) = terminal_error {
                                        warn!(
                                            guild_id = %guild_key,
                                            meeting_id = expected_meeting_id_ref,
                                            attempts = lookup_failures,
                                            "driver-disconnect active-meeting lookup retry limit reached; marking recording failed"
                                        );
                                        match runtime
                                            .fail_recording_after_lookup_exhaustion(
                                                &lifecycle_permit,
                                                &ctx_for_task,
                                                http.as_ref(),
                                                &RecordingLookupFailureRequest {
                                                    guild_id: runtime.guild_id,
                                                    guild_key: &guild_key,
                                                    expected_meeting_id: expected_meeting_id_ref,
                                                    terminal_error: &terminal_error,
                                                    context:
                                                        "driver-disconnect active-meeting lookup",
                                                },
                                            )
                                            .await
                                        {
                                            Ok(()) => return,
                                            Err(mark_err) => {
                                                warn!(
                                                    guild_id = %guild_key,
                                                    meeting_id = expected_meeting_id_ref,
                                                    error = %mark_err,
                                                    "failed to mark recording failed after driver-disconnect lookup exhaustion; rescheduling"
                                                );
                                                if let TerminalCleanupRetryDecision::Cleared {
                                                    removed_session,
                                                } = runtime
                                                    .handle_terminal_cleanup_retry_failure(
                                                        TerminalCleanupRetryFailureRequest {
                                                            guild_key: &guild_key,
                                                            expected_meeting_id:
                                                                expected_meeting_id_ref,
                                                            phase: "driver-disconnect active-meeting lookup",
                                                            err: &mark_err,
                                                        },
                                                        &mut terminal_cleanup_failures,
                                                    )
                                                    .await
                                                {
                                                    drop(lifecycle_permit);
                                                    runtime
                                                        .finish_terminal_absence_cleanup(
                                                            &ctx_for_task,
                                                            runtime.guild_id,
                                                            &guild_key,
                                                            expected_meeting_id_ref,
                                                            "driver-disconnect active-meeting lookup",
                                                            *removed_session,
                                                    )
                                                    .await;
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    continue;
                                }
                            };
                            if current_meeting_id.as_deref() != Some(expected_meeting_id_ref) {
                                let mut startups = runtime.recording_startups.lock().await;
                                clear_matching_recording_startup(
                                    &mut startups,
                                    &guild_key,
                                    expected_meeting_id_ref,
                                );
                                return;
                            }
                            let target_voice_channel_id =
                                match runtime.active_meeting_voice_channel_result().await {
                                    Ok(Some(active_voice_channel))
                                        if active_voice_channel.meeting_id
                                            == expected_meeting_id_ref =>
                                    {
                                        active_voice_channel.voice_channel_id
                                    }
                                    Ok(Some(active_voice_channel)) => {
                                        warn!(
                                            guild_id = %guild_key,
                                            meeting_id = expected_meeting_id_ref,
                                            actual_meeting_id = %active_voice_channel.meeting_id,
                                            "driver-disconnect voice-channel lookup found a different active meeting"
                                        );
                                        let local = runtime.lifecycle_local_state();
                                        clear_failed_recording_start_local_state_with_dependencies(
                                            &local,
                                            &guild_key,
                                            expected_meeting_id_ref,
                                            FailedRecordingStartLocalCleanup::FullRuntimeState,
                                            |session: &RecordingSession<MeetingChunkStorage>, tracker| {
                                                session.persist_ssrc_mapping(tracker);
                                            },
                                        )
                                        .await;
                                        return;
                                    }
                                    Ok(None) => {
                                        let terminal_error = "active recording voice channel disappeared during driver-disconnect grace";
                                        warn!(
                                            guild_id = %guild_key,
                                            meeting_id = expected_meeting_id_ref,
                                            "driver-disconnect voice-channel lookup returned no active meeting after active id verification; marking recording failed"
                                        );
                                        match runtime
                                            .fail_recording_after_lookup_exhaustion(
                                                &lifecycle_permit,
                                                &ctx_for_task,
                                                http.as_ref(),
                                                &RecordingLookupFailureRequest {
                                                    guild_id: runtime.guild_id,
                                                    guild_key: &guild_key,
                                                    expected_meeting_id:
                                                        expected_meeting_id_ref,
                                                    terminal_error,
                                                    context:
                                                        "driver-disconnect voice-channel absence",
                                                },
                                            )
                                            .await
                                        {
                                            Ok(()) => return,
                                            Err(mark_err) => {
                                                warn!(
                                                    guild_id = %guild_key,
                                                    meeting_id = expected_meeting_id_ref,
                                                    error = %mark_err,
                                                    "failed to mark recording failed after driver-disconnect voice-channel absence; rescheduling"
                                                );
                                                if let TerminalCleanupRetryDecision::Cleared {
                                                    removed_session,
                                                } = runtime
                                                    .handle_terminal_cleanup_retry_failure(
                                                        TerminalCleanupRetryFailureRequest {
                                                            guild_key: &guild_key,
                                                            expected_meeting_id:
                                                                expected_meeting_id_ref,
                                                            phase: "driver-disconnect voice-channel absence",
                                                            err: &mark_err,
                                                        },
                                                        &mut terminal_cleanup_failures,
                                                    )
                                                    .await
                                                {
                                                    drop(lifecycle_permit);
                                                    runtime
                                                        .finish_terminal_absence_cleanup(
                                                            &ctx_for_task,
                                                            runtime.guild_id,
                                                            &guild_key,
                                                            expected_meeting_id_ref,
                                                            "driver-disconnect voice-channel absence",
                                                            *removed_session,
                                                        )
                                                        .await;
                                                    return;
                                                }
                                                continue;
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        let lookup_error = err.to_string();
                                        let terminal_error = recording_lookup_terminal_error(
                                            &mut lookup_failures,
                                            "driver-disconnect voice-channel lookup",
                                            &lookup_error,
                                        );
                                        warn!(
                                            guild_id = %guild_key,
                                            meeting_id = expected_meeting_id_ref,
                                            error = %err,
                                            attempts = lookup_failures,
                                            "failed to resolve active voice channel during driver-disconnect grace; rescheduling"
                                        );
                                        if let Some(terminal_error) = terminal_error {
                                            warn!(
                                                guild_id = %guild_key,
                                                meeting_id = expected_meeting_id_ref,
                                                attempts = lookup_failures,
                                                "driver-disconnect voice-channel lookup retry limit reached; marking recording failed"
                                            );
                                            match runtime
                                                .fail_recording_after_lookup_exhaustion(
                                                    &lifecycle_permit,
                                                    &ctx_for_task,
                                                    http.as_ref(),
                                                    &RecordingLookupFailureRequest {
                                                        guild_id: runtime.guild_id,
                                                        guild_key: &guild_key,
                                                        expected_meeting_id:
                                                            expected_meeting_id_ref,
                                                        terminal_error: &terminal_error,
                                                        context:
                                                            "driver-disconnect voice-channel lookup",
                                                    },
                                                )
                                                .await
                                            {
                                                Ok(()) => return,
                                                Err(mark_err) => {
                                                    warn!(
                                                        guild_id = %guild_key,
                                                        meeting_id = expected_meeting_id_ref,
                                                        error = %mark_err,
                                                        "failed to mark recording failed after driver-disconnect voice-channel lookup exhaustion; rescheduling"
                                                    );
                                                    if let TerminalCleanupRetryDecision::Cleared {
                                                        removed_session,
                                                    } = runtime
                                                        .handle_terminal_cleanup_retry_failure(
                                                            TerminalCleanupRetryFailureRequest {
                                                                guild_key: &guild_key,
                                                                expected_meeting_id:
                                                                    expected_meeting_id_ref,
                                                                phase: "driver-disconnect voice-channel lookup",
                                                                err: &mark_err,
                                                            },
                                                            &mut terminal_cleanup_failures,
                                                        )
                                                        .await
                                                    {
                                                        drop(lifecycle_permit);
                                                        runtime
                                                            .finish_terminal_absence_cleanup(
                                                                &ctx_for_task,
                                                                runtime.guild_id,
                                                                &guild_key,
                                                                expected_meeting_id_ref,
                                                                "driver-disconnect voice-channel lookup",
                                                                *removed_session,
                                                        )
                                                        .await;
                                                        return;
                                                    }
                                                }
                                            }
                                        }
                                        continue;
                                    }
                                };
                            reset_recording_lookup_failures(&mut lookup_failures);
                            let reconnected = is_bot_connected_to_voice_channel(
                                &ctx_for_task,
                                runtime.guild_id,
                                target_voice_channel_id,
                            );
                            match decide_driver_disconnect_grace_expiry(reconnected) {
                                GraceExpiryDecision::Reschedule => {
                                    let terminal_error = driver_disconnect_cache_miss_terminal_error(
                                        &mut grace_cache_misses,
                                    );
                                    warn!(
                                        guild_id = %runtime.guild_id,
                                        target_voice_channel_id,
                                        cache_misses = grace_cache_misses,
                                        "voice state cache unavailable on driver-disconnect grace expiry; rescheduling stop check"
                                    );
                                    if let Some(terminal_error) = terminal_error {
                                        warn!(
                                            guild_id = %guild_key,
                                            meeting_id = expected_meeting_id_ref,
                                            cache_misses = grace_cache_misses,
                                            "driver-disconnect cache-miss retry limit reached; marking recording failed"
                                        );
                                        match runtime
                                            .fail_recording_after_teardown_exhaustion(
                                                &lifecycle_permit,
                                                &ctx_for_task,
                                                runtime.guild_id,
                                                &guild_key,
                                                expected_meeting_id_ref,
                                                &terminal_error,
                                            )
                                            .await
                                        {
                                            Ok(()) => {
                                                if let Err(status_err) = runtime
                                                    .update_status_message(
                                                        &http,
                                                        expected_meeting_id_ref,
                                                        StatusMessageUpdate::Failed {
                                                            phase: "Voice state cache",
                                                            error: &terminal_error,
                                                        },
                                                    )
                                                    .await
                                                {
                                                    warn!(
                                                        guild_id = %guild_key,
                                                        meeting_id = expected_meeting_id_ref,
                                                        error = %status_err,
                                                        "failed to notify driver-disconnect cache-miss exhaustion"
                                                    );
                                                }
                                                return;
                                            }
                                            Err(mark_err) => {
                                                warn!(
                                                    guild_id = %guild_key,
                                                    meeting_id = expected_meeting_id_ref,
                                                    error = %mark_err,
                                                    "failed to mark recording failed after driver-disconnect cache-miss exhaustion; rescheduling"
                                                );
                                                if let TerminalCleanupRetryDecision::Cleared {
                                                    removed_session,
                                                } = runtime
                                                    .handle_terminal_cleanup_retry_failure(
                                                        TerminalCleanupRetryFailureRequest {
                                                            guild_key: &guild_key,
                                                            expected_meeting_id:
                                                                expected_meeting_id_ref,
                                                            phase: "driver-disconnect cache-miss exhaustion",
                                                            err: &mark_err,
                                                        },
                                                        &mut terminal_cleanup_failures,
                                                    )
                                                    .await
                                                {
                                                    drop(lifecycle_permit);
                                                    runtime
                                                        .finish_terminal_absence_cleanup(
                                                            &ctx_for_task,
                                                            runtime.guild_id,
                                                            &guild_key,
                                                            expected_meeting_id_ref,
                                                            "driver-disconnect cache-miss exhaustion",
                                                            *removed_session,
                                                        )
                                                        .await;
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    continue;
                                }
                                GraceExpiryDecision::Cancel => return,
                                GraceExpiryDecision::Stop => {
                                    // Reset only the cache-miss counter; flush/stop
                                    // failure counters keep enforcing their own limits
                                    // across rescheduled Stop-path iterations.
                                    grace_cache_misses = 0;
                                }
                            }
                            let teardown_request = RecordingStopTeardownRequest {
                                guild_key: &guild_key,
                                caller_user_id: "driver-disconnect",
                                caller_role: UserRole::BotAdmin,
                                expected_meeting_id: expected_meeting_id_ref,
                                reason: StopReason::ClientDisconnect,
                                phase: "driver disconnect",
                            };
                            match runtime
                                .prepare_recording_stop_after_teardown(
                                    &lifecycle_permit,
                                    &teardown_request,
                                )
                                .await
                            {
                                Ok((result, removed_session)) => {
                                    let reset_guard =
                                        Arc::clone(&runtime.ssrc_tracker_reset_gate)
                                            .lock_owned()
                                            .await;
                                    drop(lifecycle_permit);
                                    if let Err(err) = runtime
                                        .leave_after_recording_stop(
                                            &ctx_for_task,
                                            &guild_key,
                                            expected_meeting_id_ref,
                                            "driver disconnect",
                                            result.summary_job_deferred,
                                            removed_session,
                                            reset_guard,
                                        )
                                        .await
                                    {
                                        warn!(
                                            guild_id = %guild_key,
                                            meeting_id = expected_meeting_id_ref,
                                            error = %err,
                                            "driver-disconnect tail audio flush incomplete; marked recording failed"
                                        );
                                        return;
                                    }
                                    break result;
                                }
                                Err(RecordingTeardownError::Stop(err)) => {
                                    if err.is_target_absent() {
                                        warn!(
                                            guild_id = %guild_key,
                                            meeting_id = expected_meeting_id_ref,
                                            error = %err,
                                            "driver-disconnect terminal cleanup retry found no active meeting; treating as already handled"
                                        );
                                        let removed_session = runtime
                                            .remove_local_recording_state_after_terminal_absence(
                                                &guild_key,
                                                expected_meeting_id_ref,
                                            )
                                            .await;
                                        drop(lifecycle_permit);
                                        runtime
                                            .finish_terminal_absence_cleanup(
                                                &ctx_for_task,
                                                runtime.guild_id,
                                                &guild_key,
                                                expected_meeting_id_ref,
                                                "driver-disconnect terminal cleanup retry",
                                                removed_session,
                                            )
                                            .await;
                                        return;
                                    }
                                    let terminal_error = recording_stop_terminal_error(
                                        &mut stop_failures,
                                        "driver-disconnect",
                                        &err.to_string(),
                                    );
                                    warn!(
                                        guild_id = %guild_key,
                                        meeting_id = expected_meeting_id_ref,
                                        error = %err,
                                        attempts = stop_failures,
                                        "failed to stop recording on driver disconnect; rescheduling"
                                    );
                                    if let Some(terminal_error) = terminal_error {
                                        warn!(
                                            guild_id = %guild_key,
                                            meeting_id = expected_meeting_id_ref,
                                            attempts = stop_failures,
                                            "driver-disconnect stop retry limit reached; marking recording failed"
                                        );
                                        match runtime
                                            .fail_recording_after_teardown_exhaustion(
                                                &lifecycle_permit,
                                                &ctx_for_task,
                                                runtime.guild_id,
                                                &guild_key,
                                                expected_meeting_id_ref,
                                                &terminal_error,
                                            )
                                            .await
                                        {
                                            Ok(()) => {
                                                if let Err(status_err) = runtime
                                                    .update_status_message(
                                                        &http,
                                                        expected_meeting_id_ref,
                                                        StatusMessageUpdate::Failed {
                                                            phase: "Recording stop",
                                                            error: &terminal_error,
                                                        },
                                                    )
                                                    .await
                                                {
                                                    warn!(
                                                        guild_id = %guild_key,
                                                        meeting_id = expected_meeting_id_ref,
                                                        error = %status_err,
                                                        "failed to notify driver-disconnect stop retry exhaustion"
                                                    );
                                                }
                                                return;
                                            }
                                            Err(mark_err) => {
                                                warn!(
                                                    guild_id = %guild_key,
                                                    meeting_id = expected_meeting_id_ref,
                                                    error = %mark_err,
                                                    "failed to mark recording failed after driver-disconnect stop exhaustion; rescheduling"
                                                );
                                                if let TerminalCleanupRetryDecision::Cleared {
                                                    removed_session,
                                                } = runtime
                                                    .handle_terminal_cleanup_retry_failure(
                                                        TerminalCleanupRetryFailureRequest {
                                                            guild_key: &guild_key,
                                                            expected_meeting_id:
                                                                expected_meeting_id_ref,
                                                            phase: "driver-disconnect stop exhaustion",
                                                            err: &mark_err,
                                                        },
                                                        &mut terminal_cleanup_failures,
                                                    )
                                                    .await
                                                {
                                                    drop(lifecycle_permit);
                                                    runtime
                                                        .finish_terminal_absence_cleanup(
                                                            &ctx_for_task,
                                                            runtime.guild_id,
                                                            &guild_key,
                                                            expected_meeting_id_ref,
                                                            "driver-disconnect stop exhaustion",
                                                            *removed_session,
                                                        )
                                                        .await;
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    continue;
                                }
                            }
                        };
                        let summary_job_enqueued = stop_result.summary_job_enqueued;
                        let stop_result = stop_result.stop_result;
                        if stop_result.outcome == StopOutcome::Owner
                            && let Err(err) = runtime
                                .update_status_message(
                                    &http,
                                    &stop_result.meeting_id,
                                    StatusMessageUpdate::RecordingStopped,
                                )
                                .await
                        {
                            warn!(
                                guild_id = %guild_key,
                                meeting_id = %stop_result.meeting_id,
                                error = %err,
                                "failed to update status message after driver disconnect stop"
                            );
                        }
                        if summary_job_enqueued && runtime.summary_job_processing_enabled {
                            tokio::select! {
                                summary_result = run_summary_background(
                                    &runtime,
                                    Arc::clone(&http),
                                    &stop_result.meeting_id,
                                ) => {
                                    if let Err(err) = summary_result {
                                        warn!(
                                            guild_id = %guild_key,
                                            meeting_id = %stop_result.meeting_id,
                                            error = %err,
                                            "failed to process summary after driver disconnect"
                                        );
                                    }
                                }
                                _ = runtime.shutdown_token.cancelled() => {
                                    debug!(
                                        guild_id = %guild_key,
                                        meeting_id = %stop_result.meeting_id,
                                        "driver-disconnect summary task deferred by shutdown"
                                    );
                                }
                            }
                        }
                    });
                }
            }
            _ => {}
        }
        None
    }
}

pub fn ingest_voice_frames_into_session<S: ChunkStorage>(
    session: &mut RecordingSession<S>,
    adapted: &AdaptedVoiceFrames,
) -> Result<Vec<PersistedChunk>, String> {
    for (user_id, frame) in &adapted.per_user {
        session.ingest_frame(user_id, frame.clone());
    }

    session
        .flush_due(Instant::now())
        .map(|result| {
            if result.newly_failed > 0 {
                tracing::warn!(
                    failed_count = result.failed.len(),
                    newly_failed = result.newly_failed,
                    cumulative_dropped_chunks = result.audio_loss.dropped_chunks,
                    cumulative_dropped_bytes = result.audio_loss.dropped_bytes,
                    "some audio chunks could not be persisted or were dropped during ingest flush"
                );
            }
            result.persisted
        })
        .map_err(|err| err.to_string())
}

fn now_ms() -> u64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as u64,
        Err(err) => {
            warn!(error = %err, "system clock is before UNIX epoch, returning 0");
            0
        }
    }
}

fn is_bot_connected_to_voice_channel(
    ctx: &Context,
    guild_id: GuildId,
    target_voice_channel_id: u64,
) -> Option<bool> {
    let guild = ctx.cache.guild(guild_id)?;
    let bot_user_id = ctx.cache.current_user().id;
    let connected_channel = guild
        .voice_states
        .get(&bot_user_id)
        .and_then(|voice| voice.channel_id)
        .map(|channel| channel.get());
    Some(connected_channel == Some(target_voice_channel_id))
}

fn count_non_bot_members_in_target_voice(
    ctx: &Context,
    guild_id: GuildId,
    target_voice_channel_id: u64,
) -> Option<usize> {
    let guild = ctx.cache.guild(guild_id)?;
    let mut non_bot_count = 0usize;
    for (user_id, voice_state) in &guild.voice_states {
        if voice_state.channel_id.map(|channel| channel.get()) != Some(target_voice_channel_id) {
            continue;
        }
        let is_bot = voice_state
            .member
            .as_ref()
            .map(|member| member.user.bot)
            .or_else(|| ctx.cache.user(*user_id).map(|user| user.bot))
            .unwrap_or(false);
        if !is_bot {
            non_bot_count += 1;
        }
    }
    Some(non_bot_count)
}

fn scheduled_recording_channels_valid(
    ctx: &Context,
    guild_id: GuildId,
    creator_id: u64,
    voice_channel_id: u64,
    report_channel_id: u64,
) -> bool {
    use serenity::all::{ChannelType, Permissions};

    let Some(guild) = ctx.cache.guild(guild_id) else {
        return false;
    };
    let Some(voice_channel) = guild.channels.get(&ChannelId::new(voice_channel_id)) else {
        return false;
    };
    let Some(report_channel) = guild.channels.get(&ChannelId::new(report_channel_id)) else {
        return false;
    };
    if !matches!(voice_channel.kind, ChannelType::Voice | ChannelType::Stage)
        || report_channel.kind != ChannelType::Text
    {
        return false;
    }
    let bot_id = ctx.cache.current_user().id;
    let Some(bot_member) = guild.members.get(&bot_id) else {
        return false;
    };
    let Some(creator_member) = guild.members.get(&UserId::new(creator_id)) else {
        return false;
    };
    let bot_voice_permissions = guild.user_permissions_in(voice_channel, bot_member);
    let bot_report_permissions = guild.user_permissions_in(report_channel, bot_member);
    let creator_voice_permissions = guild.user_permissions_in(voice_channel, creator_member);
    let creator_report_permissions = guild.user_permissions_in(report_channel, creator_member);
    bot_voice_permissions.contains(Permissions::CONNECT | Permissions::VIEW_CHANNEL)
        && bot_report_permissions.contains(Permissions::SEND_MESSAGES | Permissions::VIEW_CHANNEL)
        && creator_voice_permissions.contains(Permissions::VIEW_CHANNEL)
        && creator_report_permissions.contains(Permissions::VIEW_CHANNEL)
}

fn resolve_bot_permissions(
    ctx: &Context,
    guild_id: GuildId,
    voice_channel_id: Option<u64>,
    text_channel_id: Option<u64>,
) -> PermissionSet {
    use serenity::all::Permissions;

    let Some(guild) = ctx.cache.guild(guild_id) else {
        warn!(guild_id = %guild_id, "guild not found in cache, denying bot permissions");
        return denied_bot_permissions();
    };
    let bot_id = ctx.cache.current_user().id;
    let Some(member) = guild.members.get(&bot_id) else {
        warn!(guild_id = %guild_id, bot_id = %bot_id, "bot member not found in cache, denying bot permissions");
        return denied_bot_permissions();
    };

    let voice_channel_permission = voice_channel_id.and_then(|vc_id| {
        let channel = guild.channels.get(&ChannelId::new(vc_id))?;
        let perms = guild.user_permissions_in(channel, member);
        Some(perms.contains(Permissions::CONNECT))
    });

    let text_channel_permission = text_channel_id.and_then(|tc_id| {
        let channel = guild.channels.get(&ChannelId::new(tc_id))?;
        let perms = guild.user_permissions_in(channel, member);
        Some(perms.contains(Permissions::SEND_MESSAGES))
    });

    bot_permissions_from_cache_state(
        true,
        true,
        voice_channel_permission,
        text_channel_permission,
    )
}

fn resolve_command_user_role(
    ctx: &Context,
    guild_id: GuildId,
    user_id: UserId,
    interaction_member: Option<&Member>,
    bot_admin_user_ids: &HashSet<String>,
) -> UserRole {
    use serenity::all::{Permissions, RoleId};

    if bot_admin_user_ids.contains(&user_id.get().to_string()) {
        return UserRole::BotAdmin;
    }

    let Some(guild) = ctx.cache.guild(guild_id) else {
        return interaction_member
            .and_then(|member| member.permissions)
            .filter(|permissions| permissions.contains(Permissions::ADMINISTRATOR))
            .map(|_| UserRole::GuildAdmin)
            .unwrap_or_else(|| {
                warn!(guild_id = %guild_id, user_id = %user_id, "guild not found in cache, treating command user as member");
                UserRole::Member
            });
    };
    if guild.owner_id == user_id {
        return UserRole::GuildAdmin;
    }
    if interaction_member
        .and_then(|member| member.permissions)
        .is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR))
    {
        return UserRole::GuildAdmin;
    }
    let cached_member = guild.members.get(&user_id);
    let role_ids = interaction_member
        .map(|member| member.roles.as_slice())
        .or_else(|| cached_member.map(|member| member.roles.as_slice()));
    let Some(role_ids) = role_ids else {
        warn!(guild_id = %guild_id, user_id = %user_id, "command user not found in cache, treating as member");
        return UserRole::Member;
    };
    let everyone_is_admin = guild
        .roles
        .get(&RoleId::new(guild_id.get()))
        .is_some_and(|role| role.permissions.contains(Permissions::ADMINISTRATOR));
    let role_is_admin = role_ids.iter().any(|role_id| {
        guild
            .roles
            .get(role_id)
            .is_some_and(|role| role.permissions.contains(Permissions::ADMINISTRATOR))
    });
    if everyone_is_admin || role_is_admin {
        UserRole::GuildAdmin
    } else {
        UserRole::Member
    }
}

fn resolve_command_member_roles(
    ctx: &Context,
    guild_id: GuildId,
    user_id: UserId,
    interaction_member: Option<&Member>,
) -> Option<Vec<String>> {
    if let Some(member) = interaction_member {
        return Some(
            member
                .roles
                .iter()
                .map(|role_id| role_id.get().to_string())
                .collect(),
        );
    }
    ctx.cache.guild(guild_id).and_then(|guild| {
        guild.members.get(&user_id).map(|member| {
            member
                .roles
                .iter()
                .map(|role_id| role_id.get().to_string())
                .collect()
        })
    })
}

fn authorize_runtime_rbac_permission(
    permission: RbacPermission,
    guild_id: &str,
    caller_role: UserRole,
    member_roles: Option<&[String]>,
    role_grants: &[crate::domain::authz::RbacRoleGrant],
    is_meeting_starter: bool,
) -> Result<(), CommandError> {
    let decision = resolve_rbac_permission(
        permission,
        guild_id,
        RbacSubject {
            is_bot_admin: caller_role == UserRole::BotAdmin,
            is_guild_admin: caller_role == UserRole::GuildAdmin,
            has_channel_view: false,
            is_meeting_starter,
        },
        member_roles
            .map(MemberRoleSource::Available)
            .unwrap_or(MemberRoleSource::LookupFailed),
        role_grants,
    );
    if decision.allowed {
        Ok(())
    } else {
        Err(CommandError::Unauthorized(match permission {
            RbacPermission::RecordingStart => "start recording",
            RbacPermission::RecordingStop => "stop recording",
            _ => "use command",
        }))
    }
}

pub fn denied_bot_permissions() -> PermissionSet {
    PermissionSet {
        can_connect_voice: false,
        can_send_messages: false,
    }
}

pub fn bot_permissions_from_cache_state(
    guild_present: bool,
    bot_member_present: bool,
    voice_channel_permission: Option<bool>,
    text_channel_permission: Option<bool>,
) -> PermissionSet {
    if !guild_present || !bot_member_present {
        return denied_bot_permissions();
    }
    PermissionSet {
        can_connect_voice: voice_channel_permission.unwrap_or(false),
        can_send_messages: text_channel_permission.unwrap_or(false),
    }
}

fn resolve_user_voice_channel_id(ctx: &Context, guild_id: GuildId, user_id: UserId) -> Option<u64> {
    let guild = ctx.cache.guild(guild_id)?;
    guild
        .voice_states
        .get(&user_id)
        .and_then(|state| state.channel_id)
        .map(|id| id.get())
}

const MAX_VOICE_CHANNEL_NAME_CHARS: usize = 100;

/// Voice channel names are administrator-controlled text that reaches
/// agent-consumed manifests and bot-posted messages. Strip control/format
/// characters (zero-width and bidi overrides can smuggle invisible prompt
/// instructions) and cap the length; mention ping risk is handled by the
/// HTTP client's empty default allowed_mentions.
fn sanitize_voice_channel_name(name: &str) -> Option<String> {
    let sanitized = name
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(*ch as u32, 0x00AD | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x2069 | 0xFEFF))
        .take(MAX_VOICE_CHANNEL_NAME_CHARS)
        .collect::<String>();
    (!sanitized.trim().is_empty()).then_some(sanitized)
}

fn resolve_voice_channel_name(ctx: &Context, guild_id: GuildId, channel_id: u64) -> Option<String> {
    let guild = ctx.cache.guild(guild_id)?;
    guild
        .channels
        .get(&ChannelId::new(channel_id))
        .and_then(|channel| sanitize_voice_channel_name(&channel.name))
}

pub fn stop_reason_from_interaction(command: &CommandInteraction) -> Result<StopReason, String> {
    for option in &command.data.options {
        if option.name != "reason" {
            continue;
        }
        if let CommandDataOptionValue::String(value) = &option.value {
            return parse_stop_reason(value);
        }
    }
    Ok(StopReason::Manual)
}

pub fn parse_stop_reason(value: &str) -> Result<StopReason, String> {
    StopReason::parse_str(value).ok_or_else(|| format!("invalid stop reason: {value}"))
}

/// Runs summary + notify in a background context (merge is handled inside the job).
/// All errors are handled internally (failure notification + status update).
async fn run_summary_background(
    handler: &ScaffoldHandler,
    http: Arc<Http>,
    meeting_id: &str,
) -> Result<(), String> {
    handler.run_summary_and_notify(http, meeting_id).await
}

async fn post_summary_to_report_channel(
    http: &Http,
    report_channel_id: u64,
    chunks: &[String],
) -> Result<(), String> {
    let channel = ChannelId::new(report_channel_id);
    for chunk in chunks {
        if chunk.trim().is_empty() {
            continue;
        }
        channel
            .say(http, chunk)
            .await
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

async fn post_summary_to_channel(
    http: &Http,
    channel_id: u64,
    chunks: &[String],
) -> Result<(), String> {
    post_summary_to_report_channel(http, channel_id, chunks).await
}

async fn validate_summary_thread(http: &Http, thread_id: u64) -> Result<u64, String> {
    let channel_id = ChannelId::new(thread_id);
    let channel = channel_id
        .to_channel(http)
        .await
        .map_err(|err| err.to_string())?
        .guild()
        .ok_or_else(|| "summary thread is not a guild channel".to_owned())?;
    let metadata = channel
        .thread_metadata
        .ok_or_else(|| "summary channel is not a thread".to_owned())?;
    if metadata.archived || metadata.locked {
        channel_id
            .edit_thread(http, EditThread::new().archived(false).locked(false))
            .await
            .map_err(|err| err.to_string())?;
    }
    Ok(thread_id)
}

async fn ensure_summary_thread(
    http: &Http,
    channel_id: &str,
    message_id: &str,
    meeting_id: &str,
    existing_thread_id: Option<String>,
) -> Result<u64, String> {
    let saved_thread_id = existing_thread_id.and_then(|id| id.parse::<u64>().ok());
    if let Some(thread_id) = saved_thread_id
        && let Ok(thread_id) = validate_summary_thread(http, thread_id).await
    {
        return Ok(thread_id);
    }
    let channel_id = channel_id
        .parse::<u64>()
        .map_err(|err| format!("invalid status channel id: {err}"))?;
    let message_id = message_id
        .parse::<u64>()
        .map_err(|err| format!("invalid status message id: {err}"))?;
    let channel = ChannelId::new(channel_id);
    if let Ok(message) = channel.message(http, MessageId::new(message_id)).await
        && let Some(thread) = message.thread
        && let Ok(thread_id) = validate_summary_thread(http, thread.id.get()).await
    {
        return Ok(thread_id);
    }
    match channel
        .create_thread_from_message(
            http,
            MessageId::new(message_id),
            CreateThread::new(format!("要約 {meeting_id}")),
        )
        .await
    {
        Ok(thread) => Ok(thread.id.get()),
        Err(create_error) => {
            if let Ok(message) = channel.message(http, MessageId::new(message_id)).await
                && let Some(thread) = message.thread
                && let Ok(thread_id) = validate_summary_thread(http, thread.id.get()).await
            {
                return Ok(thread_id);
            }
            Err(create_error.to_string())
        }
    }
}

fn meeting_voice_channel_display(meeting: &StoredMeeting) -> String {
    meeting
        .voice_channel_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("VC ID: {}", meeting.voice_channel_id))
}

fn summary_chunks_with_voice_channel_metadata(
    meeting: &StoredMeeting,
    chunks: Vec<String>,
) -> Vec<String> {
    let display = meeting_voice_channel_display(meeting);
    let has_name = meeting
        .voice_channel_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .is_some();
    let header = if has_name {
        format!("VC: {display} ({})", meeting.voice_channel_id)
    } else {
        display
    };
    let mut with_metadata = Vec::with_capacity(chunks.len().saturating_add(1));
    with_metadata.push(header);
    with_metadata.extend(chunks);
    with_metadata
}

async fn post_failure_to_report_channel(
    http: &Http,
    report_channel_id: u64,
    meeting_id: &str,
    error_message: &str,
) -> Result<(), String> {
    let base = format!("要約処理に失敗しました: meeting_id={meeting_id}\nerror={error_message}");
    let channel = ChannelId::new(report_channel_id);
    for part in split_discord_message(&base, DISCORD_MESSAGE_LIMIT) {
        if part.trim().is_empty() {
            continue;
        }
        channel
            .say(http, part)
            .await
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod status_message_tests {
    use super::*;
    use crate::audio::receiver::{BufferedFrame, ReceiverConfig};
    use crate::domain::authz::RbacRoleGrant;
    use crate::infrastructure::sql_store::{FakeSqlExecutor, SqlExecutor, SqlJobQueue};
    use crate::infrastructure::storage_fs::{ChunkStorageError, SavedChunk};
    use serenity::async_trait;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_live_transcription_save_does_not_block_other_tokio_tasks() {
        let service = Arc::new(tokio::sync::Mutex::new(()));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let saving_service = Arc::clone(&service);
        let saving = tokio::spawn(async move {
            with_service_lock_blocking(&saving_service, move |_| {
                entered_tx.send(()).expect("test receiver remains open");
                release_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("test releases the simulated slow database");
            })
            .await;
        });

        entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("blocking save starts");
        let (progress_tx, progress_rx) = std::sync::mpsc::channel();
        tokio::spawn(async move {
            progress_tx.send(()).expect("test receiver remains open");
        });
        progress_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("unrelated Tokio task progresses while the database save is slow");

        release_tx
            .send(())
            .expect("save remains blocked until released");
        saving.await.expect("save task completes");
    }

    #[test]
    fn generated_summary_persistence_failure_is_fatal_to_completion_path() {
        let mut executor = FakeSqlExecutor::strict();
        let params = [
            "m1-s-1",
            "m1",
            "## Summary\nresult",
            &crate::application::summary::SUMMARY_CONTEXT_SELECTION_VERSION.to_string(),
        ];
        executor.execute_error.insert(
            format!(
                "{}|{}",
                crate::infrastructure::sql::INSERT_SUMMARY_SQL,
                params.join("\u{1f}")
            ),
            "database unavailable".to_owned(),
        );

        let err = persist_generated_summary(&mut executor, "m1", "## Summary\nresult")
            .expect_err("database failure must prevent summary completion");

        assert!(err.contains("failed to persist generated summary"));
        assert!(err.contains("database unavailable"));
        assert_eq!(executor.executed.len(), 1);
        assert_eq!(
            executor.executed[0].0,
            crate::infrastructure::sql::INSERT_SUMMARY_SQL
        );
    }

    #[test]
    fn summary_job_processing_runs_only_in_all_role() {
        assert!(summary_job_processing_enabled_for_role(AppRole::All));
        assert!(!summary_job_processing_enabled_for_role(AppRole::WebBot));
        assert!(!summary_job_processing_enabled_for_role(AppRole::Worker));
    }

    #[test]
    fn runtime_rbac_allows_role_granted_recording_commands() {
        let member_roles = vec!["role-recorder".to_owned()];
        let role_grants = vec![
            RbacRoleGrant {
                guild_id: "guild-1".to_owned(),
                discord_role_id: "role-recorder".to_owned(),
                permission: RbacPermission::RecordingStart,
            },
            RbacRoleGrant {
                guild_id: "guild-1".to_owned(),
                discord_role_id: "role-recorder".to_owned(),
                permission: RbacPermission::RecordingStop,
            },
        ];

        assert_eq!(
            authorize_runtime_rbac_permission(
                RbacPermission::RecordingStart,
                "guild-1",
                UserRole::Member,
                Some(&member_roles),
                &role_grants,
                false,
            ),
            Ok(())
        );
        assert_eq!(
            authorize_runtime_rbac_permission(
                RbacPermission::RecordingStop,
                "guild-1",
                UserRole::Member,
                Some(&member_roles),
                &role_grants,
                false,
            ),
            Ok(())
        );
    }

    #[test]
    fn runtime_rbac_preserves_legacy_stop_starter_fallback() {
        assert_eq!(
            authorize_runtime_rbac_permission(
                RbacPermission::RecordingStop,
                "guild-1",
                UserRole::Member,
                None,
                &[],
                true,
            ),
            Ok(())
        );
        assert_eq!(
            authorize_runtime_rbac_permission(
                RbacPermission::RecordingStop,
                "guild-1",
                UserRole::Member,
                None,
                &[],
                false,
            ),
            Err(CommandError::Unauthorized("stop recording"))
        );
    }

    #[derive(Debug, Clone)]
    struct RuntimeFlakyChunkStorage {
        failures_remaining: Arc<AtomicUsize>,
        saved_chunks: Arc<AtomicUsize>,
    }

    impl ChunkStorage for RuntimeFlakyChunkStorage {
        fn save_chunk(
            &self,
            _meeting_id: &str,
            user_id: &str,
            sequence: u64,
            start_ms: u64,
            bytes: &[u8],
        ) -> Result<SavedChunk, ChunkStorageError> {
            if self
                .failures_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                    if value > 0 { Some(value - 1) } else { None }
                })
                .is_ok()
            {
                return Err(ChunkStorageError::Io("injected failure".to_owned()));
            }
            self.saved_chunks.fetch_add(1, Ordering::SeqCst);
            Ok(SavedChunk {
                path: std::env::temp_dir().join(format!("{user_id}_{sequence}_{start_ms}.wav")),
                size_bytes: bytes.len(),
            })
        }
    }

    fn session_with_one_flaky_chunk(failures: usize) -> RecordingSession<RuntimeFlakyChunkStorage> {
        session_with_one_flaky_chunk_and_counter(failures, Arc::new(AtomicUsize::new(0)))
    }

    fn session_with_one_flaky_chunk_and_counter(
        failures: usize,
        saved_chunks: Arc<AtomicUsize>,
    ) -> RecordingSession<RuntimeFlakyChunkStorage> {
        let mut session = RecordingSession::new(
            "meeting-1".to_owned(),
            RuntimeFlakyChunkStorage {
                failures_remaining: Arc::new(AtomicUsize::new(failures)),
                saved_chunks,
            },
            ReceiverConfig {
                chunk_duration: Duration::from_secs(20),
                silence_flush_duration: Duration::from_secs(30),
            },
            48_000,
        );
        session.ingest_frame(
            "u1",
            BufferedFrame {
                timestamp_ms: 1_000,
                pcm_16le_bytes: vec![0, 0, 1, 0],
                opus_packet: None,
            },
        );
        session
    }

    fn assert_final_flush_failure_is_retryable(phase: &str) {
        let mut session = session_with_one_flaky_chunk(1);

        assert!(flush_session_for_teardown(&mut session, "g1", phase).is_err());
        assert!(
            flush_session_for_teardown(&mut session, "g1", phase).is_ok(),
            "{phase} should be able to retry retained failed chunks"
        );
    }

    #[test]
    fn shutdown_flushes_pending_recording_chunks() {
        let saved_chunks = Arc::new(AtomicUsize::new(0));
        let session = session_with_one_flaky_chunk_and_counter(0, Arc::clone(&saved_chunks));
        let mut sessions = HashMap::from([("g1".to_owned(), session)]);

        assert_eq!(flush_sessions_for_shutdown(&mut sessions), 1);
        assert_eq!(saved_chunks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_start_cleanup_flushes_removed_session_chunks() {
        let saved_chunks = Arc::new(AtomicUsize::new(0));
        let mut session = session_with_one_flaky_chunk_and_counter(0, Arc::clone(&saved_chunks));

        flush_removed_session_after_stop(&mut session, "g1", "record-start failure cleanup")
            .expect("tail flush should succeed");

        assert_eq!(saved_chunks.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_start_cleanup_reports_removed_session_flush_failure() {
        let mut session = session_with_one_flaky_chunk(1);

        let err =
            flush_removed_session_after_stop(&mut session, "g1", "record-start failure cleanup")
                .expect_err("tail flush failures should be surfaced to callers");

        assert!(err.contains("failed to persist 1 tail audio chunk"));
    }

    #[test]
    fn summary_retry_exhaustion_only_on_durable_failed_status() {
        assert!(summary_retry_exhausted(
            Ok(crate::domain::JobStatus::Failed),
            "m1",
            "j1",
            "summary"
        ));
        assert!(!summary_retry_exhausted(
            Ok(crate::domain::JobStatus::Queued),
            "m1",
            "j1",
            "summary"
        ));
    }

    #[test]
    fn recovery_meeting_status_rejects_unknown_values() {
        assert_eq!(
            parse_meeting_status("recording"),
            Ok(crate::domain::MeetingStatus::Recording)
        );
        assert_eq!(
            parse_meeting_status("corrupt"),
            Err("unknown meeting status: corrupt".to_owned())
        );
    }

    struct RuntimeTempDir {
        path: PathBuf,
    }

    impl Drop for RuntimeTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn runtime_temp_dir(label: &str) -> RuntimeTempDir {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time should be after epoch")
            .as_nanos();
        RuntimeTempDir {
            path: std::env::temp_dir().join(format!("discord_transcript_runtime_{label}_{nanos}")),
        }
    }

    fn write_test_wav(path: &std::path::Path) {
        let wav = crate::audio::build_wav_bytes_raw(&vec![0; 2_000], 1_000, 1, 16)
            .expect("wav should build");
        std::fs::write(path, wav).expect("wav should be written");
    }

    #[test]
    fn audio_chunk_predicate_ignores_mixdown_and_empty_files() {
        let temp = runtime_temp_dir("audio_predicate");
        let audio_dir = temp.path.join("audio");
        std::fs::create_dir_all(&audio_dir).expect("audio dir should be created");
        write_test_wav(&audio_dir.join("mixdown.wav"));
        std::fs::write(audio_dir.join("user-empty.wav"), []).expect("empty wav should be written");

        assert_eq!(has_nonempty_audio_chunk(&audio_dir), Ok(false));

        std::fs::write(audio_dir.join("user-corrupt.WAV"), vec![0; 45])
            .expect("non-empty wav should be written");

        assert_eq!(has_nonempty_audio_chunk(&audio_dir), Ok(true));
    }

    #[test]
    fn startup_recovery_final_transcript_fallback_is_summary_pipeline_only() {
        assert!(recovery_can_resume_from_final_transcript(
            crate::domain::MeetingStatus::Stopping
        ));
        assert!(recovery_can_resume_from_final_transcript(
            crate::domain::MeetingStatus::Transcribing
        ));
        assert!(recovery_can_resume_from_final_transcript(
            crate::domain::MeetingStatus::Summarizing
        ));
        assert!(!recovery_can_resume_from_final_transcript(
            crate::domain::MeetingStatus::Recording
        ));
    }

    #[test]
    fn startup_recovery_local_session_presence_requires_matching_meeting() {
        let mut session = session_with_one_flaky_chunk(0);
        session.meeting_id = "m1".to_owned();
        let sessions = HashMap::from([("g1".to_owned(), session)]);

        assert!(has_matching_local_recovery_session(&sessions, "g1", "m1"));
        assert!(!has_matching_local_recovery_session(&sessions, "g1", "m2"));
        assert!(!has_matching_local_recovery_session(&sessions, "g2", "m1"));
    }

    #[test]
    fn startup_recovery_uses_nonempty_legacy_audio_when_primary_is_empty() {
        let temp = runtime_temp_dir("legacy_recovery");
        let mut meeting = recording_meeting();
        meeting.status = crate::domain::MeetingStatus::Stopping;
        let layout = crate::infrastructure::workspace::MeetingWorkspaceLayout::new(&temp.path);
        let workspace =
            layout.for_meeting(&meeting.guild_id, &meeting.voice_channel_id, &meeting.id);
        std::fs::create_dir_all(workspace.audio_dir()).expect("primary audio dir should exist");
        let legacy_dir = layout.legacy_meeting_dir(&meeting.id);
        std::fs::create_dir_all(&legacy_dir).expect("legacy audio dir should exist");
        write_test_wav(&legacy_dir.join("user-1.wav"));

        let recovered_audio =
            recoverable_audio_dir_with_legacy_fallback(workspace.audio_dir(), legacy_dir.clone())
                .expect("audio lookup should succeed");

        assert_eq!(
            recovered_audio,
            Some(RecoverableAudioDir {
                path: legacy_dir,
                is_legacy: true,
            })
        );

        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(meeting.clone());
        let effect = run_recovery(
            &mut store,
            &RecoveryCandidate {
                meeting_id: meeting.id,
                status: crate::domain::MeetingStatus::Stopping,
                voice_connected: false,
                has_local_session: false,
                has_recording_file: recovered_audio.is_some(),
            },
        )
        .expect("recovery should succeed");

        assert_eq!(
            effect,
            RecoveryEffect::SummaryRequeued {
                meeting_id: "m1".to_owned(),
            }
        );
    }

    #[test]
    fn final_transcript_recovery_rediscovers_legacy_playback_audio() {
        let temp = runtime_temp_dir("final_transcript_legacy_playback");
        let layout = crate::infrastructure::workspace::MeetingWorkspaceLayout::new(&temp.path);
        let primary_dir = layout.for_meeting("g1", "vc", "m1").audio_dir();
        let legacy_dir = layout.legacy_meeting_dir("m1");
        std::fs::create_dir_all(&primary_dir).expect("primary workspace should exist");
        std::fs::create_dir_all(&legacy_dir).expect("legacy audio directory should exist");
        write_test_wav(&legacy_dir.join("user-1.wav"));

        let recovered_dir = final_transcript_playback_dir(primary_dir, legacy_dir.clone())
            .expect("final transcript recovery should locate legacy audio");

        assert_eq!(recovered_dir, legacy_dir);
    }

    #[test]
    fn audio_dir_fallback_uses_legacy_when_primary_read_fails() {
        let temp = runtime_temp_dir("legacy_recovery_primary_error");
        std::fs::create_dir_all(&temp.path).expect("temp root should exist");
        let primary_file = temp.path.join("audio");
        std::fs::write(&primary_file, b"not a directory").expect("primary file should be written");
        let legacy_dir = temp.path.join("legacy");
        std::fs::create_dir_all(&legacy_dir).expect("legacy audio dir should exist");
        write_test_wav(&legacy_dir.join("user-1.wav"));

        let recovered_audio =
            recoverable_audio_dir_with_legacy_fallback(primary_file, legacy_dir.clone())
                .expect("legacy fallback should succeed after primary read error");

        assert_eq!(
            recovered_audio,
            Some(RecoverableAudioDir {
                path: legacy_dir,
                is_legacy: true,
            })
        );
    }

    #[test]
    fn summary_retry_backend_error_does_not_mark_exhausted() {
        assert!(!summary_retry_exhausted(
            Err(crate::infrastructure::queue::QueueError::Backend(
                "retry backend down".to_owned()
            )),
            "m1",
            "j1",
            "summary"
        ));
    }

    #[test]
    fn summary_retry_missing_or_invalid_job_does_not_mark_exhausted() {
        assert!(!summary_retry_exhausted(
            Err(crate::infrastructure::queue::QueueError::NotFound {
                job_id: "j1".to_owned()
            }),
            "m1",
            "j1",
            "summary"
        ));
        assert!(!summary_retry_exhausted(
            Err(crate::infrastructure::queue::QueueError::InvalidState {
                job_id: "j1".to_owned(),
                expected: "running".to_owned(),
                actual: "done".to_owned()
            }),
            "m1",
            "j1",
            "summary"
        ));
    }

    #[derive(Debug)]
    struct RecoverySummaryJobExecutor {
        inner: FakeSqlExecutor,
        job_status: String,
        next_run_at: Option<String>,
        stale_running: bool,
    }

    impl RecoverySummaryJobExecutor {
        fn new(job_status: &str, stale_running: bool) -> Self {
            let mut inner = FakeSqlExecutor::default();
            let enqueue_key = format!(
                "{}|{}",
                crate::infrastructure::sql::ENQUEUE_JOB_SQL,
                ["summary-m1", "m1", "summarize"].join("\u{1f}")
            );
            inner.execute_error.insert(
                enqueue_key,
                format!(
                    "{}duplicate job",
                    crate::infrastructure::sql_store::UNIQUE_VIOLATION_PREFIX
                ),
            );
            Self {
                inner,
                job_status: job_status.to_owned(),
                next_run_at: None,
                stale_running,
            }
        }
    }

    impl SqlExecutor for RecoverySummaryJobExecutor {
        fn execute(&mut self, sql: &str, params: &[String]) -> Result<u64, String> {
            self.inner.executed.push((sql.to_owned(), params.to_vec()));
            if sql == RECOVERY_REQUEUE_STALE_RUNNING_SUMMARY_JOB_SQL {
                if self.job_status == "running" && self.stale_running {
                    self.job_status = "queued".to_owned();
                    return Ok(1);
                }
                return Ok(0);
            }
            let key = format!("{}|{}", sql, params.join("\u{1f}"));
            if let Some(err) = self.inner.execute_error.get(&key) {
                return Err(err.clone());
            }
            Ok(*self.inner.execute_result.get(&key).unwrap_or(&1))
        }

        fn query_active_meeting(
            &mut self,
            guild_id: &str,
        ) -> Result<Option<crate::infrastructure::storage::StoredMeeting>, String> {
            self.inner.query_active_meeting(guild_id)
        }

        fn query_rows(
            &mut self,
            sql: &str,
            params: &[String],
        ) -> Result<Vec<crate::infrastructure::sql_store::SqlRow>, String> {
            self.inner.executed.push((sql.to_owned(), params.to_vec()));
            let key = format!("{}|{}", sql, params.join("\u{1f}"));
            if let Some(err) = self.inner.query_rows_error.get(&key) {
                return Err(err.clone());
            }
            if sql == RECOVERY_SUMMARY_JOB_STATUS_SQL {
                return Ok(vec![vec![
                    Some(self.job_status.clone()),
                    self.next_run_at.clone(),
                ]]);
            }
            Ok(self
                .inner
                .query_rows_result
                .get(&key)
                .cloned()
                .unwrap_or_default())
        }

        fn run_migration(&mut self, migration_sql: &str) -> Result<(), String> {
            self.inner.run_migration(migration_sql)
        }
    }

    type RecoverySummaryJobQueue = SqlJobQueue<RecoverySummaryJobExecutor>;

    fn fake_recovery_queue_with_existing_summary_job_status(
        inspected_status: &str,
    ) -> RecoverySummaryJobQueue {
        fake_recovery_queue_with_existing_summary_job(inspected_status, false)
    }

    fn fake_recovery_queue_with_existing_summary_job(
        initial_status: &str,
        stale_running: bool,
    ) -> RecoverySummaryJobQueue {
        SqlJobQueue::new(RecoverySummaryJobExecutor::new(
            initial_status,
            stale_running,
        ))
    }

    fn fake_recovery_queue_with_delayed_summary_job() -> RecoverySummaryJobQueue {
        let mut queue = fake_recovery_queue_with_existing_summary_job_status("queued");
        queue.executor.next_run_at = Some("2999-01-01T00:00:00.000Z".to_owned());
        queue
    }

    #[test]
    fn recovery_existing_queued_summary_job_is_claimable() {
        let mut queue = fake_recovery_queue_with_existing_summary_job_status("queued");

        assert_eq!(
            recover_summary_job_for_startup(&mut queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Claimable
        );
    }

    #[test]
    fn recovery_existing_future_queued_summary_job_is_delayed() {
        let mut queue = fake_recovery_queue_with_delayed_summary_job();

        assert!(matches!(
            recover_summary_job_for_startup(&mut queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Delayed { .. }
        ));
    }

    #[test]
    fn recovery_existing_past_queued_summary_job_is_claimable() {
        let mut queue = fake_recovery_queue_with_existing_summary_job_status("queued");
        queue.executor.next_run_at = Some("2000-01-01T00:00:00.000Z".to_owned());

        assert_eq!(
            recover_summary_job_for_startup(&mut queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Claimable
        );
    }

    #[test]
    fn recovery_existing_malformed_due_time_is_not_claimable() {
        let mut queue = fake_recovery_queue_with_existing_summary_job_status("queued");
        queue.executor.next_run_at = Some("soon".to_owned());

        assert_eq!(
            recover_summary_job_for_startup(&mut queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Unavailable
        );
    }

    #[test]
    fn recovery_existing_running_or_failed_summary_job_is_not_claimable() {
        let mut running_queue = fake_recovery_queue_with_existing_summary_job_status("running");
        assert_eq!(
            recover_summary_job_for_startup(&mut running_queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Busy
        );

        let mut failed_queue = fake_recovery_queue_with_existing_summary_job_status("failed");
        assert_eq!(
            recover_summary_job_for_startup(&mut failed_queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Terminal
        );
    }

    #[test]
    fn recovery_existing_summary_job_status_error_is_not_claimable() {
        let mut queue = fake_recovery_queue_with_existing_summary_job_status("queued");
        let status_key = format!("{}|{}", RECOVERY_SUMMARY_JOB_STATUS_SQL, "summary-m1");
        queue
            .executor
            .inner
            .query_rows_error
            .insert(status_key, "status lookup failed".to_owned());

        assert_eq!(
            recover_summary_job_for_startup(&mut queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Unavailable
        );
    }

    #[test]
    fn recovery_stale_running_summary_job_becomes_claimable() {
        let mut queue = fake_recovery_queue_with_existing_summary_job("running", true);

        assert_eq!(
            recover_summary_job_for_startup(&mut queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Claimable
        );
        assert_eq!(queue.executor.job_status, "queued");
        assert!(queue.executor.inner.executed.iter().any(|(sql, params)| {
            sql == RECOVERY_REQUEUE_STALE_RUNNING_SUMMARY_JOB_SQL
                && params == &vec!["summary-m1".to_owned()]
        }));
    }

    #[test]
    fn recovery_failed_summary_job_is_not_requeued_as_stale_running() {
        let mut queue = fake_recovery_queue_with_existing_summary_job("failed", false);

        assert_eq!(
            recover_summary_job_for_startup(&mut queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Terminal
        );
        assert_eq!(queue.executor.job_status, "failed");
    }

    #[test]
    fn recovery_fresh_running_summary_job_is_not_requeued_as_stale_running() {
        let mut queue = fake_recovery_queue_with_existing_summary_job("running", false);

        assert_eq!(
            recover_summary_job_for_startup(&mut queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Busy
        );
        assert_eq!(queue.executor.job_status, "running");
    }

    #[test]
    fn recovery_stale_running_reset_does_not_target_failed_jobs() {
        assert!(RECOVERY_REQUEUE_STALE_RUNNING_SUMMARY_JOB_SQL.contains("status='running'"));
        assert!(!RECOVERY_REQUEUE_STALE_RUNNING_SUMMARY_JOB_SQL.contains("status IN"));
        assert!(!RECOVERY_REQUEUE_STALE_RUNNING_SUMMARY_JOB_SQL.contains("'failed'"));
        assert!(RECOVERY_REQUEUE_STALE_RUNNING_SUMMARY_JOB_SQL.contains("leased_until"));
    }

    #[test]
    fn recovery_requeues_running_job_when_lease_expired_before_updated_at_stale() {
        let mut queue = fake_recovery_queue_with_existing_summary_job("running", true);
        assert_eq!(
            recover_summary_job_for_startup(&mut queue, "summary-m1", "m1", true),
            RecoverySummaryJobClaimState::Claimable
        );
        assert_eq!(queue.executor.job_status, "queued");
    }

    #[test]
    fn recovery_does_not_recover_summary_job_when_snapshot_disables_summary() {
        let mut queue = fake_recovery_queue_with_existing_summary_job_status("queued");

        assert_eq!(
            recover_summary_job_for_startup(&mut queue, "summary-m1", "m1", false),
            RecoverySummaryJobClaimState::Unavailable
        );
        assert!(queue.executor.inner.executed.is_empty());
    }

    fn running_summary_job() -> crate::infrastructure::queue::Job {
        crate::infrastructure::queue::Job {
            id: "summary-m1".to_owned(),
            meeting_id: "m1".to_owned(),
            job_type: crate::domain::JobType::Summarize,
            status: crate::domain::JobStatus::Running,
            retry_count: 0,
            error_message: None,
            claim_token: Some("token-m1".to_owned()),
            leased_until: Some(chrono::Utc::now() + chrono::Duration::seconds(90)),
            next_run_at: None,
        }
    }

    #[test]
    fn summary_status_transition_backend_error_retries_without_failing_meeting() {
        for (status, transition) in [
            (
                crate::domain::MeetingStatus::Stopping,
                "Stopping->Transcribing",
            ),
            (
                crate::domain::MeetingStatus::Transcribing,
                "Transcribing->Summarizing",
            ),
        ] {
            let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
            let mut meeting = summarizing_meeting();
            meeting.status = status;
            store.insert(meeting);
            let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
            let mut job = running_summary_job();
            job.retry_count = 42;
            queue.enqueue(job.clone()).expect("test job should enqueue");

            let err = handle_summary_status_transition_failure(
                &mut queue,
                &job,
                StoreError::Backend("status update unavailable".to_owned()),
                transition,
            );

            assert!(matches!(
                err,
                SummaryJobRunError::RetryScheduled { message, .. }
                    if message.contains("store backend error: status update unavailable")
            ));
            let updated = queue.get(&job.id).expect("job should remain");
            assert_eq!(updated.status, crate::domain::JobStatus::Queued);
            assert_eq!(updated.retry_count, 43);
            assert_eq!(
                updated.error_message.as_deref(),
                Some("store backend error: status update unavailable")
            );
            assert!(updated.claim_token.is_none());
            assert!(updated.leased_until.is_none());
            assert!(updated.next_run_at.is_some());

            let meeting = store.get("m1").expect("meeting should remain");
            assert_eq!(meeting.status, status);
            assert_eq!(meeting.error_message, None);
        }
    }

    #[test]
    fn summary_status_transition_backend_retry_limit_fits_sql_integer() {
        let mut executor = FakeSqlExecutor::strict();
        executor.register_query_rows_wildcard(
            crate::infrastructure::sql::RETRY_JOB_SQL,
            4,
            &[0, 1, 2, 3],
            vec![vec![Some("queued".to_owned())]],
        );
        let mut queue = SqlJobQueue::new(executor);
        let mut job = running_summary_job();
        job.retry_count = 42;

        let err = handle_summary_status_transition_failure(
            &mut queue,
            &job,
            StoreError::Backend("status update unavailable".to_owned()),
            "Stopping->Transcribing",
        );

        assert!(matches!(
            err,
            SummaryJobRunError::RetryScheduled { message, .. }
                if message.contains("store backend error: status update unavailable")
        ));
        let (_, params) = queue
            .executor
            .executed
            .iter()
            .find(|(sql, _)| sql == crate::infrastructure::sql::RETRY_JOB_SQL)
            .expect("status transition backend error should retry SQL queue");
        assert_eq!(params[2], "43");
    }

    #[test]
    fn summary_status_transition_cas_conflict_fails_job_without_failing_meeting() {
        for (status, transition) in [
            (
                crate::domain::MeetingStatus::Stopping,
                "Stopping->Transcribing",
            ),
            (
                crate::domain::MeetingStatus::Transcribing,
                "Transcribing->Summarizing",
            ),
        ] {
            let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
            let mut meeting = summarizing_meeting();
            meeting.status = status;
            store.insert(meeting);
            let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
            let job = running_summary_job();
            queue.enqueue(job.clone()).expect("test job should enqueue");

            let err = handle_summary_status_transition_failure(
                &mut queue,
                &job,
                StoreError::CasConflict {
                    meeting_id: "m1".to_owned(),
                },
                transition,
            );

            assert!(matches!(
                err,
                SummaryJobRunError::Terminal(message)
                    if message.contains("meeting status does not match expected value: m1")
            ));
            let updated = queue.get(&job.id).expect("job should remain");
            assert_eq!(updated.status, crate::domain::JobStatus::Failed);
            assert_eq!(updated.retry_count, 0);
            assert_eq!(
                updated.error_message.as_deref(),
                Some("meeting status does not match expected value: m1")
            );
            assert!(updated.claim_token.is_none());
            assert!(updated.leased_until.is_none());

            let meeting = store.get("m1").expect("meeting should remain");
            assert_eq!(meeting.status, status);
            assert_eq!(meeting.error_message, None);
        }
    }

    #[test]
    fn summary_status_transition_sql_cas_conflict_is_registered_and_detected() {
        let mut executor = FakeSqlExecutor::strict();
        executor.register_execute_wildcard(
            crate::infrastructure::sql::MARK_JOB_FAILED_SQL,
            3,
            &[0, 1, 2],
            0,
        );
        let mut queue = SqlJobQueue::new(executor);
        let job = running_summary_job();

        let err = handle_summary_status_transition_failure(
            &mut queue,
            &job,
            StoreError::CasConflict {
                meeting_id: job.meeting_id.clone(),
            },
            "Transcribing->Summarizing",
        );

        assert!(matches!(
            err,
            SummaryJobRunError::Terminal(message)
                if message.contains("meeting status does not match expected value")
        ));
        assert_eq!(queue.executor.executed.len(), 1);
        assert_eq!(
            queue.executor.executed[0].0,
            crate::infrastructure::sql::MARK_JOB_FAILED_SQL
        );
        assert_eq!(queue.executor.executed[0].1.len(), 3);
        assert_eq!(queue.executor.executed[0].1[0], job.id);
        assert!(!queue.executor.executed[0].1[1].is_empty());
        assert_eq!(queue.executor.executed[0].1[2], "token-m1");
    }

    #[test]
    fn claimed_summary_job_validation_rejects_non_summarize_job_type() {
        let mut job = running_summary_job();
        job.job_type = crate::domain::JobType::Cleanup;

        let err = validate_claimed_summary_job(job, "m1")
            .expect_err("non-summarize summary-id claim should be rejected");

        assert!(matches!(
            err,
            SummaryJobRunError::NotClaimable(message)
                if message.contains("job_type=cleanup")
                    && message.contains("job_id=summary-m1")
        ));
    }

    #[test]
    fn claimed_summary_job_validation_stops_wrong_type_from_in_memory_claim() {
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let mut job = running_summary_job();
        job.job_type = crate::domain::JobType::Cleanup;
        job.status = crate::domain::JobStatus::Queued;
        job.claim_token = None;
        job.leased_until = None;
        queue.enqueue(job).expect("test job should enqueue");

        let claimed_job = queue
            .claim_by_id("summary-m1")
            .expect("claim should succeed")
            .expect("in-memory queue can still claim by id alone");

        let err = validate_claimed_summary_job(claimed_job, "m1")
            .expect_err("runtime guard should reject wrong-type in-memory claims");

        assert!(matches!(
            err,
            SummaryJobRunError::NotClaimable(message)
                if message.contains("job_type=cleanup")
                    && message.contains("job_id=summary-m1")
        ));
    }

    struct LeaseAwareSummaryJobState {
        inner: StdMutex<LeaseAwareSummaryJobInner>,
        heartbeat_notify: Notify,
    }

    struct LeaseAwareSummaryJobInner {
        status: crate::domain::JobStatus,
        claim_token: Option<String>,
        lease_expires_at: Instant,
        heartbeat_attempts: usize,
        heartbeat_count: usize,
        ready_polls: usize,
        second_claims: usize,
        done_count: usize,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct LeaseAwareSummaryJobSnapshot {
        status: crate::domain::JobStatus,
        heartbeat_attempts: usize,
        heartbeat_count: usize,
        ready_polls: usize,
        second_claims: usize,
        done_count: usize,
    }

    impl LeaseAwareSummaryJobState {
        fn new(initial_lease: Duration) -> Arc<Self> {
            Arc::new(Self {
                inner: StdMutex::new(LeaseAwareSummaryJobInner {
                    status: crate::domain::JobStatus::Running,
                    claim_token: Some("token-m1".to_owned()),
                    lease_expires_at: Instant::now() + initial_lease,
                    heartbeat_attempts: 0,
                    heartbeat_count: 0,
                    ready_polls: 0,
                    second_claims: 0,
                    done_count: 0,
                }),
                heartbeat_notify: Notify::new(),
            })
        }

        fn snapshot(&self) -> LeaseAwareSummaryJobSnapshot {
            let inner = self
                .inner
                .lock()
                .expect("lease state lock should not poison");
            LeaseAwareSummaryJobSnapshot {
                status: inner.status,
                heartbeat_attempts: inner.heartbeat_attempts,
                heartbeat_count: inner.heartbeat_count,
                ready_polls: inner.ready_polls,
                second_claims: inner.second_claims,
                done_count: inner.done_count,
            }
        }
    }

    #[derive(Clone)]
    struct LeaseAwareSummaryJobExecutor {
        state: Arc<LeaseAwareSummaryJobState>,
        lease_duration: Duration,
    }

    impl LeaseAwareSummaryJobExecutor {
        fn new(state: Arc<LeaseAwareSummaryJobState>, lease_duration: Duration) -> Self {
            Self {
                state,
                lease_duration,
            }
        }

        fn claimed_job_row(claim_token: &str) -> crate::infrastructure::sql_store::SqlRow {
            vec![
                Some("summary-m1".to_owned()),
                Some("m1".to_owned()),
                Some("summarize".to_owned()),
                Some("running".to_owned()),
                Some("0".to_owned()),
                None,
                Some(claim_token.to_owned()),
                Some("2999-01-01T00:00:00.000Z".to_owned()),
                None,
            ]
        }
    }

    impl SqlExecutor for LeaseAwareSummaryJobExecutor {
        fn execute(&mut self, sql: &str, params: &[String]) -> Result<u64, String> {
            let mut inner = self
                .state
                .inner
                .lock()
                .expect("lease state lock should not poison");
            if sql == crate::infrastructure::sql::HEARTBEAT_RUNNING_JOB_SQL {
                inner.heartbeat_attempts += 1;
                if params.first().is_some_and(|value| value == "summary-m1")
                    && params.get(1) == inner.claim_token.as_ref()
                    && inner.status == crate::domain::JobStatus::Running
                {
                    inner.lease_expires_at = Instant::now() + self.lease_duration;
                    inner.heartbeat_count += 1;
                    drop(inner);
                    self.state.heartbeat_notify.notify_waiters();
                    return Ok(1);
                }
                return Ok(0);
            }
            if sql == crate::infrastructure::sql::MARK_JOB_DONE_SQL {
                if params.first().is_some_and(|value| value == "summary-m1")
                    && params.get(1) == inner.claim_token.as_ref()
                    && inner.status == crate::domain::JobStatus::Running
                {
                    inner.status = crate::domain::JobStatus::Done;
                    inner.claim_token = None;
                    inner.done_count += 1;
                    return Ok(1);
                }
                return Ok(0);
            }
            Ok(0)
        }

        fn query_active_meeting(
            &mut self,
            _guild_id: &str,
        ) -> Result<Option<crate::infrastructure::storage::StoredMeeting>, String> {
            Ok(None)
        }

        fn query_rows(
            &mut self,
            sql: &str,
            params: &[String],
        ) -> Result<Vec<crate::infrastructure::sql_store::SqlRow>, String> {
            let mut inner = self
                .state
                .inner
                .lock()
                .expect("lease state lock should not poison");
            if sql == crate::infrastructure::sql::RECOVERY_READY_SUMMARY_JOBS_SQL {
                inner.ready_polls += 1;
                if inner.status == crate::domain::JobStatus::Running
                    && Instant::now() >= inner.lease_expires_at
                {
                    inner.status = crate::domain::JobStatus::Queued;
                    inner.claim_token = None;
                    return Ok(vec![vec![Some("m1".to_owned())]]);
                }
                if inner.status == crate::domain::JobStatus::Queued {
                    return Ok(vec![vec![Some("m1".to_owned())]]);
                }
                return Ok(Vec::new());
            }
            if sql == crate::infrastructure::sql::CLAIM_JOB_BY_ID_SQL
                && params.first().is_some_and(|value| value == "summary-m1")
                && inner.status == crate::domain::JobStatus::Queued
            {
                let claim_token = params
                    .get(1)
                    .cloned()
                    .ok_or_else(|| "claim token missing".to_owned())?;
                inner.status = crate::domain::JobStatus::Running;
                inner.claim_token = Some(claim_token.clone());
                inner.lease_expires_at = Instant::now() + self.lease_duration;
                inner.second_claims += 1;
                return Ok(vec![Self::claimed_job_row(&claim_token)]);
            }
            Ok(Vec::new())
        }

        fn run_migration(&mut self, _migration_sql: &str) -> Result<(), String> {
            Ok(())
        }
    }

    async fn wait_for_heartbeats(state: &LeaseAwareSummaryJobState, expected: usize) {
        timeout(Duration::from_secs(1), async {
            loop {
                if state.snapshot().heartbeat_count >= expected {
                    break;
                }
                state.heartbeat_notify.notified().await;
            }
        })
        .await
        .expect("summary heartbeat should run before timeout");
    }

    #[tokio::test]
    async fn summary_heartbeat_output_guard_prevents_ready_reclaim_during_delayed_posting() {
        let state = LeaseAwareSummaryJobState::new(Duration::from_millis(10));
        let queue = Arc::new(tokio::sync::Mutex::new(SqlJobQueue::new(
            LeaseAwareSummaryJobExecutor::new(Arc::clone(&state), Duration::from_millis(50)),
        )));
        let posted_messages = Arc::new(AtomicUsize::new(0));
        let job = running_summary_job();
        let job_output = RuntimeSummaryJobOutput {
            job: job.clone(),
            output: crate::application::worker::ProcessMeetingOutput {
                meeting_id: "m1".to_owned(),
                title: "Weekly sync".to_owned(),
                markdown: "Summary".to_owned(),
                chunks: vec!["Summary".to_owned()],
            },
            heartbeat_guard: spawn_summary_job_heartbeat(
                &job,
                Arc::clone(&queue),
                CancellationToken::new(),
                Duration::from_millis(5),
            ),
        };

        run_summary_job_completion_with_heartbeat(job_output, {
            let queue = Arc::clone(&queue);
            let state = Arc::clone(&state);
            let posted_messages = Arc::clone(&posted_messages);
            move |posted_job, output| async move {
                wait_for_heartbeats(&state, 2).await;
                let heartbeat_count_before_delay = state.snapshot().heartbeat_count;
                sleep(Duration::from_millis(30)).await;
                wait_for_heartbeats(&state, heartbeat_count_before_delay + 1).await;
                let ready_during_post = {
                    let mut queue = queue.lock().await;
                    queue
                        .ready_summary_meeting_ids()
                        .expect("ready poll should succeed")
                };
                assert!(
                    ready_during_post.is_empty(),
                    "fresh heartbeat lease must keep delayed posting from being requeued"
                );
                let duplicate_job = {
                    let mut queue = queue.lock().await;
                    queue
                        .claim_by_id(&posted_job.id)
                        .expect("duplicate claim attempt should not fail")
                };
                if let Some(duplicate_job) = duplicate_job {
                    posted_messages.fetch_add(1, Ordering::SeqCst);
                    let mut queue = queue.lock().await;
                    queue
                        .mark_done(&duplicate_job)
                        .expect("duplicate owner would be able to finish");
                }

                for _chunk in output
                    .chunks
                    .iter()
                    .filter(|chunk| !chunk.trim().is_empty())
                {
                    posted_messages.fetch_add(1, Ordering::SeqCst);
                }
                assert_eq!(
                    posted_messages.load(Ordering::SeqCst),
                    1,
                    "summary should be posted once"
                );

                let mut queue = queue.lock().await;
                queue
                    .mark_done(&posted_job)
                    .expect("current owner should mark the job done");
            }
        })
        .await;

        let heartbeat_attempts_after_stop = state.snapshot().heartbeat_attempts;
        sleep(Duration::from_millis(20)).await;
        let snapshot = state.snapshot();
        assert_eq!(snapshot.status, crate::domain::JobStatus::Done);
        assert_eq!(snapshot.done_count, 1);
        assert_eq!(snapshot.ready_polls, 1);
        assert_eq!(snapshot.second_claims, 0);
        assert_eq!(posted_messages.load(Ordering::SeqCst), 1);
        assert_eq!(
            snapshot.heartbeat_attempts, heartbeat_attempts_after_stop,
            "heartbeat task should stop after the output guard is dropped"
        );
    }

    fn recording_meeting() -> crate::infrastructure::storage::StoredMeeting {
        crate::infrastructure::storage::StoredMeeting {
            id: "m1".to_owned(),
            guild_id: "g1".to_owned(),
            voice_channel_id: "vc1".to_owned(),
            voice_channel_name: None,
            report_channel_id: "tc1".to_owned(),
            status_message_channel_id: None,
            status_message_id: None,
            started_by_user_id: "u1".to_owned(),
            title: None,
            status: crate::domain::MeetingStatus::Recording,
            stop_reason: None,
            error_message: None,
            started_at: None,
            stopped_at: None,
            duration_seconds: None,
        }
    }

    struct RecordingLocalState<S: ChunkStorage> {
        sessions: HashMap<String, RecordingSession<S>>,
        auto_stop_states: HashMap<String, AutoStopState>,
        live_transcription_titles: HashMap<String, Option<String>>,
        recording_startups: HashMap<String, String>,
    }

    impl RecordingLocalState<RuntimeFlakyChunkStorage> {
        fn with_matching_session(failures: usize) -> Self {
            Self::with_matching_session_and_saved_counter(failures, Arc::new(AtomicUsize::new(0)))
        }

        fn with_matching_session_and_saved_counter(
            failures: usize,
            saved_chunks: Arc<AtomicUsize>,
        ) -> Self {
            let mut auto_stop_state =
                AutoStopState::new_for_meeting(Duration::from_secs(0), Some("m1".to_owned()));
            assert_eq!(
                auto_stop_state.on_non_bot_member_count_changed(0),
                AutoStopSignal::StartTimer
            );
            auto_stop_state.set_empty_since_elapsed_for_test(Duration::from_secs(1));
            let mut session = session_with_one_flaky_chunk_and_counter(failures, saved_chunks);
            session.meeting_id = "m1".to_owned();

            Self {
                sessions: HashMap::from([("g1".to_owned(), session)]),
                auto_stop_states: HashMap::from([("g1".to_owned(), auto_stop_state)]),
                live_transcription_titles: HashMap::from([(
                    "m1".to_owned(),
                    Some("title".to_owned()),
                )]),
                recording_startups: HashMap::from([("g1".to_owned(), "m1".to_owned())]),
            }
        }

        fn with_startup_only() -> Self {
            Self {
                sessions: HashMap::new(),
                auto_stop_states: HashMap::new(),
                live_transcription_titles: HashMap::new(),
                recording_startups: HashMap::from([("g1".to_owned(), "m1".to_owned())]),
            }
        }

        fn with_newer_session_on_same_guild() -> Self {
            let mut session = session_with_one_flaky_chunk(0);
            session.meeting_id = "m2".to_owned();
            Self {
                sessions: HashMap::from([("g1".to_owned(), session)]),
                auto_stop_states: HashMap::from([(
                    "g1".to_owned(),
                    AutoStopState::new_for_meeting(Duration::from_secs(0), Some("m2".to_owned())),
                )]),
                live_transcription_titles: HashMap::from([(
                    "m2".to_owned(),
                    Some("newer".to_owned()),
                )]),
                recording_startups: HashMap::from([("g1".to_owned(), "m2".to_owned())]),
            }
        }
    }

    impl<S: ChunkStorage> RecordingLocalState<S> {
        fn clear_expected_meeting(&mut self) -> Option<RecordingSession<S>> {
            let removed =
                remove_matching_recording_session_for_meeting(&mut self.sessions, "g1", "m1");
            clear_local_recording_state_maps_after_terminal_absence(
                &mut self.auto_stop_states,
                &mut self.live_transcription_titles,
                &mut self.recording_startups,
                "g1",
                "m1",
            );
            removed
        }

        fn assert_matching_state_present(&self) {
            assert!(
                self.sessions
                    .get("g1")
                    .is_some_and(|session| session.meeting_id == "m1"),
                "matching recording session should remain retryable"
            );
            assert!(
                self.auto_stop_states
                    .get("g1")
                    .is_some_and(|state| state.belongs_to_meeting("m1")),
                "auto-stop state should remain scoped to the retrying meeting"
            );
            assert!(
                self.live_transcription_titles.contains_key("m1"),
                "live title cache should remain until terminal cleanup succeeds"
            );
            assert_eq!(
                self.recording_startups.get("g1").map(String::as_str),
                Some("m1"),
                "startup reservation should remain while teardown can retry"
            );
        }

        fn assert_matching_state_cleared(&self) {
            assert!(!self.sessions.contains_key("g1"));
            assert!(!self.auto_stop_states.contains_key("g1"));
            assert!(!self.live_transcription_titles.contains_key("m1"));
            assert!(!self.recording_startups.contains_key("g1"));
        }
    }

    struct FaultInjectedMeetingStore {
        inner: crate::infrastructure::storage::InMemoryMeetingStore,
        set_status_failures_remaining: usize,
        set_error_message_failures_remaining: usize,
        find_active_failures_remaining: usize,
        set_status_attempts: usize,
    }

    impl FaultInjectedMeetingStore {
        fn with_recording_meeting() -> Self {
            let mut inner = crate::infrastructure::storage::InMemoryMeetingStore::new();
            inner.insert(recording_meeting());
            Self {
                inner,
                set_status_failures_remaining: 0,
                set_error_message_failures_remaining: 0,
                find_active_failures_remaining: 0,
                set_status_attempts: 0,
            }
        }

        fn meeting(&self) -> &crate::infrastructure::storage::StoredMeeting {
            self.inner.get("m1").expect("meeting should exist")
        }

        fn fail_status_updates(mut self, failures: usize) -> Self {
            self.set_status_failures_remaining = failures;
            self
        }

        fn fail_error_message_updates(mut self, failures: usize) -> Self {
            self.set_error_message_failures_remaining = failures;
            self
        }

        fn fail_active_meeting_lookups(mut self, failures: usize) -> Self {
            self.find_active_failures_remaining = failures;
            self
        }

        fn status_update_attempts(&self) -> usize {
            self.set_status_attempts
        }
    }

    impl crate::infrastructure::storage::UsageEventStore for FaultInjectedMeetingStore {
        fn append_usage_event(
            &mut self,
            event: &crate::domain::usage::NewUsageEvent,
        ) -> Result<(), crate::infrastructure::storage::StoreError> {
            self.inner.append_usage_event(event)
        }

        fn list_recent_usage_events(
            &mut self,
            tenant_id: Option<&str>,
            guild_id: Option<&str>,
            limit: u32,
        ) -> Result<Vec<crate::domain::usage::UsageEvent>, crate::infrastructure::storage::StoreError>
        {
            self.inner
                .list_recent_usage_events(tenant_id, guild_id, limit)
        }

        fn aggregate_recent_usage(
            &mut self,
            tenant_id: Option<&str>,
            guild_id: Option<&str>,
            window_seconds: u64,
        ) -> Result<
            Vec<crate::domain::usage::UsageAggregate>,
            crate::infrastructure::storage::StoreError,
        > {
            self.inner
                .aggregate_recent_usage(tenant_id, guild_id, window_seconds)
        }
    }

    impl crate::infrastructure::storage::MeetingStore for FaultInjectedMeetingStore {
        fn mark_stopping_if_recording(
            &mut self,
            meeting_id: &str,
            reason: StopReason,
        ) -> Result<
            crate::infrastructure::storage::StopTransition,
            crate::infrastructure::storage::StoreError,
        > {
            self.inner.mark_stopping_if_recording(meeting_id, reason)
        }

        fn find_active_meeting_by_guild(
            &mut self,
            guild_id: &str,
        ) -> Result<
            Option<crate::infrastructure::storage::StoredMeeting>,
            crate::infrastructure::storage::StoreError,
        > {
            if self.find_active_failures_remaining > 0 {
                self.find_active_failures_remaining -= 1;
                return Err(crate::infrastructure::storage::StoreError::Backend(
                    "active meeting lookup unavailable".to_owned(),
                ));
            }
            self.inner.find_active_meeting_by_guild(guild_id)
        }

        fn get_meeting(
            &mut self,
            meeting_id: &str,
        ) -> Result<
            Option<crate::infrastructure::storage::StoredMeeting>,
            crate::infrastructure::storage::StoreError,
        > {
            self.inner.get_meeting(meeting_id)
        }

        fn create_scheduled_meeting(
            &mut self,
            request: crate::infrastructure::storage::CreateMeetingRequest,
        ) -> Result<(), crate::infrastructure::storage::StoreError> {
            self.inner.create_scheduled_meeting(request)
        }

        fn create_meeting_as_recording(
            &mut self,
            request: crate::infrastructure::storage::CreateMeetingRequest,
        ) -> Result<(), crate::infrastructure::storage::StoreError> {
            self.inner.create_meeting_as_recording(request)
        }

        fn set_meeting_status(
            &mut self,
            meeting_id: &str,
            status: crate::domain::MeetingStatus,
            expected_current: Option<crate::domain::MeetingStatus>,
        ) -> Result<(), crate::infrastructure::storage::StoreError> {
            self.set_status_attempts += 1;
            if self.set_status_failures_remaining > 0 {
                self.set_status_failures_remaining -= 1;
                return Err(crate::infrastructure::storage::StoreError::Backend(
                    "status update unavailable".to_owned(),
                ));
            }
            self.inner
                .set_meeting_status(meeting_id, status, expected_current)
        }

        fn set_error_message(
            &mut self,
            meeting_id: &str,
            error_message: Option<String>,
        ) -> Result<(), crate::infrastructure::storage::StoreError> {
            if self.set_error_message_failures_remaining > 0 {
                self.set_error_message_failures_remaining -= 1;
                return Err(crate::infrastructure::storage::StoreError::Backend(
                    "error message update unavailable".to_owned(),
                ));
            }
            self.inner.set_error_message(meeting_id, error_message)
        }

        fn set_meeting_title(
            &mut self,
            meeting_id: &str,
            title: String,
        ) -> Result<(), crate::infrastructure::storage::StoreError> {
            self.inner.set_meeting_title(meeting_id, title)
        }

        fn get_status_message_metadata(
            &mut self,
            meeting_id: &str,
        ) -> Result<
            crate::infrastructure::storage::StatusMessageMetadata,
            crate::infrastructure::storage::StoreError,
        > {
            self.inner.get_status_message_metadata(meeting_id)
        }

        fn set_status_message(
            &mut self,
            meeting_id: &str,
            channel_id: String,
            message_id: String,
        ) -> Result<(), crate::infrastructure::storage::StoreError> {
            self.inner
                .set_status_message(meeting_id, channel_id, message_id)
        }

        fn set_summary_thread_id(
            &mut self,
            meeting_id: &str,
            thread_id: String,
        ) -> Result<(), crate::infrastructure::storage::StoreError> {
            self.inner.set_summary_thread_id(meeting_id, thread_id)
        }

        fn upsert_effective_meeting_settings(
            &mut self,
            meeting_id: &str,
            settings: crate::infrastructure::storage::EffectiveMeetingSettings,
        ) -> Result<(), crate::infrastructure::storage::StoreError> {
            self.inner
                .upsert_effective_meeting_settings(meeting_id, settings)
        }

        fn get_effective_meeting_settings(
            &mut self,
            meeting_id: &str,
        ) -> Result<
            Option<crate::infrastructure::storage::EffectiveMeetingSettings>,
            crate::infrastructure::storage::StoreError,
        > {
            self.inner.get_effective_meeting_settings(meeting_id)
        }
    }

    struct AsyncLifecycleHarness<S: crate::infrastructure::storage::MeetingStore, C: ChunkStorage> {
        service: Arc<tokio::sync::Mutex<BotCommandService<S>>>,
        sessions: Arc<tokio::sync::Mutex<HashMap<String, RecordingSession<C>>>>,
        auto_stop_states: Arc<tokio::sync::Mutex<HashMap<String, AutoStopState>>>,
        live_transcription_titles: Arc<tokio::sync::Mutex<HashMap<String, Option<String>>>>,
        recording_startups: Arc<tokio::sync::Mutex<HashMap<String, String>>>,
        voice_event_gate: Arc<RwLock<()>>,
        ssrc_tracker: Arc<tokio::sync::Mutex<SsrcTracker>>,
        ssrc_tracker_reset_gate: Arc<tokio::sync::Mutex<()>>,
    }

    fn async_lifecycle_harness<S: crate::infrastructure::storage::MeetingStore, C: ChunkStorage>(
        store: S,
        local_state: RecordingLocalState<C>,
    ) -> AsyncLifecycleHarness<S, C> {
        AsyncLifecycleHarness {
            service: Arc::new(tokio::sync::Mutex::new(BotCommandService::new(store))),
            sessions: Arc::new(tokio::sync::Mutex::new(local_state.sessions)),
            auto_stop_states: Arc::new(tokio::sync::Mutex::new(local_state.auto_stop_states)),
            live_transcription_titles: Arc::new(tokio::sync::Mutex::new(
                local_state.live_transcription_titles,
            )),
            recording_startups: Arc::new(tokio::sync::Mutex::new(local_state.recording_startups)),
            voice_event_gate: Arc::new(RwLock::new(())),
            ssrc_tracker: Arc::new(tokio::sync::Mutex::new(SsrcTracker::new())),
            ssrc_tracker_reset_gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    impl<S, C> AsyncLifecycleHarness<S, C>
    where
        S: crate::infrastructure::storage::MeetingStore,
        C: ChunkStorage,
    {
        fn local_state(&self) -> RecordingLifecycleLocalState<'_, C> {
            RecordingLifecycleLocalState {
                sessions: &self.sessions,
                auto_stop_states: &self.auto_stop_states,
                live_transcription_titles: &self.live_transcription_titles,
                recording_startups: &self.recording_startups,
                voice_event_gate: &self.voice_event_gate,
                recording_writer: None,
                ssrc_tracker: &self.ssrc_tracker,
                ssrc_tracker_reset_gate: &self.ssrc_tracker_reset_gate,
            }
        }

        async fn assert_matching_state_present(&self) {
            assert!(
                self.sessions
                    .lock()
                    .await
                    .get("g1")
                    .is_some_and(|session| session.meeting_id == "m1"),
                "matching recording session should remain retryable"
            );
            assert!(
                self.auto_stop_states
                    .lock()
                    .await
                    .get("g1")
                    .is_some_and(|state| state.belongs_to_meeting("m1")),
                "auto-stop state should remain scoped to the retrying meeting"
            );
            assert!(
                self.live_transcription_titles
                    .lock()
                    .await
                    .contains_key("m1"),
                "live title cache should remain until terminal cleanup succeeds"
            );
            assert_eq!(
                self.recording_startups
                    .lock()
                    .await
                    .get("g1")
                    .map(String::as_str),
                Some("m1"),
                "startup reservation should remain while cleanup can retry"
            );
        }

        async fn assert_matching_state_cleared(&self) {
            assert!(!self.sessions.lock().await.contains_key("g1"));
            assert!(!self.auto_stop_states.lock().await.contains_key("g1"));
            assert!(
                !self
                    .live_transcription_titles
                    .lock()
                    .await
                    .contains_key("m1")
            );
            assert!(!self.recording_startups.lock().await.contains_key("g1"));
        }
    }

    #[derive(Default)]
    struct StubVoiceGateway {
        failures_remaining: AtomicUsize,
        leaves: AtomicUsize,
    }

    impl StubVoiceGateway {
        fn failing_once() -> Self {
            Self {
                failures_remaining: AtomicUsize::new(1),
                leaves: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl RecordingVoiceGateway for StubVoiceGateway {
        async fn leave_recording_voice(&self, _guild_id: GuildId) -> Result<(), String> {
            self.leaves.fetch_add(1, Ordering::SeqCst);
            if self
                .failures_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                    if value > 0 { Some(value - 1) } else { None }
                })
                .is_ok()
            {
                return Err("voice leave unavailable".to_owned());
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn startup_recovery_missing_local_session_voice_teardown_leaves_after_stop_effect() {
        let voice = StubVoiceGateway::default();
        let voice_leave = Some(&voice);
        let candidate = RecoveryCandidate {
            meeting_id: "m1".to_owned(),
            status: MeetingStatus::Recording,
            voice_connected: true,
            has_local_session: false,
            has_recording_file: true,
        };
        let effect = RecoveryEffect::StopConfirmedClientDisconnect {
            meeting_id: "m1".to_owned(),
        };

        let outcome = leave_startup_recovered_voice_without_local_session(
            &voice_leave,
            GuildId::new(1),
            &candidate,
            &effect,
        )
        .await;

        assert_eq!(outcome, Some(RecordingVoiceLeaveOutcome::Succeeded));
        assert_eq!(voice.leaves.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn startup_recovery_voice_teardown_keeps_connected_local_session_noop_alive() {
        let voice = StubVoiceGateway::default();
        let voice_leave = Some(&voice);
        let candidate = RecoveryCandidate {
            meeting_id: "m1".to_owned(),
            status: MeetingStatus::Recording,
            voice_connected: true,
            has_local_session: true,
            has_recording_file: false,
        };
        let effect = RecoveryEffect::Noop {
            meeting_id: "m1".to_owned(),
        };

        let outcome = leave_startup_recovered_voice_without_local_session(
            &voice_leave,
            GuildId::new(1),
            &candidate,
            &effect,
        )
        .await;

        assert_eq!(outcome, None);
        assert_eq!(voice.leaves.load(Ordering::SeqCst), 0);
    }

    fn ignore_ssrc_mapping_persistence<C: ChunkStorage>(
        _session: &RecordingSession<C>,
        _tracker: &SsrcTracker,
    ) {
    }

    fn summarizing_meeting() -> crate::infrastructure::storage::StoredMeeting {
        crate::infrastructure::storage::StoredMeeting {
            id: "m1".to_owned(),
            guild_id: "g1".to_owned(),
            voice_channel_id: "vc1".to_owned(),
            voice_channel_name: None,
            report_channel_id: "tc1".to_owned(),
            status_message_channel_id: None,
            status_message_id: None,
            started_by_user_id: "u1".to_owned(),
            title: None,
            status: crate::domain::MeetingStatus::Summarizing,
            stop_reason: None,
            error_message: None,
            started_at: None,
            stopped_at: None,
            duration_seconds: None,
        }
    }

    fn transcribing_meeting() -> crate::infrastructure::storage::StoredMeeting {
        let mut meeting = summarizing_meeting();
        meeting.status = crate::domain::MeetingStatus::Transcribing;
        meeting
    }

    #[test]
    fn summary_state_failure_helper_marks_summary_phases_failed() {
        for status in [
            crate::domain::MeetingStatus::Stopping,
            crate::domain::MeetingStatus::Transcribing,
            crate::domain::MeetingStatus::Summarizing,
        ] {
            let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
            let mut meeting = summarizing_meeting();
            meeting.status = status;
            store.insert(meeting);

            let updated = mark_summary_meeting_failed_from_summary_state(
                &mut store,
                "m1",
                "summary CAS failed".to_owned(),
            )
            .expect("summary failure helper should update summary phase");

            assert!(updated);
            let meeting = store.get("m1").expect("meeting should remain");
            assert_eq!(meeting.status, crate::domain::MeetingStatus::Failed);
            assert_eq!(meeting.error_message.as_deref(), Some("summary CAS failed"));
        }
    }

    #[test]
    fn summary_state_failure_helper_preserves_posted_meeting() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut meeting = summarizing_meeting();
        meeting.status = crate::domain::MeetingStatus::Posted;
        store.insert(meeting);

        let updated = mark_summary_meeting_failed_from_summary_state(
            &mut store,
            "m1",
            "summary CAS failed".to_owned(),
        )
        .expect("posted meeting should not be clobbered");

        assert!(!updated);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Posted);
        assert_eq!(meeting.error_message, None);
    }

    fn transcript_segment(start_ms: u64, end_ms: u64) -> TranscriptSegment {
        TranscriptSegment {
            speaker_id: "alice".to_owned(),
            start_ms,
            end_ms,
            text: "hello".to_owned(),
            confidence: Some(0.9),
            is_noisy: false,
            source: TranscriptSource::Voice,
            merged_count: 1,
        }
    }

    fn persisted_chunk_for_live_test() -> PersistedChunk {
        PersistedChunk {
            meeting_id: "m1".to_owned(),
            user_id: "alice".to_owned(),
            sequence: 7,
            start_ms: 1_000_000,
            saved: SavedChunk {
                path: std::env::temp_dir().join("live-test.wav"),
                size_bytes: 44,
            },
        }
    }

    #[test]
    fn transcript_persist_rejects_timestamp_above_db_integer_range() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let err = persist_transcript_segments(
            &mut executor,
            "m1",
            &[transcript_segment(0, MAX_DB_TIMESTAMP_MS + 1)],
        )
        .expect_err("overflowing transcript timestamp should fail before SQL");

        assert!(matches!(err, TranscriptPersistError::Validation(_)));
        assert!(err.to_string().contains("exceeds database integer range"));
        assert!(
            executor.executed.is_empty(),
            "invalid timestamps should not reach the SQL executor"
        );
    }

    #[test]
    fn transcript_persist_surfaces_insert_failure() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let segment = transcript_segment(0, 1_000);
        let sql = crate::infrastructure::sql::build_insert_transcripts_sql_with_offset(1, 0);
        let params = vec![
            "m1-t-0".to_owned(),
            "m1".to_owned(),
            "alice".to_owned(),
            "0".to_owned(),
            "1000".to_owned(),
            "hello".to_owned(),
            "0.9".to_owned(),
            "false".to_owned(),
            "voice".to_owned(),
        ];
        let key = format!("{}|{}", sql, params.join("\u{1f}"));
        executor
            .execute_error
            .insert(key, "integer out of range".to_owned());

        let err = persist_transcript_segments(&mut executor, "m1", &[segment])
            .expect_err("insert failure should be surfaced");

        assert!(matches!(err, TranscriptPersistError::Database(_)));
        assert!(
            err.to_string()
                .contains("failed to persist transcript segments")
        );
        assert!(err.to_string().contains("integer out of range"));
    }

    #[test]
    fn transcript_persist_empty_segments_does_not_delete_durable_final_rows() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();

        persist_transcript_segments(&mut executor, "m1", &[])
            .expect("empty transcript persistence should be a safe no-op");

        assert!(
            executor.executed.is_empty(),
            "empty retry input must not erase existing final rows"
        );
    }

    #[test]
    fn transcript_persist_rolls_back_before_live_cleanup_when_final_insert_fails() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let segment = transcript_segment(0, 1_000);
        let sql = crate::infrastructure::sql::build_insert_transcripts_sql_with_offset(1, 0);
        let params = vec![
            "m1-t-0".to_owned(),
            "m1".to_owned(),
            "alice".to_owned(),
            "0".to_owned(),
            "1000".to_owned(),
            "hello".to_owned(),
            "0.9".to_owned(),
            "false".to_owned(),
            "voice".to_owned(),
        ];
        let key = format!("{}|{}", sql, params.join("\u{1f}"));
        executor
            .execute_error
            .insert(key, "connection dropped".to_owned());

        let err = persist_transcript_segments(&mut executor, "m1", &[segment])
            .expect_err("insert failure should be retryable");

        assert!(matches!(err, TranscriptPersistError::Database(_)));
        assert!(
            executor.executed.iter().any(|(sql, _)| sql == "ROLLBACK"),
            "failed final persistence should rollback"
        );
        assert!(
            !executor.executed.iter().any(|(sql, _)| {
                sql.contains("DELETE FROM transcripts") && sql.contains("transcript_stage='live'")
            }),
            "live rows must remain reconstructable until final rows are inserted"
        );
    }

    #[test]
    fn transcript_persist_rolls_back_if_cleanup_after_final_insert_fails() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let segment = transcript_segment(0, 1_000);
        let stale_sql = "DELETE FROM transcripts WHERE meeting_id=$1 AND transcript_stage='final' AND id NOT IN ($2)";
        executor.execute_error.insert(
            format!("{}|{}", stale_sql, "m1\u{1f}m1-t-0"),
            "deadlock detected".to_owned(),
        );

        let err = persist_transcript_segments(&mut executor, "m1", &[segment])
            .expect_err("cleanup failure should keep whole final persistence retryable");

        assert!(matches!(err, TranscriptPersistError::Database(_)));
        let insert_index = executor
            .executed
            .iter()
            .position(|(sql, _)| sql.contains("INSERT INTO transcripts"))
            .expect("final insert should execute before cleanup");
        let cleanup_index = executor
            .executed
            .iter()
            .position(|(sql, _)| sql == stale_sql)
            .expect("stale final cleanup should execute");
        let rollback_index = executor
            .executed
            .iter()
            .position(|(sql, _)| sql == "ROLLBACK")
            .expect("cleanup failure should rollback");
        assert!(insert_index < cleanup_index);
        assert!(cleanup_index < rollback_index);
        assert!(
            !executor.executed.iter().any(|(sql, _)| {
                sql.contains("DELETE FROM transcripts") && sql.contains("transcript_stage='live'")
            }),
            "live cleanup should not run if final cleanup fails"
        );
    }

    #[test]
    fn transcript_persist_orders_rows_by_canonical_timeline() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let mut early_alice = transcript_segment(0, 5_000);
        early_alice.text = "first alice".to_owned();
        let mut late_alice = transcript_segment(2_200, 2_600);
        late_alice.text = "second alice".to_owned();
        let mut bob = transcript_segment(1_200, 1_800);
        bob.speaker_id = "bob".to_owned();
        bob.text = "bob cuts in".to_owned();

        persist_transcript_segments(&mut executor, "m1", &[late_alice, early_alice, bob])
            .expect("transcript should persist");

        let (_, params) = executor
            .executed
            .iter()
            .find(|(sql, _)| sql.contains("INSERT INTO transcripts"))
            .expect("transcript insert should execute");
        assert_eq!(params[2], "alice");
        assert_eq!(params[3], "0");
        assert_eq!(params[11], "bob");
        assert_eq!(params[12], "1200");
        assert_eq!(params[20], "alice");
        assert_eq!(params[21], "2200");
    }

    #[test]
    fn transcript_persist_is_idempotent_for_repeated_final_writes() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let first = transcript_segment(0, 1_000);
        let mut second = transcript_segment(1_000, 2_000);
        second.text = "again".to_owned();

        persist_transcript_segments(&mut executor, "m1", &[first.clone(), second.clone()])
            .expect("first final persistence should succeed");
        persist_transcript_segments(&mut executor, "m1", &[first, second])
            .expect("retrying the same final persistence should succeed");

        let inserts = executor
            .executed
            .iter()
            .filter(|(sql, params)| {
                sql.contains("INSERT INTO transcripts")
                    && params.first() == Some(&"m1-t-0".to_owned())
                    && params.get(9) == Some(&"m1-t-1".to_owned())
            })
            .count();
        assert_eq!(
            inserts, 2,
            "retries should upsert the same deterministic final row ids"
        );
        assert!(
            executor.executed.iter().any(|(sql, _)| {
                sql.contains("ON CONFLICT (id) DO UPDATE")
                    && sql.contains("is_deleted = FALSE")
                    && sql.contains("transcript_stage = 'final'")
                    && sql.contains("live_chunk_id = NULL")
            }),
            "final upserts should repair deleted or live-staged conflicting rows"
        );
        assert!(
            !executor
                .executed
                .iter()
                .any(|(sql, _)| sql.contains("WITH cleared AS")),
            "final persistence must not use same-statement delete/upsert"
        );
    }

    #[test]
    fn transcript_persist_cleans_live_rows_only_after_final_rows_are_written() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();

        persist_transcript_segments(&mut executor, "m1", &[transcript_segment(0, 1_000)])
            .expect("final transcript should persist");

        let insert_index = executor
            .executed
            .iter()
            .position(|(sql, _)| sql.contains("INSERT INTO transcripts"))
            .expect("final insert should execute");
        let live_delete_index = executor
            .executed
            .iter()
            .position(|(sql, params)| {
                sql == "DELETE FROM transcripts WHERE meeting_id=$1 AND transcript_stage='live'"
                    && params == &vec!["m1".to_owned()]
            })
            .expect("live rows should be cleaned after final persistence");
        let commit_index = executor
            .executed
            .iter()
            .position(|(sql, _)| sql == "COMMIT")
            .expect("final persistence should commit");
        assert!(insert_index < live_delete_index);
        assert!(live_delete_index < commit_index);
    }

    #[test]
    fn mixdown_streams_opus_chunks() {
        use crate::audio::opus_chunk::{OPUS_SILENCE_FRAME, build_opus_chunk};
        let dir = std::env::temp_dir().join(format!("opus_mixdown_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let frames = vec![Some(OPUS_SILENCE_FRAME.to_vec()); 100];
        std::fs::write(
            dir.join("alice_1_0.opus"),
            build_opus_chunk(&frames, 2).unwrap(),
        )
        .unwrap();
        assert!(has_nonempty_audio_chunk(&dir).unwrap());
        let path = merge_user_chunks_to_mixdown(&dir, true).unwrap();
        let wav = std::fs::read(&path).unwrap();
        // 2 s of 16 kHz mono 16-bit + 44-byte header
        assert_eq!(wav.len(), 44 + 2 * 16_000 * 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_transcript_success_marks_chunk_done_and_uses_live_stage() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let chunk = persisted_chunk_for_live_test();
        let segment = transcript_segment(500, 1_000);

        persist_live_transcription_success(&mut executor, &chunk, &[segment])
            .expect("live transcript should persist");

        assert!(
            executor.executed.iter().any(|(sql, params)| sql
                .contains("transcript_stage, live_chunk_id")
                && sql.contains("'live'")
                && params.contains(&"m1-alice-7-1000000".to_owned())),
            "live transcript insert should mark rows as live and link the source chunk"
        );
        assert!(
            executor.executed.iter().any(|(sql, params)| {
                sql.contains("UPDATE live_transcription_chunks SET status='done'")
                    && params == &vec!["m1-alice-7-1000000".to_owned()]
            }),
            "source chunk should be marked done after row persistence"
        );
    }

    #[test]
    fn failed_live_chunk_deletes_any_staged_rows() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let chunk = persisted_chunk_for_live_test();

        mark_live_transcription_chunk_failed(&mut executor, &chunk, 1_000_000, "boom")
            .expect("failed chunk should be marked");

        assert!(
            executor.executed.iter().any(|(sql, params)| {
                sql.contains("DELETE FROM transcripts")
                    && sql.contains("transcript_stage='live'")
                    && params == &vec!["m1".to_owned(), "m1-alice-7-1000000".to_owned()]
            }),
            "failed live chunks should remove staged live rows"
        );
        assert!(
            executor.executed.iter().any(|(sql, params)| {
                sql.contains("INSERT INTO live_transcription_chunks")
                    && sql.contains("ON CONFLICT (id) DO UPDATE SET")
                    && sql.contains("status='failed'")
                    && params
                        == &vec![
                            "m1-alice-7-1000000".to_owned(),
                            "m1".to_owned(),
                            "alice".to_owned(),
                            "7".to_owned(),
                            "1000000".to_owned(),
                            "1000000".to_owned(),
                            "boom".to_owned(),
                        ]
            }),
            "source chunk should be marked failed"
        );
    }

    #[test]
    fn live_transcription_outbox_persists_audio_reference_before_admission() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let chunk = persisted_chunk_for_live_test();

        persist_live_transcription_chunk_queued(&mut executor, &chunk, 900_000)
            .expect("outbox item should persist");

        let (sql, params) = executor
            .executed
            .iter()
            .find(|(sql, _)| sql.contains("INSERT INTO live_transcription_chunks"))
            .expect("queued outbox row should be inserted");
        assert!(sql.contains("'queued'"));
        assert!(sql.contains("audio_path"));
        assert_eq!(params[0], live_chunk_id(&chunk));
        assert_eq!(params[5], "900000");
        assert_eq!(params[6], chunk.saved.path.to_string_lossy());
    }

    #[test]
    fn interrupted_live_transcription_rows_are_requeued_at_startup() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::strict();
        executor.register_execute_wildcard(
            RECOVER_INTERRUPTED_LIVE_TRANSCRIPTION_JOBS_SQL,
            0,
            &[],
            2,
        );

        let recovered = recover_interrupted_live_transcription_jobs_now(&mut executor)
            .expect("startup should recover in-flight outbox rows");

        assert_eq!(recovered, 2);
        assert_eq!(
            executor.executed[0].0,
            RECOVER_INTERRUPTED_LIVE_TRANSCRIPTION_JOBS_SQL
        );
    }

    #[test]
    fn process_wide_live_transcription_permit_prevents_gateway_restart_overlap() {
        LIVE_TRANSCRIPTION_RECOVERY_NEEDED.store(false, Ordering::Release);
        let mut first = LiveTranscriptionInferencePermit::try_acquire()
            .expect("first gateway should reserve the shared ASR slot");
        assert!(LiveTranscriptionInferencePermit::try_acquire().is_none());
        first.mark_job_claimed();
        first.mark_job_finished();
        drop(first);
        assert!(!LIVE_TRANSCRIPTION_RECOVERY_NEEDED.load(Ordering::Acquire));
        let next = LiveTranscriptionInferencePermit::try_acquire();
        assert!(next.is_some());
        drop(next);

        let mut interrupted = LiveTranscriptionInferencePermit::try_acquire().unwrap();
        interrupted.mark_job_claimed();
        drop(interrupted);
        assert!(LIVE_TRANSCRIPTION_RECOVERY_NEEDED.swap(false, Ordering::AcqRel));
    }

    #[test]
    fn unreadable_queued_audio_is_quarantined_so_later_jobs_can_run() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::strict();
        let root = std::env::temp_dir();
        let missing_audio = root.join(format!(
            "discord-transcript-missing-live-audio-{}-{}.wav",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        executor.register_query_rows_wildcard(
            LOAD_NEXT_LIVE_TRANSCRIPTION_JOB_SQL,
            0,
            &[],
            vec![crate::infrastructure::sql_store::sql_row_from_strings(
                vec![
                    "chunk-1".to_owned(),
                    "m1".to_owned(),
                    "alice".to_owned(),
                    "1".to_owned(),
                    "1000".to_owned(),
                    "0".to_owned(),
                    missing_audio.to_string_lossy().into_owned(),
                    "meeting".to_owned(),
                ],
            )],
        );
        executor.register_execute_wildcard(
            "UPDATE live_transcription_chunks SET status='failed', error_message=$2, updated_at=NOW() WHERE id=$1 AND status='queued'",
            2,
            &[0, 1],
            1,
        );

        let job = load_next_live_transcription_job(&mut executor, &root.to_string_lossy())
            .expect("unreadable outbox row should be quarantined");

        assert!(job.is_none());
        assert!(executor.executed.iter().any(|(sql, params)| {
            sql.contains("status='failed'")
                && params[0] == "chunk-1"
                && params[1].contains("failed to resolve queued live audio path")
        }));
    }

    #[test]
    fn unavailable_storage_root_does_not_quarantine_queued_jobs() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::strict();
        let root = std::env::temp_dir().join(format!(
            "discord-transcript-missing-root-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));

        let error = match load_next_live_transcription_job(&mut executor, &root.to_string_lossy()) {
            Err(error) => error,
            Ok(_) => panic!("missing root should defer outbox polling"),
        };

        assert!(error.contains("failed to resolve live transcription audio root"));
        assert!(executor.executed.is_empty());
    }

    #[test]
    fn live_transcription_drains_posted_meetings_only_when_summary_is_disabled() {
        assert!(live_transcription_status_allows(
            MeetingStatus::Recording,
            true
        ));
        assert!(live_transcription_status_allows(
            MeetingStatus::Stopping,
            true
        ));
        assert!(live_transcription_status_allows(
            MeetingStatus::Posted,
            false
        ));
        assert!(!live_transcription_status_allows(
            MeetingStatus::Posted,
            true
        ));
        assert!(!live_transcription_status_allows(
            MeetingStatus::Failed,
            false
        ));
    }

    #[test]
    fn final_transcript_rows_block_late_live_writes() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let sql = "SELECT 1 FROM transcripts WHERE meeting_id=$1 AND transcript_stage='final' AND NOT is_deleted LIMIT 1";
        executor.query_rows_result.insert(
            format!("{}|{}", sql, "m1"),
            vec![vec![Some("1".to_owned())]],
        );

        assert!(
            final_transcript_rows_exist(&mut executor, "m1")
                .expect("final row check should succeed")
        );
    }

    #[test]
    fn live_transcript_loader_rebases_and_sorts_rows_to_final_timeline() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let sql = "SELECT t.speaker_id, t.start_ms, t.end_ms, t.text, t.confidence, t.is_noisy, t.source, c.timeline_base_ms \
         FROM transcripts t \
         INNER JOIN live_transcription_chunks c ON c.id = t.live_chunk_id AND c.status='done' \
         WHERE t.meeting_id=$1 AND t.transcript_stage='live' AND NOT t.is_deleted \
         ORDER BY t.start_ms, t.end_ms, t.speaker_id, t.id";
        let key = format!("{}|{}", sql, "m1");
        executor.query_rows_result.insert(
            key,
            vec![
                vec![
                    Some("later".to_owned()),
                    Some("0".to_owned()),
                    Some("500".to_owned()),
                    Some("later".to_owned()),
                    Some("0.9".to_owned()),
                    Some("false".to_owned()),
                    Some("voice".to_owned()),
                    Some("2000".to_owned()),
                ],
                vec![
                    Some("earlier".to_owned()),
                    Some("0".to_owned()),
                    Some("500".to_owned()),
                    Some("earlier".to_owned()),
                    Some("0.9".to_owned()),
                    Some("false".to_owned()),
                    Some("voice".to_owned()),
                    Some("1000".to_owned()),
                ],
            ],
        );

        let segments = load_live_transcript_segments(&mut executor, "m1", Some(1_000))
            .expect("live transcript should load");

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].speaker_id, "earlier");
        assert_eq!(segments[0].start_ms, 0);
        assert_eq!(segments[0].end_ms, 500);
        assert_eq!(segments[1].speaker_id, "later");
        assert_eq!(segments[1].start_ms, 1_000);
        assert_eq!(segments[1].end_ms, 1_500);
    }

    #[test]
    fn final_transcript_can_be_rebuilt_from_completed_live_rows() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let sql = "SELECT t.speaker_id, t.start_ms, t.end_ms, t.text, t.confidence, t.is_noisy, t.source, c.timeline_base_ms \
         FROM transcripts t \
         INNER JOIN live_transcription_chunks c ON c.id = t.live_chunk_id AND c.status='done' \
         WHERE t.meeting_id=$1 AND t.transcript_stage='live' AND NOT t.is_deleted \
         ORDER BY t.start_ms, t.end_ms, t.speaker_id, t.id";
        executor.query_rows_result.insert(
            format!("{}|{}", sql, "m1"),
            vec![vec![
                Some("alice".to_owned()),
                Some("250".to_owned()),
                Some("750".to_owned()),
                Some("recovered live text".to_owned()),
                Some("0.8".to_owned()),
                Some("false".to_owned()),
                Some("voice".to_owned()),
                Some("1000".to_owned()),
            ]],
        );

        let segments = load_live_transcript_segments(&mut executor, "m1", Some(1_000))
            .expect("completed live rows should load");
        persist_transcript_segments(&mut executor, "m1", &segments)
            .expect("final transcript should rebuild from completed live rows");

        let (_, params) = executor
            .executed
            .iter()
            .find(|(sql, _)| sql.contains("INSERT INTO transcripts"))
            .expect("rebuilt final transcript should be inserted");
        assert_eq!(params[0], "m1-t-0");
        assert_eq!(params[2], "alice");
        assert_eq!(params[3], "250");
        assert_eq!(params[4], "750");
        assert_eq!(params[5], "recovered live text");
        assert!(executor.executed.iter().any(|(sql, params)| {
            sql == "DELETE FROM transcripts WHERE meeting_id=$1 AND transcript_stage='live'"
                && params == &vec!["m1".to_owned()]
        }));
    }

    #[test]
    fn final_transcript_loader_recovers_existing_final_rows_for_retry() {
        let mut executor = crate::infrastructure::sql_store::FakeSqlExecutor::default();
        let sql = "SELECT speaker_id, start_ms, end_ms, text, confidence, is_noisy, source \
         FROM transcripts \
         WHERE meeting_id=$1 AND transcript_stage='final' AND NOT is_deleted \
         ORDER BY start_ms, end_ms, CASE source WHEN 'voice' THEN 0 ELSE 1 END, substring(id from '-t-([0-9]+)$')::INTEGER NULLS LAST, id";
        executor.query_rows_result.insert(
            format!("{}|{}", sql, "m1"),
            vec![vec![
                Some("alice".to_owned()),
                Some("250".to_owned()),
                Some("750".to_owned()),
                Some("existing final text".to_owned()),
                Some("0.8".to_owned()),
                Some("false".to_owned()),
                Some("voice".to_owned()),
            ]],
        );

        let segments = load_final_transcript_segments(&mut executor, "m1")
            .expect("existing final rows should load");

        assert!(
            executor
                .executed
                .iter()
                .any(|(sql, _)| sql.contains("substring(id from '-t-([0-9]+)$')::INTEGER")),
            "final recovery should use persisted final row ids as its stable tie-breaker"
        );
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].speaker_id, "alice");
        assert_eq!(segments[0].start_ms, 250);
        assert_eq!(segments[0].end_ms, 750);
        assert_eq!(segments[0].text, "existing final text");
    }

    #[test]
    fn merge_phase_error_requeues_claimed_summary_job_before_exhaustion() {
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let job = running_summary_job();
        queue.enqueue(job.clone()).expect("enqueue should succeed");

        let exhausted =
            retry_claimed_summary_job(&mut queue, &job, "merge failed".to_owned(), 2, "merge");

        assert!(!exhausted);
        let updated = queue.get(&job.id).expect("job should remain");
        assert_eq!(updated.status, crate::domain::JobStatus::Queued);
        assert_eq!(updated.retry_count, 1);
        assert_eq!(updated.error_message.as_deref(), Some("merge failed"));
    }

    #[test]
    fn merge_phase_error_marks_claimed_summary_job_failed_after_exhaustion() {
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let job = running_summary_job();
        queue.enqueue(job.clone()).expect("enqueue should succeed");

        let exhausted =
            retry_claimed_summary_job(&mut queue, &job, "merge failed".to_owned(), 0, "merge");

        assert!(exhausted);
        let updated = queue.get(&job.id).expect("job should remain");
        assert_eq!(updated.status, crate::domain::JobStatus::Failed);
        assert_eq!(updated.retry_count, 1);
        assert_eq!(updated.error_message.as_deref(), Some("merge failed"));
    }

    #[test]
    fn summary_post_error_requeues_job_and_reverts_meeting_before_exhaustion() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(summarizing_meeting());
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let job = running_summary_job();
        queue.enqueue(job.clone()).expect("enqueue should succeed");

        let exhausted = retry_summary_job_after_posting_failure(
            &mut store,
            &mut queue,
            "m1",
            &job,
            "summary posting failed: discord 500".to_owned(),
            2,
        )
        .expect("retry should update meeting");

        assert!(!exhausted);
        let updated = queue.get(&job.id).expect("job should remain");
        assert_eq!(updated.status, crate::domain::JobStatus::Queued);
        assert_eq!(updated.retry_count, 1);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Stopping);
        assert_eq!(
            meeting.error_message.as_deref(),
            Some("summary posting failed: discord 500")
        );
    }

    #[test]
    fn summary_post_error_marks_job_and_meeting_failed_after_exhaustion() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(summarizing_meeting());
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let job = running_summary_job();
        queue.enqueue(job.clone()).expect("enqueue should succeed");

        let exhausted = retry_summary_job_after_posting_failure(
            &mut store,
            &mut queue,
            "m1",
            &job,
            "summary posting failed: discord 500".to_owned(),
            0,
        )
        .expect("retry exhaustion should update meeting");

        assert!(exhausted);
        let updated = queue.get(&job.id).expect("job should remain");
        assert_eq!(updated.status, crate::domain::JobStatus::Failed);
        assert_eq!(updated.retry_count, 1);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Failed);
        assert_eq!(
            meeting.error_message.as_deref(),
            Some("summary posting failed: discord 500")
        );
    }

    #[cfg(unix)]
    #[test]
    fn post_persist_workspace_cleanup_removes_workspace_with_tampered_marker() {
        let temp = runtime_temp_dir("post_persist_cleanup_tampered_marker");
        let meeting_root = temp.path.join("meeting");
        let agent_root = meeting_root.join("agent").join("run-1");
        std::fs::create_dir_all(&meeting_root).expect("meeting root");
        let source = meeting_root.join("transcript.md");
        std::fs::write(&source, "transcript").expect("source");
        let agent_workspace = crate::infrastructure::workspace::AgentWorkspaceBuilder::new(
            &meeting_root,
            &agent_root,
        )
        .add_input_file(&source, "input/transcript/transcript_masked.md")
        .expect("register source")
        .build()
        .expect("materialize");
        // A prompt-injected agent rewriting the cleanup marker must not be
        // able to keep transcript copies on disk: the workspace inode is
        // unchanged, so cleanup still removes it.
        std::fs::write(agent_root.join(".cleanup-token"), "tampered-marker")
            .expect("tamper cleanup marker");

        cleanup_agent_workspace_after_persist("m1", agent_workspace);

        assert!(!agent_root.exists());
        assert_eq!(
            std::fs::read_to_string(&source).expect("source remains"),
            "transcript"
        );
    }

    #[cfg(unix)]
    #[test]
    fn post_persist_workspace_cleanup_failure_does_not_propagate() {
        let temp = runtime_temp_dir("post_persist_cleanup_failure");
        let meeting_root = temp.path.join("meeting");
        let agent_root = meeting_root.join("agent").join("run-1");
        std::fs::create_dir_all(&meeting_root).expect("meeting root");
        let source = meeting_root.join("transcript.md");
        std::fs::write(&source, "transcript").expect("source");
        let agent_workspace = crate::infrastructure::workspace::AgentWorkspaceBuilder::new(
            &meeting_root,
            &agent_root,
        )
        .add_input_file(&source, "input/transcript/transcript_masked.md")
        .expect("register source")
        .build()
        .expect("materialize");
        // A root swapped for a symlink must be refused rather than
        // traversed, and the failure must not propagate to the job.
        std::fs::remove_dir_all(&agent_root).expect("remove original agent root");
        let symlink_target = temp.path.join("unrelated");
        std::fs::create_dir_all(&symlink_target).expect("target dir");
        std::fs::write(symlink_target.join("unrelated.txt"), "do not delete").expect("target file");
        std::os::unix::fs::symlink(&symlink_target, &agent_root).expect("symlink swap");

        cleanup_agent_workspace_after_persist("m1", agent_workspace);

        assert!(
            std::fs::symlink_metadata(&agent_root)
                .expect("symlink remains")
                .file_type()
                .is_symlink()
        );
        assert!(symlink_target.join("unrelated.txt").is_file());
    }

    #[test]
    fn transcript_persist_error_requeues_job_and_reverts_meeting_before_exhaustion() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(transcribing_meeting());
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let job = running_summary_job();
        queue.enqueue(job.clone()).expect("enqueue should succeed");

        let exhausted = retry_summary_job_after_transcribing_phase_failure(
            &mut store,
            &mut queue,
            &job,
            "failed to persist transcript segments: integer out of range".to_owned(),
            2,
            "transcript_persist",
            crate::domain::MeetingStatus::Transcribing,
        )
        .expect("retry should update meeting");

        assert!(!exhausted);
        let updated = queue.get(&job.id).expect("job should remain");
        assert_eq!(updated.status, crate::domain::JobStatus::Queued);
        assert_eq!(updated.retry_count, 1);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Stopping);
        assert_eq!(
            meeting.error_message.as_deref(),
            Some("failed to persist transcript segments: integer out of range")
        );
    }

    #[test]
    fn transcript_persist_error_marks_job_and_meeting_failed_after_exhaustion() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(transcribing_meeting());
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let job = running_summary_job();
        queue.enqueue(job.clone()).expect("enqueue should succeed");

        let exhausted = retry_summary_job_after_transcribing_phase_failure(
            &mut store,
            &mut queue,
            &job,
            "failed to persist transcript segments: integer out of range".to_owned(),
            0,
            "transcript_persist",
            crate::domain::MeetingStatus::Transcribing,
        )
        .expect("retry exhaustion should update meeting");

        assert!(exhausted);
        let updated = queue.get(&job.id).expect("job should remain");
        assert_eq!(updated.status, crate::domain::JobStatus::Failed);
        assert_eq!(updated.retry_count, 1);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Failed);
        assert_eq!(
            meeting.error_message.as_deref(),
            Some("failed to persist transcript segments: integer out of range")
        );
    }

    #[test]
    fn stale_transcript_retry_cannot_fail_or_dead_letter_posted_meeting() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut meeting = transcribing_meeting();
        meeting.status = crate::domain::MeetingStatus::Posted;
        store.insert(meeting);
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let job = running_summary_job();
        queue.enqueue(job.clone()).expect("enqueue should succeed");

        let exhausted = retry_summary_job_after_transcribing_phase_failure(
            &mut store,
            &mut queue,
            &job,
            "failed to persist transcript segments: database unavailable".to_owned(),
            2,
            "transcript_persist",
            crate::domain::MeetingStatus::Transcribing,
        )
        .expect("stale retry should not fail posted meeting");

        assert!(exhausted);
        let updated = queue.get(&job.id).expect("job should remain");
        assert_eq!(updated.status, crate::domain::JobStatus::Failed);
        assert_eq!(updated.retry_count, 0);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Posted);
        assert_eq!(meeting.error_message, None);
    }

    #[test]
    fn stale_transcript_retry_cannot_fail_advanced_summarizing_meeting() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(summarizing_meeting());
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let job = running_summary_job();
        queue.enqueue(job.clone()).expect("enqueue should succeed");

        let exhausted = retry_summary_job_after_transcribing_phase_failure(
            &mut store,
            &mut queue,
            &job,
            "failed to persist transcript segments: database unavailable".to_owned(),
            2,
            "transcript_persist",
            crate::domain::MeetingStatus::Transcribing,
        )
        .expect("advanced meeting state should be treated as stale ownership");

        assert!(exhausted);
        let updated = queue.get(&job.id).expect("job should remain");
        assert_eq!(updated.status, crate::domain::JobStatus::Failed);
        assert_eq!(updated.retry_count, 0);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Summarizing);
        assert_eq!(meeting.error_message, None);
    }

    #[test]
    fn stale_claim_token_cannot_revert_transcribing_meeting_for_retry() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(transcribing_meeting());
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let stale_job = running_summary_job();
        let mut live_job = stale_job.clone();
        live_job.claim_token = Some("new-owner-token".to_owned());
        queue.enqueue(live_job).expect("enqueue should succeed");

        let exhausted = retry_summary_job_after_transcribing_phase_failure(
            &mut store,
            &mut queue,
            &stale_job,
            "failed to persist transcript segments: database unavailable".to_owned(),
            2,
            "transcript_persist",
            crate::domain::MeetingStatus::Transcribing,
        )
        .expect("lost ownership should be handled without failing the meeting");

        assert!(!exhausted);
        let updated = queue.get(&stale_job.id).expect("job should remain");
        assert_eq!(updated.status, crate::domain::JobStatus::Running);
        assert_eq!(updated.retry_count, 0);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Transcribing);
        assert_eq!(meeting.error_message, None);
    }

    struct UnexpectedRetryStatusQueue;

    impl crate::infrastructure::queue::JobQueue for UnexpectedRetryStatusQueue {
        fn enqueue(
            &mut self,
            _job: crate::infrastructure::queue::Job,
        ) -> Result<(), crate::infrastructure::queue::QueueError> {
            Ok(())
        }

        fn claim_next(
            &mut self,
            _job_type: crate::domain::JobType,
        ) -> Result<
            Option<crate::infrastructure::queue::Job>,
            crate::infrastructure::queue::QueueError,
        > {
            Ok(None)
        }

        fn claim_by_id(
            &mut self,
            _job_id: &str,
        ) -> Result<
            Option<crate::infrastructure::queue::Job>,
            crate::infrastructure::queue::QueueError,
        > {
            Ok(None)
        }

        fn heartbeat(
            &mut self,
            _job: &crate::infrastructure::queue::Job,
        ) -> Result<(), crate::infrastructure::queue::QueueError> {
            Ok(())
        }

        fn mark_done(
            &mut self,
            _job: &crate::infrastructure::queue::Job,
        ) -> Result<(), crate::infrastructure::queue::QueueError> {
            Ok(())
        }

        fn mark_failed(
            &mut self,
            _job: &crate::infrastructure::queue::Job,
            _error_message: String,
        ) -> Result<(), crate::infrastructure::queue::QueueError> {
            Ok(())
        }

        fn retry(
            &mut self,
            _job: &crate::infrastructure::queue::Job,
            _error_message: String,
            _max_retries: u32,
        ) -> Result<crate::domain::JobStatus, crate::infrastructure::queue::QueueError> {
            Ok(crate::domain::JobStatus::Running)
        }
    }

    #[test]
    fn transcript_persist_unexpected_retry_status_marks_meeting_failed() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(transcribing_meeting());
        let mut queue = UnexpectedRetryStatusQueue;

        let exhausted = retry_summary_job_after_transcribing_phase_failure(
            &mut store,
            &mut queue,
            &running_summary_job(),
            "failed to persist transcript segments: database unavailable".to_owned(),
            2,
            "transcript_persist",
            crate::domain::MeetingStatus::Transcribing,
        )
        .expect("unexpected retry status should be terminalized");

        assert!(exhausted);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Failed);
        assert_eq!(
            meeting.error_message.as_deref(),
            Some("failed to persist transcript segments: database unavailable")
        );
    }

    struct BackendRetryQueue;

    impl crate::infrastructure::queue::JobQueue for BackendRetryQueue {
        fn enqueue(
            &mut self,
            _job: crate::infrastructure::queue::Job,
        ) -> Result<(), crate::infrastructure::queue::QueueError> {
            Ok(())
        }

        fn claim_next(
            &mut self,
            _job_type: crate::domain::JobType,
        ) -> Result<
            Option<crate::infrastructure::queue::Job>,
            crate::infrastructure::queue::QueueError,
        > {
            Ok(None)
        }

        fn claim_by_id(
            &mut self,
            _job_id: &str,
        ) -> Result<
            Option<crate::infrastructure::queue::Job>,
            crate::infrastructure::queue::QueueError,
        > {
            Ok(None)
        }

        fn heartbeat(
            &mut self,
            _job: &crate::infrastructure::queue::Job,
        ) -> Result<(), crate::infrastructure::queue::QueueError> {
            Ok(())
        }

        fn mark_done(
            &mut self,
            _job: &crate::infrastructure::queue::Job,
        ) -> Result<(), crate::infrastructure::queue::QueueError> {
            Ok(())
        }

        fn mark_failed(
            &mut self,
            _job: &crate::infrastructure::queue::Job,
            _error_message: String,
        ) -> Result<(), crate::infrastructure::queue::QueueError> {
            Ok(())
        }

        fn retry(
            &mut self,
            _job: &crate::infrastructure::queue::Job,
            _error_message: String,
            _max_retries: u32,
        ) -> Result<crate::domain::JobStatus, crate::infrastructure::queue::QueueError> {
            Err(crate::infrastructure::queue::QueueError::Backend(
                "database unavailable".to_owned(),
            ))
        }
    }

    #[test]
    fn summary_post_retry_backend_error_leaves_meeting_summarizing() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(summarizing_meeting());
        let mut queue = BackendRetryQueue;

        let exhausted = retry_summary_job_after_posting_failure(
            &mut store,
            &mut queue,
            "m1",
            &running_summary_job(),
            "summary posting failed: discord 500".to_owned(),
            2,
        )
        .expect("backend retry failure should leave meeting unchanged");

        assert!(!exhausted);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Summarizing);
        assert_eq!(
            meeting.error_message.as_deref(),
            Some("summary posting failed: discord 500")
        );
    }

    #[test]
    fn summary_post_retry_surfaces_meeting_update_failure() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut meeting = summarizing_meeting();
        meeting.status = crate::domain::MeetingStatus::Posted;
        store.insert(meeting);
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();
        let job = running_summary_job();
        queue.enqueue(job.clone()).expect("enqueue should succeed");

        let result = retry_summary_job_after_posting_failure(
            &mut store,
            &mut queue,
            "m1",
            &job,
            "summary posting failed: discord 500".to_owned(),
            2,
        );

        assert!(result.is_err());
        assert!(
            result
                .expect_err("status update should fail")
                .contains("meeting status update failed")
        );
        let updated = queue.get(&job.id).expect("job should remain");
        assert_eq!(updated.status, crate::domain::JobStatus::Queued);
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Posted);
    }

    #[derive(Default)]
    struct StubMessenger {
        edits: Mutex<Vec<(u64, u64, String)>>,
        sends: Mutex<Vec<(u64, String)>>,
        edit_error: Option<String>,
        send_id: Mutex<u64>,
    }

    #[async_trait]
    impl StatusMessenger for StubMessenger {
        async fn send(&self, channel_id: u64, content: &str) -> Result<u64, String> {
            self.sends
                .lock()
                .unwrap()
                .push((channel_id, content.to_owned()));
            let mut id = self.send_id.lock().unwrap();
            *id += 1;
            Ok(*id)
        }

        async fn edit(
            &self,
            channel_id: u64,
            message_id: u64,
            content: &str,
        ) -> Result<(), String> {
            self.edits
                .lock()
                .unwrap()
                .push((channel_id, message_id, content.to_owned()));
            if let Some(err) = &self.edit_error {
                return Err(err.clone());
            }
            Ok(())
        }
    }

    #[test]
    fn manual_stop_final_flush_retains_failed_chunks_for_tail_retry() {
        assert_final_flush_failure_is_retryable("manual stop");
    }

    #[test]
    fn auto_stop_final_flush_retains_failed_chunks_for_tail_retry() {
        assert_final_flush_failure_is_retryable("auto-stop");
    }

    #[test]
    fn driver_disconnect_final_flush_retains_failed_chunks_for_tail_retry() {
        assert_final_flush_failure_is_retryable("driver disconnect");
    }

    #[test]
    fn final_flush_reports_dropped_pending_failed_audio() {
        let mut session = session_with_one_flaky_chunk(1);
        session.set_pending_failed_chunk_limit_for_tests(1);

        let err = flush_session_for_teardown(&mut session, "g1", "manual stop")
            .expect_err("dropped pending audio should block successful teardown");

        assert!(err.contains("lost 1 final audio chunk"));
        assert!(err.contains("pending failed audio retry buffer"));

        let err = flush_session_for_teardown(&mut session, "g1", "manual stop")
            .expect_err("audio loss should remain visible after pending chunks are gone");
        assert!(err.contains("lost 1 final audio chunk"));
    }

    #[test]
    fn removed_session_flush_reports_dropped_tail_audio() {
        let mut session = session_with_one_flaky_chunk(1);
        session.set_pending_failed_chunk_limit_for_tests(1);

        let err = flush_removed_session_after_stop(&mut session, "g1", "manual stop")
            .expect_err("dropped tail audio should be surfaced");

        assert!(err.contains("lost 1 tail audio chunk"));
        assert!(err.contains("pending failed audio retry buffer"));
    }

    #[test]
    fn stopped_tail_audio_loss_marks_post_stop_statuses_failed() {
        for status in [
            MeetingStatus::Stopping,
            MeetingStatus::Transcribing,
            MeetingStatus::Summarizing,
            MeetingStatus::Posted,
        ] {
            let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
            let mut meeting = recording_meeting();
            meeting.status = status;
            store.insert(meeting);

            mark_stopped_recording_failed_after_audio_loss(
                &mut store,
                "m1",
                "lost 1 tail audio chunk",
            )
            .expect("audio loss should mark the stopped meeting failed");

            let meeting = store.get("m1").expect("meeting should exist");
            assert_eq!(meeting.status, MeetingStatus::Failed);
            assert_eq!(
                meeting.error_message.as_deref(),
                Some("lost 1 tail audio chunk")
            );
        }
    }

    #[test]
    fn auto_stop_cache_miss_reschedules_instead_of_stopping() {
        assert_eq!(
            decide_auto_stop_grace_expiry(None),
            GraceExpiryDecision::Reschedule
        );
        assert_eq!(
            decide_auto_stop_grace_expiry(Some(1)),
            GraceExpiryDecision::Cancel
        );
        assert_eq!(
            decide_auto_stop_grace_expiry(Some(0)),
            GraceExpiryDecision::Stop
        );
    }

    #[test]
    fn voice_state_update_cache_miss_arms_timer_until_occupied_recheck() {
        let mut state =
            AutoStopState::new_for_meeting(Duration::from_secs(30), Some("m1".to_owned()));

        // A voice-state cache miss feeds 0 so the empty-channel grace timer
        // arms instead of the event being dropped entirely.
        assert_eq!(
            state.on_non_bot_member_count_changed(auto_stop_event_member_count(None)),
            AutoStopSignal::StartTimer
        );
        // A second miss while the timer is in flight does not arm another.
        assert_eq!(
            state.on_non_bot_member_count_changed(auto_stop_event_member_count(None)),
            AutoStopSignal::AlreadyWaiting
        );
        // Once the cache recovers with members present, the next event
        // cancels the pending stop.
        assert_eq!(
            state.on_non_bot_member_count_changed(auto_stop_event_member_count(Some(2))),
            AutoStopSignal::Cancelled
        );
    }

    #[test]
    fn auto_stop_cache_miss_retry_limit_returns_terminal_error() {
        let mut cache_misses = 0;

        for expected in 1..AUTO_STOP_GRACE_MAX_CACHE_MISS_CHECKS {
            assert_eq!(auto_stop_cache_miss_terminal_error(&mut cache_misses), None);
            assert_eq!(cache_misses, expected);
        }

        let error = auto_stop_cache_miss_terminal_error(&mut cache_misses)
            .expect("retry limit should terminalize");
        assert_eq!(cache_misses, AUTO_STOP_GRACE_MAX_CACHE_MISS_CHECKS);
        assert!(error.contains("auto-stop grace stop check"));
    }

    #[test]
    fn driver_disconnect_grace_expiry_stops_when_still_disconnected() {
        assert_eq!(
            decide_driver_disconnect_grace_expiry(None),
            GraceExpiryDecision::Reschedule
        );
        assert_eq!(
            decide_driver_disconnect_grace_expiry(Some(true)),
            GraceExpiryDecision::Cancel
        );
        // Whether or not non-bot occupants remain, a still-disconnected bot
        // cannot record; stop the meeting instead of leaving it active.
        assert_eq!(
            decide_driver_disconnect_grace_expiry(Some(false)),
            GraceExpiryDecision::Stop
        );
    }

    #[test]
    fn driver_disconnect_cache_miss_retry_limit_returns_terminal_error() {
        let mut cache_misses = 0;

        for expected in 1..DRIVER_DISCONNECT_GRACE_MAX_CACHE_MISS_CHECKS {
            assert_eq!(
                driver_disconnect_cache_miss_terminal_error(&mut cache_misses),
                None
            );
            assert_eq!(cache_misses, expected);
        }

        let error = driver_disconnect_cache_miss_terminal_error(&mut cache_misses)
            .expect("retry limit should terminalize");
        assert_eq!(cache_misses, DRIVER_DISCONNECT_GRACE_MAX_CACHE_MISS_CHECKS);
        assert!(error.contains("voice state cache remained unavailable"));
    }

    #[test]
    fn recording_stop_retry_limit_returns_terminal_error() {
        let mut stop_failures = 0;

        for expected in 1..RECORDING_STOP_MAX_RETRIES {
            assert_eq!(
                recording_stop_terminal_error(&mut stop_failures, "auto-stop", "queue down"),
                None
            );
            assert_eq!(stop_failures, expected);
        }

        let error = recording_stop_terminal_error(&mut stop_failures, "auto-stop", "queue down")
            .expect("retry limit should terminalize");
        assert_eq!(stop_failures, RECORDING_STOP_MAX_RETRIES);
        assert!(error.contains("recording stop failed"));
        assert!(error.contains("queue down"));
    }

    #[test]
    fn recording_lookup_retry_limit_returns_terminal_error() {
        let mut lookup_failures = 0;

        for expected in 1..RECORDING_LOOKUP_MAX_RETRIES {
            assert_eq!(
                recording_lookup_terminal_error(
                    &mut lookup_failures,
                    "auto-stop grace",
                    "database down",
                ),
                None
            );
            assert_eq!(lookup_failures, expected);
        }

        let error = recording_lookup_terminal_error(
            &mut lookup_failures,
            "auto-stop grace",
            "database down",
        )
        .expect("retry limit should terminalize");
        assert_eq!(lookup_failures, RECORDING_LOOKUP_MAX_RETRIES);
        assert!(error.contains("recording state lookup failed"));
        assert!(error.contains("database down"));
    }

    #[test]
    fn recording_lookup_success_resets_retry_counter() {
        let mut lookup_failures = 0;

        assert_eq!(
            recording_lookup_terminal_error(&mut lookup_failures, "auto-stop grace", "db hiccup"),
            None
        );
        assert_eq!(lookup_failures, 1);

        reset_recording_lookup_failures(&mut lookup_failures);
        assert_eq!(lookup_failures, 0);

        assert_eq!(
            recording_lookup_terminal_error(&mut lookup_failures, "auto-stop grace", "db hiccup"),
            None
        );
        assert_eq!(lookup_failures, 1);
    }

    #[tokio::test]
    async fn lifecycle_write_permit_excludes_concurrent_callers() {
        let command_gate = Arc::new(RwLock::new(()));
        let first_permit = recording_lifecycle_write_permit_for_gate(command_gate.as_ref()).await;
        let (attempt_tx, attempt_rx) = tokio::sync::oneshot::channel();
        let (acquired_tx, mut acquired_rx) = tokio::sync::oneshot::channel();
        let gate_for_task = Arc::clone(&command_gate);
        let second_permit_task = tokio::spawn(async move {
            let _ = attempt_tx.send(());
            let _second_permit =
                recording_lifecycle_write_permit_for_gate(gate_for_task.as_ref()).await;
            let _ = acquired_tx.send(());
        });

        attempt_rx
            .await
            .expect("second lifecycle permit task should start");
        tokio::task::yield_now().await;
        assert!(
            matches!(
                acquired_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "second lifecycle permit should wait while first permit is held"
        );

        drop(first_permit);
        tokio::time::timeout(Duration::from_secs(1), acquired_rx)
            .await
            .expect("second lifecycle permit should acquire after first permit drops")
            .expect("second lifecycle permit task should report acquisition");
        second_permit_task
            .await
            .expect("second permit task should not panic");
    }

    #[test]
    fn teardown_stop_error_classifies_terminal_absence_without_string_matching() {
        assert!(
            TeardownStopError::TargetAbsent(CommandError::NoActiveMeeting.to_string())
                .is_target_absent()
        );
        assert!(
            TeardownStopError::TargetAbsent(
                "active meeting changed before stop: expected=old, actual=new".to_owned(),
            )
            .is_target_absent()
        );
        assert!(!TeardownStopError::Other("database unavailable".to_owned()).is_target_absent());
    }

    #[test]
    fn teardown_stop_helper_returns_typed_target_absence() {
        let store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut service = BotCommandService::new(store);
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();

        let err = stop_and_enqueue_summary_job_for_teardown(
            &mut service,
            &mut queue,
            "g1",
            "u1",
            UserRole::BotAdmin,
            Some("m1"),
            StopReason::ScheduledEnd,
            false,
        )
        .expect_err("missing active meeting should be typed as target absence");

        assert!(err.is_target_absent());
        assert_eq!(err.to_string(), CommandError::NoActiveMeeting.to_string());
    }

    fn disabled_summary_effective_settings() -> EffectiveMeetingSettings {
        EffectiveMeetingSettings {
            whisper_language: None,
            whisper_vad: false,
            whisper_beam_size: 5,
            whisper_suppress_non_speech: false,
            whisper_prompt: None,
            whisper_temperature: 0.0,
            whisper_resample_to_16k: false,
            auto_stop_grace_seconds: 120,
            retention_raw_audio_ttl_days: 7,
            retention_transcript_ttl_days: 30,
            retention_summary_ttl_days: None,
            summary_enabled: false,
            summary_template_id: None,
            domain_knowledge_version_id: None,
        }
    }

    #[test]
    fn summary_disabled_teardown_marks_meeting_posted_without_job() {
        let store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut service = BotCommandService::new(store);
        service
            .handle_record_start(StartCommandInput {
                meeting_id: "m1".to_owned(),
                guild_id: "g1".to_owned(),
                user_id: "u1".to_owned(),
                command_channel_id: "tc1".to_owned(),
                user_voice_channel_id: Some("vc1".to_owned()),
                user_voice_channel_name: None,
                permissions: PermissionSet {
                    can_connect_voice: true,
                    can_send_messages: true,
                },
                caller_role: UserRole::GuildAdmin,
                effective_settings: Some(disabled_summary_effective_settings()),
            })
            .expect("recording should start");
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();

        let result = stop_and_enqueue_summary_job_for_teardown(
            &mut service,
            &mut queue,
            "g1",
            "u1",
            UserRole::BotAdmin,
            Some("m1"),
            StopReason::AutoEmpty,
            false,
        )
        .expect("summary-disabled teardown should stop cleanly");

        assert_eq!(result.stop_result.outcome, StopOutcome::Owner);
        assert!(!result.summary_job_enqueued);
        assert!(
            queue.get("summary-m1").is_none(),
            "summary-disabled meetings should not enqueue summary jobs"
        );
        let meeting = service
            .store
            .get_meeting("m1")
            .expect("meeting lookup should succeed")
            .expect("meeting should remain");
        assert_eq!(meeting.status, MeetingStatus::Posted);
        assert_eq!(meeting.error_message, None);
        assert!(meeting.started_at.is_some());
        assert!(meeting.stopped_at.is_some());
        assert_eq!(
            meeting.duration_seconds,
            Some(recording_duration_seconds(&meeting).unwrap())
        );
    }

    #[test]
    fn deferred_summary_job_waits_for_successful_tail_flush() {
        let store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut service = BotCommandService::new(store);
        service
            .handle_record_start(StartCommandInput {
                meeting_id: "m1".to_owned(),
                guild_id: "g1".to_owned(),
                user_id: "u1".to_owned(),
                command_channel_id: "tc1".to_owned(),
                user_voice_channel_id: Some("vc1".to_owned()),
                user_voice_channel_name: None,
                permissions: PermissionSet {
                    can_connect_voice: true,
                    can_send_messages: true,
                },
                caller_role: UserRole::GuildAdmin,
                effective_settings: None,
            })
            .expect("recording should start");
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();

        let result = stop_and_enqueue_summary_job_for_teardown(
            &mut service,
            &mut queue,
            "g1",
            "u1",
            UserRole::BotAdmin,
            Some("m1"),
            StopReason::Manual,
            true,
        )
        .expect("teardown should succeed while the summary job is deferred");

        assert!(result.summary_job_deferred);
        assert!(!result.summary_job_enqueued);
        assert!(
            queue.get("summary-m1").is_none(),
            "deferred job must not be claimable while chunks are only in memory"
        );

        match finalize_stopped_recording_after_flush(
            &mut service,
            &mut queue,
            "m1",
            result.summary_job_deferred,
            None,
            "manual stop",
        ) {
            StoppedRecordingFinalize::Done => {}
            other => panic!("successful tail flush should finalize cleanly: {other:?}"),
        }
        assert!(
            queue.get("summary-m1").is_some(),
            "deferred job must become claimable once the tail flush saves the chunks"
        );
    }

    #[test]
    fn tail_flush_failure_marks_meeting_failed_without_summary_job() {
        let store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut service = BotCommandService::new(store);
        service
            .handle_record_start(StartCommandInput {
                meeting_id: "m1".to_owned(),
                guild_id: "g1".to_owned(),
                user_id: "u1".to_owned(),
                command_channel_id: "tc1".to_owned(),
                user_voice_channel_id: Some("vc1".to_owned()),
                user_voice_channel_name: None,
                permissions: PermissionSet {
                    can_connect_voice: true,
                    can_send_messages: true,
                },
                caller_role: UserRole::GuildAdmin,
                effective_settings: None,
            })
            .expect("recording should start");
        let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();

        let result = stop_and_enqueue_summary_job_for_teardown(
            &mut service,
            &mut queue,
            "g1",
            "u1",
            UserRole::BotAdmin,
            Some("m1"),
            StopReason::Manual,
            true,
        )
        .expect("teardown should succeed while the summary job is deferred");
        assert!(result.summary_job_deferred);

        match finalize_stopped_recording_after_flush(
            &mut service,
            &mut queue,
            "m1",
            result.summary_job_deferred,
            Some("failed to persist 1 tail audio chunk".to_owned()),
            "manual stop",
        ) {
            StoppedRecordingFinalize::AudioLost {
                error_message,
                mark_retry_needed,
            } => {
                assert!(
                    !mark_retry_needed,
                    "a successful mark should not request a retry"
                );
                assert!(error_message.contains("tail audio flush incomplete"));
            }
            other => panic!("expected audio-loss resolution, got {other:?}"),
        }
        let meeting = service
            .store
            .get_meeting("m1")
            .expect("meeting lookup should succeed")
            .expect("meeting should remain");
        assert_eq!(meeting.status, MeetingStatus::Failed);
        assert!(
            queue.get("summary-m1").is_none(),
            "no summary job may be enqueued when the tail audio is lost"
        );
    }

    #[test]
    fn stop_paths_finalize_meeting_timing_metadata() {
        for (meeting_id, reason) in [
            ("manual", StopReason::Manual),
            ("auto-empty", StopReason::AutoEmpty),
            ("client-disconnect", StopReason::ClientDisconnect),
        ] {
            let store = crate::infrastructure::storage::InMemoryMeetingStore::new();
            let mut service = BotCommandService::new(store);
            service
                .handle_record_start(StartCommandInput {
                    meeting_id: meeting_id.to_owned(),
                    guild_id: "g1".to_owned(),
                    user_id: "u1".to_owned(),
                    command_channel_id: "tc1".to_owned(),
                    user_voice_channel_id: Some("vc1".to_owned()),
                    user_voice_channel_name: None,
                    permissions: PermissionSet {
                        can_connect_voice: true,
                        can_send_messages: true,
                    },
                    caller_role: UserRole::GuildAdmin,
                    effective_settings: None,
                })
                .expect("recording should start");
            let mut queue = crate::infrastructure::queue::InMemoryJobQueue::new();

            let result = stop_and_enqueue_summary_job_for_teardown(
                &mut service,
                &mut queue,
                "g1",
                "u1",
                UserRole::BotAdmin,
                Some(meeting_id),
                reason,
                false,
            )
            .expect("stop should finalize timing metadata");

            assert_eq!(result.stop_result.outcome, StopOutcome::Owner);
            let meeting = service
                .store
                .get_meeting(meeting_id)
                .expect("meeting lookup should succeed")
                .expect("meeting should remain");
            let started_at = meeting.started_at.expect("started_at should be preserved");
            let stopped_at = meeting.stopped_at.expect("stopped_at should be finalized");
            assert!(stopped_at >= started_at);
            assert_eq!(meeting.stop_reason, Some(reason));
            assert_eq!(
                meeting.duration_seconds,
                Some(recording_duration_seconds(&meeting).unwrap())
            );
            assert!(
                queue.get(&format!("summary-{meeting_id}")).is_some(),
                "summary-enabled stop should enqueue summary job"
            );
        }
    }

    #[test]
    fn final_flush_exhaustion_retains_session_until_terminal_cleanup_succeeds() {
        const FLUSH_ATTEMPTS: usize = 3;
        let mut store = FaultInjectedMeetingStore::with_recording_meeting();
        let mut local_state = RecordingLocalState::with_matching_session(FLUSH_ATTEMPTS);

        for _ in 0..FLUSH_ATTEMPTS {
            let session = local_state
                .sessions
                .get_mut("g1")
                .expect("session should remain through flush retry attempts");
            let err = flush_session_for_teardown(session, "g1", "auto-stop")
                .expect_err("injected chunk persistence should fail");
            assert!(err.contains("failed to persist"));
            local_state.assert_matching_state_present();
        }

        mark_recording_failed_after_teardown_exhaustion(
            &mut store,
            "m1",
            "final audio flush failed after 3 auto-stop attempt(s): injected failure",
        )
        .expect("terminal status write should succeed after flush retry exhaustion");
        let removed = local_state.clear_expected_meeting();

        assert!(
            removed.is_some(),
            "terminal cleanup should evict the exhausted local session"
        );
        local_state.assert_matching_state_cleared();
        let meeting = store.meeting();
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Failed);
        assert!(
            meeting
                .error_message
                .as_deref()
                .is_some_and(|message| message.contains("final audio flush failed"))
        );
    }

    #[test]
    fn teardown_exhaustion_status_update_failure_preserves_retryable_local_state() {
        let mut store = FaultInjectedMeetingStore::with_recording_meeting().fail_status_updates(1);
        let local_state = RecordingLocalState::with_matching_session(0);

        let err = mark_recording_failed_after_teardown_exhaustion(
            &mut store,
            "m1",
            "recording stop failed after retries",
        )
        .expect_err("backend write failure should be surfaced for retry");

        assert!(err.to_string().contains("status update unavailable"));
        assert_eq!(
            store.meeting().status,
            crate::domain::MeetingStatus::Recording
        );
        assert_eq!(store.meeting().error_message, None);
        local_state.assert_matching_state_present();
    }

    #[test]
    fn teardown_exhaustion_error_message_failure_still_terminalizes_recording() {
        let mut store =
            FaultInjectedMeetingStore::with_recording_meeting().fail_error_message_updates(1);
        let mut local_state = RecordingLocalState::with_matching_session(0);

        mark_recording_failed_after_teardown_exhaustion(
            &mut store,
            "m1",
            "recording stop failed after retries",
        )
        .expect("status update should win even if error text persistence fails");
        let removed = local_state.clear_expected_meeting();

        assert!(removed.is_some());
        local_state.assert_matching_state_cleared();
        let meeting = store.meeting();
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Failed);
        assert_eq!(
            meeting.error_message, None,
            "error-message write failure is logged but does not revive recording state"
        );
    }

    #[test]
    fn terminal_cleanup_retry_exhaustion_preserves_local_state_when_db_update_fails() {
        let mut store =
            FaultInjectedMeetingStore::with_recording_meeting().fail_status_updates(usize::MAX);
        let local_state = RecordingLocalState::with_matching_session(0);
        let mut terminal_cleanup_failures = 0;

        for expected_attempts in 1..RECORDING_TERMINAL_CLEANUP_MAX_RETRIES {
            let outcome = record_terminal_cleanup_retry_failure(
                &mut terminal_cleanup_failures,
                "auto-stop stop exhaustion",
                "status update unavailable",
            );
            assert_eq!(outcome.attempts, expected_attempts);
            assert_eq!(outcome.terminal_error, None);
            local_state.assert_matching_state_present();
        }

        let outcome = record_terminal_cleanup_retry_failure(
            &mut terminal_cleanup_failures,
            "auto-stop stop exhaustion",
            "status update unavailable",
        );
        let terminal_error = outcome
            .terminal_error
            .as_deref()
            .expect("retry limit should request local cleanup");

        let err = persist_terminal_cleanup_retry_exhaustion(&mut store, "m1", terminal_error)
            .expect_err("DB outage should preserve local state for retry");

        assert!(err.to_string().contains("status update unavailable"));
        local_state.assert_matching_state_present();
        assert_eq!(
            store.meeting().status,
            crate::domain::MeetingStatus::Recording,
            "DB outage is not hidden by local cleanup"
        );
    }

    #[test]
    fn terminal_cleanup_persistence_failure_restarts_retry_window() {
        let mut terminal_cleanup_failures = RECORDING_TERMINAL_CLEANUP_MAX_RETRIES - 1;

        let outcome = record_terminal_cleanup_retry_failure(
            &mut terminal_cleanup_failures,
            "auto-stop stop exhaustion",
            "status update unavailable",
        );
        assert!(outcome.terminal_error.is_some());

        restart_terminal_cleanup_retry_window_after_persistence_failure(
            &mut terminal_cleanup_failures,
        );
        assert_eq!(terminal_cleanup_failures, 0);

        let outcome = record_terminal_cleanup_retry_failure(
            &mut terminal_cleanup_failures,
            "auto-stop stop exhaustion",
            "status update unavailable",
        );
        assert_eq!(outcome.attempts, 1);
        assert!(
            outcome.terminal_error.is_none(),
            "the next retry should wait for the cleanup window before terminal persistence"
        );
    }

    #[test]
    fn terminal_cleanup_retry_exhaustion_clears_local_state_after_db_terminalizes() {
        let mut store = FaultInjectedMeetingStore::with_recording_meeting();
        let mut local_state = RecordingLocalState::with_matching_session(0);
        let mut terminal_cleanup_failures = RECORDING_TERMINAL_CLEANUP_MAX_RETRIES - 1;

        let outcome = record_terminal_cleanup_retry_failure(
            &mut terminal_cleanup_failures,
            "auto-stop stop exhaustion",
            "status update unavailable",
        );
        let terminal_error = outcome
            .terminal_error
            .as_deref()
            .expect("retry limit should request local cleanup");
        persist_terminal_cleanup_retry_exhaustion(&mut store, "m1", terminal_error)
            .expect("terminal DB update must succeed before local cleanup");
        let removed = local_state.clear_expected_meeting();

        assert!(removed.is_some());
        local_state.assert_matching_state_cleared();
        assert_eq!(store.meeting().status, crate::domain::MeetingStatus::Failed);
    }

    #[tokio::test]
    async fn async_terminal_cleanup_retry_preserves_state_until_store_recovers() {
        let store = FaultInjectedMeetingStore::with_recording_meeting().fail_status_updates(1);
        let local_state = RecordingLocalState::with_matching_session(0);
        let harness = async_lifecycle_harness(store, local_state);
        let mut terminal_cleanup_failures = RECORDING_TERMINAL_CLEANUP_MAX_RETRIES - 1;
        let local = harness.local_state();

        let decision = handle_terminal_cleanup_retry_failure_with_dependencies(
            &harness.service,
            &local,
            TerminalCleanupRetryFailureRequest {
                guild_key: "g1",
                expected_meeting_id: "m1",
                phase: "auto-stop stop exhaustion",
                err: "status update unavailable",
            },
            &mut terminal_cleanup_failures,
        )
        .await;

        assert!(matches!(decision, TerminalCleanupRetryDecision::Reschedule));
        assert_eq!(
            terminal_cleanup_failures, 0,
            "persistence failures should preserve local state while restarting the retry window"
        );
        harness.assert_matching_state_present().await;
        {
            let service = harness.service.lock().await;
            assert_eq!(
                service.store.meeting().status,
                crate::domain::MeetingStatus::Recording
            );
        }

        terminal_cleanup_failures = RECORDING_TERMINAL_CLEANUP_MAX_RETRIES - 1;
        let decision = handle_terminal_cleanup_retry_failure_with_dependencies(
            &harness.service,
            &local,
            TerminalCleanupRetryFailureRequest {
                guild_key: "g1",
                expected_meeting_id: "m1",
                phase: "auto-stop stop exhaustion",
                err: "status update unavailable",
            },
            &mut terminal_cleanup_failures,
        )
        .await;

        match decision {
            TerminalCleanupRetryDecision::Cleared { removed_session } => {
                assert!(removed_session.is_some());
            }
            TerminalCleanupRetryDecision::Reschedule => {
                panic!("terminal cleanup should clear once the store recovers")
            }
        }
        harness.assert_matching_state_cleared().await;
        let service = harness.service.lock().await;
        assert_eq!(
            service.store.meeting().status,
            crate::domain::MeetingStatus::Failed
        );
    }

    #[tokio::test]
    async fn async_terminal_cleanup_retry_waits_full_window_after_store_failure() {
        let store = FaultInjectedMeetingStore::with_recording_meeting().fail_status_updates(1);
        let local_state = RecordingLocalState::with_matching_session(0);
        let harness = async_lifecycle_harness(store, local_state);
        let mut terminal_cleanup_failures = RECORDING_TERMINAL_CLEANUP_MAX_RETRIES - 1;
        let local = harness.local_state();
        let request = TerminalCleanupRetryFailureRequest {
            guild_key: "g1",
            expected_meeting_id: "m1",
            phase: "auto-stop stop exhaustion",
            err: "status update unavailable",
        };

        let decision = handle_terminal_cleanup_retry_failure_with_dependencies(
            &harness.service,
            &local,
            request,
            &mut terminal_cleanup_failures,
        )
        .await;
        assert!(matches!(decision, TerminalCleanupRetryDecision::Reschedule));
        assert_eq!(terminal_cleanup_failures, 0);
        {
            let service = harness.service.lock().await;
            assert_eq!(service.store.status_update_attempts(), 1);
        }

        for expected_attempts in 1..RECORDING_TERMINAL_CLEANUP_MAX_RETRIES {
            let decision = handle_terminal_cleanup_retry_failure_with_dependencies(
                &harness.service,
                &local,
                request,
                &mut terminal_cleanup_failures,
            )
            .await;

            assert!(matches!(decision, TerminalCleanupRetryDecision::Reschedule));
            assert_eq!(terminal_cleanup_failures, expected_attempts);
            harness.assert_matching_state_present().await;
            let service = harness.service.lock().await;
            assert_eq!(
                service.store.status_update_attempts(),
                1,
                "store terminalization must wait for the full retry window"
            );
            assert_eq!(
                service.store.meeting().status,
                crate::domain::MeetingStatus::Recording
            );
        }

        let decision = handle_terminal_cleanup_retry_failure_with_dependencies(
            &harness.service,
            &local,
            request,
            &mut terminal_cleanup_failures,
        )
        .await;

        match decision {
            TerminalCleanupRetryDecision::Cleared { removed_session } => {
                assert!(removed_session.is_some());
            }
            TerminalCleanupRetryDecision::Reschedule => {
                panic!("terminal cleanup should clear once the retry window elapses")
            }
        }
        harness.assert_matching_state_cleared().await;
        let service = harness.service.lock().await;
        assert_eq!(service.store.status_update_attempts(), 2);
        assert_eq!(
            service.store.meeting().status,
            crate::domain::MeetingStatus::Failed
        );
    }

    #[tokio::test]
    async fn async_teardown_exhaustion_store_failure_keeps_state_and_skips_voice_leave() {
        let store = FaultInjectedMeetingStore::with_recording_meeting().fail_status_updates(1);
        let saved_chunks = Arc::new(AtomicUsize::new(0));
        let local_state = RecordingLocalState::with_matching_session_and_saved_counter(
            0,
            Arc::clone(&saved_chunks),
        );
        let harness = async_lifecycle_harness(store, local_state);
        let voice = StubVoiceGateway::default();
        let local = harness.local_state();
        let voice_leave = Some(&voice);
        let persisted_mappings = Arc::new(AtomicUsize::new(0));

        let err = fail_recording_after_teardown_exhaustion_with_dependencies(
            &harness.service,
            &local,
            &voice_leave,
            TerminalAbsenceCleanupRequest {
                guild_id: GuildId::new(1),
                guild_key: "g1",
                expected_meeting_id: "m1",
                phase: "teardown exhaustion",
            },
            "recording stop failed after retries",
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await
        .expect_err("store failure should be surfaced before local cleanup");

        assert!(err.contains("status update unavailable"));
        assert_eq!(voice.leaves.load(Ordering::SeqCst), 0);
        assert_eq!(
            saved_chunks.load(Ordering::SeqCst),
            0,
            "store failure must not flush tail audio before terminal DB state is durable"
        );
        assert_eq!(
            persisted_mappings.load(Ordering::SeqCst),
            0,
            "store failure must not persist SSRC mappings before terminal DB state is durable"
        );
        harness.assert_matching_state_present().await;
        let service = harness.service.lock().await;
        assert_eq!(
            service.store.meeting().status,
            crate::domain::MeetingStatus::Recording
        );
    }

    #[test]
    fn auto_stop_retry_state_unavailable_after_stop_failure_is_terminal() {
        let mut states = HashMap::new();

        let err = rearm_auto_stop_state_for_retry_or_terminal_error(
            &mut states,
            "g1",
            "m1",
            "stop failure",
            "queue down",
        )
        .expect_err("missing auto-stop state must force terminal cleanup");

        assert_eq!(
            err,
            "auto-stop timer state unavailable after stop failure: queue down"
        );
    }

    #[tokio::test]
    async fn async_auto_stop_state_loss_after_stop_failure_retries_store_before_clearing() {
        let store = FaultInjectedMeetingStore::with_recording_meeting().fail_status_updates(1);
        let saved_chunks = Arc::new(AtomicUsize::new(0));
        let mut local_state = RecordingLocalState::with_matching_session_and_saved_counter(
            0,
            Arc::clone(&saved_chunks),
        );
        local_state.auto_stop_states.clear();
        let harness = async_lifecycle_harness(store, local_state);
        let voice = StubVoiceGateway::default();
        let local = harness.local_state();
        let voice_leave = Some(&voice);
        let persisted_mappings = Arc::new(AtomicUsize::new(0));
        let terminal_error = auto_stop_retry_state_unavailable_error("stop failure", "queue down");

        let err = fail_recording_after_teardown_exhaustion_with_dependencies(
            &harness.service,
            &local,
            &voice_leave,
            TerminalAbsenceCleanupRequest {
                guild_id: GuildId::new(1),
                guild_key: "g1",
                expected_meeting_id: "m1",
                phase: "auto-stop missing timer state after stop failure",
            },
            &terminal_error,
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await
        .expect_err("store failure should keep retryable recording state");

        assert!(err.contains("status update unavailable"));
        assert_eq!(voice.leaves.load(Ordering::SeqCst), 0);
        assert_eq!(saved_chunks.load(Ordering::SeqCst), 0);
        assert_eq!(persisted_mappings.load(Ordering::SeqCst), 0);
        assert!(
            harness
                .sessions
                .lock()
                .await
                .get("g1")
                .is_some_and(|session| session.meeting_id == "m1"),
            "session must remain retryable until terminal status is durable"
        );
        assert!(
            harness.auto_stop_states.lock().await.is_empty(),
            "the missing auto-stop state should not be recreated as part of cleanup retry"
        );
        assert_eq!(
            harness
                .recording_startups
                .lock()
                .await
                .get("g1")
                .map(String::as_str),
            Some("m1"),
            "startup reservation must not be cleared while the recording is still active"
        );
        let service = harness.service.lock().await;
        assert_eq!(
            service.store.meeting().status,
            crate::domain::MeetingStatus::Recording
        );
    }

    #[tokio::test]
    async fn async_auto_stop_state_loss_after_stop_failure_terminalizes_and_clears_state() {
        let store = FaultInjectedMeetingStore::with_recording_meeting();
        let saved_chunks = Arc::new(AtomicUsize::new(0));
        let mut local_state = RecordingLocalState::with_matching_session_and_saved_counter(
            0,
            Arc::clone(&saved_chunks),
        );
        local_state.auto_stop_states.clear();
        let harness = async_lifecycle_harness(store, local_state);
        let voice = StubVoiceGateway::default();
        let local = harness.local_state();
        let voice_leave = Some(&voice);
        let persisted_mappings = Arc::new(AtomicUsize::new(0));
        let terminal_error = auto_stop_retry_state_unavailable_error("stop failure", "queue down");

        fail_recording_after_teardown_exhaustion_with_dependencies(
            &harness.service,
            &local,
            &voice_leave,
            TerminalAbsenceCleanupRequest {
                guild_id: GuildId::new(1),
                guild_key: "g1",
                expected_meeting_id: "m1",
                phase: "auto-stop missing timer state after stop failure",
            },
            &terminal_error,
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await
        .expect("terminal cleanup should complete once failed status is durable");

        assert_eq!(voice.leaves.load(Ordering::SeqCst), 1);
        assert_eq!(
            saved_chunks.load(Ordering::SeqCst),
            1,
            "tail audio should flush only after terminal status is durable"
        );
        assert_eq!(persisted_mappings.load(Ordering::SeqCst), 1);
        harness.assert_matching_state_cleared().await;
        let service = harness.service.lock().await;
        assert_eq!(
            service.store.meeting().status,
            crate::domain::MeetingStatus::Failed
        );
        assert_eq!(
            service.store.meeting().error_message.as_deref(),
            Some("auto-stop timer state unavailable after stop failure: queue down")
        );
    }

    #[tokio::test]
    async fn async_teardown_exhaustion_tolerates_voice_leave_failure_after_terminalizing() {
        let store = FaultInjectedMeetingStore::with_recording_meeting();
        let saved_chunks = Arc::new(AtomicUsize::new(0));
        let local_state = RecordingLocalState::with_matching_session_and_saved_counter(
            0,
            Arc::clone(&saved_chunks),
        );
        let harness = async_lifecycle_harness(store, local_state);
        let voice = StubVoiceGateway::failing_once();
        let local = harness.local_state();
        let voice_leave = Some(&voice);
        let persisted_mappings = Arc::new(AtomicUsize::new(0));

        let leave_outcome = fail_recording_after_teardown_exhaustion_with_dependencies(
            &harness.service,
            &local,
            &voice_leave,
            TerminalAbsenceCleanupRequest {
                guild_id: GuildId::new(1),
                guild_key: "g1",
                expected_meeting_id: "m1",
                phase: "teardown exhaustion",
            },
            "recording stop failed after retries",
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await
        .expect("voice leave failure should not undo terminal cleanup");

        assert_eq!(leave_outcome, Some(RecordingVoiceLeaveOutcome::Failed));
        assert_eq!(voice.leaves.load(Ordering::SeqCst), 1);
        assert_eq!(
            saved_chunks.load(Ordering::SeqCst),
            1,
            "teardown exhaustion must flush tail audio after terminalizing even when leave fails"
        );
        assert_eq!(
            persisted_mappings.load(Ordering::SeqCst),
            1,
            "teardown exhaustion must persist final SSRC mappings after terminalizing"
        );
        harness.assert_matching_state_cleared().await;
        let service = harness.service.lock().await;
        assert_eq!(
            service.store.meeting().status,
            crate::domain::MeetingStatus::Failed
        );
        assert_eq!(
            service.store.meeting().error_message.as_deref(),
            Some("recording stop failed after retries")
        );
    }

    #[tokio::test]
    async fn async_failed_start_cleanup_retries_store_failure_before_clearing_startup() {
        let store = FaultInjectedMeetingStore::with_recording_meeting().fail_status_updates(1);
        let saved_chunks = Arc::new(AtomicUsize::new(0));
        let local_state = RecordingLocalState::with_matching_session_and_saved_counter(
            0,
            Arc::clone(&saved_chunks),
        );
        let harness = async_lifecycle_harness(store, local_state);
        let local = harness.local_state();
        let persisted_mappings = Arc::new(AtomicUsize::new(0));

        let cleaned = try_cleanup_failed_recording_start_with_dependencies(
            &harness.service,
            &local,
            "g1",
            "m1",
            "voice join failed after setup",
            FailedRecordingStartLocalCleanup::FullRuntimeState,
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await;

        assert!(
            !cleaned,
            "failed-start cleanup must retry while the store write is unavailable"
        );
        assert_eq!(
            saved_chunks.load(Ordering::SeqCst),
            0,
            "store failure must not flush failed-start tail audio before DB failure is durable"
        );
        assert_eq!(
            persisted_mappings.load(Ordering::SeqCst),
            0,
            "store failure must not persist failed-start SSRC mappings before DB failure is durable"
        );
        harness.assert_matching_state_present().await;
        {
            let service = harness.service.lock().await;
            assert_eq!(
                service.store.meeting().status,
                crate::domain::MeetingStatus::Recording
            );
        }

        let cleaned = try_cleanup_failed_recording_start_with_dependencies(
            &harness.service,
            &local,
            "g1",
            "m1",
            "voice join failed after setup",
            FailedRecordingStartLocalCleanup::FullRuntimeState,
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await;

        assert!(cleaned);
        assert_eq!(
            saved_chunks.load(Ordering::SeqCst),
            1,
            "successful failed-start cleanup must flush tail audio from the removed session"
        );
        assert_eq!(
            persisted_mappings.load(Ordering::SeqCst),
            1,
            "successful failed-start cleanup must persist final SSRC mappings"
        );
        harness.assert_matching_state_cleared().await;
        let service = harness.service.lock().await;
        assert_eq!(
            service.store.meeting().status,
            crate::domain::MeetingStatus::Failed
        );
        assert_eq!(
            service.store.meeting().error_message.as_deref(),
            Some("voice join failed after setup")
        );
    }

    #[tokio::test]
    async fn async_failed_start_startup_only_retries_store_before_clearing_reservation() {
        let store = FaultInjectedMeetingStore::with_recording_meeting().fail_status_updates(1);
        let local_state = RecordingLocalState::with_startup_only();
        let harness = async_lifecycle_harness(store, local_state);
        let local = harness.local_state();
        let persisted_mappings = Arc::new(AtomicUsize::new(0));

        let cleaned = try_cleanup_failed_recording_start_with_dependencies(
            &harness.service,
            &local,
            "g1",
            "m1",
            "voice join failed before session setup",
            FailedRecordingStartLocalCleanup::StartupOnly,
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await;

        assert!(!cleaned);
        assert!(
            harness.sessions.lock().await.is_empty(),
            "pre-session cleanup starts before any recording session exists"
        );
        assert!(
            harness.auto_stop_states.lock().await.is_empty(),
            "pre-session cleanup starts before auto-stop state exists"
        );
        assert!(
            harness.live_transcription_titles.lock().await.is_empty(),
            "pre-session cleanup starts before title cache insertion"
        );
        assert_eq!(
            harness
                .recording_startups
                .lock()
                .await
                .get("g1")
                .map(String::as_str),
            Some("m1"),
            "startup reservation should remain retryable while the store write is unavailable"
        );
        assert_eq!(
            persisted_mappings.load(Ordering::SeqCst),
            0,
            "StartupOnly cleanup must not persist SSRC mappings while the store write fails"
        );

        let cleaned = try_cleanup_failed_recording_start_with_dependencies(
            &harness.service,
            &local,
            "g1",
            "m1",
            "voice join failed before session setup",
            FailedRecordingStartLocalCleanup::StartupOnly,
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await;

        assert!(cleaned);
        assert!(
            harness.sessions.lock().await.is_empty(),
            "pre-session cleanup scope runs before any recording session exists"
        );
        assert!(
            harness.auto_stop_states.lock().await.is_empty(),
            "pre-session cleanup scope runs before auto-stop state exists"
        );
        assert!(
            harness.live_transcription_titles.lock().await.is_empty(),
            "pre-session cleanup scope runs before title cache insertion"
        );
        assert!(!harness.recording_startups.lock().await.contains_key("g1"));
        assert_eq!(
            persisted_mappings.load(Ordering::SeqCst),
            0,
            "StartupOnly cleanup must not persist SSRC mappings"
        );
        let service = harness.service.lock().await;
        assert_eq!(
            service.store.meeting().status,
            crate::domain::MeetingStatus::Failed
        );
        assert_eq!(
            service.store.meeting().error_message.as_deref(),
            Some("voice join failed before session setup")
        );
    }

    #[tokio::test]
    async fn async_failed_start_retry_exhaustion_force_marks_failed_and_clears_full_state() {
        let store = FaultInjectedMeetingStore::with_recording_meeting();
        let saved_chunks = Arc::new(AtomicUsize::new(0));
        let local_state = RecordingLocalState::with_matching_session_and_saved_counter(
            0,
            Arc::clone(&saved_chunks),
        );
        let harness = async_lifecycle_harness(store, local_state);
        let local = harness.local_state();
        let persisted_mappings = Arc::new(AtomicUsize::new(0));

        finish_failed_recording_start_cleanup_retry_exhaustion_with_dependencies(
            &harness.service,
            &local,
            "g1",
            "m1",
            "voice join cleanup retries exhausted",
            FailedRecordingStartLocalCleanup::FullRuntimeState,
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await;

        assert_eq!(
            saved_chunks.load(Ordering::SeqCst),
            1,
            "cleanup retry exhaustion must flush tail audio before clearing the session"
        );
        assert_eq!(
            persisted_mappings.load(Ordering::SeqCst),
            1,
            "cleanup retry exhaustion must persist final SSRC mappings"
        );
        harness.assert_matching_state_cleared().await;
        let service = harness.service.lock().await;
        assert_eq!(
            service.store.meeting().status,
            crate::domain::MeetingStatus::Failed
        );
        assert_eq!(
            service.store.meeting().error_message.as_deref(),
            Some("voice join cleanup retries exhausted")
        );
    }

    #[tokio::test]
    async fn async_stale_auto_stop_timer_clears_old_local_state_without_touching_successor_timer() {
        let store = FaultInjectedMeetingStore::with_recording_meeting();
        let saved_chunks = Arc::new(AtomicUsize::new(0));
        let mut local_state = RecordingLocalState::with_matching_session_and_saved_counter(
            0,
            Arc::clone(&saved_chunks),
        );
        local_state.auto_stop_states = HashMap::from([(
            "g1".to_owned(),
            AutoStopState::new_for_meeting(Duration::from_secs(0), Some("m2".to_owned())),
        )]);
        let harness = async_lifecycle_harness(store, local_state);
        let local = harness.local_state();
        let persisted_mappings = Arc::new(AtomicUsize::new(0));

        clear_failed_recording_start_local_state_with_dependencies(
            &local,
            "g1",
            "m1",
            FailedRecordingStartLocalCleanup::FullRuntimeState,
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await;

        assert_eq!(
            saved_chunks.load(Ordering::SeqCst),
            1,
            "stale auto-stop cleanup should flush tail audio from the old session"
        );
        assert_eq!(
            persisted_mappings.load(Ordering::SeqCst),
            1,
            "stale auto-stop cleanup should persist final SSRC mappings"
        );
        assert!(!harness.sessions.lock().await.contains_key("g1"));
        assert!(!harness.recording_startups.lock().await.contains_key("g1"));
        assert!(
            !harness
                .live_transcription_titles
                .lock()
                .await
                .contains_key("m1")
        );
        assert!(
            harness
                .auto_stop_states
                .lock()
                .await
                .get("g1")
                .is_some_and(|state| state.belongs_to_meeting("m2")),
            "successor auto-stop state must survive stale timer cleanup"
        );
    }

    #[tokio::test]
    async fn async_terminal_absence_cleanup_does_not_leave_successor_recording() {
        let store = FaultInjectedMeetingStore::with_recording_meeting();
        let local_state = RecordingLocalState::with_newer_session_on_same_guild();
        let harness = async_lifecycle_harness(store, local_state);
        let voice = StubVoiceGateway::default();
        let local = harness.local_state();
        let voice_leave = Some(&voice);

        let removed_session =
            remove_local_recording_state_after_terminal_absence_with_dependencies(
                &local, "g1", "m1",
            )
            .await;

        assert!(
            removed_session.is_none(),
            "stale terminal cleanup must not remove a successor session"
        );
        let leave_outcome = finish_terminal_absence_cleanup_with_dependencies(
            &local,
            &voice_leave,
            TerminalAbsenceCleanupRequest {
                guild_id: GuildId::new(1),
                guild_key: "g1",
                expected_meeting_id: "m1",
                phase: "terminal absence",
            },
            removed_session,
            ignore_ssrc_mapping_persistence,
        )
        .await;

        assert_eq!(leave_outcome, None);
        assert_eq!(
            voice.leaves.load(Ordering::SeqCst),
            0,
            "successor recordings must not be disconnected by stale cleanup"
        );
        assert!(
            harness
                .sessions
                .lock()
                .await
                .get("g1")
                .is_some_and(|session| session.meeting_id == "m2")
        );
        assert!(
            harness
                .auto_stop_states
                .lock()
                .await
                .get("g1")
                .is_some_and(|state| state.belongs_to_meeting("m2"))
        );
        assert_eq!(
            harness
                .recording_startups
                .lock()
                .await
                .get("g1")
                .map(String::as_str),
            Some("m2")
        );
    }

    #[tokio::test]
    async fn async_terminal_absence_cleanup_leaves_flushes_and_persists_removed_session() {
        let store = FaultInjectedMeetingStore::with_recording_meeting();
        let saved_chunks = Arc::new(AtomicUsize::new(0));
        let local_state = RecordingLocalState::with_matching_session_and_saved_counter(
            0,
            Arc::clone(&saved_chunks),
        );
        let harness = async_lifecycle_harness(store, local_state);
        let voice = StubVoiceGateway::default();
        let local = harness.local_state();
        let voice_leave = Some(&voice);
        let persisted_mappings = Arc::new(AtomicUsize::new(0));

        let removed_session =
            remove_local_recording_state_after_terminal_absence_with_dependencies(
                &local, "g1", "m1",
            )
            .await;

        assert!(
            removed_session.is_some(),
            "matching target-absent cleanup should remove the stale session"
        );
        let leave_outcome = finish_terminal_absence_cleanup_with_dependencies(
            &local,
            &voice_leave,
            TerminalAbsenceCleanupRequest {
                guild_id: GuildId::new(1),
                guild_key: "g1",
                expected_meeting_id: "m1",
                phase: "terminal absence",
            },
            removed_session,
            {
                let persisted_mappings = Arc::clone(&persisted_mappings);
                move |_, _| {
                    persisted_mappings.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await;

        assert_eq!(leave_outcome, Some(RecordingVoiceLeaveOutcome::Succeeded));
        assert_eq!(voice.leaves.load(Ordering::SeqCst), 1);
        assert_eq!(
            saved_chunks.load(Ordering::SeqCst),
            1,
            "target-absent cleanup must flush tail audio from the removed session"
        );
        assert_eq!(
            persisted_mappings.load(Ordering::SeqCst),
            1,
            "target-absent cleanup must persist final SSRC mapping after flush"
        );
        harness.assert_matching_state_cleared().await;
    }

    #[test]
    fn auto_stop_and_driver_disconnect_cache_misses_keep_state_until_terminal_error() {
        for (context, max_cache_miss_checks, terminal_error_for_attempt) in [
            (
                "auto-stop",
                AUTO_STOP_GRACE_MAX_CACHE_MISS_CHECKS,
                auto_stop_cache_miss_terminal_error as fn(&mut u32) -> Option<String>,
            ),
            (
                "driver-disconnect",
                DRIVER_DISCONNECT_GRACE_MAX_CACHE_MISS_CHECKS,
                driver_disconnect_cache_miss_terminal_error as fn(&mut u32) -> Option<String>,
            ),
        ] {
            let mut store = FaultInjectedMeetingStore::with_recording_meeting();
            let mut local_state = RecordingLocalState::with_matching_session(0);
            let mut cache_misses = 0;

            for expected_misses in 1..max_cache_miss_checks {
                let terminal_error = terminal_error_for_attempt(&mut cache_misses);
                assert_eq!(terminal_error, None, "{context} should reschedule");
                assert_eq!(cache_misses, expected_misses);
                assert!(rearm_auto_stop_state_for_retry(
                    &mut local_state.auto_stop_states,
                    "g1",
                    "m1"
                ));
                local_state.assert_matching_state_present();
            }

            let terminal_error = terminal_error_for_attempt(&mut cache_misses);
            let terminal_error =
                terminal_error.expect("cache-miss retry limit should become terminal");
            mark_recording_failed_after_teardown_exhaustion(&mut store, "m1", &terminal_error)
                .expect("terminal cache-miss cleanup should mark recording failed");
            let removed = local_state.clear_expected_meeting();

            assert!(
                removed.is_some(),
                "{context} terminal cleanup should remove session"
            );
            local_state.assert_matching_state_cleared();
            assert_eq!(store.meeting().status, crate::domain::MeetingStatus::Failed);
            assert!(
                store
                    .meeting()
                    .error_message
                    .as_deref()
                    .is_some_and(|message| message.contains("voice state cache")),
                "{context} should persist the cache-miss terminal reason"
            );
        }
    }

    #[test]
    fn active_meeting_lookup_failures_terminalize_after_bounded_reschedules() {
        let mut store = FaultInjectedMeetingStore::with_recording_meeting()
            .fail_active_meeting_lookups(RECORDING_LOOKUP_MAX_RETRIES as usize);
        let mut lookup_failures = 0;

        for expected_attempts in 1..RECORDING_LOOKUP_MAX_RETRIES {
            let err = store
                .find_active_meeting_by_guild("g1")
                .expect_err("lookup should be fault-injected")
                .to_string();
            let terminal_error =
                recording_lookup_terminal_error(&mut lookup_failures, "auto-stop grace", &err);
            assert_eq!(terminal_error, None);
            assert_eq!(lookup_failures, expected_attempts);
        }

        let err = store
            .find_active_meeting_by_guild("g1")
            .expect_err("lookup should fail through terminal attempt")
            .to_string();
        let terminal_error =
            recording_lookup_terminal_error(&mut lookup_failures, "auto-stop grace", &err);
        let terminal_error = terminal_error.expect("lookup retry limit should terminalize");

        assert_eq!(lookup_failures, RECORDING_LOOKUP_MAX_RETRIES);
        assert!(terminal_error.contains("recording state lookup failed"));
        mark_recording_failed_after_teardown_exhaustion(&mut store, "m1", &terminal_error)
            .expect("lookup exhaustion should mark recording failed");
        assert_eq!(store.meeting().status, crate::domain::MeetingStatus::Failed);
    }

    #[test]
    fn stale_terminal_cleanup_preserves_newer_recording_state_on_same_guild() {
        let mut local_state = RecordingLocalState::with_newer_session_on_same_guild();

        let removed = local_state.clear_expected_meeting();

        assert!(
            removed.is_none(),
            "stale cleanup for m1 must not evict the newer m2 session"
        );
        assert!(
            local_state
                .sessions
                .get("g1")
                .is_some_and(|session| session.meeting_id == "m2")
        );
        assert!(
            local_state
                .auto_stop_states
                .get("g1")
                .is_some_and(|state| state.belongs_to_meeting("m2"))
        );
        assert_eq!(
            local_state.recording_startups.get("g1").map(String::as_str),
            Some("m2")
        );
        assert!(local_state.live_transcription_titles.contains_key("m2"));
    }

    #[test]
    fn teardown_exhaustion_marks_recording_failed() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(recording_meeting());

        mark_recording_failed_after_teardown_exhaustion(
            &mut store,
            "m1",
            "final audio flush failed after retries",
        )
        .expect("recording should become failed");

        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Failed);
        assert_eq!(
            meeting.error_message.as_deref(),
            Some("final audio flush failed after retries")
        );
    }

    #[test]
    fn teardown_exhaustion_marks_stopping_failed() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut meeting = recording_meeting();
        meeting.status = crate::domain::MeetingStatus::Stopping;
        store.insert(meeting);

        mark_recording_failed_after_teardown_exhaustion(
            &mut store,
            "m1",
            "recording stop failed after retries",
        )
        .expect("stopping recording should become failed");

        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Failed);
        assert_eq!(
            meeting.error_message.as_deref(),
            Some("recording stop failed after retries")
        );
    }

    #[test]
    fn auto_stop_rearm_does_not_mutate_newer_meeting_state() {
        let mut states = HashMap::new();
        states.insert(
            "g1".to_owned(),
            AutoStopState::new_for_meeting(Duration::from_secs(5), Some("m2".to_owned())),
        );

        assert!(!rearm_auto_stop_state_for_retry(&mut states, "g1", "m1"));
        assert!(
            states
                .get("g1")
                .expect("newer meeting state should remain")
                .belongs_to_meeting("m2")
        );
    }

    #[test]
    fn teardown_exhaustion_ignores_already_terminal_meeting() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut meeting = recording_meeting();
        meeting.status = crate::domain::MeetingStatus::Posted;
        store.insert(meeting);

        mark_recording_failed_after_teardown_exhaustion(
            &mut store,
            "m1",
            "final audio flush failed after retries",
        )
        .expect("terminal rows should be treated as already handled");
        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Posted);
        assert_eq!(meeting.error_message, None);
    }

    #[test]
    fn teardown_exhaustion_ignores_missing_meeting() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();

        mark_recording_failed_after_teardown_exhaustion(
            &mut store,
            "missing",
            "final audio flush failed after retries",
        )
        .expect("missing rows should be treated as already handled");

        assert!(store.get("missing").is_none());
    }

    #[test]
    fn record_start_setup_cleanup_preserves_concurrent_stop() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut meeting = recording_meeting();
        meeting.status = crate::domain::MeetingStatus::Stopping;
        store.insert(meeting);

        mark_recording_start_failed_after_setup_error(
            &mut store,
            "m1",
            "voice join failed after stop started",
        )
        .expect("concurrent stop should be treated as already handled");

        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Stopping);
        assert_eq!(meeting.error_message, None);
    }

    #[test]
    fn record_start_setup_cleanup_db_failure_preserves_local_state() {
        let mut store = FaultInjectedMeetingStore::with_recording_meeting().fail_status_updates(1);
        let mut local_state = RecordingLocalState::with_matching_session(0);

        let err = mark_recording_start_failed_after_setup_error(
            &mut store,
            "m1",
            "voice join failed after setup",
        )
        .expect_err("backend failure should stop local cleanup");

        assert!(err.to_string().contains("status update unavailable"));
        assert_eq!(
            store.meeting().status,
            crate::domain::MeetingStatus::Recording
        );
        local_state.assert_matching_state_present();

        mark_recording_start_failed_after_setup_error(
            &mut store,
            "m1",
            "voice join failed after setup",
        )
        .expect("retry should mark failed once store recovers");
        let removed = local_state.clear_expected_meeting();

        assert!(removed.is_some());
        local_state.assert_matching_state_cleared();
        let meeting = store.meeting();
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Failed);
        assert_eq!(
            meeting.error_message.as_deref(),
            Some("voice join failed after setup")
        );
    }

    #[test]
    fn exhausted_start_cleanup_retry_force_marks_recording_failed() {
        let mut store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        store.insert(recording_meeting());

        assert!(
            best_effort_mark_recording_start_failed_after_cleanup_retry_exhaustion(
                &mut store,
                "m1",
                "voice join failed before session setup",
            )
        );

        let meeting = store.get("m1").expect("meeting should remain");
        assert_eq!(meeting.status, crate::domain::MeetingStatus::Failed);
        assert_eq!(
            meeting.error_message.as_deref(),
            Some("voice join failed before session setup")
        );
    }

    #[test]
    fn pre_session_start_cleanup_preserves_legacy_unscoped_auto_stop_state() {
        let mut states = HashMap::from([(
            "g1".to_owned(),
            AutoStopState::new_for_meeting(Duration::from_secs(5), None),
        )]);

        remove_auto_stop_state_for_failed_recording_start_cleanup(
            &mut states,
            "g1",
            "m1",
            FailedRecordingStartLocalCleanup::StartupOnly,
        );

        assert!(states.contains_key("g1"));
    }

    #[test]
    fn full_start_cleanup_removes_matching_auto_stop_state() {
        let mut states = HashMap::from([(
            "g1".to_owned(),
            AutoStopState::new_for_meeting(Duration::from_secs(5), Some("m1".to_owned())),
        )]);

        remove_auto_stop_state_for_failed_recording_start_cleanup(
            &mut states,
            "g1",
            "m1",
            FailedRecordingStartLocalCleanup::FullRuntimeState,
        );

        assert!(!states.contains_key("g1"));
    }

    #[test]
    fn exhausted_start_cleanup_retry_can_release_startup_reservation() {
        let mut startups = HashMap::from([("g1".to_owned(), "m1".to_owned())]);

        clear_matching_recording_startup(&mut startups, "g1", "m1");

        assert!(!startups.contains_key("g1"));
    }

    #[test]
    fn voice_join_retry_cleanup_distinguishes_removed_and_successor_sessions() {
        assert_eq!(
            classify_voice_join_retry_cleanup(Some("m1"), "m1"),
            VoiceJoinRetryCleanup::RetryCurrentSession
        );
        assert_eq!(
            classify_voice_join_retry_cleanup(None, "m1"),
            VoiceJoinRetryCleanup::StopAfterSessionRemoved
        );
        assert_eq!(
            classify_voice_join_retry_cleanup(Some("successor"), "m1"),
            VoiceJoinRetryCleanup::StopAfterSessionReplaced
        );
        assert_eq!(
            voice_join_retry_cleanup_leave_phase(VoiceJoinRetryCleanup::RetryCurrentSession),
            Some("record-start retry cleanup")
        );
        assert_eq!(
            voice_join_retry_cleanup_leave_phase(VoiceJoinRetryCleanup::StopAfterSessionRemoved),
            Some("record-start retry cleanup after stop")
        );
        assert_eq!(
            voice_join_retry_cleanup_leave_phase(VoiceJoinRetryCleanup::StopAfterSessionReplaced),
            None,
            "successor session owns the guild voice state, so stale cleanup must not leave"
        );
    }

    #[test]
    fn recording_startup_reservation_blocks_concurrent_start() {
        let startups = HashMap::from([("g1".to_owned(), "m1".to_owned())]);

        assert_eq!(
            recording_startup_conflict(&startups, "g1"),
            Some(CommandError::ActiveMeetingExists {
                meeting_id: "m1".to_owned()
            })
        );
        assert_eq!(recording_startup_conflict(&startups, "g2"), None);
    }

    #[test]
    fn recording_startup_clear_preserves_newer_reservation() {
        let mut startups = HashMap::from([("g1".to_owned(), "newer".to_owned())]);

        clear_matching_recording_startup(&mut startups, "g1", "older");
        assert_eq!(startups.get("g1").map(String::as_str), Some("newer"));

        clear_matching_recording_startup(&mut startups, "g1", "newer");
        assert!(!startups.contains_key("g1"));
    }

    #[test]
    fn recording_start_join_completed_after_stop_accepts_downstream_terminal_statuses() {
        assert!(recording_start_join_completed_after_stop(
            crate::domain::MeetingStatus::Stopping
        ));
        assert!(recording_start_join_completed_after_stop(
            crate::domain::MeetingStatus::Transcribing
        ));
        assert!(recording_start_join_completed_after_stop(
            crate::domain::MeetingStatus::Summarizing
        ));
        assert!(recording_start_join_completed_after_stop(
            crate::domain::MeetingStatus::Posted
        ));
        assert!(recording_start_join_completed_after_stop(
            crate::domain::MeetingStatus::Failed
        ));

        assert!(!recording_start_join_completed_after_stop(
            crate::domain::MeetingStatus::Recording
        ));
        assert!(!recording_start_join_completed_after_stop(
            crate::domain::MeetingStatus::Aborted
        ));
    }

    fn start_input_for_runtime_setup_test() -> StartCommandInput {
        StartCommandInput {
            meeting_id: "m1".to_owned(),
            guild_id: "g1".to_owned(),
            user_id: "u1".to_owned(),
            command_channel_id: "c1".to_owned(),
            user_voice_channel_id: Some("vc1".to_owned()),
            user_voice_channel_name: None,
            permissions: PermissionSet {
                can_connect_voice: true,
                can_send_messages: true,
            },
            caller_role: UserRole::GuildAdmin,
            effective_settings: None,
        }
    }

    #[test]
    fn runtime_setup_completion_creates_recording_row() {
        let store = crate::infrastructure::storage::InMemoryMeetingStore::new();
        let mut service = BotCommandService::new(store);
        let input = start_input_for_runtime_setup_test();
        let preflight = validate_record_start_preconditions(
            &mut service.store,
            &RecordStartRequest {
                meeting_id: input.meeting_id.clone(),
                guild_id: input.guild_id.clone(),
                started_by_user_id: input.user_id.clone(),
                command_channel_id: input.command_channel_id.clone(),
                user_voice_channel_id: input.user_voice_channel_id.clone(),
                user_voice_channel_name: input.user_voice_channel_name.clone(),
                permissions: input.permissions,
                caller_role: input.caller_role,
                effective_settings: input.effective_settings.clone(),
            },
        )
        .expect("preflight should succeed");

        let result = complete_record_start_after_runtime_setup(&mut service, input, preflight)
            .expect("start should succeed after setup");

        assert!(result.contains("meeting_id=m1"));
        let meeting = service
            .store
            .find_active_meeting_by_guild("g1")
            .expect("store lookup should succeed")
            .expect("meeting should exist");
        assert_eq!(meeting.id, "m1");
        assert_eq!(meeting.status, MeetingStatus::Recording);
    }

    #[tokio::test]
    async fn upsert_edits_when_existing_message_available() {
        let messenger = StubMessenger::default();
        let result =
            upsert_status_message_via_messenger(&messenger, "meeting-1", 1, Some(10), "hello")
                .await
                .expect("upsert should succeed");

        assert!(result.is_none());
        assert_eq!(messenger.edits.lock().unwrap().len(), 1);
        assert!(messenger.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn upsert_posts_new_when_edit_fails() {
        let messenger = StubMessenger {
            edit_error: Some("boom".to_owned()),
            ..Default::default()
        };
        let result =
            upsert_status_message_via_messenger(&messenger, "meeting-1", 1, Some(10), "hello")
                .await
                .expect("upsert should succeed");

        assert_eq!(result, Some(1));
        assert_eq!(messenger.edits.lock().unwrap().len(), 1);
        assert_eq!(messenger.sends.lock().unwrap().len(), 1);
    }

    #[test]
    fn mix_chunks_by_wallclock_aligns_speakers_on_shared_timeline() {
        use crate::audio::meeting_audio::LoadedChunk;
        use std::path::PathBuf;

        // User A speaks at t=0..1000ms with amplitude 1000.
        // User B joins late and speaks at t=2000..3000ms with amplitude 2000.
        // Their chunks have independent per-user sequence numbers (both seq=1),
        // so the old mixdown logic collapsed them to the same position.
        let sample_rate = 48_000;
        let samples_per_sec = sample_rate as usize;

        let pcm_a = i16_bytes(&vec![1000i16; samples_per_sec]);
        let pcm_b = i16_bytes(&vec![2000i16; samples_per_sec]);

        let chunks = vec![
            LoadedChunk {
                user_id: "user-a".into(),
                sequence: 1,
                start_ms: 1_000,
                duration_ms: 1_000,
                sample_rate,
                pcm: pcm_a,
                path: PathBuf::from("a.wav"),
            },
            LoadedChunk {
                user_id: "user-b".into(),
                sequence: 1,
                start_ms: 3_000,
                duration_ms: 1_000,
                sample_rate,
                pcm: pcm_b,
                path: PathBuf::from("b.wav"),
            },
        ];

        let mixed = super::mix_chunks_by_wallclock(&chunks, sample_rate);
        let sample_at = |ms: u64| {
            let i = (ms as usize) * samples_per_sec / 1000;
            i16::from_le_bytes([mixed[i * 2], mixed[i * 2 + 1]])
        };

        // meeting_start is 1000ms, so output spans 0..3000ms (3s).
        assert_eq!(mixed.len(), 3 * samples_per_sec * 2);
        assert_eq!(sample_at(500), 1000, "user A audio in first second");
        assert_eq!(sample_at(1500), 0, "silence while no one speaks");
        assert_eq!(sample_at(2500), 2000, "user B audio in third second");
    }

    #[test]
    fn mix_chunks_by_wallclock_preserves_sub_ms_tail_samples() {
        use crate::audio::meeting_audio::LoadedChunk;
        use std::path::PathBuf;

        // 47999 samples @ 48 kHz = 999 ms (floor) — if total_samples were
        // derived from duration_ms, the last 47 samples would be clipped.
        let sample_rate = 48_000;
        let sample_count = 47_999;
        let pcm = i16_bytes(&vec![1234i16; sample_count]);

        let chunks = vec![LoadedChunk {
            user_id: "user-a".into(),
            sequence: 1,
            start_ms: 0,
            duration_ms: 999,
            sample_rate,
            pcm,
            path: PathBuf::from("a.wav"),
        }];

        let mixed = super::mix_chunks_by_wallclock(&chunks, sample_rate);
        assert_eq!(mixed.len(), sample_count * 2);
        let last = i16::from_le_bytes([mixed[mixed.len() - 2], mixed[mixed.len() - 1]]);
        assert_eq!(last, 1234, "tail sample preserved despite ms rounding");
    }

    fn i16_bytes(samples: &[i16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn voice_channel_name_sanitize_strips_hidden_format_chars() {
        let sanitized = sanitize_voice_channel_name(
            "stand\u{200B}up\u{202E}room\u{0007}\u{2066}iso\u{2069}\u{00AD}late",
        );

        assert_eq!(sanitized.as_deref(), Some("standuproomisolate"));
    }

    #[test]
    fn voice_channel_name_sanitize_caps_length_and_rejects_blank() {
        let long = "a".repeat(MAX_VOICE_CHANNEL_NAME_CHARS + 10);
        let sanitized = sanitize_voice_channel_name(&long);
        assert_eq!(
            sanitized.as_deref().map(str::chars).map(Iterator::count),
            Some(MAX_VOICE_CHANNEL_NAME_CHARS)
        );
        assert_eq!(sanitize_voice_channel_name(" \u{200B} "), None);
    }

    #[test]
    fn summary_completion_message_includes_url() {
        let message = format_status_message_content(
            "meeting-1",
            &StatusMessageUpdate::SummaryCompleted {
                summary_url: Some("https://example.test/meetings/meeting-1".to_owned()),
            },
            None,
        );
        assert!(message.contains("https://example.test/meetings/meeting-1"));
        assert!(message.contains("✅"));
    }

    #[test]
    fn summary_post_chunks_include_captured_voice_channel_name_or_id_fallback() {
        let mut meeting = recording_meeting();
        meeting.voice_channel_name = Some("Sprint Room".to_owned());

        let chunks =
            summary_chunks_with_voice_channel_metadata(&meeting, vec!["summary body".to_owned()]);

        assert_eq!(chunks[0], "VC: Sprint Room (vc1)");
        assert_eq!(chunks[1], "summary body");

        meeting.voice_channel_name = None;
        let fallback = summary_chunks_with_voice_channel_metadata(&meeting, Vec::new());
        assert_eq!(fallback[0], "VC ID: vc1");
    }

    #[test]
    fn live_status_messages_include_meeting_url() {
        let updates = [
            StatusMessageUpdate::RecordingStarted {
                voice_channel_id: 10,
                report_channel_id: 20,
            },
            StatusMessageUpdate::RecordingStopped,
            StatusMessageUpdate::SummaryStarted,
            StatusMessageUpdate::Failed {
                phase: "transcription",
                error: "failed",
            },
        ];

        for update in updates {
            let message = format_status_message_content(
                "meeting-1",
                &update,
                Some("https://example.test/meetings/meeting-1"),
            );
            assert!(message.contains("https://example.test/meetings/meeting-1"));
            assert!(message.contains("meeting_id=meeting-1"));
        }
    }
}

#[cfg(test)]
mod summary_context_tests {
    use super::*;
    use crate::application::worker::{
        assert_summary_context_scope, register_summary_context_scope_fakes,
    };
    use crate::infrastructure::sql_store::FakeSqlExecutor;

    fn test_effective_settings() -> EffectiveMeetingSettings {
        EffectiveMeetingSettings {
            whisper_language: None,
            whisper_vad: false,
            whisper_beam_size: 1,
            whisper_suppress_non_speech: false,
            whisper_prompt: None,
            whisper_temperature: 0.0,
            whisper_resample_to_16k: true,
            auto_stop_grace_seconds: 0,
            retention_raw_audio_ttl_days: 0,
            retention_transcript_ttl_days: 0,
            retention_summary_ttl_days: None,
            summary_enabled: true,
            summary_template_id: None,
            domain_knowledge_version_id: None,
        }
    }

    #[test]
    fn load_runtime_summary_context_scopes_records_to_same_channel() {
        // Loader-level coverage: candidate rows flow through the real SQL call
        // path (bounded list queries, tenant resolution, channel scoping)
        // instead of being fed to the scope helper directly.
        let mut executor = FakeSqlExecutor::default();
        register_summary_context_scope_fakes(&mut executor);
        let mut store = SqlMeetingStore::new(executor);
        let settings = test_effective_settings();

        let context = load_runtime_summary_context(&mut store, "m1", "g1", &settings, &[])
            .expect("runtime summary context should load");

        assert_summary_context_scope(&context);
        assert!(
            context.speakers.is_empty(),
            "runtime path returns no speaker list"
        );
        assert!(
            context.summary_template.is_none(),
            "no active summary template is registered"
        );
    }
}
