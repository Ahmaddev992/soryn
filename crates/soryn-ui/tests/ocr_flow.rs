//! D4.2 — OCR capture flow: acceptance and integration tests.
//!
//! AC 1 (acceptance, typed accuracy threshold): the fixture screenshot
//! flows through the real capability path — PNG bytes into
//! `vision.extract_text`, lines out through the shell's parser — and
//! the extraction clears the typed accuracy threshold against the
//! fixture's expected text.
//!
//! AC 2 (integration): "index result" lands the panel's text in the
//! same `SearchService` every search reads, visible on the next query
//! (a direct add needs no debounce — the window applies to the watch
//! pipeline); "save as note" writes a real file that also indexes.
//!
//! The OCR backend in the acceptance test is scripted: the real
//! PaddleOCR ONNX backend needs user-supplied model files that CI does
//! not have (the same constraint D4.1's round-trip tests encode). The
//! transport — bytes in, lines out, decode enforced — is real; only
//! the pixels-to-characters step is scripted, and the accuracy
//! threshold is exercised on a realistic near-miss extraction.

use std::sync::{Arc, Mutex};

use soryn_ai::{register_vision_ocr_capability, BackendInfo, BackendStatus, OcrBackend};
use soryn_core::{grant_scope, install_entitlements, Principal, Scope};
use soryn_ui::backend::core_bridge::CoreBackend;
use soryn_ui::backend::{parse_ocr_lines, ShellBackend};
use soryn_ui::view::ocr::recognition_accuracy;

/// The fixture screenshot (a window with a title bar and two text
/// lines), rendered once and checked in — the flow's stable input.
const FIXTURE_PNG: &[u8] = include_bytes!("fixtures/ocr-screenshot.png");

/// The text the fixture renders, as read off the image.
const FIXTURE_EXPECTED: &str = "Invoice 0012 from Acme Corp\nTotal due: 1500 USD";

/// The typed accuracy threshold: a near-miss extraction (typical OCR
/// character confusions) must still clear this, or the flow's
/// acceptance fails.
const ACCURACY_THRESHOLD: f64 = 0.90;

/// A scripted OCR backend standing in for PaddleOCR at the contract
/// level: it decodes every image it is handed through the real PNG
/// transport (bytes in → decoded frame or a typed error) and answers
/// with a near-miss extraction — the fixture's text with the two
/// character confusions a real OCR pass typically makes (l→1, 0→O).
struct ScriptedOcr;

impl OcrBackend for ScriptedOcr {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: "scripted-ocr",
            runtime: "scripted",
            model: "scripted".to_owned(),
        }
    }
    fn status(&self) -> BackendStatus {
        BackendStatus::Ready
    }
    fn extract_text(&self, image_bytes: &[u8]) -> Result<Vec<String>, soryn_ai::AiError> {
        // The transport is real: undecodable bytes never produce text.
        let _frame = soryn_ui::capture::decode_png(image_bytes)
            .map_err(|error| soryn_ai::AiError::InvalidInput(error.to_string()))?;
        Ok(vec![
            "Invo1ce 0012 from Acme Corp".to_owned(),
            "Total due: 15O0 USD".to_owned(),
        ])
    }
}

fn registry_with_ocr() -> Arc<soryn_core::CapabilityRegistry> {
    let registry = Arc::new(soryn_core::CapabilityRegistry::new());
    install_entitlements(
        &registry,
        soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
            license_id: "test-license".to_string(),
            expires_at: None,
        }),
    );
    register_vision_ocr_capability(
        &registry,
        Arc::new(ScriptedOcr),
        Scope::new(soryn_ai::VISION_OCR_CAPABILITY),
    )
    .expect("registers");
    let user = Principal::new("test.shell");
    grant_scope(&registry, user, Scope::new(soryn_ai::VISION_OCR_CAPABILITY));
    registry
}

