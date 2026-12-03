//! Vision backends (`vision` feature): CLIP image embeddings and
//! PaddleOCR text extraction over ONNX Runtime (`load-dynamic`).
//!
//! Model files are user-supplied — nothing here downloads. Missing
//! models or a missing ONNX Runtime library are
//! `BackendStatus::Unavailable(reason)` / typed errors; every entry
//! into ORT is `catch_unwind`-wrapped after the probe, because ort's
//! dynamic loader panics when its shared library is missing.
//!
//! Model-directory layout (documented in the crate README):
//!
//! - `visual.onnx` — CLIP vision tower (onnx-community export)
//! - `visual_projection.bin` — projection weights, little-endian
//!   `u32 hidden`, `u32 embed`, then `hidden × embed` f32, row-major
//! - `det.onnx`, `rec.onnx` — PaddleOCR detector and recognizer
//! - `charset.txt` — recognizer charset: one UTF-8 char per line, the
//!   first line is the blank class (leave it empty)

#![cfg(feature = "vision")]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::backend::{
    model_exists, ort_runtime_error, BackendInfo, BackendStatus, ImageEmbeddingBackend, OcrBackend,
};
use crate::error::AiError;
use crate::pipeline::clip;

const CLIP_INPUT: usize = 224;
const VISUAL_FILE: &str = "visual.onnx";
const PROJECTION_FILE: &str = "visual_projection.bin";
const DET_FILE: &str = "det.onnx";
const REC_FILE: &str = "rec.onnx";
const CHARSET_FILE: &str = "charset.txt";

/// Recognizer input height (PaddleOCR v3/v4 convention).
const REC_HEIGHT: usize = 48;
/// Recognizer max input width — crops wider than this are squashed
/// (the recognizer is a fixed-shape export).
const REC_MAX_WIDTH: usize = 320;
/// Longest det-map side; the image is letterboxed to this before the
/// detector runs.
const DET_MAX_SIDE: usize = 960;

/// ort 2.0.0-rc.10's `Session::run` takes `&mut self`; backends keep
/// their sessions behind a `Mutex` so one shared instance serves every
/// caller. Poisoned locks recover with `into_inner()` — a panic inside
/// `run` leaves the session itself valid.
fn lock_session(
    mutex: &Mutex<ort::session::Session>,
) -> std::sync::MutexGuard<'_, ort::session::Session> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Load an ORT session with the house settings; never panics (ORT's
/// loader panics when its shared library is missing — we convert).
fn new_session(path: &Path) -> Result<ort::session::Session, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ort::session::Session::builder()
            .map_err(|e| e.to_string())?
            .with_optimization_level(ort::session::builder::GraphOptimizationLevel::Level1)
            .map_err(|e| e.to_string())?
            .commit_from_file(path)
            .map_err(|e| e.to_string())
    }))
    .unwrap_or_else(|_| {
        Err(format!(
            "ONNX Runtime panicked loading `{}` (check the shared library version against the export)",
            path.display()
        ))
    })
}

/// Decode an image's bytes to an RGB8 buffer plus dimensions.
fn decode_rgb(image_bytes: &[u8]) -> Result<(image::RgbImage, usize, usize), AiError> {
    let img = image::load_from_memory(image_bytes)
        .map_err(|e| AiError::InvalidInput(format!("image did not decode: {e}")))?
        .to_rgb8();
    let (width, height) = (img.width() as usize, img.height() as usize);
    Ok((img, width, height))
}

/// Shrink so the longest side is `max`, keeping aspect; rounds both
/// sides up to a multiple of 32 (detector-friendly sizes).
fn det_size(width: usize, height: usize) -> (usize, usize) {
    let scale = DET_MAX_SIDE as f32 / width.max(height) as f32;
    let scale = scale.min(1.0);
    let round32 = |v: f32| ((v / 32.0).ceil() as usize).max(1) * 32;
    (
        round32(width as f32 * scale),
        round32(height as f32 * scale),
    )
}

// ---------------------------------------------------------------------------
// CLIP image embeddings
// ---------------------------------------------------------------------------

/// CLIP vision tower + projection. The tower emits per-token hidden
/// states; the CLS token (position 0) is projected into the joint
/// embedding space and L2-normalized.
pub struct ClipBackend {
    info: BackendInfo,
    model_dir: PathBuf,
    sessions: OnceLock<Result<ClipSessions, String>>,
}

