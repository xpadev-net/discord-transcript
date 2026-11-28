use crate::audio::receiver::BufferedFrame;
use songbird::events::context_data::VoiceTick;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SsrcTracker {
    ssrc_to_user: HashMap<u32, String>,
}

impl SsrcTracker {
    pub fn new() -> Self {
        Self {
            ssrc_to_user: HashMap::new(),
        }
    }

    pub fn update_mapping(&mut self, ssrc: u32, user_id: u64) {
        self.ssrc_to_user.insert(ssrc, user_id.to_string());
    }

    pub fn resolve_user(&self, ssrc: u32) -> Option<&str> {
        self.ssrc_to_user.get(&ssrc).map(String::as_str)
    }

    pub fn all_mappings(&self) -> &HashMap<u32, String> {
        &self.ssrc_to_user
    }

    /// Parse an SSRC-based fallback speaker ID.
    /// Handles both `"ssrc:13829"` (in-memory format) and
    /// `"ssrc13829"` (sanitized on-disk format).
    pub fn parse_ssrc_fallback(speaker_id: &str) -> Option<u32> {
        speaker_id
            .strip_prefix("ssrc:")
            .or_else(|| speaker_id.strip_prefix("ssrc"))
            .and_then(|n| n.parse::<u32>().ok())
    }

    /// Canonical fallback key for an unresolved SSRC.
    pub fn fallback_key(ssrc: u32) -> String {
        format!("ssrc:{ssrc}")
    }

    /// Return a new tracker containing only mappings whose user_id appears
    /// in the given set.
    pub fn filtered_by_users<'a>(
        &self,
        user_ids: impl IntoIterator<Item = &'a str>,
    ) -> SsrcTracker {
        let set: std::collections::HashSet<&str> = user_ids.into_iter().collect();
        SsrcTracker {
            ssrc_to_user: self
                .ssrc_to_user
                .iter()
                .filter(|(_, uid)| set.contains(uid.as_str()))
                .map(|(ssrc, uid)| (*ssrc, uid.clone()))
                .collect(),
        }
    }
}

impl Default for SsrcTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdaptedVoiceFrames {
    pub per_user: HashMap<String, BufferedFrame>,
}

pub fn adapt_voice_tick(
    tick: &VoiceTick,
    now_ms: u64,
    tracker: &SsrcTracker,
) -> AdaptedVoiceFrames {
    let mut per_user = HashMap::new();
    for (ssrc, voice) in &tick.speaking {
        let user_id = || {
            tracker
                .resolve_user(*ssrc)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| SsrcTracker::fallback_key(*ssrc))
        };
        if let Some(decoded) = &voice.decoded_voice {
            if decoded.is_empty() {
                continue;
            }
            let mono = stereo_to_mono(decoded);
            per_user.insert(
                user_id(),
                BufferedFrame {
                    timestamp_ms: now_ms,
                    pcm_16le_bytes: i16_slice_to_le_bytes(&mono),
                    opus_packet: None,
                },
            );
        } else if let Some(packet) = voice.packet.as_ref().and_then(opus_payload) {
            // Passthrough (`DecodeMode::Decrypt`): keep the Opus packet as-is.
            per_user.insert(
                user_id(),
                BufferedFrame {
                    timestamp_ms: now_ms,
                    pcm_16le_bytes: Vec::new(),
                    opus_packet: Some(packet),
                },
            );
        }
    }
    AdaptedVoiceFrames { per_user }
}

/// The Opus payload of a decrypted voice packet: the RTP payload without
/// Discord's crypto prefix/suffix and without the RTP extension block.
fn opus_payload(data: &songbird::events::context_data::RtpData) -> Option<Vec<u8>> {
    use discortp::Packet;
    let rtp = data.rtp();
    // In a `VoiceTick`, songbird stores the END position of the payload here
    // (`payload.len() - crypto suffix`), not a trailing length.
    slice_opus_payload(
        rtp.payload(),
        data.payload_offset,
        data.payload_end_pad,
        rtp.get_extension() != 0,
    )
}

fn slice_opus_payload(
    payload: &[u8],
    offset: usize,
    end: usize,
    has_extension: bool,
) -> Option<Vec<u8>> {
    use discortp::PacketSize;
    use discortp::rtp::RtpExtensionPacket;
    let body = payload.get(offset..end)?;
    let start = if has_extension {
        RtpExtensionPacket::new(body)?.packet_size()
    } else {
        0
    };
    let packet = body.get(start..)?;
    (!packet.is_empty()).then(|| packet.to_vec())
}

fn stereo_to_mono(stereo: &[i16]) -> Vec<i16> {
    let (pairs, remainder) = stereo.as_chunks::<2>();
    let mut mono: Vec<i16> = pairs
        .iter()
        .map(|pair| ((pair[0] as i32 + pair[1] as i32) / 2) as i16)
        .collect();
    // If there is a trailing odd sample (incomplete stereo pair), keep it as-is.
    if let Some(&sample) = remainder.first() {
        mono.push(sample);
    }
    mono
}

fn i16_slice_to_le_bytes(input: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 2);
    for sample in input {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod opus_payload_tests {
    use super::slice_opus_payload;

    #[test]
    fn end_is_an_absolute_position_not_a_trailing_length() {
        // 4-byte prefix, 100 bytes audio, 16-byte suffix; end = 120 - 16 = 104.
        let mut payload = vec![0u8; 4];
        payload.extend((0..100u8).collect::<Vec<_>>());
        payload.extend([0xEE; 16]);
        let out = slice_opus_payload(&payload, 4, payload.len() - 16, false).unwrap();
        assert_eq!(out, (0..100u8).collect::<Vec<_>>());
    }

    #[test]
    fn silence_frame_survives() {
        let mut payload = vec![0u8; 4];
        payload.extend([0xF8, 0xFF, 0xFE]);
        payload.extend([0xEE; 16]);
        let out = slice_opus_payload(&payload, 4, payload.len() - 16, false).unwrap();
        assert_eq!(out, vec![0xF8, 0xFF, 0xFE]);
    }
}