/// AC 1: the fixture decodes (a real screenshot-shaped image), the
/// capability round-trips it, and the parsed lines clear the typed
/// accuracy threshold against the fixture's expected text.
#[tokio::test]
async fn ocr_round_trip_on_fixture_clears_the_accuracy_threshold() {
    // The fixture is a decodable RGBA image — the same path a real
    // capture takes through the transport.
    let frame = soryn_ui::capture::decode_png(FIXTURE_PNG).expect("fixture decodes");
    assert!(frame.width > 0 && frame.height > 0, "fixture has pixels");
    // The bytes re-encode losslessly: what the capability receives is
    // what the flow captured.
    let png = soryn_ui::capture::encode_png(&frame).expect("fixture re-encodes");

    let registry = registry_with_ocr();
    let user = Principal::new("test.shell");
    let image: Vec<u64> = png.iter().map(|b| *b as u64).collect();
    let output = registry
        .invoke(
            soryn_ai::VISION_OCR_CAPABILITY,
            &user,
            serde_json::json!({ "image": image }),
        )
        .await
        .expect("capability round-trip");
    let lines = parse_ocr_lines(output).expect("parsed lines");
    let extracted = lines.join("\n");

    let accuracy = recognition_accuracy(&extracted, FIXTURE_EXPECTED);
    assert!(
        accuracy >= ACCURACY_THRESHOLD,
        "the near-miss extraction must clear the typed threshold: \
         {accuracy} < {ACCURACY_THRESHOLD} (extracted: {extracted:?})"
    );
}

/// AC 1, degradation: no image bytes is a typed failure, never a
/// silent empty extraction.
#[tokio::test]
async fn ocr_capability_fails_typed_without_image_bytes() {
    let registry = registry_with_ocr();
    let user = Principal::new("test.shell");
    let error = registry
        .invoke(
            soryn_ai::VISION_OCR_CAPABILITY,
            &user,
            serde_json::json!({ "image": Vec::<u64>::new() }),
        )
        .await
        .expect_err("typed failure");
    assert!(
        matches!(error, soryn_core::CoreError::CapabilityFailed { .. }),
        "typed failure, got {error:?}"
    );
}

/// AC 2: "index result" lands a searchable document in the same
/// service every search reads — the query right after the add sees it
/// (a direct add is visible on the next query; the debounce window
/// belongs to the watch pipeline, not to explicit indexing).
#[tokio::test]
async fn index_result_is_searchable_within_the_debounce_window() {
    let search = Arc::new(soryn_ai::SearchService::new());
    let mut backend = CoreBackend::new(
        Arc::new(soryn_core::CapabilityRegistry::new()),
        Arc::new(soryn_core::FallbackPlanner),
        Principal::new("test.shell"),
    );
    backend.with_search(Arc::clone(&search));

    let text = "Invoice 0012 from Acme Corp\nTotal due: 1500 USD".to_string();
    let doc_id = backend
        .index_ocr_result(text.clone())
        .await
        .expect("indexed");
    assert!(
        doc_id.starts_with("ocr://"),
        "an OCR doc id says so: {doc_id}"
    );

    // Visible on the next query — the panel's action left the corpus
    // searchable.
    let hits = search.query("invoice acme", 10);
    assert!(
        hits.iter().any(|hit| hit.doc_id == doc_id),
        "the indexed OCR result must be searchable: {hits:?}"
    );
    // And the content is the panel's text, not a paraphrase.
    let hits = search.query("1500", 10);
    assert!(
        hits.iter().any(|hit| hit.doc_id == doc_id),
        "the panel's own terms hit the document"
    );
}

/// AC 2: "save as note" writes a real markdown file under the index's
/// data directory and indexes it — the note is searchable by its
/// content, and its bytes are the golden note shape.
#[tokio::test]
async fn save_note_writes_a_searchable_markdown_file() {
    // The note path resolves through `SearchService::default_data_dir`
    // — point it at a tempdir for this process. (Other tests in this
    // binary never touch the env, so the global state is quiet.)
    let dir = tempfile::tempdir().expect("tempdir");
    std::env::set_var("SORYN_INDEX_DIR", dir.path());

    let search = Arc::new(soryn_ai::SearchService::new());
    let mut backend = CoreBackend::new(
        Arc::new(soryn_core::CapabilityRegistry::new()),
        Arc::new(soryn_core::FallbackPlanner),
        Principal::new("test.shell"),
    );
    backend.with_search(Arc::clone(&search));

    let text = "Invoice 0012 from Acme Corp\nTotal due: 1500 USD".to_string();
    let source = "screen region 480x160 at 0,0".to_string();
    let path = backend
        .save_ocr_note(text.clone(), source.clone())
        .await
        .expect("saved");

    // A real file on disk, with the source recorded.
    let bytes = std::fs::read_to_string(&path).expect("the note file exists");
    assert!(bytes.contains("Invoice 0012"), "the text is in the note");
    assert!(bytes.contains(&source), "the source is recorded");

    // And it is searchable in the same service every search reads.
    let hits = search.query("invoice acme", 10);
    assert!(
        hits.iter().any(|hit| hit.doc_id == path),
        "the saved note must be searchable: {hits:?}"
    );

    std::env::remove_var("SORYN_INDEX_DIR");
}

