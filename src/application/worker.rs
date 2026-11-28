use crate::application::ai_memory_extraction::{
    AiMemoryExtractionStore, extract_ai_memory_candidates,
};
use crate::application::asr::{AsrPort, S3AudioObjectReference};
use crate::application::runtime::{has_nonempty_audio_chunk, merge_user_chunks_to_mixdown};
use crate::application::summary::{
    SpeakerAudioInput, SummaryContextInput, SummaryEngine, SummaryError, SummaryRequest,
    TranscriptionOutput, append_correction_context_from_workspace,
    build_correction_prompt_with_context, build_summary_prompt_with_context,
    correct_transcript_with_discord_context, ensure_untrusted_agent_workspace_supported,
    materialize_new_summary_agent_workspace, materialize_or_load_summary_context,
    persist_correction_prompt_debug_artifact, persist_enriched_correction_prompt_debug_artifact,
    persist_meeting_title_debug_artifact, persist_pre_correction_transcript_debug_artifact,
    persist_summary_prompt_debug_artifact, run_transcription_with_s3_sources,
    summary_context_leak_bodies_for_workspace, write_transcript_files,
};
use crate::audio::meeting_audio::build_speaker_audio_inputs;
use crate::domain::confidence::ConfidencePermille;
use crate::domain::feedback::TranscriptFeedbackStatus;
use crate::domain::person_alias::{
    NewPersonAlias, PersonAlias, PersonAliasReviewStatus, PersonAliasSourceType,
};
use crate::domain::speaker::SpeakerProfile;
use crate::domain::summary_template::SummaryTemplate;
use crate::domain::usage::{
    EntitlementAction, EntitlementEvaluator, NewUsageEvent, UsageDetailJson, UsageMetric,
    UsageSnapshot,
};
use crate::domain::{JobStatus, JobType, MeetingStatus};
use crate::infrastructure::queue::{Job, JobQueue, QueueError};
use crate::infrastructure::sql_store::{SqlExecutor, SqlMeetingStore};
use crate::infrastructure::storage::{
    EffectiveMeetingSettings, InMemoryMeetingStore, MeetingStore, StoreError, UsageEventStore,
};
use crate::infrastructure::storage_s3::{
    RecordingObjectStore, UPLOAD_RECEIPT_WAIT_TIMEOUT, UploadReceipt, UploadReceiptStatus,
};
use crate::infrastructure::workspace::{
    AGENT_SUMMARY_OUTPUT_FILENAME, MeetingWorkspaceLayout, MeetingWorkspacePaths,
};
use crate::interfaces::posting::{DISCORD_MESSAGE_LIMIT, split_discord_message};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::fs::{self, File};
use std::io::Read;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessMeetingInput {
    pub meeting_id: String,
    pub job_id: Option<String>,
    pub guild_id: String,
    pub report_channel_id: String,
    pub voice_channel_id: String,
    pub voice_channel_name: Option<String>,
    pub title: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub stopped_at: Option<DateTime<Utc>>,
    pub duration_seconds: Option<u64>,
    pub audio_path: String,
    pub speaker_audio: Vec<SpeakerAudioInput>,
    pub language: Option<String>,
    pub workspace: MeetingWorkspacePaths,
    pub summary_context: SummaryContextInput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessMeetingOutput {
    pub meeting_id: String,
    pub title: String,
    pub markdown: String,
    pub chunks: Vec<String>,
}

const MEETING_TITLE_MAX_CHARS: usize = 80;

pub const SUMMARY_JOB_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Background task handle that keeps refreshing a claimed summary job's lease
/// while long-running completion work (e.g. posting many Discord messages)
/// runs without touching the queue.
pub struct SummaryJobHeartbeatGuard {
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl SummaryJobHeartbeatGuard {
    pub async fn stop(mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for SummaryJobHeartbeatGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Spawn a task that heartbeats `job` every `interval_duration` until
/// `shutdown_token` fires or the returned guard is dropped/stopped.
///
/// Summary job leases are short (seconds), so any phase that can exceed the
/// lease — Discord notification in particular — must run under this guard or
/// the job will expire mid-flight and be re-claimed by another worker pass,
/// rerunning the expensive summary pipeline indefinitely.
pub fn spawn_summary_job_heartbeat<Q>(
    job: &Job,
    queue: Arc<Mutex<Q>>,
    shutdown_token: CancellationToken,
    interval_duration: Duration,
) -> SummaryJobHeartbeatGuard
where
    Q: JobQueue + Send + 'static,
{
    let heartbeat_job = job.clone();
    let interval_duration = if interval_duration.is_zero() {
        Duration::from_millis(1)
    } else {
        interval_duration
    };
    let heartbeat_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(interval_duration);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let result = {
                        let mut queue = queue.lock().await;
                        queue.heartbeat(&heartbeat_job)
                    };
                    if let Err(err) = result {
                        warn!(
                            job_id = %heartbeat_job.id,
                            error = %err,
                            "failed to refresh summary job lease heartbeat"
                        );
                        // Non-backend failures mean the claim is definitively
                        // lost (expired lease, another worker claimed it, or
                        // the job is terminal); beating again cannot restore
                        // ownership, so treat the job as lost and stop.
                        if !matches!(err, QueueError::Backend(_)) {
                            break;
                        }
                    }
                }
                _ = shutdown_token.cancelled() => break,
            }
        }
    });

    SummaryJobHeartbeatGuard {
        handle: Some(heartbeat_task),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerError {
    Queue(String),
    Store(String),
    Summary(String),
    Completion(String),
    /// A summary job with the same ID was already present in the queue.
    /// The caller should treat this as "a claimable job already exists" and
    /// proceed to claim it rather than treating it as a fatal error.
    AlreadyExists,
}

impl Display for WorkerError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Queue(err) => write!(f, "queue error: {err}"),
            Self::Store(err) => write!(f, "store error: {err}"),
            Self::Summary(err) => write!(f, "summary error: {err}"),
            Self::Completion(err) => write!(f, "summary completion error: {err}"),
            Self::AlreadyExists => write!(f, "summary job already exists in queue"),
        }
    }
}

impl std::error::Error for WorkerError {}

impl From<StoreError> for WorkerError {
    fn from(value: StoreError) -> Self {
        Self::Store(value.to_string())
    }
}

impl From<QueueError> for WorkerError {
    fn from(value: QueueError) -> Self {
        Self::Queue(value.to_string())
    }
}

impl From<SummaryError> for WorkerError {
    fn from(value: SummaryError) -> Self {
        Self::Summary(value.to_string())
    }
}

pub trait SummaryContextStore {
    /// Loads context used by summary generation.
    ///
    /// SQL-backed stores may also materialize low-confidence VC participant
    /// alias candidates from the meeting speaker snapshot as part of this
    /// summary-preparation step.
    fn load_summary_context(
        &mut self,
        meeting_id: &str,
        guild_id: &str,
        effective_settings: Option<&EffectiveMeetingSettings>,
    ) -> Result<SummaryContextInput, StoreError>;
}

pub const LOAD_MEETING_SPEAKERS_SQL: &str = "SELECT speaker_id, username, nickname, display_name \
             FROM meeting_speakers WHERE meeting_id=$1 ORDER BY speaker_id";

#[derive(Debug, Clone, PartialEq, Eq)]
struct AliasCandidateTenantGuild {
    tenant_discord_guild_id: String,
    tenant_id: String,
    guild_id: String,
}

impl SummaryContextStore for InMemoryMeetingStore {
    fn load_summary_context(
        &mut self,
        _meeting_id: &str,
        _guild_id: &str,
        effective_settings: Option<&EffectiveMeetingSettings>,
    ) -> Result<SummaryContextInput, StoreError> {
        Ok(SummaryContextInput {
            effective_summary_template_id: effective_settings
                .and_then(|settings| settings.summary_template_id.clone()),
            effective_domain_knowledge_version_id: effective_settings
                .and_then(|settings| settings.domain_knowledge_version_id.clone()),
            ..SummaryContextInput::default()
        })
    }
}

