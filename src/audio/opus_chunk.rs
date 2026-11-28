//! Ogg/Opus storage for recorded chunks.
//!
//! Discord delivers speech as 20 ms Opus frames. Keeping those packets as-is
//! (instead of the decoded 48 kHz PCM) shrinks recordings by roughly an order
//! of magnitude without re-encoding, so there is no extra quality loss.
//!
//! A chunk is one Ogg logical stream: `OpusHead`, `OpusTags`, then one Opus
//! packet per 20 ms tick. A tick whose packet was lost is stored as Discord's
//! standard silence frame so the timeline stays aligned.

use ogg::writing::PacketWriteEndInfo;
use ogg::{PacketReader, PacketWriter};
use opus2::{Channels, Decoder};
use std::io::Cursor;

/// Opus always runs at 48 kHz inside Ogg Opus.
pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// Samples per channel in one 20 ms frame at 48 kHz.
pub const OPUS_FRAME_SAMPLES: u64 = 960;
/// Discord's silence frame; decodes to 20 ms of silence.
pub const OPUS_SILENCE_FRAME: [u8; 3] = [0xF8, 0xFF, 0xFE];
/// Upper bound for one decoded Opus packet (120 ms) per channel.
const MAX_FRAME_SAMPLES: usize = 5_760;
const STREAM_SERIAL: u32 = 0x4F50_5553;

/// Encodes consecutive 20 ms ticks into an Ogg/Opus chunk. `None` marks a lost
/// packet and becomes silence. `channels` is the channel count of the packets
/// (Discord sends stereo).
pub fn build_opus_chunk(frames: &[Option<Vec<u8>>], channels: u8) -> Result<Vec<u8>, String> {
    if frames.is_empty() {
        return Err("cannot build an Opus chunk without frames".to_owned());
    }
    if !(1..=2).contains(&channels) {
        return Err(format!("unsupported Opus channel count: {channels}"));
    }
    let mut out = Vec::new();
    {
        let mut writer = PacketWriter::new(&mut out);
        let mut head = Vec::with_capacity(19);
        head.extend_from_slice(b"OpusHead");
        head.push(1); // version
        head.push(channels);
        head.extend_from_slice(&0u16.to_le_bytes()); // pre-skip
        head.extend_from_slice(&OPUS_SAMPLE_RATE.to_le_bytes()); // input rate
        head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        head.push(0); // channel mapping family
        writer
            .write_packet(head, STREAM_SERIAL, PacketWriteEndInfo::EndPage, 0)
            .map_err(|err| format!("failed to write OpusHead: {err}"))?;

        let mut tags = Vec::new();
        tags.extend_from_slice(b"OpusTags");
        let vendor = b"discord-transcript";
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        tags.extend_from_slice(&0u32.to_le_bytes()); // no user comments
        writer
            .write_packet(tags, STREAM_SERIAL, PacketWriteEndInfo::EndPage, 0)
            .map_err(|err| format!("failed to write OpusTags: {err}"))?;

        let last = frames.len() - 1;
        for (index, frame) in frames.iter().enumerate() {
            let payload = match frame {
                Some(packet) if !packet.is_empty() => packet.clone(),
                _ => OPUS_SILENCE_FRAME.to_vec(),
            };
            let end = if index == last {
                PacketWriteEndInfo::EndStream
            } else {
                PacketWriteEndInfo::NormalPacket
            };
            let absgp = (index as u64 + 1) * OPUS_FRAME_SAMPLES;
            writer
                .write_packet(payload, STREAM_SERIAL, end, absgp)
                .map_err(|err| format!("failed to write Opus packet: {err}"))?;
        }
    }
    Ok(out)
}

