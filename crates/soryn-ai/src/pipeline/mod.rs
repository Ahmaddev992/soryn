//! Pure, dependency-free pre/post-processing math for the model
//! backends (`pipeline::`).
//!
//! Everything here compiles in the default build on purpose: the
//! synthetic pipeline tests (sine wave → log-mel shape/determinism,
//! tokenizer round-trip, CTC decode, CLIP/OCR pre/post shapes) are the
//! default-CI proof that the pipelines are wired correctly without any
//! model file or ONNX Runtime download (stage-2 spec, risk table:
//! "model-file tests can't run in default CI"). The ORT sessions that
//! consume these functions live in the feature-gated
//! `transcribe`/`vision` modules.

pub mod audio;
pub mod clip;
pub mod ocr;
pub mod text;
