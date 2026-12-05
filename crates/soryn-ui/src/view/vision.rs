//! D4.1: the ask-about-image session — drop/pick an image, ask a
//! question, get a grounded answer from the `vision.ask` capability.
//!
//! The image lives in memory only: it is read from the user-picked
//! path, handed to the capability, and dropped. Nothing here touches
//! the disk — the exchange is persisted only when the user presses
//! Save (the note lands in the index's notes directory and joins the
//! searchable index).

use std::path::PathBuf;
use std::sync::Arc;

/// An image loaded for the session: where it came from and its bytes
/// (shared with the backend task — the view-model never copies the
/// payload per call).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedImage {
    pub path: PathBuf,
    pub bytes: Arc<Vec<u8>>,
}

impl LoadedImage {
    /// A short, honest label for the surface: file name and size.
    pub fn label(&self) -> String {
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| self.path.to_string_lossy().to_string());
        format!("{name} · {} bytes", self.bytes.len())
    }
}

/// The grounded answer the capability returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisionAnswer {
    pub answer: String,
    pub citations: Vec<String>,
    /// Characters of text extracted from the image — the grounding
    /// surface, shown so the user sees what the answer drew on.
    pub image_text_chars: usize,
}

/// What one save produced: the note path the backend reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved(String),
    Failed(String),
}

/// The pane's state: no image, no question, no answer — until the user
/// brings one. The machine states: idle → asking → answered, with a
/// failed answer degrading back to idle with the typed reason shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisionSession {
    image: Option<LoadedImage>,
    question: String,
    in_flight: bool,
    answer: Option<Result<VisionAnswer, String>>,
    /// The last save's outcome line, if any.
    save: Option<SaveOutcome>,
    /// The last failed image load, if any — a picked or dropped file
    /// that could not be read says so; nothing is guessed.
    load_error: Option<String>,
}

impl VisionSession {
    pub fn new() -> Self {
        Self {
            image: None,
            question: String::new(),
            in_flight: false,
            answer: None,
            save: None,
            load_error: None,
        }
    }

    pub fn image(&self) -> Option<&LoadedImage> {
        self.image.as_ref()
    }

    pub fn question(&self) -> &str {
        &self.question
    }

    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    pub fn answer(&self) -> Option<&Result<VisionAnswer, String>> {
        self.answer.as_ref()
    }

    /// The last save's outcome line, if any.
    pub fn save_outcome(&self) -> Option<&SaveOutcome> {
        self.save.as_ref()
    }

    /// The last failed image load, if any.
    pub fn load_error(&self) -> Option<&String> {
        self.load_error.as_ref()
    }

    /// An image landed (picker or drop). Reading already succeeded in
    /// the shell; the session just holds it. A new image clears the
    /// stale answer — it answered the previous image.
    pub fn image_loaded(&mut self, path: PathBuf, bytes: Vec<u8>) {
        self.image = Some(LoadedImage {
            path,
            bytes: Arc::new(bytes),
        });
        self.answer = None;
        self.save = None;
        self.load_error = None;
    }

    pub fn image_cleared(&mut self) {
        self.image = None;
        self.answer = None;
        self.save = None;
        self.load_error = None;
    }

    /// A picked or dropped image could not be read — the pane says so
    /// and keeps working; nothing was judged.
    pub fn load_failed(&mut self, reason: String) {
        self.load_error = Some(reason);
    }

    pub fn question_changed(&mut self, text: String) {
        self.question = text;
    }

    /// Begin asking: requires an image and a non-empty question.
    /// Returns the image handle for the backend call, or `None` when
    /// the pane cannot ask yet (no-op, never a fake submission).
    pub fn ask(&mut self) -> Option<Arc<Vec<u8>>> {
        if self.in_flight || self.image.is_none() || self.question.trim().is_empty() {
            return None;
        }
        self.in_flight = true;
        self.answer = None;
        self.save = None;
        self.image.as_ref().map(|img| Arc::clone(&img.bytes))
    }

    /// The capability's answer landed (or its typed failure did).
    pub fn answer_landed(&mut self, result: Result<VisionAnswer, String>) {
        self.in_flight = false;
        self.answer = Some(result);
    }

    /// The user pressed Save: persist the exchange. Returns the pieces
    /// the backend needs (question, answer, citations, the image's
    /// origin path when it came from disk), or `None` when there is
    /// nothing answered to save. Saving is the only persistence path —
    /// the image bytes themselves are never written.
    pub fn save(&mut self) -> Option<(String, String, Vec<String>, Option<String>)> {
        let answer = self.answer.as_ref()?;
        let VisionAnswer {
            answer: body,
            citations,
            ..
        } = answer.as_ref().ok()?;
        if self.save.is_some() {
            return None; // already saved this exchange
        }
        let question = self.question.trim().to_string();
        let image_path = self
            .image
            .as_ref()
            .map(|img| img.path.to_string_lossy().to_string());
        Some((question, body.clone(), citations.clone(), image_path))
    }

    /// The backend's save outcome landed.
    pub fn save_finished(&mut self, outcome: SaveOutcome) {
        self.save = Some(outcome);
    }
}

impl Default for VisionSession {
    fn default() -> Self {
        Self::new()
    }
}

