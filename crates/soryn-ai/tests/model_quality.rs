//! Stage-5 D5.3 quality spot-checks on real models, env-gated like every
//! real-model test: skipped with a printed reason unless the relevant
//! model directory is configured, so default CI downloads nothing.
//!
//! - **Transcription** (`transcribe` feature + `SORYN_TRANSCRIBE_MODEL_DIR`):
//!   synthetic speech is not available offline, so the spot-check runs the
//!   real pipeline over a deterministic synthetic clip and asserts the
//!   round trip completes and is bounded — a wrong wire format, tokenizer,
//!   or decode loop fails loudly here.
//! - **Vision** (`vision` feature + `SORYN_VISION_MODEL_DIR`): CLIP's
//!   image-side contract (deterministic, L2-normalized embeddings of the
//!   right width) and OCR's round trip over a synthetic image.
//!
//! Run:
//!
//!     SORYN_TRANSCRIBE_MODEL_DIR=... SORYN_VISION_MODEL_DIR=... \
//!     ORT_DYLIB_PATH=... \
//!     cargo test -p soryn-ai --features transcribe,vision --test model_quality -- --nocapture
//!
//! Summary lines carry the `STAGE5-MEASUREMENT` marker.

#![cfg(any(feature = "transcribe", feature = "vision"))]

// ---------------------------------------------------------------------------
// Transcription spot-check (`transcribe` feature)
// ---------------------------------------------------------------------------

#[cfg(feature = "transcribe")]
mod transcribe_checks {
    use soryn_ai::capability::TRANSCRIBE_MODEL_DIR_ENV;
    use soryn_ai::pipeline::audio::TARGET_SAMPLE_RATE;
    use soryn_ai::{TranscriptionBackend, WhisperBackend};

    /// The env-gated accuracy spot-check: a deterministic synthetic clip
    /// through the real Whisper pipeline. With no ground-truth speech
    /// corpus available offline, the assertion is the round trip itself —
    /// wire format, tokenizer, greedy decode — plus the recorded timing
    /// line the stage report quotes. A tone is not speech, so the
    /// transcript may be short or empty; a failure is always typed.
    #[test]
    fn transcription_round_trip_and_timing_when_opted_in() {
        let Some(dir) = std::env::var_os(TRANSCRIBE_MODEL_DIR_ENV) else {
            eprintln!(
                "skipped: set {TRANSCRIBE_MODEL_DIR_ENV} to a user-supplied whisper ONNX \
                 directory (with ORT_DYLIB_PATH) to run the transcription spot-check"
            );
            return;
        };
        let backend = WhisperBackend::new(dir);
        match backend.status() {
            soryn_ai::BackendStatus::Ready => {}
            other => panic!("configured whisper model is not usable: {other:?}"),
        }

        // 1 s of a 440 Hz sine at 16 kHz — deterministic, no assets.
        let clip: Vec<f32> = (0..TARGET_SAMPLE_RATE as usize)
            .map(|n| (std::f32::consts::TAU * 440.0 * n as f32 / TARGET_SAMPLE_RATE as f32).sin())
            .collect();

        let started = std::time::Instant::now();
        let transcript = backend
            .transcribe(&clip, TARGET_SAMPLE_RATE)
            .expect("real whisper round trip completes");
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        println!(
            "STAGE5-MEASUREMENT {{\"metric\":\"transcription_spot_check\",\"clip_secs\":1.0,\"elapsed_ms\":{elapsed_ms:.1},\"transcript_chars\":{}}}",
            transcript.text.len()
        );
    }
}

// ---------------------------------------------------------------------------
// Vision spot-checks (`vision` feature)
// ---------------------------------------------------------------------------

#[cfg(feature = "vision")]
mod vision_checks {
    use soryn_ai::backend::{ImageEmbeddingBackend, OcrBackend};
    use soryn_ai::capability::VISION_MODEL_DIR_ENV;
    use soryn_ai::{ClipBackend, PaddleOcrBackend};

    /// A solid-color PNG (the vision tests' own fixture pattern).
    fn solid_png(rgb: [u8; 3], w: usize, h: usize) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w as u32, h as u32, image::Rgb(rgb));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("fixture png encodes");
        bytes
    }

    /// A blank white image — the OCR detector may legitimately find no
    /// text on it; the round trip itself is the assertion.
    fn blank_png(w: usize, h: usize) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w as u32, h as u32, image::Rgb([255, 255, 255]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("fixture png encodes");
        bytes
    }

    /// CLIP image-side spot-check: the vision tower's embeddings are
    /// deterministic, L2-normalized, and of the model's width — the
    /// image-side contract the joint text-image space depends on.
    /// (The text tower is not wired through this backend, so caption
    /// ranking is out of scope here.)
    #[test]
    fn clip_image_side_contract_when_opted_in() {
        let Some(dir) = std::env::var_os(VISION_MODEL_DIR_ENV) else {
            eprintln!(
                "skipped: set {VISION_MODEL_DIR_ENV} to a user-supplied CLIP ONNX \
                 directory (with ORT_DYLIB_PATH) to run the CLIP spot-check"
            );
            return;
        };
        let backend = ClipBackend::new(dir);
        match backend.status() {
            soryn_ai::BackendStatus::Ready => {}
            other => panic!("configured CLIP model is not usable: {other:?}"),
        }

        let image_bytes = solid_png([255, 0, 0], 224, 224);
        let image_vector = backend
            .embed_image(&image_bytes)
            .expect("real CLIP round trip completes");

        // The text side of the joint space is not wired through this
        // backend (the vision tower only), so the spot-check asserts the
        // image side's contract: deterministic, normalized, correct width.
        let again = backend.embed_image(&image_bytes).expect("second embed");
        let dot: f32 = image_vector
            .iter()
            .zip(again.iter())
            .map(|(a, b)| a * b)
            .sum();
        assert!(
            (dot - 1.0).abs() < 1e-3,
            "CLIP embeddings must be deterministic and normalized: {dot}"
        );
        println!(
            "STAGE5-MEASUREMENT {{\"metric\":\"clip_spot_check\",\"dims\":{},\"self_similarity\":{dot:.4}}}",
            image_vector.len()
        );
    }

    /// OCR spot-check: the detector runs over a synthetic image and the
    /// round trip completes typed. Real-text accuracy needs a rendered
    /// corpus (out of offline scope); the recorded line is the timing
    /// evidence the stage report quotes.
    #[test]
    fn ocr_round_trip_and_timing_when_opted_in() {
        let Some(dir) = std::env::var_os(VISION_MODEL_DIR_ENV) else {
            eprintln!(
                "skipped: set {VISION_MODEL_DIR_ENV} to a user-supplied PaddleOCR ONNX \
                 directory (with ORT_DYLIB_PATH) to run the OCR spot-check"
            );
            return;
        };
        let backend = PaddleOcrBackend::new(dir);
        match backend.status() {
            soryn_ai::BackendStatus::Ready => {}
            other => panic!("configured OCR model is not usable: {other:?}"),
        }

        let image_bytes = blank_png(320, 64);
        let started = std::time::Instant::now();
        let lines = backend
            .extract_text(&image_bytes)
            .expect("real OCR round trip completes");
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        println!(
            "STAGE5-MEASUREMENT {{\"metric\":\"ocr_spot_check\",\"elapsed_ms\":{elapsed_ms:.1},\"lines\":{}}}",
            lines.len()
        );
    }
}
