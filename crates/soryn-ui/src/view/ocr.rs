//! D4.2: the OCR capture flow — region-screenshot → OCR → editable
//! text panel, with "index result" and "save as note" actions wired to
//! the stage-2 index.
//!
//! The frame lives in memory only: the capture layer hands it over, it
//! rides to the `vision.extract_text` capability as encoded PNG bytes,
//! and it is dropped. Nothing here touches the disk — the recognized
//! text persists only through the user's explicit actions (index it,
//! or save it as a note).

use std::sync::Arc;

use crate::capture::{CapturedFrame, Region};

/// An image captured (or loaded) for the session: a short honest label
/// and its PNG-encoded bytes, shared with the backend task — the
/// view-model never copies the payload per call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedImage {
    pub label: String,
    pub png: Arc<Vec<u8>>,
}

impl CapturedImage {
    /// From a captured frame: encode once here, so every later step
    /// (capability input) shares the same encoded bytes.
    pub fn from_frame(frame: &CapturedFrame, region: Option<Region>) -> Result<Self, String> {
        let png = crate::capture::encode_png(frame).map_err(|error| error.to_string())?;
        let label = match region {
            Some(region) => format!(
                "screen region {}x{} at {},{} · {} bytes",
                region.width,
                region.height,
                region.x,
                region.y,
                png.len()
            ),
            None => format!(
                "image {}x{} · {} bytes",
                frame.width,
                frame.height,
                png.len()
            ),
        };
        Ok(Self {
            label,
            png: Arc::new(png),
        })
    }
}

/// What one index action produced: the doc id the backend reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexOutcome {
    Indexed(String),
    Failed(String),
}

/// What one save produced: the note path the backend reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved(String),
    Failed(String),
}

/// The pane's state machine: idle → captured → recognizing →
/// recognized (editable), with each downstream action's outcome
/// recorded. A typed failure at any step degrades back to the previous
/// state with the reason shown — never a silent reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrSession {
    /// The keyboard-first region entry, `x,y,w,h`. Empty means the
    /// whole screen — the capture layer resolves that default.
    region_entry: String,
    captured: Option<CapturedImage>,
    in_flight: bool,
    recognition: Option<Result<Vec<String>, String>>,
    /// The editable draft: the recognition's text on arrival, then
    /// exactly what the user corrected. Index and save act on this.
    text: String,
    index: Option<IndexOutcome>,
    save: Option<SaveOutcome>,
    /// The last failed capture/load, if any.
    capture_error: Option<String>,
}

impl OcrSession {
    pub fn new() -> Self {
        Self {
            region_entry: String::new(),
            captured: None,
            in_flight: false,
            recognition: None,
            text: String::new(),
            index: None,
            save: None,
            capture_error: None,
        }
    }

    pub fn region_entry(&self) -> &str {
        &self.region_entry
    }

    pub fn captured(&self) -> Option<&CapturedImage> {
        self.captured.as_ref()
    }

    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    pub fn recognition(&self) -> Option<&Result<Vec<String>, String>> {
        self.recognition.as_ref()
    }

    /// The editable panel's draft.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn index_outcome(&self) -> Option<&IndexOutcome> {
        self.index.as_ref()
    }

    pub fn save_outcome(&self) -> Option<&SaveOutcome> {
        self.save.as_ref()
    }

    pub fn capture_error(&self) -> Option<&String> {
        self.capture_error.as_ref()
    }

    /// The region entry changed. Parsing happens at capture time —
    /// mid-typing never reports errors.
    pub fn region_changed(&mut self, entry: String) {
        self.region_entry = entry;
    }

    /// The parsed region, or `None` when the entry is empty (whole
    /// screen). `Some(Err)` surfaces the typed problem the Capture
    /// press will report.
    pub fn region(&self) -> Option<Result<Region, String>> {
        if self.region_entry.trim().is_empty() {
            return None;
        }
        Some(Region::parse(&self.region_entry).map_err(|error| error.to_string()))
    }

    /// A capture (or fixture load) landed. Encoding already succeeded
    /// in the caller; the session holds the bytes and clears the stale
    /// results — they answered the previous frame.
    pub fn capture_ready(&mut self, image: CapturedImage) {
        self.captured = Some(image);
        self.recognition = None;
        self.text = String::new();
        self.index = None;
        self.save = None;
        self.capture_error = None;
    }

    /// A capture or load could not be produced — the pane says so and
    /// keeps working; nothing was guessed.
    pub fn capture_failed(&mut self, reason: String) {
        self.capture_error = Some(reason);
    }

    /// Begin recognizing: requires a capture and no in-flight call.
    /// Returns the PNG bytes for the backend call, or `None` when the
    /// pane cannot run yet (no-op, never a fake submission).
    pub fn run(&mut self) -> Option<Arc<Vec<u8>>> {
        if self.in_flight || self.captured.is_none() {
            return None;
        }
        self.in_flight = true;
        self.recognition = None;
        self.index = None;
        self.save = None;
        self.captured.as_ref().map(|image| Arc::clone(&image.png))
    }

    /// The capability's lines landed (or its typed failure did).
    /// On success the editable draft is the recognized text, joined
    /// line-per-line — the user's corrections start from what the
    /// model actually read.
    pub fn lines_landed(&mut self, result: Result<Vec<String>, String>) {
        self.in_flight = false;
        match result {
            Ok(lines) => {
                self.text = lines_to_text(&lines);
                self.recognition = Some(Ok(lines));
            }
            Err(reason) => self.recognition = Some(Err(reason)),
        }
    }

    /// The user edited the panel. This is the text index and save act
    /// on — the model's output is only ever a starting draft.
    pub fn text_changed(&mut self, text: String) {
        self.text = text;
        // A previous outcome described a previous text.
        self.index = None;
        self.save = None;
    }

    /// The user pressed "Index result": put the current draft into the
    /// stage-2 index as a searchable document. Returns the text to
    /// index, or `None` when there is nothing to index (no-op, never a
    /// fake empty document).
    pub fn index(&self) -> Option<String> {
        let text = self.text.trim();
        if text.is_empty() {
            return None;
        }
        Some(text.to_string())
    }

    /// The backend's index outcome landed.
    pub fn index_finished(&mut self, outcome: IndexOutcome) {
        self.index = Some(outcome);
    }

    /// The user pressed "Save as note": persist the draft as a
    /// markdown note that joins the index. Returns the pieces the
    /// backend needs (text, capture label), or `None` when there is
    /// nothing to save. Saving is the only disk-write path — the
    /// captured frame itself is never written.
    pub fn save(&self) -> Option<(String, String)> {
        let text = self.text.trim();
        if text.is_empty() || self.save.is_some() {
            return None;
        }
        let source = self
            .captured
            .as_ref()
            .map(|image| image.label.clone())
            .unwrap_or_default();
        Some((text.to_string(), source))
    }

    /// The backend's save outcome landed.
    pub fn save_finished(&mut self, outcome: SaveOutcome) {
        self.save = Some(outcome);
    }
}

