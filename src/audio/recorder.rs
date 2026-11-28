use crate::audio::receiver::{BufferedFrame, ReceiverConfig, ReceiverState, UserChunkCandidate};
use crate::audio::{AudioError, WavChunk, build_wav_chunk};
use std::fmt::{Display, Formatter};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecorderOutputChunk {
    pub user_id: String,
    pub start_ms: u64,
    pub wav: WavChunk,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecorderError {
    Audio(String),
}

impl Display for RecorderError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Audio(err) => write!(f, "audio error: {err}"),
        }
    }
}

impl std::error::Error for RecorderError {}

impl From<AudioError> for RecorderError {
    fn from(value: AudioError) -> Self {
        Self::Audio(value.to_string())
    }
}

#[derive(Debug)]
pub struct RecorderEngine {
    receiver: ReceiverState,
    receiver_config: ReceiverConfig,
    sample_rate: u32,
}

impl RecorderEngine {
    pub fn new(receiver_config: ReceiverConfig, sample_rate: u32) -> Self {
        Self {
            receiver: ReceiverState::default(),
            receiver_config,
            sample_rate,
        }
    }

    pub fn ingest_frame(&mut self, user_id: &str, frame: BufferedFrame) {
        self.receiver.track_frame(user_id, frame);
    }

    pub fn flush_due(&mut self, now: Instant) -> Result<Vec<RecorderOutputChunk>, RecorderError> {
        let due = self.receiver.flush_due_chunks(now, &self.receiver_config);
        Ok(self.build_chunks_best_effort(due))
    }

    pub fn flush_all(&mut self) -> Result<Vec<RecorderOutputChunk>, RecorderError> {
        let all = self.receiver.flush_all_chunks();
        Ok(self.build_chunks_best_effort(all))
    }

    /// Build WAV chunks best-effort: individual user errors are logged and
    /// skipped so that one user's bad audio does not discard all other users'
    /// chunks in the same tick.
    fn build_chunks_best_effort(
        &self,
        candidates: Vec<UserChunkCandidate>,
    ) -> Vec<RecorderOutputChunk> {
        let mut out = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            match self.build_chunk(candidate) {
                Ok(chunk) => out.push(chunk),
                Err(err) => {
                    tracing::warn!(error = %err, "skipping audio chunk due to build error");
                }
            }
        }
        out
    }

    pub fn rekey_user(&mut self, old_id: &str, new_id: &str) -> usize {
        self.receiver.rekey_user(old_id, new_id)
    }

    fn build_chunk(
        &self,
        candidate: UserChunkCandidate,
    ) -> Result<RecorderOutputChunk, RecorderError> {
        // Passthrough frames (`RECORDING_CODEC=opus`) are muxed as received;
        // `wav.bytes` then holds an Ogg/Opus stream instead of a WAV file.
        let wav = if candidate
            .frames
            .iter()
            .all(|frame| frame.opus_packet.is_some())
            && !candidate.frames.is_empty()
        {
            let packets: Vec<(u64, &[u8])> = candidate
                .frames
                .iter()
                .filter_map(|frame| {
                    frame
                        .opus_packet
                        .as_deref()
                        .map(|packet| (frame.timestamp_ms, packet))
                })
                .collect();
            let bytes = crate::audio::opus_chunk::build_opus_chunk_from_timed_packets(&packets, 2)
                .map_err(RecorderError::Audio)?;
            WavChunk { bytes }
        } else {
            build_wav_chunk(&candidate.frames, self.sample_rate)?
        };
        Ok(RecorderOutputChunk {
            user_id: candidate.user_id,
            start_ms: candidate.start_ms,
            wav,
        })
    }
}

#[cfg(test)]
mod passthrough_tests {
    use super::*;
    use crate::audio::opus_chunk::{OPUS_SILENCE_FRAME, decode_opus_chunk};
    use std::time::Duration;

    #[test]
    fn opus_frames_are_muxed_as_received_with_gap_silence() {
        let mut engine = RecorderEngine::new(
            ReceiverConfig {
                chunk_duration: Duration::from_secs(60),
                silence_flush_duration: Duration::from_secs(30),
            },
            48_000,
        );
        for timestamp_ms in [1_000u64, 1_020, 1_100] {
            engine.ingest_frame(
                "u1",
                BufferedFrame {
                    timestamp_ms,
                    pcm_16le_bytes: Vec::new(),
                    opus_packet: Some(OPUS_SILENCE_FRAME.to_vec()),
                },
            );
        }
        let chunks = engine.flush_all().unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].start_ms, 1_000);
        assert!(chunks[0].wav.bytes.starts_with(b"OggS"));
        let (rate, pcm) = decode_opus_chunk(&chunks[0].wav.bytes, usize::MAX).unwrap();
        assert_eq!(rate, 48_000);
        // 1000..1120 ms = 6 frames of 20 ms, mono 16-bit after the downmix
        assert_eq!(pcm.len(), 6 * 960 * 2);
    }
}
