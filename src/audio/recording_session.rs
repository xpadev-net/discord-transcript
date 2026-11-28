use crate::audio::receiver::{BufferedFrame, ReceiverConfig};
use crate::audio::recorder::{RecorderEngine, RecorderError, RecorderOutputChunk};
use crate::audio::songbird_adapter::SsrcTracker;
use crate::infrastructure::storage_fs::{ChunkStorage, ChunkStorageError, SavedChunk};
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::time::Instant;

const MAX_PENDING_FAILED_CHUNK_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedChunk {
    pub meeting_id: String,
    pub user_id: String,
    pub sequence: u64,
    pub start_ms: u64,
    pub saved: SavedChunk,
}

/// An immutable WAV chunk prepared for persistence. Its identity and bytes are
/// fixed before storage I/O so retries always target the same chunk path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedChunk {
    meeting_id: String,
    user_id: String,
    sequence: u64,
    start_ms: u64,
    wav: crate::audio::WavChunk,
}

impl PreparedChunk {
    pub fn meeting_id(&self) -> &str {
        &self.meeting_id
    }

    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    pub fn start_ms(&self) -> u64 {
        self.start_ms
    }

    pub fn wav(&self) -> &crate::audio::WavChunk {
        &self.wav
    }

    /// Persist this prepared chunk without changing its identity. Callers may
    /// retain the value after an error and retry it later.
    pub fn save<S: ChunkStorage>(&self, storage: &S) -> Result<SavedChunk, ChunkStorageError> {
        storage.save_chunk(
            &self.meeting_id,
            &self.user_id,
            self.sequence,
            self.start_ms,
            &self.wav.bytes,
        )
    }

    /// Finalize completion metadata only after the storage write succeeds.
    pub fn complete(self, saved: SavedChunk) -> PersistedChunk {
        PersistedChunk {
            meeting_id: self.meeting_id,
            user_id: self.user_id,
            sequence: self.sequence,
            start_ms: self.start_ms,
            saved,
        }
    }
}

/// Result of a flush operation.  Callers should inspect `failed` —
/// those chunks have been retained by the session for retry, so callers
/// can delay teardown without copying raw audio bytes.
#[derive(Debug)]
pub struct FlushResult {
    pub persisted: Vec<PersistedChunk>,
    pub failed: Vec<FailedChunk>,
    pub newly_failed: usize,
    pub audio_loss: AudioLoss,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AudioLoss {
    pub dropped_chunks: usize,
    pub dropped_bytes: usize,
}

impl AudioLoss {
    pub fn is_empty(self) -> bool {
        self.dropped_chunks == 0 && self.dropped_bytes == 0
    }

    fn record_drop(&mut self, chunks: usize, bytes: usize) {
        self.dropped_chunks = self.dropped_chunks.saturating_add(chunks);
        self.dropped_bytes = self.dropped_bytes.saturating_add(bytes);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedChunk {
    pub user_id: String,
    pub sequence: u64,
    pub start_ms: u64,
    pub size_bytes: usize,
}

impl FailedChunk {
    fn from_chunk(chunk: &PreparedChunk) -> Self {
        Self {
            user_id: chunk.user_id.clone(),
            sequence: chunk.sequence,
            start_ms: chunk.start_ms,
            size_bytes: chunk.wav.bytes.len(),
        }
    }
}

#[derive(Debug)]
struct PersistChunksResult {
    persisted: Vec<PersistedChunk>,
    failed_chunks: Vec<PreparedChunk>,
    newly_failed: usize,
}

#[derive(Debug)]
pub struct RecordingSession<S: ChunkStorage> {
    pub meeting_id: String,
    recorder: RecorderEngine,
    storage: S,
    per_user_seq: HashMap<String, u64>,
    pending_failed_chunks: Vec<PreparedChunk>,
    audio_loss: AudioLoss,
    max_pending_failed_chunk_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordingSessionError {
    Recorder(String),
    Storage(String),
}

impl Display for RecordingSessionError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Recorder(err) => write!(f, "recorder error: {err}"),
            Self::Storage(err) => write!(f, "storage error: {err}"),
        }
    }
}

impl std::error::Error for RecordingSessionError {}

impl From<RecorderError> for RecordingSessionError {
    fn from(value: RecorderError) -> Self {
        Self::Recorder(value.to_string())
    }
}

impl From<ChunkStorageError> for RecordingSessionError {
    fn from(value: ChunkStorageError) -> Self {
        Self::Storage(value.to_string())
    }
}

impl<S: ChunkStorage> RecordingSession<S> {
    pub fn new(
        meeting_id: String,
        storage: S,
        receiver_config: ReceiverConfig,
        sample_rate: u32,
    ) -> Self {
        Self {
            meeting_id,
            recorder: RecorderEngine::new(receiver_config, sample_rate),
            storage,
            per_user_seq: HashMap::new(),
            pending_failed_chunks: Vec::new(),
            audio_loss: AudioLoss::default(),
            max_pending_failed_chunk_bytes: MAX_PENDING_FAILED_CHUNK_BYTES,
        }
    }

