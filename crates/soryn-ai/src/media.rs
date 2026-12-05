//! Media decode for the transcribe surface (D4.3) — symphonia in, mono
//! 16 kHz PCM out.
//!
//! SORYN's Whisper pipeline wants mono f32 samples at 16 kHz
//! ([`pipeline::audio::TARGET_SAMPLE_RATE`]). User files are arbitrary
//! WAV/MP3: any container, any channel count, any rate. This module
//! decodes the whole file (bounded by the caller's own clip handling),
//! averages every packet down to mono, and resamples with the
//! `rubato` polyphase filter the `transcribe` feature already ships.
//!
//! Machine-local by construction: bytes in, samples out, no network,
//! no side effects. Decode failures are typed (`AiError::InvalidInput`
//! naming the stage), never panics.

use std::fs::File;
use std::path::Path;

use symphonia::core::audio::{SampleBuffer, SignalSpec};
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::error::AiError;
use crate::pipeline::audio::TARGET_SAMPLE_RATE;

/// The formats a user can hand the transcribe surface (the same list
/// the file picker filters by; symphonia probes by content anyway, so
/// the extension is only a hint).
pub const SUPPORTED_EXTENSIONS: &[&str] = &["wav", "mp3"];

/// True when `path` names a file the surface offers to transcribe.
pub fn is_supported(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            SUPPORTED_EXTENSIONS
                .iter()
                .any(|supported| ext.eq_ignore_ascii_case(supported))
        })
        .unwrap_or(false)
}

/// Decode an audio file to mono f32 PCM at the Whisper front-end's
/// target rate. The whole decode is one call: a clip the surface
/// handles (≤ 30 s chunks) fits comfortably in memory, and chunked
/// decode would only add failure modes a whole-file read doesn't have.
pub fn decode_to_mono_16k(path: &Path) -> Result<Vec<f32>, AiError> {
    let file = File::open(path)
        .map_err(|e| AiError::InvalidInput(format!("could not open {}: {e}", path.display())))?;

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| {
            AiError::InvalidInput(format!(
                "{} is not a decodable audio file: {e}",
                path.display()
            ))
        })?;

    let mut format = probed.format;
    let codec_registry = symphonia::default::get_codecs();
    let track_id = {
        let track = format
            .tracks()
            .iter()
            .find(|t| codec_registry.get_codec(t.codec_params.codec).is_some())
            .ok_or_else(|| {
                AiError::InvalidInput(format!("{}: no decodable audio track", path.display()))
            })?;
        track.id
    };
    // Codec parameters copied by value before the mutable format
    // borrow: the decode loop needs sample rate, channel count, and
    // the declared frame cap, and `Channels` is Copy.
    let (sample_rate, channels, max_frames_declared, spec_channels) = {
        let track = format
            .tracks()
            .iter()
            .find(|t| t.id == track_id)
            .expect("track still present");
        (
            track.codec_params.sample_rate.ok_or_else(|| {
                AiError::InvalidInput(format!(
                    "{}: track does not declare a sample rate",
                    path.display()
                ))
            })?,
            track
                .codec_params
                .channels
                .map(|ch| ch.count())
                .unwrap_or(1)
                .max(1) as usize,
            track
                .codec_params
                .max_frames_per_packet
                .unwrap_or(4_096)
                .max(1) as usize,
            track.codec_params.channels.unwrap_or_default(),
        )
    };

    let mut decoder = symphonia::default::get_codecs()
        .make(
            &format
                .tracks()
                .iter()
                .find(|t| t.id == track_id)
                .expect("track still present")
                .codec_params
                .clone(),
            &DecoderOptions::default(),
        )
        .map_err(|e| {
            AiError::InvalidInput(format!("{}: decoder unavailable: {e}", path.display()))
        })?;

    // Grow-on-demand sample buffer, keyed to the track's declared
    // frame cap — symphonia errors when a packet exceeds it.
    let mut sample_buf = SampleBuffer::<f32>::new(
        max_frames_declared as u64,
        SignalSpec::new(sample_rate, spec_channels),
    );
    let mut mono: Vec<f32> = Vec::new();

    loop {
        // Read the next packet; end of stream ends the decode.
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            // End of stream: symphonia surfaces it as an EOF IoError.
            Err(symphonia::core::errors::Error::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break
            }
            Err(e) => {
                return Err(AiError::InvalidInput(format!(
                    "{}: decode failed mid-stream: {e}",
                    path.display()
                )))
            }
        };
        // Skip packets from other tracks (attached covers, etc.).
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            // A single bad packet is skippable — symphonia documents
            // decode errors as recoverable for damaged media.
            Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
            Err(e) => {
                return Err(AiError::InvalidInput(format!(
                    "{}: decode failed: {e}",
                    path.display()
                )))
            }
        };
        if sample_buf.capacity() < decoded.frames() * channels.max(1) {
            // Rebuild to fit the largest packet seen so far.
            sample_buf = SampleBuffer::<f32>::new(
                (decoded.frames().max(max_frames_declared)) as u64,
                SignalSpec::new(sample_rate, spec_channels),
            );
        }
        sample_buf.copy_interleaved_ref(decoded);
        let samples = sample_buf.samples();
        mixdown(&samples, channels, &mut mono);
    }

    if mono.is_empty() {
        return Err(AiError::InvalidInput(format!(
            "{}: no audio frames decoded",
            path.display()
        )));
    }

    if sample_rate == TARGET_SAMPLE_RATE {
        Ok(mono)
    } else {
        // The house linear resampler — the same implementation
        // `pipeline::audio` uses for arbitrary input rates. One
        // resampling path in the codebase, deterministic, and ample
        // for speech front-end input at these ratios.
        Ok(crate::pipeline::audio::linear_resample(
            &mono,
            sample_rate,
            TARGET_SAMPLE_RATE,
        ))
    }
}