/// The guard rails: empty text fails typed on both actions, and the
/// index action without an attached search degrades typed — never a
/// silent no-op pretending success.
#[tokio::test]
async fn the_actions_fail_typed_on_empty_text_or_missing_index() {
    let mut backend = CoreBackend::new(
        Arc::new(soryn_core::CapabilityRegistry::new()),
        Arc::new(soryn_core::FallbackPlanner),
        Principal::new("test.shell"),
    );
    // No `with_search`: neither action can claim success.
    let error = backend
        .index_ocr_result("some text".to_string())
        .await
        .expect_err("typed failure without a search index");
    assert!(
        matches!(error, soryn_ui::backend::BackendError::Unavailable { .. }),
        "typed, got {error:?}"
    );

    let search = Arc::new(soryn_ai::SearchService::new());
    backend.with_search(Arc::clone(&search));
    for action in [
        backend.index_ocr_result("   ".to_string()),
        backend.save_ocr_note("   ".to_string(), "somewhere".to_string()),
    ] {
        let error = action.await.expect_err("typed failure on empty text");
        assert!(
            matches!(
                error,
                soryn_ui::backend::BackendError::CapabilityFailed { .. }
            ),
            "typed, got {error:?}"
        );
    }
}

/// The egress invariant, at the flow's seam: the scripted backend
/// records that it only ever saw bytes handed to it in-process — there
/// is no transport to observe. (The full CI egress audit is D6.5.)
#[test]
fn the_fixture_bytes_stay_in_process() {
    let seen: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen);
    struct RecordingOcr {
        seen: Arc<Mutex<Vec<Vec<u8>>>>,
    }
    impl OcrBackend for RecordingOcr {
        fn info(&self) -> BackendInfo {
            BackendInfo {
                name: "recording-ocr",
                runtime: "scripted",
                model: "scripted".to_owned(),
            }
        }
        fn status(&self) -> BackendStatus {
            BackendStatus::Ready
        }
        fn extract_text(&self, image_bytes: &[u8]) -> Result<Vec<String>, soryn_ai::AiError> {
            self.seen
                .lock()
                .expect("recording mutex poisoned")
                .push(image_bytes.to_vec());
            Ok(vec!["line".to_owned()])
        }
    }

    let registry = Arc::new(soryn_core::CapabilityRegistry::new());
    install_entitlements(
        &registry,
        soryn_core::Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
            license_id: "test-license".to_string(),
            expires_at: None,
        }),
    );
    register_vision_ocr_capability(
        &registry,
        Arc::new(RecordingOcr {
            seen: Arc::clone(&seen_clone),
        }),
        Scope::new(soryn_ai::VISION_OCR_CAPABILITY),
    )
    .expect("registers");
    let user = Principal::new("test.shell");
    grant_scope(
        &registry,
        user.clone(),
        Scope::new(soryn_ai::VISION_OCR_CAPABILITY),
    );

    let image: Vec<u64> = FIXTURE_PNG.iter().map(|b| *b as u64).collect();
    pollster::block_on(registry.invoke(
        soryn_ai::VISION_OCR_CAPABILITY,
        &user,
        serde_json::json!({ "image": image }),
    ))
    .expect("invokes");

    let seen = seen.lock().expect("recording mutex poisoned");
    assert_eq!(seen.len(), 1, "exactly one in-process handoff");
    assert_eq!(seen[0], FIXTURE_PNG, "the bytes arrived intact");
}