impl<E: SqlExecutor> SummaryContextStore for SqlMeetingStore<E> {
    fn load_summary_context(
        &mut self,
        meeting_id: &str,
        guild_id: &str,
        effective_settings: Option<&EffectiveMeetingSettings>,
    ) -> Result<SummaryContextInput, StoreError> {
        let speakers = load_meeting_speakers(self, meeting_id)?;
        // Meeting summaries are visible to anyone who can view the recorded
        // voice channel (verify_meeting_access), while domain knowledge,
        // AI memory, accepted feedback, and person aliases are readable only
        // by holders of admin-tier RBAC permissions. Materializing
        // admin-curated records into a viewer-visible summary crosses that
        // authorization boundary, and meeting participants can steer both
        // relevance matching and the agent's output from inside the meeting.
        // Context records are therefore only eligible when they are anchored
        // to a meeting recorded in the same voice channel; records without a
        // meeting anchor (guild-global admin data) are never materialized.
        // Domain knowledge has no meeting anchor; it is only materialized
        // when an admin explicitly approved the record for viewer-visible
        // summaries (`allow_summary_context`).
        let summary_template = load_effective_summary_template(self, guild_id, effective_settings)?;
        if let Err(err) =
            upsert_vc_participant_alias_candidates_for_guild(self, meeting_id, guild_id, &speakers)
        {
            warn!(
                meeting_id = %meeting_id,
                guild_id = %guild_id,
                error = %err,
                "failed to upsert VC participant alias candidates"
            );
        }
        let tenant = self.resolve_tenant_by_guild(guild_id)?;
        let (domain_knowledge, ai_memory, user_feedback, person_aliases) = if let Some(tenant) =
            tenant.as_ref()
        {
            // The eligible-anchor set is resolved first so the candidate lists
            // can pre-filter by anchor in SQL: the per-list LIMIT then applies
            // to eligible records only, so guild-wide records can neither make
            // the lookup unbounded nor crowd out eligible context.
            let domain_knowledge = self.list_domain_knowledge_for_summary_context(
                guild_id,
                Some(SUMMARY_CONTEXT_LIST_LIMIT),
            )?;
            let allowed_meetings = summary_context_allowed_meeting_ids(self, meeting_id, guild_id)?;
            let anchor_csv = summary_context_anchor_csv(&allowed_meetings);
            let ai_memory = self.list_ai_memory_notes(
                &tenant.tenant_id,
                guild_id,
                false,
                None,
                Some(&anchor_csv),
                Some(SUMMARY_CONTEXT_LIST_LIMIT),
            )?;
            let user_feedback = self.list_transcript_feedback(
                &tenant.tenant_id,
                guild_id,
                Some(TranscriptFeedbackStatus::Accepted),
                None,
                Some(&anchor_csv),
                Some(SUMMARY_CONTEXT_LIST_LIMIT),
            )?;
            let person_aliases = self.list_person_aliases(
                &tenant.tenant_id,
                guild_id,
                false,
                Some(PersonAliasReviewStatus::Accepted),
                Some(&anchor_csv),
                Some(SUMMARY_CONTEXT_LIST_LIMIT),
            )?;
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

        Ok(SummaryContextInput {
            speakers,
            domain_knowledge,
            ai_memory,
            user_feedback,
            person_aliases,
            summary_template,
            effective_summary_template_id: effective_settings
                .and_then(|settings| settings.summary_template_id.clone()),
            effective_domain_knowledge_version_id: effective_settings
                .and_then(|settings| settings.domain_knowledge_version_id.clone()),
        })
    }
}

pub(crate) const SUMMARY_CONTEXT_MEETING_CHANNEL_SQL: &str =
    "SELECT voice_channel_id FROM meetings WHERE id=$1 AND guild_id=$2";
pub(crate) const SUMMARY_CONTEXT_SAME_CHANNEL_MEETING_IDS_SQL: &str = "SELECT id FROM meetings \
             WHERE guild_id=$1 AND voice_channel_id=$2 AND id <> $3 ORDER BY id";

/// Maximum rows loaded per candidate list (AI memory, feedback, aliases) for
/// summary context scoping. Keeps each summary job's context lookup bounded
/// regardless of how large the guild's record set grows.
pub(crate) const SUMMARY_CONTEXT_LIST_LIMIT: u32 = 500;

/// Maximum anchor meeting ids sent to the channel lookup in a single query.
/// Bounds the comma-joined parameter size even if candidate lists grow.
pub(crate) const SUMMARY_CONTEXT_ANCHOR_LOOKUP_LIMIT: usize = 1500;

/// Returns the meeting ids whose records may be materialized into a summary's
/// context: the meeting being summarized plus every meeting recorded in the
/// same voice channel. Summary consumers are the viewers of that channel
/// (verify_meeting_access), so context from meetings in other channels — or
/// records with no meeting anchor — would cross the channel authorization
/// boundary.
pub(crate) fn summary_context_allowed_meeting_ids<E: SqlExecutor>(
    store: &mut SqlMeetingStore<E>,
    meeting_id: &str,
    guild_id: &str,
) -> Result<HashSet<String>, StoreError> {
    let mut allowed = HashSet::from([meeting_id.to_owned()]);
    let current = store
        .executor
        .query_rows(
            SUMMARY_CONTEXT_MEETING_CHANNEL_SQL,
            &[meeting_id.to_owned(), guild_id.to_owned()],
        )
        .map_err(StoreError::Backend)?;
    let Some(channel) = current
        .first()
        .and_then(|row| row.first().cloned().flatten())
    else {
        // The meeting's channel cannot be proven, so only the current meeting
        // anchor is allowed.
        return Ok(allowed);
    };
    // Ordering by id before the cap keeps the surviving subset deterministic;
    // meetings beyond the cap are excluded from the allowed set (fail closed).
    let same_channel_sql = format!(
        "{SUMMARY_CONTEXT_SAME_CHANNEL_MEETING_IDS_SQL} LIMIT {SUMMARY_CONTEXT_ANCHOR_LOOKUP_LIMIT}"
    );
    let rows = store
        .executor
        .query_rows(
            &same_channel_sql,
            &[guild_id.to_owned(), channel, meeting_id.to_owned()],
        )
        .map_err(StoreError::Backend)?;
    allowed.extend(
        rows.into_iter()
            .filter_map(|row| row.into_iter().next().flatten()),
    );
    Ok(allowed)
}

/// Serializes the allowed meeting set as a sorted CSV so the scoped list
/// queries bind a deterministic `string_to_array` parameter.
pub(crate) fn summary_context_anchor_csv(allowed: &HashSet<String>) -> String {
    let mut ids = allowed.iter().map(String::as_str).collect::<Vec<_>>();
    ids.sort_unstable();
    ids.join(",")
}

/// Registers the fake rows for the shared summary-context fixture: tenant
/// "t1"/guild "g1" whose candidates anchor to meeting "m1" (the summarized
/// meeting), "m2" (same voice channel "vc1"), "m3" (other channel "vc2"), and
/// unanchored rows. Used by the worker- and runtime-path loader tests so both
/// loaders exercise identical records through their full SQL call paths.
#[cfg(test)]
pub(crate) fn register_summary_context_scope_fakes(
    executor: &mut crate::infrastructure::sql_store::FakeSqlExecutor,
) {
    use crate::infrastructure::sql::{
        LIST_AI_MEMORY_NOTES_SQL, LIST_DOMAIN_KNOWLEDGE_FOR_SUMMARY_CONTEXT_SQL,
        LIST_PERSON_ALIASES_SQL, LIST_TRANSCRIPT_FEEDBACK_FOR_CONTEXT_SQL,
        RESOLVE_TENANT_BY_GUILD_SQL,
    };
    use crate::infrastructure::sql_store::{
        ai_memory_note_row, domain_knowledge_row, person_alias_row, sql_key, sql_row_from_strings,
        tenant_installation_row, transcript_feedback_row,
    };

    // The loaders resolve the channel first, then bind the allowed meeting
    // set into the list queries so LIMIT applies after the anchor filter.
    let same_channel_sql = format!(
        "{SUMMARY_CONTEXT_SAME_CHANNEL_MEETING_IDS_SQL} LIMIT {SUMMARY_CONTEXT_ANCHOR_LOOKUP_LIMIT}"
    );
    let list_limit = SUMMARY_CONTEXT_LIST_LIMIT.to_string();
    // Sorted CSV of the allowed set: m1 (current) + m2 (same channel); m3 is
    // excluded by the same-channel query below.
    let anchor_csv = "m1,m2";
    executor.query_rows_result.insert(
        sql_key(RESOLVE_TENANT_BY_GUILD_SQL, &["g1"]),
        vec![tenant_installation_row("t1", "g1")],
    );
    executor.query_rows_result.insert(
        sql_key(
            LIST_AI_MEMORY_NOTES_SQL,
            &["t1", "g1", "false", "", anchor_csv, &list_limit],
        ),
        vec![
            ai_memory_note_row("n1", "t1", "g1", Some("m1")),
            ai_memory_note_row("n2", "t1", "g1", Some("m2")),
            ai_memory_note_row("n3", "t1", "g1", Some("m3")),
            ai_memory_note_row("n4", "t1", "g1", None),
        ],
    );
    executor.query_rows_result.insert(
        sql_key(
            LIST_TRANSCRIPT_FEEDBACK_FOR_CONTEXT_SQL,
            &["t1", "g1", "accepted", "", anchor_csv, &list_limit],
        ),
        vec![
            transcript_feedback_row("f1", "t1", "g1", Some("m1")),
            transcript_feedback_row("f2", "t1", "g1", Some("m3")),
            transcript_feedback_row("f3", "t1", "g1", None),
        ],
    );
    executor.query_rows_result.insert(
        sql_key(
            LIST_PERSON_ALIASES_SQL,
            &["t1", "g1", "false", "accepted", anchor_csv, &list_limit],
        ),
        vec![
            person_alias_row("a1", "t1", "g1", Some("m2")),
            person_alias_row("a2", "t1", "g1", Some("m3")),
            person_alias_row("a3", "t1", "g1", None),
        ],
    );
    // Domain knowledge has no meeting anchor: the query is gated on the
    // admin's `allow_summary_context` approval instead.
    executor.query_rows_result.insert(
        sql_key(
            LIST_DOMAIN_KNOWLEDGE_FOR_SUMMARY_CONTEXT_SQL,
            &["g1", &list_limit],
        ),
        vec![domain_knowledge_row("d1", "t1", "g1")],
    );
    executor.query_rows_result.insert(
        sql_key(SUMMARY_CONTEXT_MEETING_CHANNEL_SQL, &["m1", "g1"]),
        vec![sql_row_from_strings(vec!["vc1".to_owned()])],
    );
    // m3's meeting lives in vc2, so the database only returns m2 for the
    // same-channel lookup.
    executor.query_rows_result.insert(
        sql_key(&same_channel_sql, &["g1", "vc1", "m1"]),
        vec![sql_row_from_strings(vec!["m2".to_owned()])],
    );
}

/// Asserts that a loader kept only records anchored to the summarized meeting
/// or to same-channel meetings, dropping cross-channel and unanchored rows.
#[cfg(test)]
pub(crate) fn assert_summary_context_scope(
    context: &crate::application::summary::SummaryContextInput,
) {
    let ai_memory_ids = context
        .ai_memory
        .iter()
        .map(|note| note.id.as_str())
        .collect::<HashSet<_>>();
    assert_eq!(
        ai_memory_ids,
        HashSet::from(["n1", "n2"]),
        "AI memory must keep only the current meeting and same-channel anchors"
    );
    let feedback_ids = context
        .user_feedback
        .iter()
        .map(|feedback| feedback.id.as_str())
        .collect::<HashSet<_>>();
    assert_eq!(
        feedback_ids,
        HashSet::from(["f1"]),
        "feedback must keep only the current meeting anchor"
    );
    let alias_ids = context
        .person_aliases
        .iter()
        .map(|alias| alias.id.as_str())
        .collect::<HashSet<_>>();
    assert_eq!(
        alias_ids,
        HashSet::from(["a1"]),
        "aliases must keep only the same-channel anchor"
    );
    let domain_knowledge_ids = context
        .domain_knowledge
        .iter()
        .map(|item| item.id.as_str())
        .collect::<HashSet<_>>();
    assert_eq!(
        domain_knowledge_ids,
        HashSet::from(["d1"]),
        "domain knowledge must keep only admin-approved records"
    );
}

pub(crate) fn upsert_vc_participant_alias_candidates_for_guild<E: SqlExecutor>(
    store: &mut SqlMeetingStore<E>,
    meeting_id: &str,
    guild_id: &str,
    speakers: &[SpeakerProfile],
) -> Result<Vec<PersonAlias>, StoreError> {
    if speakers.is_empty() {
        return Ok(Vec::new());
    }
    let Some(tenant_guild) = resolve_alias_candidate_tenant_guild(store, guild_id)? else {
        warn!(
            meeting_id = %meeting_id,
            guild_id = %guild_id,
            "skipping VC participant alias candidates because tenant/guild ownership is unavailable"
        );
        return Ok(Vec::new());
    };
    let mut speakers = speakers.to_vec();
    speakers.sort_by(|left, right| left.speaker_id.cmp(&right.speaker_id));
    let candidates = build_vc_participant_alias_candidates(&tenant_guild, meeting_id, &speakers);
    let mut upserted = Vec::new();
    for candidate in candidates {
        match store.upsert_vc_participant_person_alias_candidate(&candidate) {
            Ok(Some(alias)) => upserted.push(alias),
            Ok(None) => {
                debug!(
                    meeting_id = %meeting_id,
                    guild_id = %guild_id,
                    canonical_name = %candidate.canonical_name,
                    alias = %candidate.alias,
                    "skipped VC participant alias candidate because existing alias was not eligible for automatic update"
                );
            }
            Err(err) => {
                warn!(
                    meeting_id = %meeting_id,
                    guild_id = %guild_id,
                    canonical_name = %candidate.canonical_name,
                    alias = %candidate.alias,
                    error = %err,
                    "failed to upsert VC participant alias candidate"
                );
            }
        }
    }
    Ok(upserted)
}

fn resolve_alias_candidate_tenant_guild<E: SqlExecutor>(
    store: &mut SqlMeetingStore<E>,
    guild_id: &str,
) -> Result<Option<AliasCandidateTenantGuild>, StoreError> {
    let rows = store
        .executor
        .query_rows(
            crate::infrastructure::sql::RESOLVE_SINGLE_ACTIVE_TENANT_GUILD_SQL,
            &[guild_id.to_owned()],
        )
        .map_err(StoreError::Backend)?;
    let Some(row) = rows.into_iter().next() else {
        return Ok(None);
    };
    if row.len() < 3 {
        return Err(StoreError::Backend(format!(
            "invalid tenant guild row length for alias candidates: {}",
            row.len()
        )));
    }
    let tenant_discord_guild_id = row
        .first()
        .and_then(|value| value.clone())
        .ok_or_else(|| StoreError::Backend("tenant_discord_guild_id is NULL".to_owned()))?;
    let tenant_id = row
        .get(1)
        .and_then(|value| value.clone())
        .ok_or_else(|| StoreError::Backend("tenant_id is NULL".to_owned()))?;
    let guild_id = row
        .get(2)
        .and_then(|value| value.clone())
        .ok_or_else(|| StoreError::Backend("guild_id is NULL".to_owned()))?;
    Ok(Some(AliasCandidateTenantGuild {
        tenant_discord_guild_id,
        tenant_id,
        guild_id,
    }))
}

fn build_vc_participant_alias_candidates(
    tenant_guild: &AliasCandidateTenantGuild,
    meeting_id: &str,
    speakers: &[SpeakerProfile],
) -> Vec<NewPersonAlias> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for speaker in speakers {
        if speaker.speaker_id.parse::<u64>().is_err() {
            continue;
        }
        let Some(canonical_name) = normalize_person_alias_candidate_text(&speaker.display_label())
        else {
            continue;
        };
        for alias in [
            speaker.nickname.as_deref(),
            speaker.display_name.as_deref(),
            speaker.username.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let Some(alias) = normalize_person_alias_candidate_text(alias) else {
                continue;
            };
            if alias.eq_ignore_ascii_case(&canonical_name) {
                continue;
            }
            let identity_key = (canonical_name.to_lowercase(), alias.to_lowercase());
            if !seen.insert(identity_key) {
                continue;
            }
            candidates.push(NewPersonAlias {
                id: vc_participant_alias_candidate_id(
                    &tenant_guild.tenant_id,
                    &tenant_guild.guild_id,
                    &canonical_name,
                    &alias,
                ),
                tenant_discord_guild_id: tenant_guild.tenant_discord_guild_id.clone(),
                tenant_id: tenant_guild.tenant_id.clone(),
                guild_id: tenant_guild.guild_id.clone(),
                canonical_name: canonical_name.clone(),
                alias,
                discord_user_id: Some(speaker.speaker_id.clone()),
                source_type: PersonAliasSourceType::VcParticipant,
                source_meeting_id: Some(meeting_id.to_owned()),
                source_feedback_id: None,
                confidence: Some(vc_participant_alias_confidence()),
                active: true,
                review_status: PersonAliasReviewStatus::Unreviewed,
                actor_user_id: "system:vc_participant".to_owned(),
            });
        }
    }
    candidates
}