/// The saved note's markdown — pure, so the golden test pins the
/// exchange shape exactly (what save writes is what the user saw).
/// Sections join with one blank line, no stray doubles.
pub fn vision_note_markdown(
    question: &str,
    answer: &str,
    citations: &[String],
    image_path: Option<&str>,
) -> String {
    let mut sections = vec![format!("## Question\n\n{}", question.trim())];
    if let Some(path) = image_path {
        sections.push(format!("## Image\n\n{path}"));
    }
    sections.push(format!("## Answer\n\n{}", answer.trim()));
    if !citations.is_empty() {
        let list = citations
            .iter()
            .map(|citation| format!("- {citation}"))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!("## Citations\n\n{list}"));
    }
    // The file ends with a newline, as a file should.
    format!("# Vision exchange\n\n{}\n", sections.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOME_BYTES: &[u8] = b"fixture image bytes";

    fn loaded(session: &mut VisionSession) {
        session.image_loaded(PathBuf::from("~/pictures/receipt.png"), SOME_BYTES.to_vec());
    }

    #[test]
    fn a_failed_image_load_says_so_and_keeps_working() {
        let mut session = VisionSession::new();
        session.load_failed("image could not be read: no such file".to_string());
        assert_eq!(
            session.load_error().map(String::as_str),
            Some("image could not be read: no such file")
        );
        // The pane is still empty, not half-loaded.
        assert!(session.image().is_none());
        // A later successful load clears the notice.
        loaded(&mut session);
        assert!(session.load_error().is_none());
        assert!(session.image().is_some());
    }

    #[test]
    fn asking_requires_image_and_question() {
        let mut session = VisionSession::new();
        assert!(session.ask().is_none(), "no image yet");
        loaded(&mut session);
        assert!(session.ask().is_none(), "no question yet");
        session.question_changed("  \t ".to_string());
        assert!(session.ask().is_none(), "blank question is not a question");
        session.question_changed("what is the total due?".to_string());
        let bytes = session.ask().expect("both present");
        assert_eq!(bytes.as_slice(), SOME_BYTES);
        assert!(session.in_flight());
        // A second ask while in flight is a no-op.
        assert!(session.ask().is_none());
    }

    #[test]
    fn a_new_image_clears_the_stale_answer() {
        let mut session = VisionSession::new();
        loaded(&mut session);
        session.question_changed("what?".to_string());
        session.ask();
        session.answer_landed(Ok(VisionAnswer {
            answer: "forty two".to_string(),
            citations: vec!["~/scans/a.pdf".to_string()],
            image_text_chars: 12,
        }));
        assert!(session.answer().is_some());
        loaded(&mut session);
        assert!(
            session.answer().is_none(),
            "the answer was for the old image"
        );
        // And saving the cleared session saves nothing.
        assert!(session.save().is_none());
    }

    #[test]
    fn a_failed_answer_stays_readable_and_unsaved() {
        let mut session = VisionSession::new();
        loaded(&mut session);
        session.question_changed("what?".to_string());
        session.ask();
        session.answer_landed(Err("backend unavailable: no model".to_string()));
        match session.answer() {
            Some(Err(error)) => assert!(error.contains("backend unavailable")),
            other => panic!("typed failure expected, got {other:?}"),
        }
        // A typed failure is nothing to save.
        assert!(session.save().is_none());
        assert!(!session.in_flight());
    }

    #[test]
    fn save_is_the_only_persistence_and_reports_what_it_writes() {
        let mut session = VisionSession::new();
        loaded(&mut session);
        session.question_changed("what is the total due?".to_string());
        session.ask();
        session.answer_landed(Ok(VisionAnswer {
            answer: "900".to_string(),
            citations: vec!["~/scans/invoice-2024-002.pdf".to_string()],
            image_text_chars: 31,
        }));
        let (question, answer, citations, image_path) = session.save().expect("answered");
        assert_eq!(question, "what is the total due?");
        assert_eq!(answer, "900");
        assert_eq!(citations, vec!["~/scans/invoice-2024-002.pdf".to_string()]);
        assert_eq!(image_path.as_deref(), Some("~/pictures/receipt.png"));

        session.save_finished(SaveOutcome::Saved("~/data/notes/vision-1.md".to_string()));
        assert_eq!(
            session.save_outcome(),
            Some(&SaveOutcome::Saved("~/data/notes/vision-1.md".to_string()))
        );
        // Saving twice does not double-write.
        assert!(session.save().is_none());
    }

    #[test]
    fn saved_note_markdown_is_golden() {
        let note = vision_note_markdown(
            "what is the total due?",
            "900",
            &["~/scans/invoice-2024-002.pdf".to_string()],
            Some("~/pictures/receipt.png"),
        );
        assert_eq!(
            note,
            "# Vision exchange\n\n## Question\n\nwhat is the total due?\n\n\
             ## Image\n\n~/pictures/receipt.png\n\n\
             ## Answer\n\n900\n\n\
             ## Citations\n\n- ~/scans/invoice-2024-002.pdf\n"
        );
        // No image path (a dropped/pasted image), no Image section.
        let note = vision_note_markdown("q", "a", &[], None);
        assert!(!note.contains("## Image"));
        assert!(!note.contains("## Citations"));
    }
}
