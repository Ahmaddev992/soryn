//! D4.3: the transcribe session — pick an audio/video file, transcribe
//! it machine-local, get a timestamped transcript with save/index
//! actions.
//!
//! Same discipline as the D4.1 vision session: the media is read from
//! the user-picked path and handed to the capability; nothing here
//! touches the disk — the transcript is persisted only when the user
//! presses Save (the note lands in the index's notes directory and
//! joins the searchable index). Cancelling mid-run leaves nothing:
//! there is nothing to leave.

use std::path::PathBuf;

/// One finished chunked segment the streaming surface renders as it
/// arrives — the timestamp label plus the model's text for it. Serde
/// derives: save serializes the segments into the note payload and
/// the note writer parses them back.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LiveSegment {
    pub timestamp: String,
    pub text: String,
}

/// What one save produced: the note path the backend reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved(String),
    Failed(String),
}

/// The surface's state: no file, no run — until the user brings one.
/// States: idle → running (chunks accumulate live) → done, with a
/// failed run degrading back to idle with the typed reason shown and
/// a cancelled run dropping back with the partial transcript kept on
/// screen (the user saw it stream; it never fakes completion).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscribeSession {
    file: Option<PathBuf>,
    running: bool,
    /// The segments as they stream in — the progress surface.
    segments: Vec<LiveSegment>,
    /// The composed final transcript, once the stream's Final lands.
    final_text: Option<String>,
    /// The run's outcome: `Cancelled` keeps the partial on screen.
    outcome: Option<RunOutcome>,
    save: Option<SaveOutcome>,
    load_error: Option<String>,
}

/// How the run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    Done,
    Cancelled,
    Failed(String),
}

impl TranscribeSession {
    pub fn new() -> Self {
        Self {
            file: None,
            running: false,
            segments: Vec::new(),
            final_text: None,
            outcome: None,
            save: None,
            load_error: None,
        }
    }

    pub fn file(&self) -> Option<&PathBuf> {
        self.file.as_ref()
    }

    pub fn running(&self) -> bool {
        self.running
    }

    /// The segments so far — what the surface renders live.
    pub fn segments(&self) -> &[LiveSegment] {
        &self.segments
    }

    pub fn final_text(&self) -> Option<&str> {
        self.final_text.as_deref()
    }

    pub fn outcome(&self) -> Option<&RunOutcome> {
        self.outcome.as_ref()
    }

    pub fn save_outcome(&self) -> Option<&SaveOutcome> {
        self.save.as_ref()
    }

    pub fn load_error(&self) -> Option<&String> {
        self.load_error.as_ref()
    }

    /// A media file landed (picker or drop). A new file resets the
    /// previous run — it answered the previous file.
    pub fn file_loaded(&mut self, path: PathBuf) {
        self.file = Some(path);
        self.reset_run();
        self.load_error = None;
    }

    pub fn file_cleared(&mut self) {
        self.file = None;
        self.reset_run();
        self.load_error = None;
    }

    /// A picked or dropped file could not be read — the pane says so
    /// and keeps working; nothing was judged.
    pub fn load_failed(&mut self, reason: String) {
        self.load_error = Some(reason);
    }

    /// Begin transcribing: requires a loaded file and no run in
    /// flight. Returns the path for the backend call, or `None` when
    /// the pane cannot start yet (no-op, never a fake start).
    pub fn start(&mut self) -> Option<String> {
        if self.running || self.file.is_none() {
            return None;
        }
        self.running = true;
        self.segments = Vec::new();
        self.final_text = None;
        self.outcome = None;
        self.save = None;
        self.file.as_ref().map(|p| p.to_string_lossy().to_string())
    }

    /// One progress chunk landed: a finished timestamped segment.
    /// Rendered as it arrives — the long-file progress surface.
    pub fn segment_chunk(&mut self, timestamp: String, text: String) {
        self.segments.push(LiveSegment { timestamp, text });
    }

    /// The stream's Final landed (or its typed failure did) — the run
    /// is over either way.
    pub fn finished(&mut self, result: Result<String, String>) {
        self.running = false;
        match result {
            Ok(text) => {
                self.final_text = Some(text);
                self.outcome = Some(RunOutcome::Done);
            }
            Err(reason) => {
                self.outcome = Some(RunOutcome::Failed(reason));
            }
        }
    }

    /// The user cancelled: the run ends with the partial transcript
    /// kept on screen — the user saw it stream; the surface never
    /// fakes completion. Nothing was persisted (nothing ever is until
    /// Save).
    pub fn cancelled(&mut self) {
        self.running = false;
        self.outcome = Some(RunOutcome::Cancelled);
    }

    /// The user pressed Save: persist the finished transcript. Returns
    /// the pieces the backend needs (source path, composed text,
    /// segments as JSON), or `None` when there is nothing finished to
    /// save. Saving is the only persistence path.
    pub fn save(&mut self) -> Option<(String, String, String)> {
        if self.save.is_some() {
            return None; // already saved this transcript
        }
        let text = self.final_text.as_ref()?;
        let source = self.file.as_ref()?.to_string_lossy().to_string();
        let segments = serde_json::to_string(&self.segments).ok()?;
        self.save = Some(SaveOutcome::Saved(String::new()));
        Some((source, text.clone(), segments))
    }

    /// The backend's save outcome landed, replacing the placeholder.
    pub fn save_finished(&mut self, outcome: SaveOutcome) {
        self.save = Some(outcome);
    }