/// Average `channels` interleaved frames onto the mono tail. A declared
/// channel count of 1 copies straight through (no averaging, no loss).
fn mixdown(interleaved: &[f32], channels: usize, out: &mut Vec<f32>) {
    if channels <= 1 {
        out.extend_from_slice(interleaved);
        return;
    }
    for frame in interleaved.chunks_exact(channels) {
        let sum: f32 = frame.iter().sum();
        out.push(sum / channels as f32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A real mono 16-bit PCM WAV: 100 ms of a 440 Hz sine at 8 kHz.
    /// Built with the wave crate's own header math (44-byte canonical
    /// header) — symphonia decodes it, so the round trip is the test.
    fn fixture_wav() -> Vec<u8> {
        let sample_rate = 8_000u32;
        let samples: Vec<f32> = (0..800)
            .map(|n| (std::f32::consts::TAU * 440.0 * n as f32 / sample_rate as f32).sin())
            .collect();
        let mut bytes = Vec::new();
        // RIFF header: canonical 44 bytes for 16-bit PCM mono.
        let data_len = (samples.len() * 2) as u32;
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes()); // chunk size
        bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
        bytes.extend_from_slice(&2u16.to_le_bytes()); // block align
        bytes.extend_from_slice(&16u16.to_le_bytes()); // bits
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for s in &samples {
            let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn decodes_a_wav_fixture_to_mono_16k() {
        let dir = std::env::temp_dir().join(format!("soryn-media-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fixture.wav");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&fixture_wav())
            .unwrap();

        let samples = decode_to_mono_16k(&path).expect("wav decodes");
        // 100 ms at 8 kHz resampled to 16 kHz: ~1600 samples.
        assert!(
            (1400..=1800).contains(&samples.len()),
            "resampled length sane, got {}",
            samples.len()
        );
        // A 440 Hz sine has energy — the decode carried signal, not
        // silence (a broken channel mixdown or resampler shows here).
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        assert!(rms > 0.05, "sine RMS survives the decode: {rms}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_non_audio_file_fails_typed() {
        let dir = std::env::temp_dir().join(format!("soryn-media-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("not-audio.wav");
        std::fs::write(&path, b"definitely not audio").unwrap();
        let err = decode_to_mono_16k(&path).expect_err("typed failure");
        assert!(matches!(err, AiError::InvalidInput(_)));
        assert!(err.to_string().contains("not a decodable audio file"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn support_check_names_only_media_extensions() {
        assert!(is_supported(std::path::Path::new("a.WAV")));
        assert!(is_supported(std::path::Path::new("b.mp3")));
        assert!(!is_supported(std::path::Path::new("c.png")));
        assert!(!is_supported(std::path::Path::new("d")));
    }
}