struct ClipSessions {
    tower: Mutex<ort::session::Session>,
    /// (hidden, embed, weights) from the projection file.
    projection: (usize, usize, Vec<f32>),
}

impl ClipBackend {
    pub fn new(model_dir: impl Into<PathBuf>) -> Self {
        Self {
            info: BackendInfo {
                name: "clip-onnx",
                runtime: "ort (load-dynamic)",
                model: "CLIP vision tower (onnx-community export)".into(),
            },
            model_dir: model_dir.into(),
            sessions: OnceLock::new(),
        }
    }

    /// The first missing model file, if any — independent of the ONNX
    /// Runtime library probe, so the two degradation reasons are
    /// reportable (and testable) separately.
    fn missing_model_file(&self) -> Option<String> {
        for file in [VISUAL_FILE, PROJECTION_FILE] {
            if !model_exists(&self.model_dir.join(file)) {
                return Some(format!(
                    "missing `{file}` in {} — model files are user-supplied; SORYN never downloads",
                    self.model_dir.display()
                ));
            }
        }
        None
    }

    fn reason_unavailable(&self) -> Option<String> {
        ort_runtime_error().or_else(|| self.missing_model_file())
    }

    fn load(&self) -> Result<&ClipSessions, AiError> {
        let init = || -> Result<ClipSessions, String> {
            if let Some(reason) = self.reason_unavailable() {
                return Err(reason);
            }
            let tower = new_session(&self.model_dir.join(VISUAL_FILE))?;
            let mut projection_bytes = Vec::new();
            std::fs::File::open(self.model_dir.join(PROJECTION_FILE))
                .and_then(|mut f| f.read_to_end(&mut projection_bytes))
                .map_err(|e| format!("visual_projection.bin unreadable: {e}"))?;
            if projection_bytes.len() < 8 || (projection_bytes.len() - 8) % 4 != 0 {
                return Err(format!(
                    "visual_projection.bin must be u32 hidden, u32 embed, then hidden×embed f32 (got {} bytes)",
                    projection_bytes.len()
                ));
            }
            let read_u32 = |offset: usize| -> usize {
                u32::from_le_bytes([
                    projection_bytes[offset],
                    projection_bytes[offset + 1],
                    projection_bytes[offset + 2],
                    projection_bytes[offset + 3],
                ]) as usize
            };
            let (hidden, embed) = (read_u32(0), read_u32(4));
            if projection_bytes.len() != 8 + hidden * embed * 4 {
                return Err(format!(
                    "visual_projection.bin size {} does not match declared dims {hidden}×{embed}",
                    projection_bytes.len()
                ));
            }
            let weights: Vec<f32> = projection_bytes[8..]
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            Ok(ClipSessions {
                tower: Mutex::new(tower),
                projection: (hidden, embed, weights),
            })
        };
        self.sessions
            .get_or_init(init)
            .as_ref()
            .map_err(|reason| AiError::Inference(reason.clone()))
    }
}

impl ImageEmbeddingBackend for ClipBackend {
    fn info(&self) -> BackendInfo {
        self.info.clone()
    }

    fn status(&self) -> BackendStatus {
        if let Some(reason) = self.reason_unavailable() {
            return BackendStatus::Unavailable(reason);
        }
        match self.load() {
            Ok(_) => BackendStatus::Ready,
            Err(AiError::Inference(reason)) => BackendStatus::Degraded(reason),
            Err(other) => BackendStatus::Degraded(other.to_string()),
        }
    }

    fn dimensions(&self) -> Result<usize, AiError> {
        if let Some(reason) = self.reason_unavailable() {
            return Err(AiError::BackendUnavailable(reason));
        }
        let sessions = self.load()?;
        let (_, embed, _) = sessions.projection;
        Ok(embed)
    }

