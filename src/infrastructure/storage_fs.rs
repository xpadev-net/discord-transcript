use crate::infrastructure::workspace::MeetingWorkspacePaths;
use std::fmt::{Display, Formatter};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedChunk {
    pub path: PathBuf,
    pub size_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkStorageError {
    Io(String),
    /// The remote (object-store) copy failed after the local staging write
    /// succeeded. Callers retry, which rewrites the same local path and
    /// re-uploads the same key.
    Remote(String),
}

impl Display for ChunkStorageError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "filesystem error: {err}"),
            Self::Remote(err) => write!(f, "object store error: {err}"),
        }
    }
}

impl std::error::Error for ChunkStorageError {}

pub trait ChunkStorage {
    fn save_chunk(
        &self,
        meeting_id: &str,
        user_id: &str,
        sequence: u64,
        start_ms: u64,
        bytes: &[u8],
    ) -> Result<SavedChunk, ChunkStorageError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalChunkStorage {
    pub workspace: MeetingWorkspacePaths,
    pub meeting_id: String,
}

impl LocalChunkStorage {
    pub fn new(workspace: MeetingWorkspacePaths, meeting_id: impl Into<String>) -> Self {
        Self {
            workspace,
            meeting_id: meeting_id.into(),
        }
    }

    fn chunk_file_path(
        &self,
        user_id: &str,
        sequence: u64,
        start_ms: u64,
        extension: &str,
    ) -> PathBuf {
        let safe_user_id = sanitize_path_component(user_id);
        self.workspace.audio_dir().join(format!(
            "{}_{}_{}.{extension}",
            safe_user_id, sequence, start_ms
        ))
    }
}

/// Default floor of free space that must remain after a chunk write.
const DEFAULT_MIN_FREE_DISK_BYTES: u64 = 512 * 1024 * 1024;

/// `MIN_FREE_DISK_BYTES` (0 disables). Read once; invalid values fall back to
/// the default so a typo cannot silently turn the guard off.
fn min_free_disk_bytes() -> u64 {
    static VALUE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("MIN_FREE_DISK_BYTES")
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_MIN_FREE_DISK_BYTES)
    })
}

/// Free bytes available to unprivileged writers on the filesystem of `dir`.
#[cfg(unix)]
fn available_disk_bytes(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is NUL-terminated and `stat` is a valid out-pointer.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(not(unix))]
fn available_disk_bytes(_dir: &Path) -> Option<u64> {
    None
}

/// Refuse the write instead of filling the disk. The error flows into the
/// recording session's pending-chunk retry and `audio_loss` accounting, so a
/// full disk is surfaced rather than leaving truncated files behind. An
/// unreadable free-space figure never blocks recording.
fn ensure_free_disk_space(
    dir: &Path,
    incoming_bytes: u64,
    min_free_bytes: u64,
) -> Result<(), ChunkStorageError> {
    if min_free_bytes == 0 {
        return Ok(());
    }
    let Some(available) = available_disk_bytes(dir) else {
        return Ok(());
    };
    if available < min_free_bytes.saturating_add(incoming_bytes) {
        return Err(ChunkStorageError::Io(format!(
            "insufficient free disk space in {}: {available} bytes available, need {incoming_bytes} plus a {min_free_bytes} byte reserve (MIN_FREE_DISK_BYTES)",
            dir.display()
        )));
    }
    Ok(())
}

fn temp_chunk_file_path(file_path: &Path) -> Result<PathBuf, ChunkStorageError> {
    let file_name = file_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| ChunkStorageError::Io("chunk path has no file name".to_owned()))?;
    Ok(file_path.with_file_name(format!("{file_name}.tmp")))
}

/// Recordings contain meeting audio, so new directories are owner-only.
pub(crate) fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// New chunk files are owner-only (0600) regardless of the process umask.
fn create_private_file(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        File::create(path)
    }
}

