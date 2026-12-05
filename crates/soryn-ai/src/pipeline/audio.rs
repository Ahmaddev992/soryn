//! Log-mel spectrogram for the Whisper pipeline — pure Rust, no deps.
//!
//! Follows the Whisper front-end conventions (16 kHz mono, 25 ms window,
//! 10 ms hop, 80 mel bins in the Slaney scale, log-10 with an 8-dB
//! dynamic range), so the values are directly consumable by the
//! onnx-community/whisper ONNX exports.
//!
//! One deliberate deviation, documented in the crate README: the DFT is
//! a radix-2 FFT over a zero-padded 512-point window (Whisper itself
//! uses a 400-point non-power-of-two FFT). The spectrogram stays
//! [80, 3000] in the model's expected layout; the padded FFT shifts the
//! spectral estimate slightly but deterministically.

/// Target sample rate of the Whisper front-end.
pub const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Whisper's window: 25 ms (400 samples at 16 kHz).
const WINDOW_SIZE: usize = 400;
/// Whisper's hop: 10 ms (160 samples at 16 kHz).
const HOP_SIZE: usize = 160;
/// FFT size used here: the 400-sample window zero-padded to the next
/// power of two so a radix-2 FFT applies.
const FFT_SIZE: usize = 512;
/// Number of frequency bins the mel filterbank spans (`FFT_SIZE/2 + 1`,
/// of which the first `WINDOW_SIZE/2 + 1` carry the window's spectrum).
const SPECTRUM_BINS: usize = FFT_SIZE / 2 + 1;
/// Number of mel bins the Whisper encoder expects.
pub const N_MELS: usize = 80;
/// Whisper pads or trims every clip to exactly 30 s of audio. Public
/// since D4.3: the transcribe surface chunks long files at this
/// length — one Whisper clip per chunk, chunk-derived timestamps.
pub const CLIP_SAMPLES: usize = 30 * TARGET_SAMPLE_RATE as usize;
/// Whisper emits exactly 3000 frames for a 30 s clip.
pub const N_FRAMES: usize = 3000;

/// Log-mel spectrogram of mono PCM samples at any input sample rate.
///
/// Returns `N_MELS` rows of `N_FRAMES` frames (row-major `[mel][time]`),
/// resampled to 16 kHz and padded/trimmed to 30 s exactly as Whisper's
/// `pad_or_trim` does. The same input always produces the same output.
pub fn log_mel_spectrogram(samples: &[f32], sample_rate: u32) -> Vec<Vec<f32>> {
    let at_16k = if sample_rate == TARGET_SAMPLE_RATE {
        samples.to_vec()
    } else {
        linear_resample(samples, sample_rate, TARGET_SAMPLE_RATE)
    };

    let at_16k = pad_or_trim(&at_16k, CLIP_SAMPLES);
    let mel = mel_filterbank();
    let window = hann_window();
    // Only the first `WINDOW_SIZE/2 + 1` bins carry the real spectrum;
    // the mel filterbank spans exactly those.
    let useful_bins = WINDOW_SIZE / 2 + 1;

    let mut spectrogram = vec![vec![0.0_f32; N_FRAMES]; N_MELS];
    let mut energies = vec![0.0_f32; N_MELS];
    let mut re = vec![0.0_f32; FFT_SIZE];
    let mut im = vec![0.0_f32; FFT_SIZE];
    for frame in 0..N_FRAMES {
        let start = frame * HOP_SIZE;
        // Hann-window the frame into the zero-padded FFT buffer.
        for (n, value) in re.iter_mut().enumerate().take(WINDOW_SIZE) {
            *value = at_16k.get(start + n).copied().unwrap_or(0.0) * window[n];
        }
        im.iter_mut().for_each(|value| *value = 0.0);
        fft_in_place(&mut re, &mut im);

        for (mel_bin, filter_row) in mel.iter().enumerate() {
            let energy: f32 = filter_row[..useful_bins]
                .iter()
                .zip(&re[..useful_bins])
                .zip(&im[..useful_bins])
                .map(|((weight, re), im)| weight * (re * re + im * im))
                .sum();
            energies[mel_bin] = energy;
        }

        // Whisper front-end: log10, clamp to an 8-dB range below the
        // loudest bin, then rescale to roughly [-1, 1].
        let frame_mel: Vec<f32> = energies.iter().map(|e| e.max(1e-10).log10()).collect();
        let loudest = frame_mel.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        for (mel_bin, value) in frame_mel.iter().enumerate() {
            spectrogram[mel_bin][frame] = (value.max(loudest - 8.0) + 4.0) / 4.0;
        }
    }
    spectrogram
}