fn normalize_person_alias_candidate_text(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 200
        || trimmed.chars().any(char::is_control)
        || trimmed.parse::<u64>().is_ok()
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn vc_participant_alias_candidate_id(
    tenant_id: &str,
    guild_id: &str,
    canonical_name: &str,
    alias: &str,
) -> String {
    let mut hasher = Sha256::new();
    for part in [
        "vc_participant",
        tenant_id,
        guild_id,
        &canonical_name.to_lowercase(),
        &alias.to_lowercase(),
    ] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let suffix = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("vc-participant-{suffix}")
}

fn vc_participant_alias_confidence() -> ConfidencePermille {
    ConfidencePermille::new(650).expect("static VC participant confidence is valid")
}

fn load_meeting_speakers<E: SqlExecutor>(
    store: &mut SqlMeetingStore<E>,
    meeting_id: &str,
) -> Result<Vec<SpeakerProfile>, StoreError> {
    let rows = store
        .executor
        .query_rows(LOAD_MEETING_SPEAKERS_SQL, &[meeting_id.to_owned()])
        .map_err(StoreError::Backend)?;
    let mut speakers = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() < 4 {
            return Err(StoreError::Backend(format!(
                "invalid meeting speaker row length: {}",
                row.len()
            )));
        }
        let Some(speaker_id) = row.first().and_then(|value| value.clone()) else {
            continue;
        };
        speakers.push(SpeakerProfile {
            speaker_id,
            username: row.get(1).and_then(|value| value.clone()),
            nickname: row.get(2).and_then(|value| value.clone()),
            display_name: row.get(3).and_then(|value| value.clone()),
        });
    }
    Ok(speakers)
}

pub(crate) fn load_effective_summary_template<E: SqlExecutor>(
    store: &mut SqlMeetingStore<E>,
    guild_id: &str,
    effective_settings: Option<&EffectiveMeetingSettings>,
) -> Result<Option<SummaryTemplate>, StoreError> {
    if let Some(template_id) = effective_settings
        .and_then(|settings| settings.summary_template_id.as_deref())
        .filter(|template_id| !template_id.trim().is_empty())
    {
        return store.get_summary_template(guild_id, template_id);
    }
    store.get_active_summary_template(guild_id)
}