impl Default for OcrSession {
    fn default() -> Self {
        Self::new()
    }
}

/// The panel's text from the capability's lines: one line each, in
/// reading order, no invented joins.
pub fn lines_to_text(lines: &[String]) -> String {
    lines.join("\n")
}

/// The saved note's markdown — pure, so the golden test pins the
/// note shape exactly (what save writes is what the user saw).
pub fn ocr_note_markdown(text: &str, source: &str) -> String {
    let mut sections = vec![format!("## Recognized text\n\n{}", text.trim())];
    if !source.is_empty() {
        sections.push(format!("## Source\n\n{source}"));
    }
    format!("# OCR note\n\n{}\n", sections.join("\n\n"))
}

/// Char-level accuracy of an extraction against the expected text:
/// the Levenshtein similarity of the normalized strings (lowercase,
/// whitespace collapsed). 1.0 is exact, 0.0 shares nothing. Pure, so
/// the acceptance threshold is asserted the same way in CI (against
/// synthetic pairs) and in the env-gated real-model run.
pub fn recognition_accuracy(extracted: &str, expected: &str) -> f64 {
    let a = normalize_for_accuracy(extracted);
    let b = normalize_for_accuracy(expected);
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let max = a.chars().count().max(b.chars().count());
    if max == 0 {
        return 1.0;
    }
    let distance = levenshtein(&a, &b);
    (max - distance) as f64 / max as f64
}