/// Builds an Ogg/Opus chunk from received packets with wall-clock timestamps
/// (milliseconds). Gaps between packets are filled with silence frames so the
/// chunk length matches the timeline; packets that overlap in time (tick
/// jitter) are simply appended. Packets are stored exactly as received.
pub fn build_opus_chunk_from_timed_packets(
    packets: &[(u64, &[u8])],
    channels: u8,
) -> Result<Vec<u8>, String> {
    const FRAME_MS: u64 = OPUS_FRAME_SAMPLES * 1_000 / OPUS_SAMPLE_RATE as u64;
    /// Longest silence gap filled inside one chunk (matches the 24 h cap).
    const MAX_FILL_FRAMES: u64 = 24 * 3_600 * 1_000 / FRAME_MS;
    let mut sorted = packets.to_vec();
    sorted.sort_by_key(|(timestamp_ms, _)| *timestamp_ms);
    let Some(&(first_ms, _)) = sorted.first() else {
        return Err("cannot build an Opus chunk without packets".to_owned());
    };
    let mut frames: Vec<Option<Vec<u8>>> = Vec::with_capacity(sorted.len());
    let mut end_ms = first_ms;
    for (timestamp_ms, packet) in sorted {
        if timestamp_ms > end_ms {
            // Round to the nearest whole frame; the remainder is absorbed
            // because later gaps are measured against the running end.
            let fill = (timestamp_ms - end_ms + FRAME_MS / 2) / FRAME_MS;
            if fill > MAX_FILL_FRAMES {
                return Err("silence gap too large for one Opus chunk".to_owned());
            }
            frames.extend(std::iter::repeat_n(None, fill as usize));
            end_ms += fill * FRAME_MS;
        }
        frames.push(Some(packet.to_vec()));
        end_ms += FRAME_MS;
    }
    build_opus_chunk(&frames, channels)
}

/// Reads the stream length (samples per channel at 48 kHz) without decoding,
/// from the number of audio packets. Validates the headers on the way.
pub fn probe_opus_chunk_samples(bytes: &[u8]) -> Result<u64, String> {
    let mut reader = PacketReader::new(Cursor::new(bytes));
    let head = reader
        .read_packet_expected()
        .map_err(|err| format!("failed to read OpusHead: {err}"))?;
    if head.data.len() < 19 || &head.data[..8] != b"OpusHead" || head.data[8] != 1 {
        return Err("invalid OpusHead".to_owned());
    }
    let tags = reader
        .read_packet_expected()
        .map_err(|err| format!("failed to read OpusTags: {err}"))?;
    if tags.data.len() < 8 || &tags.data[..8] != b"OpusTags" {
        return Err("invalid OpusTags".to_owned());
    }
    let mut samples = 0u64;
    let mut packets = 0u64;
    while let Some(packet) = reader
        .read_packet()
        .map_err(|err| format!("failed to read Opus packet: {err}"))?
    {
        // Count each packet's real duration from its TOC; do not assume 20 ms.
        let count = opus2::packet::get_nb_samples(&packet.data, OPUS_SAMPLE_RATE)
            .map_err(|err| format!("invalid Opus packet: {err}"))?;
        samples = samples.saturating_add(count as u64);
        packets += 1;
    }
    if packets == 0 {
        return Err("Opus chunk contains no audio packets".to_owned());
    }
    Ok(samples)
}