fn write_chunk_atomically(file_path: &Path, bytes: &[u8]) -> Result<(), ChunkStorageError> {
    let temp_path = temp_chunk_file_path(file_path)?;
    let write_result = (|| {
        let mut file = create_private_file(&temp_path)
            .map_err(|err| ChunkStorageError::Io(err.to_string()))?;
        file.write_all(bytes)
            .map_err(|err| ChunkStorageError::Io(err.to_string()))?;
        file.sync_all()
            .map_err(|err| ChunkStorageError::Io(err.to_string()))
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    fs::rename(&temp_path, file_path).map_err(|err| {
        let _ = fs::remove_file(&temp_path);
        ChunkStorageError::Io(err.to_string())
    })?;

    if let Some(dir) = file_path.parent()
        && let Ok(dir_file) = File::open(dir)
    {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

pub fn sanitize_path_component(input: &str) -> String {
    let mut encoded = String::with_capacity(input.len());
    for byte in input.bytes() {
        if is_plain_path_component_byte(byte) {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut encoded, "%{byte:02X}");
        }
    }

    match encoded.as_str() {
        "" => "%EMPTY".to_owned(),
        "." => "%2E".to_owned(),
        ".." => "%2E%2E".to_owned(),
        _ => encoded,
    }
}

pub fn sanitize_path_component_candidates(input: &str) -> Vec<String> {
    let primary = sanitize_path_component(input);
    let legacy = legacy_sanitize_path_component(input);
    if legacy == primary {
        vec![primary]
    } else {
        vec![primary, legacy]
    }
}

pub fn decode_sanitized_path_component(component: &str) -> Option<String> {
    if component == "%EMPTY" {
        return Some(String::new());
    }

    let bytes = percent_decode_component(component)?;
    let decoded = String::from_utf8(bytes).ok()?;
    if sanitize_path_component(&decoded) == component {
        Some(decoded)
    } else {
        None
    }
}

#[doc(hidden)]
pub fn legacy_sanitize_path_component(input: &str) -> String {
    let sanitized: String = input
        .replace(['/', '\\'], "_")
        .replace("..", "_")
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .collect();

    // Guard against empty result or lone "." / ".." which have special filesystem meaning.
    // Append a short hash of the original input to prevent collisions between
    // different raw IDs that all sanitize to the fallback.
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        let hash = simple_hash(input);
        return format!("unknown_{hash:016x}");
    }
    sanitized
}

fn is_plain_path_component_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.'
    )
}

fn percent_decode_component(component: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(component.len());
    let mut input = component.as_bytes().iter().copied();
    while let Some(byte) = input.next() {
        if byte != b'%' {
            bytes.push(byte);
            continue;
        }
        let high = input.next()?;
        let low = input.next()?;
        bytes.push(hex_value(high)?.checked_mul(16)? + hex_value(low)?);
    }
    Some(bytes)
}

fn hex_value(byte: u8) -> Option<u8> {
    // Only uppercase hex is accepted so decoding enforces the canonical
    // `%XX` form produced by sanitize_path_component.
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Cheap, deterministic hash for filesystem-safe fallback names.
fn simple_hash(input: &str) -> u64 {
    // FNV-1a 64-bit
    let mut h: u64 = 0xcbf29ce484222325;
    for b in input.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

impl LocalChunkStorage {
    /// Writes already-encoded chunk bytes (see [`encode_chunk_for_storage`]).
    pub fn save_stored(
        &self,
        meeting_id: &str,
        user_id: &str,
        sequence: u64,
        start_ms: u64,
        stored: &StoredChunk<'_>,
    ) -> Result<SavedChunk, ChunkStorageError> {
        let file_path = self.chunk_file_path(user_id, sequence, start_ms, stored.extension);
        if meeting_id != self.meeting_id {
            tracing::warn!(
                expected = %self.meeting_id,
                provided = %meeting_id,
                "meeting_id mismatch while saving chunk; proceeding with stored workspace"
            );
        }
        let Some(dir) = file_path.parent() else {
            return Err(ChunkStorageError::Io(
                "chunk path has no parent directory".to_owned(),
            ));
        };
        fs::create_dir_all(dir).map_err(|err| ChunkStorageError::Io(err.to_string()))?;
        ensure_free_disk_space(dir, stored.bytes.len() as u64, min_free_disk_bytes())?;
        write_chunk_atomically(&file_path, &stored.bytes)?;

        Ok(SavedChunk {
            path: file_path,
            size_bytes: stored.bytes.len(),
        })
    }
}

impl ChunkStorage for LocalChunkStorage {
    fn save_chunk(
        &self,
        meeting_id: &str,
        user_id: &str,
        sequence: u64,
        start_ms: u64,
        bytes: &[u8],
    ) -> Result<SavedChunk, ChunkStorageError> {
        let stored = encode_chunk_for_storage(bytes);
        self.save_stored(meeting_id, user_id, sequence, start_ms, &stored)
    }
}

/// Chunk bytes as they are written to disk and the object store.
#[derive(Debug, Clone)]
pub struct StoredChunk<'a> {
    pub bytes: std::borrow::Cow<'a, [u8]>,
    pub extension: &'static str,
    pub content_type: &'static str,
}

/// `RECORDING_CODEC=opus` stores chunks as Ogg/Opus instead of WAV (default
/// `wav`). Read once at first use.
fn recording_codec_is_opus() -> bool {
    static VALUE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("RECORDING_CODEC").is_ok_and(|raw| raw.trim().eq_ignore_ascii_case("opus"))
    })
}

/// `RECORDING_OPUS_BITRATE` in bits/second for mono speech (default 32000).
fn recording_opus_bitrate() -> i32 {
    static VALUE: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("RECORDING_OPUS_BITRATE")
            .ok()
            .and_then(|raw| raw.trim().parse::<i32>().ok())
            .filter(|bitrate| (6_000..=128_000).contains(bitrate))
            .unwrap_or(32_000)
    })
}