fn advance_to_transcribing<S: MeetingStore>(
    store: &mut S,
    meeting_id: &str,
) -> Result<(), WorkerError> {
    for expected in [
        MeetingStatus::Stopping,
        MeetingStatus::Transcribing,
        MeetingStatus::Summarizing,
    ] {
        match store.set_meeting_status(meeting_id, MeetingStatus::Transcribing, Some(expected)) {
            Ok(()) => return Ok(()),
            Err(StoreError::CasConflict { .. }) => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Err(WorkerError::Store(format!(
        "could not advance meeting {meeting_id} to transcribing"
    )))
}

fn revert_to_stopping_for_retry<S: MeetingStore>(
    store: &mut S,
    meeting_id: &str,
    from: MeetingStatus,
) {
    if let Err(err) = store.set_meeting_status(meeting_id, MeetingStatus::Stopping, Some(from)) {
        warn!(
            meeting_id = %meeting_id,
            from = ?from,
            error = %err,
            "failed to revert meeting to stopping after pipeline error"
        );
    }
}

pub(crate) fn mark_summary_meeting_failed_from_summary_state<S: MeetingStore>(
    store: &mut S,
    meeting_id: &str,
    error_message: String,
) -> Result<bool, StoreError> {
    for expected in [
        MeetingStatus::Stopping,
        MeetingStatus::Transcribing,
        MeetingStatus::Summarizing,
    ] {
        match store.set_meeting_status(meeting_id, MeetingStatus::Failed, Some(expected)) {
            Ok(()) => {
                if let Err(err) = store.set_error_message(meeting_id, Some(error_message)) {
                    warn!(
                        meeting_id = %meeting_id,
                        error = %err,
                        "mark_summary_meeting_failed_from_summary_state set_meeting_status succeeded but set_error_message failed"
                    );
                    return Err(err);
                }
                return Ok(true);
            }
            Err(StoreError::CasConflict { .. }) => continue,
            Err(err) => return Err(err),
        }
    }
    warn!(
        meeting_id = %meeting_id,
        "summary job exhausted retries but meeting is no longer in a summary-owned status"
    );
    Ok(false)
}

pub fn process_meeting_summary<S, W, C>(
    store: &mut S,
    whisper: &W,
    summary_engine: &C,
    input: &ProcessMeetingInput,
) -> Result<ProcessMeetingOutput, WorkerError>
where
    S: MeetingStore + AiMemoryExtractionStore,
    W: AsrPort,
    C: SummaryEngine,
{
    process_meeting_summary_with_ownership_check(store, whisper, summary_engine, input, || Ok(()))
}

pub(crate) fn durable_s3_audio_source(
    objects: &RecordingObjectStore,
    path: &std::path::Path,
    speaker_id: Option<String>,
    offset_ms: Option<u64>,
    receipt: Option<UploadReceipt>,
    immutable_object: bool,
    require_durable: bool,
) -> Result<Option<S3AudioObjectReference>, WorkerError> {
    let Some(key) = objects.object_key(path) else {
        return Ok(None);
    };
    let durable = if path.is_file() {
        match receipt {
            Some(receipt) => upload_receipt_is_durable(receipt),
            None if immutable_object
                && objects.object_exists(path).map_err(|err| {
                    WorkerError::Summary(format!("failed to verify ASR audio object: {err}"))
                })? =>
            {
                true
            }
            None => {
                let receipt = match objects.upload_file_with_receipt(path, "audio/wav") {
                    Ok(Some(receipt)) => receipt,
                    // Local audio remains a valid input when S3 is unavailable or its
                    // upload queue cannot accept another artifact.
                    Ok(None) | Err(_) => return Ok(None),
                };
                upload_receipt_is_durable(receipt)
            }
        }
    } else {
        objects.object_exists(path).map_err(|err| {
            WorkerError::Summary(format!("failed to verify existing ASR audio object: {err}"))
        })?
    };
    if !durable {
        if !require_durable {
            return Ok(None);
        }
        return Err(WorkerError::Summary(format!(
            "ASR audio object is not durable for {}",
            path.display()
        )));
    }
    S3AudioObjectReference::new(key, speaker_id, offset_ms)
        .map(Some)
        .map_err(|err| WorkerError::Summary(err.to_string()))
}

fn upload_receipt_is_durable(receipt: UploadReceipt) -> bool {
    matches!(
        receipt.wait_timeout(UPLOAD_RECEIPT_WAIT_TIMEOUT),
        Some(UploadReceiptStatus::Durable)
    )
}

fn process_meeting_summary_with_ownership_check<S, W, C, F>(
    store: &mut S,
    whisper: &W,
    summary_engine: &C,
    input: &ProcessMeetingInput,
    ensure_owned: F,
) -> Result<ProcessMeetingOutput, WorkerError>
where
    S: MeetingStore + AiMemoryExtractionStore,
    W: AsrPort,
    C: SummaryEngine,
    F: FnMut() -> Result<(), WorkerError>,
{
    process_meeting_summary_with_s3_sources(
        store,
        whisper,
        summary_engine,
        input,
        &HashMap::new(),
        ensure_owned,
    )
}

fn process_meeting_summary_with_s3_sources<S, W, C, F>(
    store: &mut S,
    whisper: &W,
    summary_engine: &C,
    input: &ProcessMeetingInput,
    s3_sources: &HashMap<std::path::PathBuf, S3AudioObjectReference>,
    mut ensure_owned: F,
) -> Result<ProcessMeetingOutput, WorkerError>
where
    S: MeetingStore + AiMemoryExtractionStore,
    W: AsrPort,
    C: SummaryEngine,
    F: FnMut() -> Result<(), WorkerError>,
{
    info!(meeting_id = %input.meeting_id, "summary pipeline started");

    let request = SummaryRequest {
        meeting_id: input.meeting_id.clone(),
        guild_id: input.guild_id.clone(),
        report_channel_id: input.report_channel_id.clone(),
        voice_channel_id: input.voice_channel_id.clone(),
        voice_channel_name: input.voice_channel_name.clone(),
        title: input.title.clone(),
        started_at: input.started_at,
        stopped_at: input.stopped_at,
        duration_seconds: input.duration_seconds,
        audio_path: input.audio_path.clone(),
        speaker_audio: input.speaker_audio.clone(),
        language: input.language.clone(),
        workspace: input.workspace.clone(),
    };

    ensure_owned()?;
    advance_to_transcribing(store, &input.meeting_id)?;
    let transcription_result = run_transcription_with_s3_sources(whisper, &request, s3_sources);
    ensure_owned()?;
    let transcription = match transcription_result {
        Ok(value) => value,
        Err(err) => {
            error!(meeting_id = %input.meeting_id, error = %err, "transcription failed");
            revert_to_stopping_for_retry(store, &input.meeting_id, MeetingStatus::Transcribing);
            return Err(WorkerError::from(err));
        }
    };
    match asr_seconds_from_audio_path(&input.audio_path) {
        Ok(asr_seconds) => {
            // The runtime scaffold and batch worker are deployment alternatives today.
            // Keep the same ASR event id so retries remain idempotent if topology changes.
            record_usage_event_observe_only(
                store,
                NewUsageEvent {
                    id: format!("usage:asr_seconds:{}", input.meeting_id),
                    tenant_id: None,
                    guild_id: input.guild_id.clone(),
                    meeting_id: Some(input.meeting_id.clone()),
                    job_id: input.job_id.clone(),
                    resource_type: Some("meeting".to_owned()),
                    resource_id: Some(input.meeting_id.clone()),
                    metric: UsageMetric::AsrSeconds,
                    quantity: asr_seconds,
                    detail_json: UsageDetailJson::new(serde_json::json!({
                        "source": "audio_duration",
                        "whisper_segment_count": transcription.segments.len(),
                        "surface": "process_meeting_summary_done"
                    }))
                    .expect("usage detail must be a JSON object"),
                    observed_at: Utc::now(),
                },
            );
        }
        Err(err) => warn!(
            meeting_id = %input.meeting_id,
            audio_path = %input.audio_path,
            error = %err,
            "skipping ASR usage event because audio duration is unavailable"
        ),
    }

    ensure_owned()?;
    persist_pre_correction_transcript_debug_artifact(
        &request.workspace,
        &transcription.transcript_for_summary,
    );
    ensure_owned()?;
    store.set_meeting_status(
        &input.meeting_id,
        MeetingStatus::Summarizing,
        Some(MeetingStatus::Transcribing),
    )?;
    ensure_owned()?;
    let context_manifest_result = materialize_or_load_summary_context(
        &request,
        &input.summary_context,
        Some(&transcription.transcript_for_summary),
    );
    ensure_owned()?;
    let context_manifest = match context_manifest_result {
        Ok(value) => value,
        Err(err) => {
            error!(meeting_id = %input.meeting_id, error = %err, "summary context materialization failed");
            revert_to_stopping_for_retry(store, &input.meeting_id, MeetingStatus::Summarizing);
            return Err(WorkerError::from(err));
        }
    };

    // Apply LLM-based error correction to the transcript before summarization.
    let transcription = if !summary_engine.supports_transcript_correction() {
        info!(
            meeting_id = %input.meeting_id,
            "skipping LLM transcript correction (not supported by summary harness)"
        );
        transcription
    } else {
        // Reuse the persisted prompt (when one was written) instead of rebuilding
        // it inside `correct_transcript`. Falls back to a fresh build only for the
        // (rare) case where the artifact was skipped — e.g., transcript fully
        // empty — but `correct_transcript_with_prompt` still short-circuits there.
        ensure_owned()?;
        let correction_prompt = persist_correction_prompt_debug_artifact(
            &request.workspace,
            &transcription.transcript_for_summary,
            request.language.as_deref(),
            Some(&context_manifest),
        )
        .unwrap_or_else(|| {
            build_correction_prompt_with_context(
                &transcription.transcript_for_summary,
                request.language.as_deref(),
                Some(&context_manifest),
            )
        });

        let correction_result = match append_correction_context_from_workspace(
            &correction_prompt,
            &request.workspace,
        ) {
            Ok(correction_prompt) => {
                persist_enriched_correction_prompt_debug_artifact(
                    &request.workspace,
                    &correction_prompt,
                );
                let protected_bodies = summary_context_leak_bodies_for_workspace(
                    &request.workspace,
                    &input.summary_context,
                );
                correct_transcript_with_discord_context(
                    summary_engine,
                    &transcription.transcript_for_summary,
                    &correction_prompt,
                    None,
                    Some(&request.report_channel_id),
                    &protected_bodies,
                )
            }
            Err(err) => Err(err),
        };
        match correction_result {
            Ok(corrected) => TranscriptionOutput {
                transcript_for_summary: corrected,
                ..transcription
            },
            Err(err) => {
                warn!(meeting_id = %input.meeting_id, error = %err, "transcript correction failed, using original");
                transcription
            }
        }
    };

    ensure_owned()?;
    let manifest_result = write_transcript_files(&request, &transcription);
    ensure_owned()?;
    let manifest = match manifest_result {
        Ok(value) => value,
        Err(err) => {
            error!(meeting_id = %input.meeting_id, error = %err, "transcript materialization failed");
            revert_to_stopping_for_retry(store, &input.meeting_id, MeetingStatus::Summarizing);
            return Err(WorkerError::from(err));
        }
    };
    if let Err(err) = ensure_untrusted_agent_workspace_supported(summary_engine) {
        error!(meeting_id = %input.meeting_id, error = %err, "summary harness cannot safely process untrusted agent workspace");
        revert_to_stopping_for_retry(store, &input.meeting_id, MeetingStatus::Summarizing);
        return Err(WorkerError::from(err));
    }
    let prompt = build_summary_prompt_with_context(&request, &manifest, Some(&context_manifest));
    ensure_owned()?;
    persist_summary_prompt_debug_artifact(&request.workspace, &prompt);
    ensure_owned()?;
    let agent_workspace_result = materialize_new_summary_agent_workspace(&request);
    ensure_owned()?;
    let agent_workspace = match agent_workspace_result {
        Ok(value) => value,
        Err(err) => {
            error!(meeting_id = %input.meeting_id, error = %err, "summary agent workspace materialization failed");
            revert_to_stopping_for_retry(store, &input.meeting_id, MeetingStatus::Summarizing);
            return Err(WorkerError::from(err));
        }
    };
    let markdown_result = summary_engine.summarize(&prompt, Some(agent_workspace.root()));
    ensure_owned()?;
    let markdown = match markdown_result {
        Ok(value) => value,
        Err(err) => {
            error!(meeting_id = %input.meeting_id, error = %err, "summarization failed");
            revert_to_stopping_for_retry(store, &input.meeting_id, MeetingStatus::Summarizing);
            return Err(WorkerError::from(err));
        }
    };
    if let Some(leaked_kind) = crate::application::summary::summary_output_verbatim_leak_in_bodies(
        &markdown,
        // Compare the bodies materialized for this attempt's workspace (the
        // snapshot may predate edits made between retries).
        &crate::application::summary::summary_context_leak_bodies_for_workspace(
            &request.workspace,
            &input.summary_context,
        ),
    ) {
        let err = SummaryError::SummaryEngine(format!(
            "summary output quoted materialized {leaked_kind} verbatim"
        ));
        error!(meeting_id = %input.meeting_id, error = %err, "summary output verbatim context leak rejected");
        revert_to_stopping_for_retry(store, &input.meeting_id, MeetingStatus::Summarizing);
        return Err(WorkerError::from(err));
    }
    ensure_owned()?;
    if let Err(err) = persist_generated_summary_markdown(&request.workspace, &markdown) {
        error!(meeting_id = %input.meeting_id, error = %err, "generated summary persistence failed");
        revert_to_stopping_for_retry(store, &input.meeting_id, MeetingStatus::Summarizing);
        return Err(WorkerError::from(err));
    }
    if store.supports_ai_memory_extraction() {
        match extract_ai_memory_candidates(
            summary_engine,
            &request,
            &transcription.transcript_for_summary,
            &markdown,
            &context_manifest,
        ) {
            Ok(candidates) => {
                ensure_owned()?;
                match store.persist_ai_memory_extraction_candidates(
                    &input.meeting_id,
                    &input.guild_id,
                    &candidates,
                ) {
                    Ok(saved) => info!(
                        meeting_id = %input.meeting_id,
                        proposed = candidates.len(),
                        saved,
                        "AI memory extraction completed"
                    ),
                    Err(err) => warn!(
                        meeting_id = %input.meeting_id,
                        error = %err,
                        "failed to persist AI memory extraction candidates; keeping summary completion successful"
                    ),
                }
            }
            Err(err) => warn!(
                meeting_id = %input.meeting_id,
                error = %err,
                "AI memory extraction failed; keeping summary completion successful"
            ),
        }
    }
    ensure_owned()?;

    let title = derive_meeting_title(
        input.title.as_deref(),
        &markdown,
        input.voice_channel_name.as_deref(),
        &input.voice_channel_id,
        &input.meeting_id,
        context_manifest.summary_template_path.is_none(),
    );
    ensure_owned()?;
    store.set_meeting_title(&input.meeting_id, title.clone())?;
    ensure_owned()?;
    persist_meeting_title_debug_artifact(&request.workspace, &title);
    ensure_owned()?;

    let post_markdown = markdown_with_title_for_post(
        &title,
        &markdown,
        context_manifest.summary_template_path.is_some(),
    );
    let chunks = split_discord_message(&post_markdown, DISCORD_MESSAGE_LIMIT);
    info!(
        meeting_id = %input.meeting_id,
        title = %title,
        chunks = chunks.len(),
        "summary pipeline completed"
    );

    Ok(ProcessMeetingOutput {
        meeting_id: input.meeting_id.clone(),
        title,
        markdown,
        chunks,
    })
}

pub(crate) fn derive_meeting_title(
    existing_title: Option<&str>,
    markdown: &str,
    voice_channel_name: Option<&str>,
    voice_channel_id: &str,
    meeting_id: &str,
    allow_generated_heading: bool,
) -> String {
    allow_generated_heading
        .then(|| extract_title_from_summary_markdown(markdown))
        .flatten()
        .or_else(|| sanitize_meeting_title(existing_title))
        .unwrap_or_else(|| fallback_meeting_title(voice_channel_name, voice_channel_id, meeting_id))
}

fn sanitize_meeting_title(value: Option<&str>) -> Option<String> {
    let normalized = value?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(['*', '_', '`', '"', '\''])
        .trim()
        .to_owned();
    if normalized.is_empty()
        || normalized.chars().any(char::is_control)
        || normalized.chars().count() > MEETING_TITLE_MAX_CHARS
    {
        return None;
    }
    Some(normalized)
}

fn extract_title_from_summary_markdown(markdown: &str) -> Option<String> {
    let title = normalized_leading_h1(markdown)?;
    (!matches_builtin_summary_heading(&title)).then_some(title)
}

fn normalized_leading_h1(markdown: &str) -> Option<String> {
    sanitize_meeting_title(leading_h1_content(markdown))
}

fn leading_h1_content(markdown: &str) -> Option<&str> {
    let line = markdown.lines().find(|line| !line.trim().is_empty())?;
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return None;
    }
    let after_marker = line[indentation..].strip_prefix('#')?;
    let heading = after_marker
        .strip_prefix(' ')
        .or_else(|| after_marker.strip_prefix('\t'))?;
    let heading = strip_atx_closing_sequence(heading).trim();
    (!heading.is_empty()).then_some(heading)
}

fn strip_atx_closing_sequence(heading: &str) -> &str {
    let trimmed = heading.trim_end();
    if !trimmed.is_empty() && trimmed.bytes().all(|byte| byte == b'#') {
        return "";
    }
    let content_end = trimmed.trim_end_matches('#').len();
    if content_end == trimmed.len() {
        return trimmed;
    }
    let content = &trimmed[..content_end];
    if content.ends_with(' ') || content.ends_with('\t') {
        content.trim_end()
    } else {
        trimmed
    }
}

fn matches_builtin_summary_heading(title: &str) -> bool {
    matches!(
        title.to_ascii_lowercase().as_str(),
        "summary" | "decisions" | "todo" | "open questions"
    ) || matches!(title, "概要" | "決定事項" | "TODO" | "未解決事項" | "課題")
}

fn fallback_meeting_title(
    voice_channel_name: Option<&str>,
    voice_channel_id: &str,
    meeting_id: &str,
) -> String {
    let channel = voice_channel_name
        .and_then(|name| sanitize_meeting_title(Some(name)))
        .unwrap_or_else(|| format!("VC {}", voice_channel_id));
    sanitize_meeting_title(Some(&format!("{} meeting", channel)))
        .unwrap_or_else(|| format!("Meeting {}", meeting_id))
}

pub(crate) fn markdown_with_title_for_post(
    title: &str,
    markdown: &str,
    preserve_template_heading: bool,
) -> String {
    if preserve_template_heading && leading_h1_content(markdown).is_some() {
        return markdown.to_owned();
    }
    let normalized_title = sanitize_meeting_title(Some(title));
    if normalized_title
        .as_deref()
        .is_some_and(|expected| normalized_leading_h1(markdown).as_deref() == Some(expected))
    {
        return markdown.to_owned();
    }
    format!("# {title}\n\n{}", trim_leading_blank_lines(markdown))
}

fn trim_leading_blank_lines(markdown: &str) -> &str {
    let mut offset = 0;
    for line in markdown.split_inclusive('\n') {
        let content = line.trim_end_matches(['\n', '\r']);
        if !content.trim().is_empty() {
            return &markdown[offset..];
        }
        offset += line.len();
    }
    &markdown[offset..]
}

pub(crate) fn persist_generated_summary_markdown(
    workspace: &MeetingWorkspacePaths,
    markdown: &str,
) -> Result<(), SummaryError> {
    let summary_dir = workspace.summary_dir();
    fs::create_dir_all(&summary_dir).map_err(|err| {
        SummaryError::SummaryEngine(format!(
            "failed to prepare generated summary directory {}: {err}",
            summary_dir.display()
        ))
    })?;
    let summary_path = summary_dir.join(AGENT_SUMMARY_OUTPUT_FILENAME);
    fs::write(&summary_path, markdown).map_err(|err| {
        SummaryError::SummaryEngine(format!(
            "failed to persist generated summary {}: {err}",
            summary_path.display()
        ))
    })?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessJobResult {
    pub job_id: String,
    pub job: Job,
    pub output: ProcessMeetingOutput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryUrlNotification {
    NotConfigured,
    Posted,
    FailedBestEffort,
    NotAttempted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryStatusNotification {
    Updated,
    FailedBestEffort,
    NotAttempted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SummaryNotificationReceipt {
    posted_chunk_count: NonZeroUsize,
    pub url_notification: SummaryUrlNotification,
    pub status_notification: SummaryStatusNotification,
}

impl SummaryNotificationReceipt {
    pub fn new(
        posted_chunk_count: usize,
        url_notification: SummaryUrlNotification,
        status_notification: SummaryStatusNotification,
    ) -> Result<Self, WorkerError> {
        let posted_chunk_count = NonZeroUsize::new(posted_chunk_count).ok_or_else(|| {
            WorkerError::Completion(
                "summary completion requires at least one successful Discord post chunk".to_owned(),
            )
        })?;
        if url_notification == SummaryUrlNotification::NotAttempted {
            return Err(WorkerError::Completion(
                "summary completion requires an explicit meeting URL notification outcome"
                    .to_owned(),
            ));
        }
        if status_notification == SummaryStatusNotification::NotAttempted {
            return Err(WorkerError::Completion(
                "summary completion requires an explicit status message update outcome".to_owned(),
            ));
        }
        Ok(Self {
            posted_chunk_count,
            url_notification,
            status_notification,
        })
    }

    pub fn posted_chunk_count(self) -> usize {
        self.posted_chunk_count.get()
    }
}

#[derive(Debug, Clone)]
pub struct SummaryJobOptions {
    pub max_retries: u32,
    pub audio_base_dir: String,
    pub language: Option<String>,
    pub resample_to_16k: bool,
    /// Present iff `CHUNK_STORAGE_BACKEND=s3`: playback artifacts produced
    /// here (mixdown, per-speaker wavs) are uploaded so the web layer can
    /// serve them via presigned URLs.
    pub recording_objects: Option<RecordingObjectStore>,
}

pub fn process_next_summary_job<S, Q, W, C>(
    store: &mut S,
    queue: &mut Q,
    whisper: &W,
    summary_engine: &C,
    options: &SummaryJobOptions,
) -> Result<Option<ProcessJobResult>, WorkerError>
where
    S: MeetingStore + SummaryContextStore + AiMemoryExtractionStore,
    Q: JobQueue,
    W: AsrPort,
    C: SummaryEngine,
{
    let Some(job) = queue.claim_next(JobType::Summarize)? else {
        return Ok(None);
    };
    process_claimed_summary_job(store, queue, job, whisper, summary_engine, options)
}

/// Process a summary job the caller has already claimed. Separating the claim
/// from the work lets the caller arm a lease heartbeat before the
/// (potentially long) transcription and summary generation starts — a single
/// command can run longer than the lease and would otherwise be reclaimed by
/// another worker mid-generation.
pub fn process_claimed_summary_job<S, Q, W, C>(
    store: &mut S,
    queue: &mut Q,
    job: Job,
    whisper: &W,
    summary_engine: &C,
    options: &SummaryJobOptions,
) -> Result<Option<ProcessJobResult>, WorkerError>
where
    S: MeetingStore + SummaryContextStore + AiMemoryExtractionStore,
    Q: JobQueue,
    W: AsrPort,
    C: SummaryEngine,
{
    info!(job_id = %job.id, meeting_id = %job.meeting_id, "claimed summary job");

    let result = (|| {
        let meeting = store
            .get_meeting(&job.meeting_id)
            .map_err(WorkerError::from)?
            .ok_or_else(|| {
                WorkerError::Store(format!("meeting not found for summary: {}", job.meeting_id))
            })?;
        let effective_settings = store
            .get_effective_meeting_settings(&job.meeting_id)
            .map_err(WorkerError::from)?;
        let summary_enabled = effective_settings
            .as_ref()
            .is_none_or(|settings| settings.summary_enabled);
        if meeting.status == MeetingStatus::Posted {
            queue.heartbeat(&job)?;
            queue.mark_done(&job)?;
            if summary_enabled {
                record_summary_completion_usage_observe_only(store, &job.meeting_id, &job.id, 0);
            }
            info!(
                job_id = %job.id,
                meeting_id = %job.meeting_id,
                "summary job marked done because meeting is already posted"
            );
            return Ok(None);
        }
        if !summary_enabled {
            match meeting.status {
                MeetingStatus::Stopping => {
                    queue.heartbeat(&job)?;
                    store.set_meeting_status(
                        &job.meeting_id,
                        MeetingStatus::Posted,
                        Some(MeetingStatus::Stopping),
                    )?;
                }
                status => {
                    return Err(WorkerError::Store(format!(
                        "cannot suppress disabled summary job for meeting {} in status {}",
                        job.meeting_id,
                        status.as_str()
                    )));
                }
            }
            queue.heartbeat(&job)?;
            queue.mark_done(&job)?;
            info!(
                job_id = %job.id,
                meeting_id = %job.meeting_id,
                "summary job marked done without processing because meeting snapshot disabled summaries"
            );
            return Ok(None);
        }
        let layout = MeetingWorkspaceLayout::new(&options.audio_base_dir);
        let workspace = layout.for_meeting(
            &meeting.guild_id,
            &meeting.voice_channel_id,
            &job.meeting_id,
        );
        workspace.ensure_base_dirs().map_err(|err| {
            WorkerError::from(SummaryError::SummaryEngine(format!(
                "failed to prepare workspace: {err}"
            )))
        })?;
        let legacy_dir = layout.legacy_meeting_dir(&job.meeting_id);
        let primary_dir = workspace.audio_dir();
        let primary_has_nonempty =
            has_nonempty_audio_chunk(&primary_dir).map_err(WorkerError::Summary)?;
        let resample_to_16k = effective_settings
            .as_ref()
            .map(|settings| settings.whisper_resample_to_16k)
            .unwrap_or(options.resample_to_16k);
        let meeting_dir = if primary_has_nonempty {
            primary_dir.clone()
        } else {
            let legacy_has_nonempty =
                has_nonempty_audio_chunk(&legacy_dir).map_err(WorkerError::Summary)?;
            if legacy_has_nonempty {
                let expected_mixdown_path = legacy_dir.join("mixdown.wav");
                warn!(
                    meeting_id = %job.meeting_id,
                    path = %expected_mixdown_path.display(),
                    "workspace audio dir missing non-empty chunks; falling back to legacy mixdown path"
                );
                legacy_dir.clone()
            } else {
                return Err(WorkerError::Summary(format!(
                    "no non-empty audio chunks found for meeting {} in {} or {}",
                    job.meeting_id,
                    primary_dir.display(),
                    legacy_dir.display()
                )));
            }
        };

        let mixdown_path = merge_user_chunks_to_mixdown(&meeting_dir, resample_to_16k)
            .map_err(WorkerError::Summary)?;
        let speaker_audio = build_speaker_audio_inputs(&meeting_dir, resample_to_16k)
            .map_err(WorkerError::Summary)?;
        let mut pending_s3_sources = HashMap::new();
        if let Some(objects) = &options.recording_objects {
            // Playback artifacts must exist in the object store for the web
            // presigned-URL path. Uploads warn rather than fail the job: the
            // local staging copies still serve playback until retention.
            // Paths outside the storage dir (the legacy fallback) cannot be
            // keyed and are reported by upload_file's error.
            let artifact_paths = std::iter::once(std::path::Path::new(&mixdown_path)).chain(
                speaker_audio
                    .iter()
                    .map(|input| std::path::Path::new(&input.audio_path)),
            );
            let mut upload_receipts = HashMap::new();
            for path in artifact_paths {
                match objects.upload_file_with_receipt(path, "audio/wav") {
                    Ok(Some(receipt)) => {
                        upload_receipts.insert(path.to_path_buf(), receipt);
                    }
                    Ok(None) => warn!(
                        meeting_id = %job.meeting_id,
                        path = %path.display(),
                        "playback artifact missing locally; skipped object upload"
                    ),
                    Err(err) => warn!(
                        meeting_id = %job.meeting_id,
                        path = %path.display(),
                        error = %err,
                        "failed to upload playback artifact to object store"
                    ),
                }
            }
            // Reuse these same generations for ASR instead of enqueueing a
            // second PUT for audio that was already selected for playback.
            if speaker_audio.is_empty()
                && let Some(source) = durable_s3_audio_source(
                    objects,
                    std::path::Path::new(&mixdown_path),
                    None,
                    None,
                    upload_receipts.remove(std::path::Path::new(&mixdown_path)),
                    false,
                    false,
                )?
            {
                pending_s3_sources.insert(std::path::PathBuf::from(&mixdown_path), source);
            }
            for speaker in &speaker_audio {
                if let Some(source) = durable_s3_audio_source(
                    objects,
                    std::path::Path::new(&speaker.audio_path),
                    Some(speaker.speaker_id.clone()),
                    Some(speaker.offset_ms),
                    upload_receipts.remove(std::path::Path::new(&speaker.audio_path)),
                    false,
                    false,
                )? {
                    pending_s3_sources
                        .insert(std::path::PathBuf::from(&speaker.audio_path), source);
                }
            }
        }
        let input = ProcessMeetingInput {
            meeting_id: job.meeting_id.clone(),
            job_id: Some(job.id.clone()),
            guild_id: meeting.guild_id.clone(),
            report_channel_id: meeting.report_channel_id.clone(),
            voice_channel_id: meeting.voice_channel_id.clone(),
            voice_channel_name: meeting.voice_channel_name.clone(),
            title: meeting.title.clone(),
            started_at: meeting.started_at,
            stopped_at: meeting.stopped_at,
            duration_seconds: meeting.duration_seconds,
            audio_path: mixdown_path,
            speaker_audio,
            language: effective_settings
                .as_ref()
                .and_then(|settings| settings.whisper_language.clone())
                .or_else(|| options.language.clone()),
            workspace,
            summary_context: store
                .load_summary_context(
                    &job.meeting_id,
                    &meeting.guild_id,
                    effective_settings.as_ref(),
                )
                .map_err(WorkerError::from)?,
        };
        process_meeting_summary_with_s3_sources(
            store,
            whisper,
            summary_engine,
            &input,
            &pending_s3_sources,
            || queue.heartbeat(&job).map_err(WorkerError::from),
        )
        .map(Some)
    })();
    match result {
        Ok(Some(output)) => {
            queue.heartbeat(&job)?;
            info!(
                job_id = %job.id,
                meeting_id = %job.meeting_id,
                "summary job generated; awaiting notification before completion"
            );
            Ok(Some(ProcessJobResult {
                job_id: job.id.clone(),
                job,
                output,
            }))
        }
        Ok(None) => Ok(None),
        Err(err) => {
            queue.heartbeat(&job)?;
            let status = queue.retry(&job, err.to_string(), options.max_retries)?;
            if status == JobStatus::Failed {
                mark_summary_meeting_failed_from_summary_state(
                    store,
                    &job.meeting_id,
                    err.to_string(),
                )
                .map_err(WorkerError::from)?;
                warn!(
                    job_id = %job.id,
                    meeting_id = %job.meeting_id,
                    "summary job exhausted retries"
                );
            } else {
                info!(
                    job_id = %job.id,
                    meeting_id = %job.meeting_id,
                    "summary job queued for retry"
                );
            }
            Err(err)
        }
    }
}

/// Finalize a generated summary job after user-facing notification has been
/// attempted according to the current runtime contract.
///
/// This helper only owns the meeting/job completion transition. It does not
/// record `SummaryRuns` usage; callers should record usage after `Ok(true)`
/// with their surface-specific recorder or
/// [`record_summary_completion_usage_observe_only`].
pub fn complete_summary_job_after_notification<S, Q>(
    store: &mut S,
    queue: &mut Q,
    job: &Job,
    receipt: SummaryNotificationReceipt,
) -> Result<bool, WorkerError>
where
    S: MeetingStore,
    Q: JobQueue,
{
    let posted_chunk_count = receipt.posted_chunk_count();
    queue.heartbeat(job)?;
    // Set meeting status first: if this fails the job stays Running and can be
    // retried. The reverse order (mark_done first) would leave the meeting
    // stuck in Summarizing with no way to recover.
    store.set_meeting_status(
        &job.meeting_id,
        MeetingStatus::Posted,
        Some(MeetingStatus::Summarizing),
    )?;
    store.set_error_message(&job.meeting_id, None)?;
    match queue.mark_done(job) {
        Ok(()) => {
            info!(
                job_id = %job.id,
                posted_chunk_count,
                "summary job marked done after notification"
            );
            Ok(true)
        }
        Err(err) => {
            error!(
                job_id = %job.id,
                meeting_id = %job.meeting_id,
                error = %err,
                "failed to mark summary job as done after notification"
            );
            Ok(false)
        }
    }
}

/// Compute the audio duration in whole seconds from a WAV file header.
/// Only the canonical 44-byte PCM layout is supported (RIFF/WAVE, `fmt `
/// chunk size == 16, `data` chunk starting at byte 36). Files with extended
/// format chunks or interleaved metadata chunks return `Err` so the caller
/// can warn and skip the observe-only ASR usage event without failing.
pub(crate) fn asr_seconds_from_audio_path(audio_path: &str) -> Result<i64, String> {
    asr_seconds_from_audio_paths(std::iter::once(audio_path))
}

pub(crate) fn asr_seconds_from_audio_paths<'a>(
    audio_paths: impl IntoIterator<Item = &'a str>,
) -> Result<i64, String> {
    let duration_ms = audio_paths.into_iter().try_fold(0_u64, |total, path| {
        total
            .checked_add(asr_audio_duration_ms_from_audio_path(path)?)
            .ok_or_else(|| "ASR audio duration total overflow".to_owned())
    })?;
    Ok(duration_ms.div_ceil(1000).min(i64::MAX as u64) as i64)
}

fn asr_audio_duration_ms_from_audio_path(audio_path: &str) -> Result<u64, String> {
    if crate::audio::meeting_audio::is_opus_chunk_path(std::path::Path::new(audio_path)) {
        let data = std::fs::read(audio_path)
            .map_err(|err| format!("failed to read ASR audio file: {err}"))?;
        let samples = crate::audio::opus_chunk::probe_opus_chunk_samples(&data)?;
        return Ok(
            samples.saturating_mul(1_000) / u64::from(crate::audio::opus_chunk::OPUS_SAMPLE_RATE)
        );
    }
    let mut file =
        File::open(audio_path).map_err(|err| format!("failed to open ASR audio file: {err}"))?;
    let mut header = [0_u8; 44];
    file.read_exact(&mut header)
        .map_err(|err| format!("failed to read ASR audio header: {err}"))?;
    wav_header_duration_ms(&header)
}

fn wav_header_duration_ms(header: &[u8; 44]) -> Result<u64, String> {
    let fmt_chunk_size = u32::from_le_bytes([header[16], header[17], header[18], header[19]]);
    let audio_format = u16::from_le_bytes([header[20], header[21]]);
    // Only the canonical 44-byte PCM layout is supported here. Files with
    // metadata chunks between `fmt ` and `data` return Err so the caller can
    // warn and skip the observe-only ASR usage event.
    if &header[0..4] != b"RIFF"
        || &header[8..12] != b"WAVE"
        || &header[12..16] != b"fmt "
        || fmt_chunk_size != 16
        || audio_format != 1
        || &header[36..40] != b"data"
    {
        return Err(format!(
            "ASR audio file is not a supported PCM WAV: audio_format={audio_format}, fmt_chunk_size={fmt_chunk_size}"
        ));
    }
    let byte_rate = u32::from_le_bytes([header[28], header[29], header[30], header[31]]) as u128;
    if byte_rate == 0 {
        return Err("ASR audio file is not a supported PCM WAV: byte_rate=0".to_owned());
    }
    let data_size = u32::from_le_bytes([header[40], header[41], header[42], header[43]]);
    // Conforming RF64 streaming files should fail the canonical-header checks
    // above, but keep this defensive guard for malformed sentinel-like inputs.
    if data_size == 0 || data_size == u32::MAX {
        return Err(format!(
            "ASR audio file is not a supported PCM WAV: data_size={data_size}"
        ));
    }
    let data_size = data_size as u128;
    Ok(data_size.saturating_mul(1_000).div_ceil(byte_rate) as u64)
}

fn record_usage_event_observe_only<S: UsageEventStore>(store: &mut S, event: NewUsageEvent) {
    if let Err(err) = store.append_usage_event(&event) {
        warn!(
            usage_event_id = %event.id,
            metric = %event.metric.as_str(),
            error = %err,
            "failed to append usage event; continuing in observe-only mode"
        );
    }
}

pub fn record_summary_completion_usage_observe_only<S: MeetingStore>(
    store: &mut S,
    meeting_id: &str,
    job_id: &str,
    chunk_count: usize,
) {
    let meeting = match store.get_meeting(meeting_id) {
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
    record_usage_event_observe_only(
        store,
        NewUsageEvent {
            id: format!("usage:summary_runs:{meeting_id}"),
            tenant_id: None,
            guild_id: meeting.guild_id.clone(),
            meeting_id: Some(meeting_id.to_owned()),
            job_id: Some(job_id.to_owned()),
            resource_type: Some("meeting".to_owned()),
            resource_id: Some(meeting_id.to_owned()),
            metric: UsageMetric::SummaryRuns,
            quantity: 1,
            detail_json: UsageDetailJson::new(serde_json::json!({
                "chunk_count": chunk_count,
                "surface": "process_next_summary_job_done"
            }))
            .expect("usage detail must be a JSON object"),
            observed_at: Utc::now(),
        },
    );
    // Unlike the scaffold path, the batch worker observes synchronously.
    // The aggregate includes the summary_runs event just written above,
    // giving the desired post-completion usage snapshot.
    observe_worker_completion_entitlement(store, &meeting.guild_id);
}

pub(crate) fn observe_worker_completion_entitlement<S: UsageEventStore>(
    store: &mut S,
    guild_id: &str,
) {
    let aggregates = match store.aggregate_recent_usage(None, Some(guild_id), 30 * 24 * 60 * 60) {
        Ok(aggregates) => aggregates,
        Err(err) => {
            warn!(
                guild_id,
                error = %err,
                "usage entitlement observation failed after worker completion"
            );
            return;
        }
    };
    let snapshot = UsageSnapshot::from_aggregates(aggregates);
    let decision =
        EntitlementEvaluator::observe_only().evaluate(EntitlementAction::CompleteWorker, &snapshot);
    if decision
        .observations
        .iter()
        .any(|observation| observation.exceeded)
    {
        warn!(
            guild_id,
            observations = ?decision.observations,
            "usage entitlement would exceed policy; observe-only mode allows worker completion"
        );
    }
}

pub fn enqueue_summary_job<Q: JobQueue>(
    queue: &mut Q,
    job_id: &str,
    meeting_id: &str,
) -> Result<(), WorkerError> {
    match queue.enqueue(Job {
        id: job_id.to_owned(),
        meeting_id: meeting_id.to_owned(),
        job_type: JobType::Summarize,
        status: JobStatus::Queued,
        retry_count: 0,
        error_message: None,
        next_run_at: None,
        claim_token: None,
        leased_until: None,
    }) {
        Ok(()) => {}
        Err(QueueError::AlreadyExists { .. }) => return Err(WorkerError::AlreadyExists),
        Err(err) => return Err(WorkerError::Queue(err.to_string())),
    }
    info!(job_id = %job_id, meeting_id = %meeting_id, "summary job enqueued");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::summary::ClaudeSummaryClient;
    use crate::audio::build_wav_bytes_raw;
    use crate::infrastructure::asr::StubWhisperClient;
    use crate::infrastructure::storage::StoredMeeting;
    use std::path::PathBuf;

    #[test]
    fn derive_meeting_title_preserves_existing_title_for_custom_template_heading() {
        assert_eq!(
            derive_meeting_title(
                Some("Previously generated topic"),
                "# Executive Summary\n\n## Summary\nDiscussion details",
                Some("Roadmap VC"),
                "vc",
                "m1",
                false,
            ),
            "Previously generated topic"
        );
    }

    #[test]
    fn derive_meeting_title_does_not_extract_a_fenced_heading() {
        assert_eq!(
            derive_meeting_title(
                None,
                "```md\n# Not the meeting title\n```\n\n## Summary\nDiscussion details",
                Some("Roadmap VC"),
                "vc",
                "m1",
                true,
            ),
            "Roadmap VC meeting"
        );
    }

    #[test]
    fn derive_meeting_title_does_not_extract_an_indented_code_heading() {
        assert_eq!(
            derive_meeting_title(
                Some("Previously generated topic"),
                "    # Release planning\n\n## Summary\nDiscussion details",
                Some("Roadmap VC"),
                "vc",
                "m1",
                true,
            ),
            "Previously generated topic"
        );
    }

    #[test]
    fn derive_meeting_title_accepts_markdown_h1_with_up_to_three_leading_spaces() {
        for indentation in 1..=3 {
            let markdown = format!("{}# Valid topic\n\n## Summary", " ".repeat(indentation));
            assert_eq!(
                derive_meeting_title(None, &markdown, Some("Roadmap VC"), "vc", "m1", true),
                "Valid topic"
            );
        }
    }

    #[test]
    fn derive_meeting_title_accepts_tab_delimiter_after_atx_marker() {
        assert_eq!(
            derive_meeting_title(
                None,
                "#\tRelease planning\n\n## Summary",
                Some("Roadmap VC"),
                "vc",
                "m1",
                true,
            ),
            "Release planning"
        );
    }

    #[test]
    fn derive_meeting_title_preserves_hash_punctuation_and_strips_closing_sequence() {
        assert_eq!(
            derive_meeting_title(None, "# C#\n\n## Summary", None, "vc", "m1", true),
            "C#"
        );
        assert_eq!(
            derive_meeting_title(None, "# Topic ###\n\n## Summary", None, "vc", "m1", true),
            "Topic"
        );
        assert_eq!(
            derive_meeting_title(
                Some("Previously generated topic"),
                "# ###\n\n## Summary",
                None,
                "vc",
                "m1",
                true,
            ),
            "Previously generated topic"
        );
    }

    #[test]
    fn post_formatter_preserves_custom_template_heading() {
        let markdown = "# Executive Summary\n\n## Findings\nDetails";
        assert_eq!(
            markdown_with_title_for_post("Roadmap VC meeting", markdown, true),
            markdown
        );
        assert!(
            markdown_with_title_for_post("Roadmap VC meeting", markdown, false)
                .starts_with("# Roadmap VC meeting\n\n# Executive Summary")
        );

        let oversized_heading = format!("# {}\n\n## Findings", "x".repeat(81));
        assert_eq!(
            markdown_with_title_for_post("Roadmap VC meeting", &oversized_heading, true),
            oversized_heading
        );

        let indented_code = "    # Example\n\n## Findings";
        assert!(
            markdown_with_title_for_post("Roadmap VC meeting", indented_code, true)
                .starts_with("# Roadmap VC meeting\n\n    # Example")
        );
    }

    struct SummaryOnlyTestClient;

    impl ClaudeSummaryClient for SummaryOnlyTestClient {
        fn supports_transcript_correction(&self) -> bool {
            false
        }

        fn supports_untrusted_agent_workspace(&self) -> bool {
            true
        }

        fn summarize(
            &self,
            _prompt: &str,
            _workdir: Option<&std::path::Path>,
        ) -> Result<String, SummaryError> {
            Ok("## Summary\nshould not run".to_owned())
        }
    }

    struct TempWorkspaceGuard {
        base: PathBuf,
        workspace: MeetingWorkspacePaths,
    }

    impl Drop for TempWorkspaceGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn temp_workspace(meeting_id: &str) -> TempWorkspaceGuard {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time should be after epoch")
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "discord_transcript_worker_ownership_{meeting_id}_{nanos}"
        ));
        let layout = MeetingWorkspaceLayout::new(&base);
        let workspace = layout.for_meeting("g1", "vc", meeting_id);
        std::fs::create_dir_all(workspace.audio_dir()).expect("audio dir should be created");
        let wav = build_wav_bytes_raw(&vec![0; 2_000], 1_000, 1, 16).expect("wav should build");
        std::fs::write(workspace.mixdown_path(), wav).expect("mixdown should be written");
        TempWorkspaceGuard { base, workspace }
    }

    #[test]
    fn aggregate_asr_usage_rounds_only_after_summing_chunk_durations() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time should be after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("asr-duration-aggregate-{nanos}"));
        std::fs::create_dir_all(&root).expect("duration fixture directory should be created");
        let wav = build_wav_bytes_raw(&vec![0; 1_000], 1_000, 1, 16)
            .expect("500 ms wav fixture should build");
        let paths = [root.join("first.wav"), root.join("second.wav")];
        for path in &paths {
            std::fs::write(path, &wav).expect("duration fixture should be written");
        }

        let seconds = asr_seconds_from_audio_paths(
            paths
                .iter()
                .map(|path| path.to_str().expect("fixture path should be UTF-8")),
        )
        .expect("aggregate duration should be readable");

        let _ = std::fs::remove_dir_all(root);
        assert_eq!(seconds, 1);
    }

    #[test]
    fn asr_usage_counts_opus_chunk_duration() {
        let root = std::env::temp_dir().join(format!("asr-opus-duration-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let frames = vec![Some(crate::audio::opus_chunk::OPUS_SILENCE_FRAME.to_vec()); 100];
        let path = root.join("u_1_0.opus");
        std::fs::write(
            &path,
            crate::audio::opus_chunk::build_opus_chunk(&frames, 2).unwrap(),
        )
        .unwrap();
        let seconds = asr_seconds_from_audio_paths([path.to_str().unwrap()]).unwrap();
        let _ = std::fs::remove_dir_all(root);
        assert_eq!(seconds, 2);
    }

    fn stopping_meeting() -> StoredMeeting {
        StoredMeeting {
            id: "m1".to_owned(),
            guild_id: "g1".to_owned(),
            voice_channel_id: "vc".to_owned(),
            voice_channel_name: None,
            report_channel_id: "c1".to_owned(),
            status_message_channel_id: None,
            status_message_id: None,
            started_by_user_id: "u1".to_owned(),
            title: None,
            status: MeetingStatus::Stopping,
            stop_reason: None,
            error_message: None,
            started_at: None,
            stopped_at: None,
            duration_seconds: None,
        }
    }

    #[test]
    fn stale_worker_cannot_write_transcript_files_after_losing_ownership() {
        let mut store = InMemoryMeetingStore::new();
        store.insert(stopping_meeting());
        let whisper = StubWhisperClient {
            mocked_response_json: r#"{
              "text":"ok",
              "segments":[{"speaker":"alice","start":0.0,"end":1.0,"text":"hello"}]
            }"#
            .to_owned(),
        };
        let client = SummaryOnlyTestClient;
        let temp = temp_workspace("m1");
        let workspace = temp.workspace.clone();
        let mut ownership_checks = 0usize;

        let result = process_meeting_summary_with_ownership_check(
            &mut store,
            &whisper,
            &client,
            &ProcessMeetingInput {
                meeting_id: "m1".to_owned(),
                job_id: Some("summary-m1".to_owned()),
                guild_id: "g1".to_owned(),
                report_channel_id: "report1".to_owned(),
                voice_channel_id: "vc".to_owned(),
                voice_channel_name: None,
                title: None,
                started_at: None,
                stopped_at: None,
                duration_seconds: None,
                audio_path: workspace.mixdown_path().to_string_lossy().to_string(),
                speaker_audio: vec![SpeakerAudioInput {
                    speaker_id: "alice".to_owned(),
                    audio_path: "audio.wav".to_owned(),
                    offset_ms: 0,
                }],
                language: None,
                workspace: workspace.clone(),
                summary_context: SummaryContextInput::default(),
            },
            || {
                ownership_checks += 1;
                if ownership_checks == 7 {
                    Err(WorkerError::Queue("lost summary job ownership".to_owned()))
                } else {
                    Ok(())
                }
            },
        );

        assert!(result.is_err());
        assert!(workspace.pre_correction_transcript_path().is_file());
        assert!(!workspace.masked_transcript_path().exists());
        assert!(!workspace.transcript_manifest_path().exists());
    }

    #[test]
    fn summary_context_allowed_meeting_ids_restricts_to_same_channel() {
        use crate::infrastructure::sql_store::{FakeSqlExecutor, sql_key, sql_row_from_strings};

        let mut executor = FakeSqlExecutor::default();
        executor.query_rows_result.insert(
            sql_key(SUMMARY_CONTEXT_MEETING_CHANNEL_SQL, &["m1", "g1"]),
            vec![sql_row_from_strings(vec!["vc1".to_owned()])],
        );
        let same_channel_sql = format!(
            "{SUMMARY_CONTEXT_SAME_CHANNEL_MEETING_IDS_SQL} LIMIT {SUMMARY_CONTEXT_ANCHOR_LOOKUP_LIMIT}"
        );
        // The meetings table only holds m2 (vc1) and m3 (vc2) besides m1, so
        // the database returns just the same-channel id.
        executor.query_rows_result.insert(
            sql_key(&same_channel_sql, &["g1", "vc1", "m1"]),
            vec![sql_row_from_strings(vec!["m2".to_owned()])],
        );
        let mut store = SqlMeetingStore::new(executor);

        let allowed = summary_context_allowed_meeting_ids(&mut store, "m1", "g1")
            .expect("scope should resolve");

        assert_eq!(allowed, HashSet::from(["m1".to_owned(), "m2".to_owned()]));
    }

    #[test]
    fn summary_context_allowed_meeting_ids_limits_to_current_meeting_without_siblings() {
        use crate::infrastructure::sql_store::{FakeSqlExecutor, sql_key, sql_row_from_strings};

        let mut executor = FakeSqlExecutor::default();
        executor.query_rows_result.insert(
            sql_key(SUMMARY_CONTEXT_MEETING_CHANNEL_SQL, &["m1", "g1"]),
            vec![sql_row_from_strings(vec!["vc1".to_owned()])],
        );
        // No other meetings exist in the channel -> unregistered query.
        let mut store = SqlMeetingStore::new(executor);

        let allowed = summary_context_allowed_meeting_ids(&mut store, "m1", "g1")
            .expect("scope should resolve");

        assert_eq!(allowed, HashSet::from(["m1".to_owned()]));
    }

    #[test]
    fn summary_context_allowed_meeting_ids_deny_when_channel_unknown() {
        use crate::infrastructure::sql_store::FakeSqlExecutor;

        // Meeting row missing -> channel cannot be proven, so only the current
        // meeting anchor is allowed.
        let executor = FakeSqlExecutor::default();
        let mut store = SqlMeetingStore::new(executor);

        let allowed = summary_context_allowed_meeting_ids(&mut store, "m1", "g1")
            .expect("scope should resolve");

        assert_eq!(allowed, HashSet::from(["m1".to_owned()]));
    }

    #[test]
    fn load_summary_context_scopes_records_to_same_channel() {
        use crate::infrastructure::sql_store::FakeSqlExecutor;

        // Loader-level coverage: candidate rows flow through the real SQL call
        // path (bounded list queries, tenant resolution, channel scoping)
        // instead of being fed to the scope helper directly.
        let mut executor = FakeSqlExecutor::default();
        register_summary_context_scope_fakes(&mut executor);
        let mut store = SqlMeetingStore::new(executor);

        let context = store
            .load_summary_context("m1", "g1", None)
            .expect("summary context should load");

        assert_summary_context_scope(&context);
        assert!(
            context.speakers.is_empty(),
            "no meeting speaker rows are registered for m1"
        );
        assert!(
            context.summary_template.is_none(),
            "no active summary template is registered"
        );
    }
}