    fn reset_run(&mut self) {
        self.running = false;
        self.segments = Vec::new();
        self.final_text = None;
        self.outcome = None;
        self.save = None;
    }
}

impl Default for TranscribeSession {
    fn default() -> Self {
        Self::new()
    }
}

/// The saved note's markdown — pure, so the golden test pins the
/// transcript shape exactly (what save writes is what the user saw).
/// Sections join with one blank line, no stray doubles.
pub fn transcript_note_markdown(
    source_path: &str,
    transcript_text: &str,
    segments_json: &str,
) -> String {
    let mut sections = vec![format!("## Source\n\n{source_path}")];
    if let Ok(segments) = serde_json::from_str::<Vec<LiveSegment>>(segments_json) {
        let lines = segments
            .iter()
            .map(|s| format!("- {} {}", s.timestamp, s.text))
            .collect::<Vec<_>>()
            .join("\n");
        if !lines.is_empty() {
            sections.push(format!("## Segments\n\n{lines}"));
        }
    }
    sections.push(format!("## Transcript\n\n{}", transcript_text.trim()));
    // The file ends with a newline, as a file should.
    format!("# Transcript\n\n{}\n", sections.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_requires_a_file_and_an_idle_run() {
        let mut session = TranscribeSession::new();
        assert_eq!(session.start(), None, "no file, no start");
        session.file_loaded(PathBuf::from("~/media/meeting.wav"));
        assert_eq!(
            session.start().as_deref(),
            Some("~/media/meeting.wav"),
            "the backend gets the file path"
        );
        assert!(session.running());
        assert_eq!(session.start(), None, "one run at a time");
    }

    #[test]
    fn a_new_file_resets_the_previous_run() {
        let mut session = TranscribeSession::new();
        session.file_loaded(PathBuf::from("a.wav"));
        session.start();
        session.segment_chunk("[0:00–0:30]".to_string(), "first".to_string());
        session.file_loaded(PathBuf::from("b.wav"));
        assert!(session.segments().is_empty(), "stale segments cleared");
        assert!(!session.running());
    }

    #[test]
    fn chunks_accumulate_live_and_the_final_completes() {
        let mut session = TranscribeSession::new();
        session.file_loaded(PathBuf::from("a.wav"));
        session.start();
        session.segment_chunk("[0:00–0:30]".to_string(), "first".to_string());
        session.segment_chunk("[0:30–1:00]".to_string(), "second".to_string());
        assert_eq!(session.segments().len(), 2);
        assert!(session.final_text().is_none(), "no fake completion");
        session.finished(Ok("first second".to_string()));
        assert!(!session.running());
        assert_eq!(session.final_text(), Some("first second"));
        assert_eq!(session.outcome(), Some(&RunOutcome::Done));
    }

    #[test]
    fn cancellation_keeps_the_partial_and_never_fakes_completion() {
        let mut session = TranscribeSession::new();
        session.file_loaded(PathBuf::from("a.wav"));
        session.start();
        session.segment_chunk("[0:00–0:30]".to_string(), "first".to_string());
        session.cancelled();
        assert!(!session.running());
        assert_eq!(session.outcome(), Some(&RunOutcome::Cancelled));
        assert_eq!(session.segments().len(), 1, "the partial stays on screen");
        assert!(session.final_text().is_none(), "no fake completion");
        assert_eq!(
            session.save(),
            None,
            "a cancelled run has nothing finished to save"
        );
    }

    #[test]
    fn a_failed_run_degrades_with_the_reason() {
        let mut session = TranscribeSession::new();
        session.file_loaded(PathBuf::from("a.wav"));
        session.start();
        session.finished(Err("backend unavailable: not configured".to_string()));
        assert!(!session.running());
        assert_eq!(
            session.outcome(),
            Some(&RunOutcome::Failed(
                "backend unavailable: not configured".to_string()
            ))
        );
        assert!(session.final_text().is_none());
    }

    #[test]
    fn save_round_trips_and_refuses_to_double_save() {
        let mut session = TranscribeSession::new();
        session.file_loaded(PathBuf::from("~/media/meeting.wav"));
        session.start();
        session.segment_chunk("[0:00–0:30]".to_string(), "hello world".to_string());
        session.finished(Ok("hello world".to_string()));
        let (source, text, segments_json) = session.save().expect("saves");
        assert_eq!(source, "~/media/meeting.wav");
        assert_eq!(text, "hello world");
        assert!(
            segments_json.contains("hello world"),
            "segments ride along: {segments_json}"
        );
        // A second press is a no-op — the surface never fakes a write.
        assert_eq!(session.save(), None);
        session.save_finished(SaveOutcome::Saved("/notes/transcript-1.md".to_string()));
        assert_eq!(
            session.save_outcome(),
            Some(&SaveOutcome::Saved("/notes/transcript-1.md".to_string()))
        );
    }

    /// The golden note shape: what save writes is what the user saw —
    /// source, the timestamped segments, the plain transcript, one
    /// blank line between sections, file ends with a newline.
    #[test]
    fn the_note_golden_shape() {
        let segments = r#"[{"timestamp":"[0:00–0:30]","text":"hello world"}]"#;
        let note = transcript_note_markdown("~/media/meeting.wav", "hello world", segments);
        assert_eq!(
            note,
            "# Transcript\n\n## Source\n\n~/media/meeting.wav\n\n## Segments\n\n- [0:00–0:30] hello world\n\n## Transcript\n\nhello world\n"
        );
    }
}