/// Clamp to exactly `target` samples: Whisper truncates longer clips and
/// zero-pads shorter ones (no repeating).
fn pad_or_trim(samples: &[f32], target: usize) -> Vec<f32> {
    let mut padded = samples.to_vec();
    padded.resize(target, 0.0);
    padded
}

/// Straight-line resampler for arbitrary input rates. Good enough as a
/// fallback for the pure-math tests; the feature-gated backend uses
/// `rubato`'s polyphase filter for quality. Deterministic. Public since
/// D4.3: the media decoder shares this one resampling path instead of
/// keeping its own copy.
pub fn linear_resample(samples: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || samples.is_empty() {
        return samples.to_vec();
    }
    let ratio = f64::from(to) / f64::from(from);
    let out_len = ((samples.len() as f64) * ratio).ceil() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src = i as f64 / ratio;
        let idx = src.floor() as usize;
        let frac = (src - idx as f64) as f32;
        let a = samples[idx.min(samples.len() - 1)];
        let b = samples[(idx + 1).min(samples.len() - 1)];
        out.push(a + (b - a) * frac);
    }
    out
}

/// In-place iterative radix-2 Cooley–Tukey FFT (`re`/`im` of length
/// `FFT_SIZE`). Deterministic: fixed twiddle table, fixed operation
/// order.
fn fft_in_place(re: &mut [f32], im: &mut [f32]) {
    debug_assert_eq!(re.len(), FFT_SIZE);
    debug_assert_eq!(im.len(), FFT_SIZE);

    // Bit-reversal permutation.
    let mut j = 0_usize;
    for i in 1..FFT_SIZE {
        let mut bit = FFT_SIZE >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    // Butterfly stages. Twiddle table holds exp(-i·τ·k/FFT_SIZE).
    let twiddles = twiddle_table();
    let mut size = 2;
    while size <= FFT_SIZE {
        let half = size / 2;
        let stride = FFT_SIZE / size;
        for start in (0..FFT_SIZE).step_by(size) {
            for k in 0..half {
                let (wr, wi) = twiddles[k * stride];
                let a = start + k;
                let b = a + half;
                let tr = re[b] * wr - im[b] * wi;
                let ti = re[b] * wi + im[b] * wr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        size *= 2;
    }
}

/// Precomputed `exp(-i·τ·k/FFT_SIZE)` for k in 0..FFT_SIZE/2.
fn twiddle_table() -> &'static [(f32, f32); FFT_SIZE / 2] {
    use std::sync::OnceLock;
    static TWIDDLES: OnceLock<[(f32, f32); FFT_SIZE / 2]> = OnceLock::new();
    TWIDDLES.get_or_init(|| {
        let mut twiddles = [(0.0_f32, 0.0_f32); FFT_SIZE / 2];
        for (k, pair) in twiddles.iter_mut().enumerate() {
            let angle = -std::f32::consts::TAU * k as f32 / FFT_SIZE as f32;
            *pair = (angle.cos(), angle.sin());
        }
        twiddles
    })
}

/// Precomputed Hann window over `WINDOW_SIZE` (periodic, as Whisper's
/// `stft` uses by default).
fn hann_window() -> &'static [f32; WINDOW_SIZE] {
    use std::sync::OnceLock;
    static WINDOW: OnceLock<[f32; WINDOW_SIZE]> = OnceLock::new();
    WINDOW.get_or_init(|| {
        let mut window = [0.0_f32; WINDOW_SIZE];
        for (n, value) in window.iter_mut().enumerate() {
            *value = 0.5 - 0.5 * (std::f32::consts::TAU * n as f32 / WINDOW_SIZE as f32).cos();
        }
        window
    })
}

/// Slaney-scale mel filterbank (librosa conventions, `norm="slaney"`):
/// linear frequency below 1 kHz, log above, triangular filters normalized
/// to constant area. `hann`+`slaney` is what the reference Whisper
/// `filters.npz` encodes.
fn mel_filterbank() -> &'static Vec<Vec<f32>> {
    use std::sync::OnceLock;
    static FILTERBANK: OnceLock<Vec<Vec<f32>>> = OnceLock::new();
    FILTERBANK.get_or_init(|| {
        const MEL_LINEAR_SPACING: f32 = 200.0 / 3.0; // mel per Hz below 1 kHz
        let log_step = 6.4_f32.ln() / 27.0;

        fn hz_to_mel(freq: f32, log_step: f32) -> f32 {
            if freq < 1000.0 {
                freq / MEL_LINEAR_SPACING
            } else {
                15.0 + (freq / 1000.0).ln() / log_step
            }
        }
        fn mel_to_hz(mel: f32, log_step: f32) -> f32 {
            if mel < 15.0 {
                mel * MEL_LINEAR_SPACING
            } else {
                1000.0 * ((mel - 15.0) * log_step).exp()
            }
        }

        // Edge frequencies of the 82 mel points spanning the spectrum.
        let mel_low = hz_to_mel(0.0, log_step);
        let mel_high = hz_to_mel(8000.0, log_step); // Nyquist at 16 kHz
        let mel_points: Vec<f32> = (0..N_MELS + 2)
            .map(|i| {
                mel_to_hz(
                    mel_low + (mel_high - mel_low) * i as f32 / (N_MELS + 1) as f32,
                    log_step,
                )
            })
            .collect();

        // Bin center frequencies for the padded FFT (Nyquist at 8 kHz).
        let bin_freqs: Vec<f32> = (0..SPECTRUM_BINS)
            .map(|b| b as f32 * 8000.0 / SPECTRUM_BINS as f32)
            .collect();

        let mut filters = vec![vec![0.0_f32; SPECTRUM_BINS]; N_MELS];
        for (mel_bin, filter) in filters.iter_mut().enumerate() {
            let left = mel_points[mel_bin];
            let center = mel_points[mel_bin + 1];
            let right = mel_points[mel_bin + 2];
            for (filter_bin, freq) in bin_freqs.iter().enumerate() {
                if *freq <= left || *freq >= right {
                    continue;
                }
                let slope = if *freq < center {
                    (freq - left) / (center - left)
                } else {
                    (right - freq) / (right - center)
                };
                // Slaney normalization: constant filter area in mel.
                filter[filter_bin] = 2.0 * slope / (right - left);
            }
        }
        filters
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 s of a 440 Hz sine at 16 kHz — the classic synthetic fixture.
    fn sine_440() -> Vec<f32> {
        (0..TARGET_SAMPLE_RATE as usize)
            .map(|n| (std::f32::consts::TAU * 440.0 * n as f32 / TARGET_SAMPLE_RATE as f32).sin())
            .collect()
    }

    #[test]
    fn sine_input_gives_the_whisper_spectrogram_shape() {
        let spectrogram = log_mel_spectrogram(&sine_440(), 16_000);
        assert_eq!(spectrogram.len(), N_MELS);
        for row in &spectrogram {
            assert_eq!(row.len(), N_FRAMES);
        }
    }

    #[test]
    fn same_input_same_spectrogram_bit_for_bit() {
        let a = log_mel_spectrogram(&sine_440(), 16_000);
        let b = log_mel_spectrogram(&sine_440(), 16_000);
        assert_eq!(a, b);
    }

    #[test]
    fn silence_is_one_flat_value_per_mel_bin() {
        let spectrogram = log_mel_spectrogram(&[0.0; 16_000], 16_000);
        for row in &spectrogram {
            for value in row {
                // log10(1e-10) = -10, clamped 8 dB below the row max
                // (itself -10), rescaled: (-10 + 4)/4 = -1.5.
                assert!((value - (-1.5)).abs() < 1e-5, "expected -1.5, got {value}");
            }
        }
    }

    #[test]
    fn tone_energy_lands_in_the_tone_region() {
        // 440 Hz sits below 1 kHz: its mel value is 440 / (200/3) ≈ 6.6,
        // so the loud bins are in the lowest fifth of the 80.
        let spectrogram = log_mel_spectrogram(&sine_440(), 16_000);
        let frame_energy_per_bin: Vec<f32> = spectrogram
            .iter()
            .map(|row| row.iter().sum::<f32>())
            .collect();
        let loud: f32 = frame_energy_per_bin[..20].iter().sum();
        let quiet: f32 = frame_energy_per_bin[40..].iter().sum();
        assert!(
            loud > quiet * 4.0,
            "low-region energy {loud} should dominate high-region {quiet}"
        );
    }

    #[test]
    fn resampling_to_16k_preserves_the_frame_count() {
        // 1 s of the same tone at 44.1 kHz: after resampling the
        // spectrogram must still be exactly [80, 3000].
        let at_44k: Vec<f32> = (0..44_100)
            .map(|n| (std::f32::consts::TAU * 440.0 * n as f32 / 44_100.0).sin())
            .collect();
        let spectrogram = log_mel_spectrogram(&at_44k, 44_100);
        assert_eq!(spectrogram.len(), N_MELS);
        assert_eq!(spectrogram[0].len(), N_FRAMES);
    }
}