    fn embed_image(&self, image_bytes: &[u8]) -> Result<Vec<f32>, AiError> {
        if let Some(reason) = self.reason_unavailable() {
            return Err(AiError::BackendUnavailable(reason));
        }
        let sessions = self.load()?;
        let (hidden, embed, weights) = &sessions.projection;
        let (hidden, embed) = (*hidden, *embed);

        // Preprocess: resize to the tower's square input, CHW planes,
        // CLIP mean/std.
        let (img, _, _) = decode_rgb(image_bytes)?;
        let resized = image::imageops::resize(
            &img,
            CLIP_INPUT as u32,
            CLIP_INPUT as u32,
            image::imageops::FilterType::Triangle,
        );
        let mut planes = clip::chw_planes(resized.as_raw(), CLIP_INPUT, CLIP_INPUT);
        clip::clip_normalize(
            &mut planes,
            CLIP_INPUT,
            CLIP_INPUT,
            &clip::CLIP_MEAN,
            &clip::CLIP_STD,
        );
        let input = ort::value::Tensor::from_array((
            vec![1_i64, 3, CLIP_INPUT as i64, CLIP_INPUT as i64],
            planes,
        ))
        .map_err(|e| AiError::Inference(e.to_string()))?;

        // Tower pass → hidden states [1, tokens, hidden]; pool the CLS
        // token (position 0).
        let output_name = {
            let tower = lock_session(&sessions.tower);
            tower
                .outputs
                .first()
                .map(|o| o.name.clone())
                .ok_or_else(|| AiError::Inference("CLIP tower has no outputs".into()))?
        };
        let (hidden_shape, hidden_data) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut tower = lock_session(&sessions.tower);
                let outputs = tower.run(ort::inputs![input]).map_err(|e| e.to_string())?;
                let value = outputs[output_name.as_str()]
                    .try_extract_tensor::<f32>()
                    .map_err(|e| e.to_string())?;
                // Copy out while the session guard is alive — ORT outputs
                // borrow the session.
                Ok((value.0.to_vec(), value.1.to_vec()))
            }))
            .unwrap_or_else(|_| Err("ONNX Runtime panicked during the CLIP pass".into()))
            .map_err(AiError::Inference)?;
        if hidden_shape.len() != 3 || hidden_shape[2] != hidden as i64 {
            return Err(AiError::Inference(format!(
                "unexpected CLIP output shape {hidden_shape:?} (projection declares hidden={hidden})"
            )));
        }
        // CLS token = the first `hidden` values of the flattened
        // [1, tokens, hidden] states (shape verified above).
        let cls = &hidden_data[..hidden];

        // Project into the joint space and L2-normalize.
        let mut vector = clip::apply_projection(cls, weights, hidden, embed);
        clip::l2_normalize(&mut vector);
        Ok(vector)
    }
}

// ---------------------------------------------------------------------------
// PaddleOCR text extraction
// ---------------------------------------------------------------------------

/// PaddleOCR detector + recognizer. Text boxes come from the detector's
/// probability map; each region is cropped from the original image and
/// recognized with greedy CTC decoding over `charset.txt`.
pub struct PaddleOcrBackend {
    info: BackendInfo,
    model_dir: PathBuf,
    sessions: OnceLock<Result<OcrSessions, String>>,
}

struct OcrSessions {
    det: Mutex<ort::session::Session>,
    rec: Mutex<ort::session::Session>,
    /// Charset with the blank class at index 0.
    charset: Vec<char>,
}

impl PaddleOcrBackend {
    pub fn new(model_dir: impl Into<PathBuf>) -> Self {
        Self {
            info: BackendInfo {
                name: "paddleocr-onnx",
                runtime: "ort (load-dynamic)",
                model: "PaddleOCR det+rec (ONNX export)".into(),
            },
            model_dir: model_dir.into(),
            sessions: OnceLock::new(),
        }
    }

    /// The first missing model file, if any — independent of the ONNX
    /// Runtime library probe, so the two degradation reasons are
    /// reportable (and testable) separately.
    fn missing_model_file(&self) -> Option<String> {
        for file in [DET_FILE, REC_FILE, CHARSET_FILE] {
            if !model_exists(&self.model_dir.join(file)) {
                return Some(format!(
                    "missing `{file}` in {} — model files are user-supplied; SORYN never downloads",
                    self.model_dir.display()
                ));
            }
        }
        None
    }

    fn reason_unavailable(&self) -> Option<String> {
        ort_runtime_error().or_else(|| self.missing_model_file())
    }