    pub fn ingest_frame(&mut self, user_id: &str, frame: BufferedFrame) {
        self.recorder.ingest_frame(user_id, frame);
    }

    /// Clone the storage handle for an out-of-lock writer. Implementations
    /// should share backend state across clones rather than duplicate queues.
    pub fn storage_handle(&self) -> S
    where
        S: Clone,
    {
        self.storage.clone()
    }

    pub fn flush_due(&mut self, now: Instant) -> Result<FlushResult, RecordingSessionError> {
        let generated = self.recorder.flush_due(now)?;
        let chunks = self.prepare_chunks(generated);
        Ok(self.persist_chunks_with_pending(chunks, false))
    }

    pub fn flush_all(&mut self) -> Result<FlushResult, RecordingSessionError> {
        let generated = self.recorder.flush_all()?;
        let chunks = self.prepare_chunks(generated);
        Ok(self.persist_chunks_with_pending(chunks, true))
    }

    /// Generate due WAV data and reserve stable sequence numbers without
    /// performing storage I/O. Callers can move these values to a writer and
    /// invoke [`PreparedChunk::save`] after releasing the session lock.
    pub fn prepare_due(
        &mut self,
        now: Instant,
    ) -> Result<Vec<PreparedChunk>, RecordingSessionError> {
        let chunks = self.recorder.flush_due(now)?;
        if chunks.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.prepare_with_pending(chunks))
    }

    /// Generate all buffered WAV data without performing storage I/O.
    pub fn prepare_all(&mut self) -> Result<Vec<PreparedChunk>, RecordingSessionError> {
        let chunks = self.recorder.flush_all()?;
        Ok(self.prepare_with_pending(chunks))
    }

    /// Return chunks that failed in an out-of-lock writer to the session's
    /// bounded retry buffer. The success value reports audio evicted by this
    /// retention attempt so callers can block teardown when it is non-empty.
    /// A chunk for another meeting is returned unchanged.
    pub fn retain_failed_prepared(
        &mut self,
        chunk: PreparedChunk,
    ) -> Result<AudioLoss, PreparedChunk> {
        if chunk.meeting_id != self.meeting_id {
            return Err(chunk);
        }
        self.pending_failed_chunks.push(chunk);
        self.sort_pending_failed_chunks();
        Ok(self.enforce_pending_failed_limit())
    }

    fn sort_pending_failed_chunks(&mut self) {
        self.pending_failed_chunks.sort_by(|left, right| {
            left.start_ms
                .cmp(&right.start_ms)
                .then_with(|| left.user_id.cmp(&right.user_id))
                .then_with(|| left.sequence.cmp(&right.sequence))
        });
    }

    fn prepare_with_pending(&mut self, chunks: Vec<RecorderOutputChunk>) -> Vec<PreparedChunk> {
        let mut prepared = std::mem::take(&mut self.pending_failed_chunks);
        prepared.extend(self.prepare_chunks(chunks));
        prepared
    }

    fn prepare_chunks(&mut self, chunks: Vec<RecorderOutputChunk>) -> Vec<PreparedChunk> {
        chunks
            .into_iter()
            .map(|chunk| {
                let sequence = self.reserve_sequence(&chunk.user_id);
                PreparedChunk {
                    meeting_id: self.meeting_id.clone(),
                    user_id: chunk.user_id,
                    sequence,
                    start_ms: chunk.start_ms,
                    wav: chunk.wav,
                }
            })
            .collect()
    }

    fn persist_chunks_with_pending(
        &mut self,
        chunks: Vec<PreparedChunk>,
        retry_pending_without_new_chunks: bool,
    ) -> FlushResult {
        if chunks.is_empty() && !retry_pending_without_new_chunks {
            // `flush_due` is called on every VoiceTick. Pending chunks remain
            // retained internally, but no-op ticks report no fresh failures so
            // callers do not warn on every tick during a storage outage.
            return FlushResult {
                persisted: vec![],
                failed: vec![],
                newly_failed: 0,
                audio_loss: self.audio_loss,
            };
        }
        let existing_pending_count = self.pending_failed_chunks.len();
        let mut retry_chunks = std::mem::take(&mut self.pending_failed_chunks);
        retry_chunks.extend(chunks);
        let result = self.persist_chunks(retry_chunks, existing_pending_count);
        self.pending_failed_chunks = result.failed_chunks;
        self.sort_pending_failed_chunks();
        self.enforce_pending_failed_limit();
        FlushResult {
            persisted: result.persisted,
            failed: self.pending_failed_metadata(),
            newly_failed: result.newly_failed,
            audio_loss: self.audio_loss,
        }
    }