/// Decodes an Ogg/Opus chunk to mono 16-bit little-endian PCM at 48 kHz.
/// Stereo is averaged to mono, matching how WAV chunks were stored.
/// `max_pcm_bytes` bounds memory for corrupt or hostile input.
pub fn decode_opus_chunk(bytes: &[u8], max_pcm_bytes: usize) -> Result<(u32, Vec<u8>), String> {
    let mut reader = PacketReader::new(Cursor::new(bytes));
    let head = reader
        .read_packet_expected()
        .map_err(|err| format!("failed to read OpusHead: {err}"))?;
    if head.data.len() < 19 || &head.data[..8] != b"OpusHead" || head.data[8] != 1 {
        return Err("invalid OpusHead".to_owned());
    }
    let channels = match head.data[9] {
        1 => Channels::Mono,
        2 => Channels::Stereo,
        other => return Err(format!("unsupported Opus channel count: {other}")),
    };
    let channel_count = head.data[9] as usize;
    if head.data[18] != 0 {
        return Err("unsupported Opus channel mapping family".to_owned());
    }
    let tags = reader
        .read_packet_expected()
        .map_err(|err| format!("failed to read OpusTags: {err}"))?;
    if tags.data.len() < 8 || &tags.data[..8] != b"OpusTags" {
        return Err("invalid OpusTags".to_owned());
    }

    let mut decoder = Decoder::new(OPUS_SAMPLE_RATE, channels)
        .map_err(|err| format!("failed to create Opus decoder: {err}"))?;
    let mut frame = vec![0i16; MAX_FRAME_SAMPLES * channel_count];
    let mut pcm = Vec::new();
    let mut packets = 0usize;
    while let Some(packet) = reader
        .read_packet()
        .map_err(|err| format!("failed to read Opus packet: {err}"))?
    {
        let samples = decoder
            .decode(&packet.data, &mut frame, false)
            .map_err(|err| format!("failed to decode Opus packet: {err}"))?;
        if pcm.len().saturating_add(samples * 2) > max_pcm_bytes {
            return Err(format!("decoded Opus audio exceeds {max_pcm_bytes} bytes"));
        }
        for index in 0..samples {
            let sample = if channel_count == 2 {
                let left = i32::from(frame[index * 2]);
                let right = i32::from(frame[index * 2 + 1]);
                ((left + right) / 2) as i16
            } else {
                frame[index]
            };
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        packets += 1;
    }
    if packets == 0 {
        return Err("Opus chunk contains no audio packets".to_owned());
    }
    Ok((OPUS_SAMPLE_RATE, pcm))
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus2::{Application, Encoder};

    fn encoded_tone(frames: usize) -> Vec<Option<Vec<u8>>> {
        let mut encoder =
            Encoder::new(OPUS_SAMPLE_RATE, Channels::Stereo, Application::Voip).expect("encoder");
        (0..frames)
            .map(|frame| {
                let mut pcm = Vec::with_capacity(960 * 2);
                for n in 0..960 {
                    let t = (frame * 960 + n) as f32 / OPUS_SAMPLE_RATE as f32;
                    let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 8_000.0) as i16;
                    pcm.push(s);
                    pcm.push(s);
                }
                Some(encoder.encode_vec(&pcm, 400).expect("encode"))
            })
            .collect()
    }

    #[test]
    fn round_trip_preserves_duration_and_signal() {
        let frames = encoded_tone(10);
        let chunk = build_opus_chunk(&frames, 2).unwrap();
        let (rate, pcm) = decode_opus_chunk(&chunk, usize::MAX).unwrap();
        assert_eq!(rate, 48_000);
        assert_eq!(pcm.len(), 10 * 960 * 2); // mono 16-bit
        let peak = pcm
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert!(peak > 2_000, "decoded tone should not be silent: {peak}");
        let raw_pcm_bytes = 10 * 960 * 2 * 2;
        assert!(chunk.len() < raw_pcm_bytes);
    }

    #[test]
    fn lost_frames_become_silence_and_keep_timeline() {
        let mut frames = encoded_tone(3);
        frames[1] = None;
        let chunk = build_opus_chunk(&frames, 2).unwrap();
        let (_, pcm) = decode_opus_chunk(&chunk, usize::MAX).unwrap();
        assert_eq!(pcm.len(), 3 * 960 * 2);
        // The codec's overlap lets the tone's tail ring into the start of the
        // silence frame, so judge the second half of that frame.
        let tail = &pcm[(960 + 480) * 2..2 * 960 * 2];
        let peak = tail
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert!(peak < 1_500, "lost frame should fade to silence: {peak}");
    }

    #[test]
    fn timed_packets_fill_gaps_with_silence() {
        let frames = encoded_tone(3);
        let packets: Vec<(u64, Vec<u8>)> = vec![
            (1_000, frames[0].clone().unwrap()),
            (1_020, frames[1].clone().unwrap()),
            // 100 ms of silence, then the next packet
            (1_140, frames[2].clone().unwrap()),
        ];
        let refs: Vec<(u64, &[u8])> = packets.iter().map(|(t, p)| (*t, p.as_slice())).collect();
        let chunk = build_opus_chunk_from_timed_packets(&refs, 2).unwrap();
        let samples = probe_opus_chunk_samples(&chunk).unwrap();
        // 2 packets + 5 filler frames + 1 packet = 8 frames = 160 ms
        assert_eq!(samples, 8 * OPUS_FRAME_SAMPLES);
        assert!(build_opus_chunk_from_timed_packets(&[], 2).is_err());
    }

    #[test]
    fn probe_matches_decoded_length() {
        let chunk = build_opus_chunk(&encoded_tone(7), 2).unwrap();
        let samples = probe_opus_chunk_samples(&chunk).unwrap();
        let (_, pcm) = decode_opus_chunk(&chunk, usize::MAX).unwrap();
        assert_eq!(samples * 2, pcm.len() as u64);
        assert!(probe_opus_chunk_samples(b"junk").is_err());
    }

    #[test]
    fn rejects_garbage_and_enforces_limit() {
        assert!(decode_opus_chunk(b"not ogg", usize::MAX).is_err());
        let chunk = build_opus_chunk(&encoded_tone(5), 2).unwrap();
        assert!(decode_opus_chunk(&chunk, 100).is_err());
        assert!(build_opus_chunk(&[], 2).is_err());
    }
}