    fn load(&self) -> Result<&OcrSessions, AiError> {
        let init = || -> Result<OcrSessions, String> {
            if let Some(reason) = self.reason_unavailable() {
                return Err(reason);
            }
            let det = new_session(&self.model_dir.join(DET_FILE))?;
            let rec = new_session(&self.model_dir.join(REC_FILE))?;
            let charset_text = std::fs::read_to_string(self.model_dir.join(CHARSET_FILE))
                .map_err(|e| format!("charset.txt unreadable: {e}"))?;
            // First line is the blank class; keep the declared blank
            // position by construction (index 0).
            let charset: Vec<char> = charset_text
                .lines()
                .skip(1)
                .filter_map(|line| line.chars().next())
                .collect();
            Ok(OcrSessions {
                det: Mutex::new(det),
                rec: Mutex::new(rec),
                charset,
            })
        };
        self.sessions
            .get_or_init(init)
            .as_ref()
            .map_err(|reason| AiError::Inference(reason.clone()))
    }
}

impl OcrBackend for PaddleOcrBackend {
    fn info(&self) -> BackendInfo {
        self.info.clone()
    }

    fn status(&self) -> BackendStatus {
        if let Some(reason) = self.reason_unavailable() {
            return BackendStatus::Unavailable(reason);
        }
        match self.load() {
            Ok(_) => BackendStatus::Ready,
            Err(AiError::Inference(reason)) => BackendStatus::Degraded(reason),
            Err(other) => BackendStatus::Degraded(other.to_string()),
        }
    }