/// Encodes a canonical 44-byte-header mono 48 kHz PCM WAV chunk to Ogg/Opus.
/// Returns `None` when the input is not such a WAV or encoding fails, so the
/// caller can keep the WAV.
fn wav_chunk_to_opus(wav: &[u8], bitrate: i32) -> Option<Vec<u8>> {
    use opus2::{Application, Bitrate, Channels, Encoder};
    if wav.len() <= 44 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return None;
    }
    let channels = u16::from_le_bytes([wav[22], wav[23]]);
    let sample_rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]);
    let bits = u16::from_le_bytes([wav[34], wav[35]]);
    if channels != 1 || bits != 16 || sample_rate != crate::audio::opus_chunk::OPUS_SAMPLE_RATE {
        return None;
    }
    let pcm = &wav[44..];
    let mut samples: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    if samples.is_empty() {
        return None;
    }
    let frame = crate::audio::opus_chunk::OPUS_FRAME_SAMPLES as usize;
    let padded = samples.len().div_ceil(frame) * frame;
    samples.resize(padded, 0);
    let mut encoder = Encoder::new(sample_rate, Channels::Mono, Application::Voip).ok()?;
    encoder.set_bitrate(Bitrate::Bits(bitrate)).ok()?;
    let mut packets = Vec::with_capacity(samples.len() / frame);
    for frame_samples in samples.chunks_exact(frame) {
        packets.push(Some(encoder.encode_vec(frame_samples, 1_275).ok()?));
    }
    crate::audio::opus_chunk::build_opus_chunk(&packets, 1).ok()
}

/// Applies the configured recording codec to a WAV chunk.
pub fn encode_chunk_for_storage(wav: &[u8]) -> StoredChunk<'_> {
    if recording_codec_is_opus()
        && let Some(opus) = wav_chunk_to_opus(wav, recording_opus_bitrate())
    {
        return StoredChunk {
            bytes: std::borrow::Cow::Owned(opus),
            extension: "opus",
            content_type: "audio/ogg",
        };
    }
    StoredChunk {
        bytes: std::borrow::Cow::Borrowed(wav),
        extension: "wav",
        content_type: "audio/wav",
    }
}

#[cfg(all(test, unix))]
mod disk_guard_tests {
    use super::*;

    #[test]
    fn guard_rejects_when_reserve_exceeds_free_space() {
        let dir = std::env::temp_dir();
        let err = ensure_free_disk_space(&dir, 1, u64::MAX / 2).unwrap_err();
        assert!(err.to_string().contains("insufficient free disk space"));
    }

    #[test]
    fn guard_allows_small_reserve_and_zero_disables() {
        let dir = std::env::temp_dir();
        assert!(ensure_free_disk_space(&dir, 1, 1).is_ok());
        assert!(ensure_free_disk_space(&dir, u64::MAX, 0).is_ok());
    }
}

#[cfg(test)]
mod opus_encode_tests {
    use super::*;

    fn tone_wav(samples: usize) -> Vec<u8> {
        let pcm: Vec<u8> = (0..samples)
            .flat_map(|n| {
                let t = n as f32 / 48_000.0;
                (((t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16).to_le_bytes()
            })
            .collect();
        crate::audio::build_wav_bytes_raw(&pcm, 48_000, 1, 16).unwrap()
    }

    #[test]
    fn wav_chunk_encodes_to_much_smaller_opus_with_same_length() {
        let wav = tone_wav(48_000 * 2 + 100);
        let opus = wav_chunk_to_opus(&wav, 32_000).expect("encodes");
        assert!(
            opus.len() * 8 < wav.len(),
            "{} vs {}",
            opus.len(),
            wav.len()
        );
        let (rate, pcm) = crate::audio::opus_chunk::decode_opus_chunk(&opus, usize::MAX).unwrap();
        assert_eq!(rate, 48_000);
        // padded to a whole 20 ms frame
        assert_eq!(pcm.len(), (48_000 * 2 + 960) * 2);
    }

    #[test]
    fn non_wav_or_other_rates_stay_unencoded() {
        assert!(wav_chunk_to_opus(b"wav-data", 32_000).is_none());
        let wav = crate::audio::build_wav_bytes_raw(&[0u8; 3200], 16_000, 1, 16).unwrap();
        assert!(wav_chunk_to_opus(&wav, 32_000).is_none());
    }

    #[test]
    fn default_codec_keeps_wav() {
        if std::env::var_os("RECORDING_CODEC").is_some() {
            return; // the process-wide codec was overridden for this run
        }
        let wav = tone_wav(960);
        let stored = encode_chunk_for_storage(&wav);
        assert_eq!(stored.extension, "wav");
        assert_eq!(stored.content_type, "audio/wav");
    }
}