    fn pending_failed_metadata(&self) -> Vec<FailedChunk> {
        self.pending_failed_chunks
            .iter()
            .map(FailedChunk::from_chunk)
            .collect()
    }

    fn enforce_pending_failed_limit(&mut self) -> AudioLoss {
        let mut dropped = AudioLoss::default();
        let mut total_bytes: usize = self
            .pending_failed_chunks
            .iter()
            .map(|chunk| chunk.wav.bytes.len())
            .sum();
        if total_bytes <= self.max_pending_failed_chunk_bytes {
            return dropped;
        }

        let mut drop_count = 0usize;
        let mut drop_bytes = 0usize;
        for chunk in &self.pending_failed_chunks {
            if total_bytes <= self.max_pending_failed_chunk_bytes {
                break;
            }
            let size = chunk.wav.bytes.len();
            total_bytes = total_bytes.saturating_sub(size);
            drop_bytes += size;
            drop_count += 1;
        }

        if drop_count > 0 {
            self.pending_failed_chunks.drain(0..drop_count);
            self.audio_loss.record_drop(drop_count, drop_bytes);
            dropped.record_drop(drop_count, drop_bytes);
            tracing::warn!(
                meeting_id = %self.meeting_id,
                dropped_chunks = drop_count,
                dropped_bytes = drop_bytes,
                retained_bytes = total_bytes,
                max_bytes = self.max_pending_failed_chunk_bytes,
                "pending failed audio chunk buffer exceeded memory limit; dropped oldest chunks"
            );
        }
        dropped
    }

    /// Persist chunks best-effort.  Successfully saved chunks are returned in
    /// `persisted`; chunks whose storage write failed are returned in `failed`
    /// so the caller can decide whether to retry or accept the loss.
    fn persist_chunks(
        &mut self,
        chunks: Vec<PreparedChunk>,
        existing_pending_count: usize,
    ) -> PersistChunksResult {
        let mut persisted = Vec::with_capacity(chunks.len());
        let mut failed_chunks = Vec::new();
        let mut newly_failed = 0usize;

        for (index, chunk) in chunks.into_iter().enumerate() {
            let saved = chunk.save(&self.storage);
            match saved {
                Ok(saved) => {
                    persisted.push(chunk.complete(saved));
                }
                Err(err) => {
                    tracing::warn!(
                        meeting_id = %self.meeting_id,
                        user_id = %chunk.user_id,
                        error = %err,
                        "failed to persist audio chunk — returning to caller for retry"
                    );
                    if index >= existing_pending_count {
                        newly_failed += 1;
                    }
                    failed_chunks.push(chunk);
                }
            }
        }

        PersistChunksResult {
            persisted,
            failed_chunks,
            newly_failed,
        }
    }

    /// Reserve a sequence when the prepared chunk is created, before storage
    /// I/O. This prevents retries or out-of-lock writers from reusing a path.
    fn reserve_sequence(&mut self, user_id: &str) -> u64 {
        let seq = self.per_user_seq.entry(user_id.to_owned()).or_insert(0);
        *seq += 1;
        *seq
    }

    /// Re-key in-memory audio buffers and sequence counters from `old_id`
    /// to `new_id`. Returns the number of in-memory frames moved.
    pub fn rekey_user(&mut self, old_id: &str, new_id: &str) -> usize {
        let moved = self.recorder.rekey_user(old_id, new_id);
        for chunk in &mut self.pending_failed_chunks {
            if chunk.user_id == old_id {
                chunk.user_id = new_id.to_owned();
            }
        }
        if let Some(old_seq) = self.per_user_seq.remove(old_id) {
            let new_seq = self.per_user_seq.entry(new_id.to_owned()).or_insert(0);
            *new_seq = (*new_seq).max(old_seq);
        }
        moved
    }

    #[cfg(test)]
    pub(crate) fn set_pending_failed_chunk_limit_for_tests(&mut self, max_bytes: usize) {
        self.max_pending_failed_chunk_bytes = max_bytes;
    }
}