/// Lowercase and collapse whitespace runs — OCR line breaks are layout,
/// not content, and the threshold is about characters read correctly.
fn normalize_for_accuracy(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Levenshtein distance over chars, single-row dynamic program.
fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitute = previous + usize::from(ca != *cb);
            previous = row[j + 1];
            row[j + 1] = usize::min(usize::min(row[j] + 1, row[j + 1] + 1), substitute);
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32) -> CapturedFrame {
        CapturedFrame::new(
            width,
            height,
            [10u8, 20, 30, 255].repeat((width * height) as usize),
        )
        .unwrap()
    }

    #[test]
    fn a_capture_lands_and_clears_the_stale_results() {
        let mut session = OcrSession::new();
        session.capture_ready(CapturedImage::from_frame(&frame(2, 2), None).unwrap());
        assert!(session.run().is_some());
        session.lines_landed(Ok(vec!["old".to_string()]));
        session.capture_ready(CapturedImage::from_frame(&frame(3, 3), None).unwrap());
        assert!(
            session.recognition().is_none(),
            "the recognition was for the old frame"
        );
        assert!(session.text().is_empty());
        assert!(session.save().is_none());
    }

    #[test]
    fn running_requires_a_capture_and_is_never_double_fired() {
        let mut session = OcrSession::new();
        assert!(session.run().is_none(), "no capture yet");
        session.capture_ready(CapturedImage::from_frame(&frame(2, 2), None).unwrap());
        let bytes = session.run().expect("capture present");
        // The transport is the encoded PNG, not raw pixels: decoding
        // it back yields the captured frame.
        let decoded = crate::capture::decode_png(&bytes).expect("a decodable PNG");
        assert_eq!((decoded.width, decoded.height), (2, 2));
        assert!(session.run().is_none(), "already in flight");
        session.lines_landed(Ok(vec!["done".to_string()]));
        assert!(!session.in_flight());
    }

    #[test]
    fn a_typed_failure_stays_readable_and_blocks_the_actions() {
        let mut session = OcrSession::new();
        session.capture_ready(CapturedImage::from_frame(&frame(2, 2), None).unwrap());
        session.run();
        session.lines_landed(Err("backend unavailable: no model".to_string()));
        match session.recognition() {
            Some(Err(error)) => assert!(error.contains("backend unavailable")),
            other => panic!("typed failure expected, got {other:?}"),
        }
        // Nothing recognized, nothing to act on — no empty document,
        // no empty note, ever.
        assert!(session.index().is_none());
        assert!(session.save().is_none());
    }

    #[test]
    fn the_draft_is_editable_and_the_actions_follow_it() {
        let mut session = OcrSession::new();
        session.capture_ready(CapturedImage::from_frame(&frame(2, 2), None).unwrap());
        session.run();
        session.lines_landed(Ok(vec![
            "Invoice 0012".to_string(),
            "Total due: 1500".to_string(),
        ]));
        assert_eq!(session.text(), "Invoice 0012\nTotal due: 1500");

        // The user corrects a digit the model misread.
        session.text_changed("Invoice 0012\nTotal due: 1500.00".to_string());
        assert_eq!(
            session.index().expect("text present"),
            "Invoice 0012\nTotal due: 1500.00"
        );
        let (text, source) = session.save().expect("text present");
        assert_eq!(text, "Invoice 0012\nTotal due: 1500.00");
        assert!(
            !source.is_empty(),
            "the note records where the text came from"
        );

        // Blank text indexes and saves nothing.
        session.text_changed("   ".to_string());
        assert!(session.index().is_none());
        assert!(session.save().is_none());
    }

    #[test]
    fn saving_twice_writes_once_and_index_reports_its_outcome() {
        let mut session = OcrSession::new();
        session.capture_ready(CapturedImage::from_frame(&frame(2, 2), None).unwrap());
        session.run();
        session.lines_landed(Ok(vec!["text".to_string()]));
        assert!(session.save().is_some());
        session.save_finished(SaveOutcome::Saved("~/data/notes/ocr-1.md".to_string()));
        assert!(session.save().is_none(), "already saved this text");
        assert_eq!(
            session.save_outcome(),
            Some(&SaveOutcome::Saved("~/data/notes/ocr-1.md".to_string()))
        );
        session.index_finished(IndexOutcome::Indexed("ocr://1".to_string()));
        assert_eq!(
            session.index_outcome(),
            Some(&IndexOutcome::Indexed("ocr://1".to_string()))
        );
    }

    #[test]
    fn region_entry_parses_only_on_demand() {
        let mut session = OcrSession::new();
        // Empty entry = whole screen; not an error.
        assert!(session.region().is_none());
        session.region_changed("10,20,300,200".to_string());
        assert_eq!(
            session.region().unwrap().unwrap(),
            Region {
                x: 10,
                y: 20,
                width: 300,
                height: 200
            }
        );
        session.region_changed("10,20".to_string());
        assert!(session.region().unwrap().is_err());
    }

    #[test]
    fn recognized_note_markdown_is_golden() {
        let note = ocr_note_markdown(
            "Invoice 0012\nTotal due: 1500",
            "screen region 480x160 at 0,0 · 9930 bytes",
        );
        assert_eq!(
            note,
            "# OCR note\n\n## Recognized text\n\nInvoice 0012\nTotal due: 1500\n\n\
             ## Source\n\nscreen region 480x160 at 0,0 · 9930 bytes\n"
        );
        // No source (a loaded image without a label), no Source section.
        let note = ocr_note_markdown("text", "");
        assert!(!note.contains("## Source"));
    }

    #[test]
    fn accuracy_is_exact_for_identical_text_and_degrades_graded() {
        assert_eq!(
            recognition_accuracy("Total due: 1500", "total DUE: 1500"),
            1.0
        );
        // Line breaks and spacing are layout, not content.
        assert_eq!(
            recognition_accuracy("invoice 0012\nfrom acme", "Invoice 0012 from  Acme"),
            1.0
        );
        let partial = recognition_accuracy("Invoice 0012", "Invoice 0013");
        assert!(partial > 0.8 && partial < 1.0, "one digit off: {partial}");
        assert_eq!(recognition_accuracy("", ""), 1.0);
        assert_eq!(recognition_accuracy("something completely else", ""), 0.0);
    }

    #[test]
    fn accuracy_threshold_holds_for_a_typical_near_miss() {
        // The acceptance threshold: a near-miss extraction (a couple of
        // character errors in a longer text) clears 0.80.
        let expected = "Invoice 0012 from Acme Corp Total due: 1500 USD";
        let extracted = "Invo1ce 0012 from Acme Corp Total due: 15O0 USD";
        let accuracy = recognition_accuracy(extracted, expected);
        assert!(
            accuracy >= 0.80,
            "a typical near miss must clear the threshold: {accuracy}"
        );
    }
}