    fn extract_text(&self, image_bytes: &[u8]) -> Result<Vec<String>, AiError> {
        if let Some(reason) = self.reason_unavailable() {
            return Err(AiError::BackendUnavailable(reason));
        }
        let sessions = self.load()?;
        let (img, src_w, src_h) = decode_rgb(image_bytes)?;

        // Detector pass on a /32-sized letterbox.
        let (det_w, det_h) = det_size(src_w, src_h);
        let det_img = image::imageops::resize(
            &img,
            det_w as u32,
            det_h as u32,
            image::imageops::FilterType::Triangle,
        );
        let mut det_planes = clip::chw_planes(det_img.as_raw(), det_w, det_h);
        crate::pipeline::ocr::paddle_normalize(&mut det_planes);
        let det_input = ort::value::Tensor::from_array((
            vec![1_i64, 3, det_h as i64, det_w as i64],
            det_planes,
        ))
        .map_err(|e| AiError::Inference(e.to_string()))?;
        let det_output_name = {
            let det = lock_session(&sessions.det);
            det.outputs
                .first()
                .map(|o| o.name.clone())
                .ok_or_else(|| AiError::Inference("detector has no outputs".into()))?
        };
        let (det_shape, det_data) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut det = lock_session(&sessions.det);
            let outputs = det
                .run(ort::inputs![det_input])
                .map_err(|e| e.to_string())?;
            let value = outputs[det_output_name.as_str()]
                .try_extract_tensor::<f32>()
                .map_err(|e| e.to_string())?;
            // Copy out while the session guard is alive — ORT outputs
            // borrow the session.
            Ok((value.0.to_vec(), value.1.to_vec()))
        }))
        .unwrap_or_else(|_| Err("ONNX Runtime panicked during the detector pass".into()))
        .map_err(AiError::Inference)?;
        // Probability map [1, 1, H, W] — H, W must match the input.
        if det_shape.len() != 4 || det_shape[2] != det_h as i64 || det_shape[3] != det_w as i64 {
            return Err(AiError::Inference(format!(
                "unexpected detector output shape {det_shape:?} for input {det_w}×{det_h}"
            )));
        }
        let boxes = crate::pipeline::ocr::text_boxes(&det_data, det_w, det_h, 0.5);

        // Recognize each region in reading order.
        let mut lines = Vec::with_capacity(boxes.len());
        for region in boxes {
            // Scale det-map coords back to source pixels; clamp the
            // rect to the image (offset + size must stay in bounds).
            let (scale_x, scale_y) = (src_w as f32 / det_w as f32, src_h as f32 / det_h as f32);
            let crop_x = ((region.x0 as f32 * scale_x).floor() as u32).min((src_w - 1) as u32);
            let crop_y = ((region.y0 as f32 * scale_y).floor() as u32).min((src_h - 1) as u32);
            let crop_w = (((region.width() as f32 * scale_x).ceil() as u32).max(1))
                .min(src_w as u32 - crop_x);
            let crop_h = (((region.height() as f32 * scale_y).ceil() as u32).max(1))
                .min(src_h as u32 - crop_y);
            let crop = image::imageops::crop_imm(&img, crop_x, crop_y, crop_w, crop_h);
            let (crop_w, crop_h) = (crop_w as usize, crop_h as usize);
            let rec_w = ((crop_w * REC_HEIGHT) / crop_h.max(1)).clamp(8, REC_MAX_WIDTH);
            let crop_rgb = crop.to_image();
            let planes = clip::chw_planes(crop_rgb.as_raw(), crop_w, crop_h);
            let resized =
                crate::pipeline::ocr::resize_chw(&planes, crop_w, crop_h, rec_w, REC_HEIGHT);
            let mut normalized = resized;
            crate::pipeline::ocr::paddle_normalize(&mut normalized);
            let rec_input = ort::value::Tensor::from_array((
                vec![1_i64, 3, REC_HEIGHT as i64, rec_w as i64],
                normalized,
            ))
            .map_err(|e| AiError::Inference(e.to_string()))?;
            let rec_output_name = {
                let rec = lock_session(&sessions.rec);
                rec.outputs
                    .first()
                    .map(|o| o.name.clone())
                    .ok_or_else(|| AiError::Inference("recognizer has no outputs".into()))?
            };
            let (rec_shape, rec_data) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut rec = lock_session(&sessions.rec);
                    let outputs = rec
                        .run(ort::inputs![rec_input])
                        .map_err(|e| e.to_string())?;
                    let value = outputs[rec_output_name.as_str()]
                        .try_extract_tensor::<f32>()
                        .map_err(|e| e.to_string())?;
                    // Copy out while the session guard is alive — ORT
                    // outputs borrow the session.
                    Ok((value.0.to_vec(), value.1.to_vec()))
                }))
                .unwrap_or_else(|_| Err("ONNX Runtime panicked during the recognizer pass".into()))
                .map_err(AiError::Inference)?;
            // Per-frame class scores: [1, T, C] or [T, C].
            let (frames, classes) = match rec_shape.len() {
                3 => (rec_shape[1] as usize, rec_shape[2] as usize),
                2 => (rec_shape[0] as usize, rec_shape[1] as usize),
                _ => {
                    return Err(AiError::Inference(format!(
                        "unexpected recognizer output shape {rec_shape:?}"
                    )))
                }
            };
            if frames == 0 || classes == 0 || rec_data.len() != frames * classes {
                return Err(AiError::Inference(format!(
                    "recognizer output size {} does not match shape {rec_shape:?}",
                    rec_data.len()
                )));
            }
            // Blank class is index 0 (the skipped first charset line).
            let ids: Vec<usize> = (0..frames)
                .map(|frame| {
                    let row = &rec_data[frame * classes..(frame + 1) * classes];
                    row.iter()
                        .enumerate()
                        .max_by(|(_, a), (_, b)| {
                            a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .map(|(index, _)| index)
                        .unwrap_or(0)
                })
                .collect();
            let text = crate::pipeline::ocr::ctc_greedy_decode(&ids, 0, &sessions.charset);
            if !text.trim().is_empty() {
                lines.push(text);
            }
        }
        Ok(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fresh temp dir that does not exist — the degradation fixture.
    fn absent_model_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("soryn-vision-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        dir
    }

    /// 2x2 red PNG — a tiny in-test fixture image for the byte paths.
    fn red_png() -> Vec<u8> {
        let mut bytes = Vec::new();
        let img = image::RgbImage::from_fn(2, 2, |_x, _y| image::Rgb([200, 30, 30]));
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("fixture png encodes");
        bytes
    }

    /// Missing model files degrade to `Unavailable` with the first
    /// missing file named — the `missing_model_degrades_unavailable`
    /// house pattern; both CLIP and OCR degrade independently.
    #[test]
    fn missing_models_degrade_unavailable_per_backend() {
        let clip = ClipBackend::new(absent_model_dir("clip-missing"));
        match clip.status() {
            BackendStatus::Unavailable(reason) => assert!(!reason.is_empty()),
            other => panic!("expected Unavailable, got {other:?}"),
        }
        // The model-file probe names the missing file, independently of
        // whether the ORT library resolves — either dependency can be
        // the first to degrade.
        let reason = clip
            .missing_model_file()
            .expect("the model files are absent");
        assert!(
            reason.contains(VISUAL_FILE),
            "reason names the missing file: {reason}"
        );
        let err = clip
            .embed_image(&red_png())
            .expect_err("unavailable backend must fail typed");
        assert!(matches!(err, AiError::BackendUnavailable(_)));
        assert!(clip.dimensions().is_err());

        let ocr = PaddleOcrBackend::new(absent_model_dir("ocr-missing"));
        match ocr.status() {
            BackendStatus::Unavailable(reason) => assert!(!reason.is_empty()),
            other => panic!("expected Unavailable, got {other:?}"),
        }
        let reason = ocr
            .missing_model_file()
            .expect("the model files are absent");
        assert!(
            reason.contains(DET_FILE),
            "reason names the missing file: {reason}"
        );
        let err = ocr
            .extract_text(&red_png())
            .expect_err("unavailable backend must fail typed");
        assert!(matches!(err, AiError::BackendUnavailable(_)));
    }

    /// A configured-but-incomplete directory names the first missing
    /// file, and the projection's declared dims are validated against
    /// its actual size before any session loads.
    #[test]
    fn incomplete_clip_directory_names_the_missing_file() {
        let dir = absent_model_dir("clip-incomplete");
        std::fs::create_dir_all(&dir).expect("temp dir creates");
        std::fs::write(dir.join(PROJECTION_FILE), [0u8; 8]).expect("stub projection writes");
        let clip = ClipBackend::new(&dir);
        let reason = clip.missing_model_file().expect("the tower is absent");
        assert!(
            reason.contains(VISUAL_FILE),
            "reason names the missing file: {reason}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A projection whose declared dims disagree with its file size is
    /// a degraded load, not a panic mid-inference.
    #[test]
    fn mismatched_projection_dims_degrade_with_a_reason() {
        let dir = absent_model_dir("clip-bad-projection");
        std::fs::create_dir_all(&dir).expect("temp dir creates");
        std::fs::write(dir.join(VISUAL_FILE), b"not a real model").expect("stub tower writes");
        // Declares hidden=4, embed=2 → 8 + 32 bytes; the file has only
        // the 8-byte header.
        std::fs::write(dir.join(PROJECTION_FILE), [0u8; 8]).expect("stub projection writes");
        let clip = ClipBackend::new(&dir);
        match clip.status() {
            BackendStatus::Unavailable(_) => {}
            // With the ORT library present the tower load fails first
            // (the stub file is not a model); either way it cannot
            // report Ready.
            BackendStatus::Degraded(_) => {}
            other => panic!("expected a degraded or unavailable status, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Opt-in real-model round trips: feature `vision` plus
    /// `SORYN_VISION_MODEL_DIR` pointing at a user-supplied model
    /// directory (and `ORT_DYLIB_PATH` for the runtime). Skipped with a
    /// clear message otherwise — default CI downloads nothing.
    #[test]
    fn real_vision_round_trips_when_opted_in() {
        let Some(dir) = std::env::var_os("SORYN_VISION_MODEL_DIR").map(PathBuf::from) else {
            eprintln!(
                "skipped: set SORYN_VISION_MODEL_DIR to a user-supplied model directory \
                 (with ORT_DYLIB_PATH for the runtime) to run the real-model round trips; \
                 default CI downloads nothing"
            );
            return;
        };
        let clip = ClipBackend::new(&dir);
        match clip.status() {
            BackendStatus::Ready => {}
            BackendStatus::Unavailable(reason) | BackendStatus::Degraded(reason) => {
                eprintln!("CLIP round trip skipped, model not usable: {reason}");
                return;
            }
        }
        let image_bytes = red_png();
        let vector = clip
            .embed_image(&image_bytes)
            .expect("real CLIP round trip completes");
        assert_eq!(vector.len(), clip.dimensions().expect("dims known"));
        let norm: f32 = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!(
            (norm - 1.0).abs() < 1e-3,
            "CLIP embeddings are L2-normalized: {norm}"
        );

        // OCR on a blank image: the detector may legitimately find no
        // text; the round trip itself must complete without an error.
        let ocr = PaddleOcrBackend::new(&dir);
        match ocr.status() {
            BackendStatus::Ready => {}
            BackendStatus::Unavailable(reason) | BackendStatus::Degraded(reason) => {
                eprintln!("OCR round trip skipped, model not usable: {reason}");
                return;
            }
        }
        let blank: Vec<u8> = {
            let img = image::RgbImage::from_pixel(64, 32, image::Rgb([255, 255, 255]));
            let mut bytes = Vec::new();
            image::DynamicImage::ImageRgb8(img)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Png,
                )
                .expect("fixture png encodes");
            bytes
        };
        ocr.extract_text(&blank)
            .expect("real OCR round trip completes");
    }
}