impl RecordingSession<crate::infrastructure::storage_s3::MeetingChunkStorage> {
    /// Persist the SSRC-to-user mapping as a JSON file in the audio directory.
    /// Only mappings for users recorded in this session are included.
    pub fn persist_ssrc_mapping(&self, tracker: &SsrcTracker) {
        let users: HashSet<&str> = self
            .per_user_seq
            .keys()
            .map(String::as_str)
            .chain(
                self.pending_failed_chunks
                    .iter()
                    .map(|chunk| chunk.user_id.as_str()),
            )
            .collect();
        let filtered = tracker.filtered_by_users(users);
        if filtered.all_mappings().is_empty() {
            return;
        }
        let path = self.storage.workspace().ssrc_mapping_path();
        match serde_json::to_vec_pretty(&filtered) {
            Ok(json) => {
                if let Err(err) = std::fs::write(&path, &json) {
                    tracing::warn!(
                        meeting_id = %self.meeting_id,
                        path = %path.display(),
                        error = %err,
                        "failed to persist SSRC mapping"
                    );
                } else if let Err(err) =
                    self.storage
                        .put_object_bytes(&path, &json, "application/json")
                {
                    tracing::warn!(
                        meeting_id = %self.meeting_id,
                        path = %path.display(),
                        error = %err,
                        "failed to upload SSRC mapping to object store"
                    );
                }
            }
            Err(err) => {
                tracing::warn!(
                    meeting_id = %self.meeting_id,
                    error = %err,
                    "failed to serialize SSRC mapping"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::storage_fs::SavedChunk;
    use std::path::PathBuf;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Debug, Clone)]
    struct FlakyMemoryChunkStorage {
        failures_remaining: Arc<AtomicUsize>,
    }

    impl ChunkStorage for FlakyMemoryChunkStorage {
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
            Ok(SavedChunk {
                path: PathBuf::from(format!("{user_id}_{sequence}_{start_ms}.wav")),
                size_bytes: bytes.len(),
            })
        }
    }

    fn test_session(failures: Arc<AtomicUsize>) -> RecordingSession<FlakyMemoryChunkStorage> {
        RecordingSession::new(
            "meeting-1".to_owned(),
            FlakyMemoryChunkStorage {
                failures_remaining: failures,
            },
            ReceiverConfig {
                chunk_duration: std::time::Duration::from_secs(20),
                silence_flush_duration: std::time::Duration::from_secs(30),
            },
            48_000,
        )
    }

    fn ingest_test_frame(
        session: &mut RecordingSession<FlakyMemoryChunkStorage>,
        timestamp_ms: u64,
    ) {
        session.ingest_frame(
            "u1",
            BufferedFrame {
                timestamp_ms,
                pcm_16le_bytes: vec![0, 0, 1, 0],
                opus_packet: None,
            },
        );
    }

    #[test]
    fn prepared_chunk_freezes_identity_and_wav_bytes_before_storage() {
        let failures = Arc::new(AtomicUsize::new(1));
        let mut session = test_session(Arc::clone(&failures));
        ingest_test_frame(&mut session, 1_000);

        let mut prepared = session.prepare_all().expect("preparation should succeed");
        assert_eq!(prepared.len(), 1);
        let chunk = prepared.pop().expect("one chunk should be ready");
        assert_eq!(chunk.meeting_id(), "meeting-1");
        assert_eq!(chunk.user_id(), "u1");
        assert_eq!(chunk.sequence(), 1);
        assert_eq!(chunk.start_ms(), 1_000);
        assert_eq!(&chunk.wav().bytes[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(chunk.wav().bytes[24..28].try_into().unwrap()),
            48_000
        );
        assert_eq!(
            failures.load(Ordering::SeqCst),
            1,
            "prepare must not write storage"
        );

        assert!(chunk.save(&session.storage).is_err());
        failures.store(0, Ordering::SeqCst);
        let saved = chunk
            .save(&session.storage)
            .expect("retry of the same prepared chunk should succeed");
        let persisted = chunk.complete(saved);
        assert_eq!(persisted.sequence, 1);
        assert_eq!(persisted.start_ms, 1_000);
        assert_eq!(persisted.user_id, "u1");
        assert_eq!(session.per_user_seq.get("u1"), Some(&1));
    }

    #[test]
    fn prepare_all_transfers_and_can_retain_failed_chunks_for_retry() {
        let failures = Arc::new(AtomicUsize::new(2));
        let mut session = test_session(Arc::clone(&failures));
        ingest_test_frame(&mut session, 1_000);

        let first = session
            .flush_all()
            .expect("sync wrapper should retain failure");
        assert_eq!(first.failed.len(), 1);
        assert_eq!(first.failed[0].sequence, 1);

        let mut prepared = session.prepare_all().expect("preparation should succeed");
        assert_eq!(prepared.len(), 1, "retained failures must be transferred");
        let chunk = prepared.pop().unwrap();
        assert_eq!(chunk.sequence(), 1);
        assert!(chunk.save(&session.storage).is_err());
        assert!(
            session
                .retain_failed_prepared(chunk)
                .expect("same-meeting failure should re-enter the retry buffer")
                .is_empty()
        );

        failures.store(0, Ordering::SeqCst);
        let mut retry = session
            .prepare_all()
            .expect("retry preparation should succeed");
        let chunk = retry
            .pop()
            .expect("retained chunk should be prepared again");
        assert_eq!(chunk.sequence(), 1);
        let persisted = chunk
            .save(&session.storage)
            .map(|saved| chunk.complete(saved))
            .expect("retry should persist");
        assert_eq!(persisted.sequence, 1);
    }

    #[test]
    fn prepare_due_does_not_retry_retained_chunks_without_fresh_audio() {
        let mut session = test_session(Arc::new(AtomicUsize::new(0)));
        ingest_test_frame(&mut session, 1_000);
        let chunk = session
            .prepare_all()
            .expect("preparation should succeed")
            .pop()
            .expect("one chunk should be prepared");
        session
            .retain_failed_prepared(chunk)
            .expect("same-meeting chunk should be retained");

        assert!(
            session
                .prepare_due(std::time::Instant::now())
                .expect("empty due flush should succeed")
                .is_empty()
        );
        assert_eq!(session.pending_failed_chunks.len(), 1);
    }

    #[test]
    fn failed_chunk_retention_evicts_oldest_audio_not_ack_arrival_order() {
        let mut session = test_session(Arc::new(AtomicUsize::new(0)));
        ingest_test_frame(&mut session, 1_000);
        let older = session
            .prepare_all()
            .expect("preparation should succeed")
            .pop()
            .expect("older chunk should be prepared");
        let chunk_bytes = older.wav().bytes.len();
        ingest_test_frame(&mut session, 2_000);
        let newer = session
            .prepare_all()
            .expect("preparation should succeed")
            .pop()
            .expect("newer chunk should be prepared");
        session.set_pending_failed_chunk_limit_for_tests(chunk_bytes);

        session
            .retain_failed_prepared(newer)
            .expect("newer chunk should be retained first");
        let loss = session
            .retain_failed_prepared(older)
            .expect("older chunk should be retained second");

        assert_eq!(loss.dropped_chunks, 1);
        assert_eq!(session.pending_failed_chunks.len(), 1);
        assert_eq!(session.pending_failed_chunks[0].start_ms(), 2_000);
    }

    #[test]
    fn retaining_prepared_chunk_reports_retry_buffer_eviction() {
        let mut session = test_session(Arc::new(AtomicUsize::new(0)));
        session.set_pending_failed_chunk_limit_for_tests(1);
        ingest_test_frame(&mut session, 1_000);
        let chunk = session
            .prepare_all()
            .expect("preparation should succeed")
            .pop()
            .expect("one chunk should be ready");

        let loss = session
            .retain_failed_prepared(chunk)
            .expect("same-meeting failure should enter bounded retention");
        assert_eq!(loss.dropped_chunks, 1);
        assert!(loss.dropped_bytes > 1);
        assert_eq!(session.audio_loss, loss);
        assert!(session.pending_failed_chunks.is_empty());
    }

    #[test]
    fn dropped_pending_failed_chunks_are_reported_after_later_successful_flush() {
        let failures = Arc::new(AtomicUsize::new(1));
        let mut session = test_session(Arc::clone(&failures));
        session.set_pending_failed_chunk_limit_for_tests(1);

        ingest_test_frame(&mut session, 1_000);
        let dropped = session.flush_all().expect("flush should not fail hard");

        assert_eq!(dropped.newly_failed, 1);
        assert!(dropped.failed.is_empty());
        assert_eq!(dropped.audio_loss.dropped_chunks, 1);
        assert!(dropped.audio_loss.dropped_bytes > 0);

        failures.store(0, Ordering::SeqCst);
        ingest_test_frame(&mut session, 2_000);
        let recovered = session.flush_all().expect("later flush should succeed");

        assert_eq!(recovered.persisted.len(), 1);
        assert!(recovered.failed.is_empty());
        assert_eq!(recovered.audio_loss.dropped_chunks, 1);
        assert_eq!(
            recovered.audio_loss.dropped_bytes,
            dropped.audio_loss.dropped_bytes
        );
    }
}
