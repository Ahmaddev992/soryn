//! D1.6: first-party note templates and the global quick capture.
//!
//! Templates are pure, versioned, byte-tested functions — the
//! `vision_note_markdown` model: what a template renders is exactly
//! what lands in the note, pinned by golden tests. Three first-party
//! templates ship (meeting note, reading note, daily scratch); each
//! carries a stable key (the palette's and the chord's handle), a
//! human label, a version, and the title/body/tags draft it seeds.
//!
//! Quick capture is the one-chord path: Ctrl+Shift+C anywhere in the
//! shell lands a scratch note through `NoteStore.create` and returns
//! focus — no overlay, no editor pane, nothing that keeps the user
//! from what they were doing. The capture rides the shell's existing
//! save transport (the editor's `NoteDraft` → `notes_create`), so the
//! store's validation, normalization, and indexing are the same gate
//! every note passes. The chord composes with the context it fires
//! from: a chat draft or a search query becomes the capture's body,
//! so "note what I was just looking at" is one press from either
//! pane.
//!
//! The capture's landed state is a session-scoped banner (the
//! editor's undo-banner pattern): the note's title and id, an
//! "edit it" affordance opening the D1.2 editor on the new note, and
//! a dismiss. A failed capture is a typed error banner — the draft
//! is kept, never dropped silently.

use crate::view::notes::NoteSummary;

/// The stable template keys — the palette's and the chord's handles.
/// Byte-stable: a stored reference to a template (a future plan step,
/// an automation) survives releases unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteTemplateKind {
    Meeting,
    Reading,
    DailyScratch,
}

impl NoteTemplateKind {
    /// Every first-party template, in palette order.
    pub const ALL: [NoteTemplateKind; 3] = [
        NoteTemplateKind::Meeting,
        NoteTemplateKind::Reading,
        NoteTemplateKind::DailyScratch,
    ];

    /// The stable key (wire name, palette handle).
    pub fn key(&self) -> &'static str {
        match self {
            NoteTemplateKind::Meeting => "meeting",
            NoteTemplateKind::Reading => "reading",
            NoteTemplateKind::DailyScratch => "daily-scratch",
        }
    }

    /// The human label.
    pub fn label(&self) -> &'static str {
        match self {
            NoteTemplateKind::Meeting => "Meeting note",
            NoteTemplateKind::Reading => "Reading note",
            NoteTemplateKind::DailyScratch => "Daily scratch",
        }
    }

    /// The template's version — bumped when the seeded content
    /// changes meaningfully. The golden tests pin the exact output
    /// per version; a changed body without a bump is a test failure.
    pub fn version(&self) -> u32 {
        match self {
            NoteTemplateKind::Meeting => 1,
            NoteTemplateKind::Reading => 1,
            NoteTemplateKind::DailyScratch => 1,
        }
    }

    /// Resolve a key back to the template (palette round-trips,
    /// future stored references). Unknown keys are `None` — never a
    /// silent fallback to another template.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.key() == key)
    }
}

/// The seeded content a template opens the editor with: title, body,
/// tags. The anchor stays the editor's own create-time choice (the
/// D1.2 anchor row) — a template does not guess where the note
/// anchors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateSeed {
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
}

/// The meeting note's markdown — pure, byte-tested. Sections join
/// with one blank line; the file ends with a newline, as a file
/// should (the `vision_note_markdown` convention).
pub fn meeting_note_markdown(date: &str, attendees: &[String]) -> String {
    let mut sections = vec![
        "## Agenda\n\n- ".to_string(),
        format!("## Attendees\n\n{}", list_or_none(attendees)),
        "## Decisions\n\n- ".to_string(),
        "## Follow-ups\n\n- [ ] ".to_string(),
    ];
    sections.insert(0, format!("## Date\n\n{date}"));
    format!("# Meeting\n\n{}\n", sections.join("\n\n"))
}

/// The reading note's markdown — pure, byte-tested.
pub fn reading_note_markdown(source: &str) -> String {
    format!(
        "# Reading\n\n## Source\n\n{source}\n\n## Summary\n\n\n## Quotes\n\n> \n\n## What changed my mind\n\n\n"
    )
}

/// The daily scratch's markdown — pure, byte-tested. `date` seeds
/// the title's day stamp; the body is a dated heading and an open
/// scratch area.
pub fn daily_scratch_markdown(date: &str) -> String {
    format!("# Scratch — {date}\n\n## Now\n\n\n## Later\n\n- [ ] \n")
}

/// A non-empty list joined, or the honest "none yet" — a template
/// never renders an empty bullet as if content were there.
fn list_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "none yet".to_string()
    } else {
        items.join(", ")
    }
}

/// The template's seeded draft, with the day stamp filled in. Pure
/// and deterministic given the inputs — the same date and attendees
/// render the same seed, byte for byte (the golden contract).
pub fn template_seed(kind: NoteTemplateKind, date: &str, attendees: &[String]) -> TemplateSeed {
    match kind {
        NoteTemplateKind::Meeting => TemplateSeed {
            title: format!("Meeting — {date}"),
            body: meeting_note_markdown(date, attendees),
            tags: vec!["meeting".to_string()],
        },
        NoteTemplateKind::Reading => TemplateSeed {
            title: format!("Reading — {date}"),
            body: reading_note_markdown(""),
            tags: vec!["reading".to_string()],
        },
        NoteTemplateKind::DailyScratch => TemplateSeed {
            title: format!("Scratch — {date}"),
            body: daily_scratch_markdown(date),
            tags: vec!["scratch".to_string()],
        },
    }
}

/// The quick capture's state: idle, in flight, landed, or failed —
/// illegal states unrepresentable. One capture at a time (a second
/// chord while one is in flight is a no-op, the palette's
/// one-gate-round rule); the banner survives until dismissed or
/// replaced by the next landing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickCaptureState {
    Idle,
    /// The create is in flight (the chord was pressed; the store has
    /// not answered yet).
    InFlight,
    /// The note landed: its title (the banner's text) and id (the
    /// edit affordance's handle).
    Landed {
        title: String,
        id: String,
    },
    /// The store rejected the capture: the reason renders, the
    /// chord's draft is kept for a retry.
    Failed {
        reason: String,
    },
}

/// The quick capture's context — where the chord fired from, and
/// what draft text it may absorb. The shell fills exactly one field
/// (the topmost surface's draft) and asks the pure questions here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CaptureContext {
    /// The chat pane's current draft, when the chord fires from the
    /// chat context (the draft becomes the capture's body).
    pub chat_draft: Option<String>,
    /// The search pane's current query, when the chord fires from
    /// the search context (the query becomes the capture's body).
    pub search_query: Option<String>,
    /// The palette's current query, when the chord fires with the
    /// palette open (the typed filter text becomes the body; the
    /// palette closes so focus returns).
    pub palette_query: Option<String>,
}

impl CaptureContext {
    /// The body a capture from this context carries: the context's
    /// text when it has real content, else the empty scratch body.
    /// Whitespace-only drafts are treated as absent — a capture
    /// never seeds a note with a blank line and calls it context.
    pub fn capture_body(&self) -> String {
        for text in [&self.chat_draft, &self.search_query, &self.palette_query]
            .into_iter()
            .flatten()
        {
            if !text.trim().is_empty() {
                return text.trim().to_string();
            }
        }
        String::new()
    }

    /// Whether this context carries a real draft — the shell uses
    /// it to label the banner's provenance honestly.
    pub fn has_context(&self) -> bool {
        !self.capture_body().is_empty()
    }
}

/// The banner's typed content — what the shell renders after a
/// capture lands or fails. `Landed` carries the stored title (the
/// banner's text); the note itself stays in the state machine for
/// the Edit affordance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureBanner {
    Landed { title: String },
    Failed { reason: String },
}

/// The capture's title: the first line of the body, trimmed to a
/// human length. A context capture ("note this: …") titles itself
/// from its own first line; a bare capture falls back to the date
/// stamp the shell supplies. Pure — the banner's text and the
/// store's title agree because this is the one function both read.
pub fn capture_title(body: &str, fallback: &str) -> String {
    let first_line = body.lines().find(|line| !line.trim().is_empty());
    match first_line {
        Some(line) => {
            let line = line.trim();
            if line.chars().count() > 60 {
                let cut: String = line.chars().take(57).collect();
                format!("{cut}…")
            } else {
                line.to_string()
            }
        }
        None => fallback.to_string(),
    }
}

/// The quick capture's view-model: the state machine over the
/// chord's one create. Lives in `ShellState` for the session; the
/// banner renders from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickCapture {
    state: QuickCaptureState,
    /// The draft the in-flight (or failed) capture carries — kept
    /// through a failure so a retry never retypes it.
    pending_body: Option<String>,
}

impl QuickCapture {
    pub fn new() -> Self {
        Self {
            state: QuickCaptureState::Idle,
            pending_body: None,
        }
    }

    pub fn state(&self) -> &QuickCaptureState {
        &self.state
    }

    /// Whether a create is in flight (the chord's one-at-a-time
    /// gate; the shell's tests assert the dispatch through it).
    pub fn is_in_flight(&self) -> bool {
        matches!(self.state, QuickCaptureState::InFlight)
    }

    /// Begin a capture with this body. `None` means the chord was a
    /// no-op — a capture is already in flight (one at a time), or
    /// the body is empty and no fallback title was supplied (the
    /// store would reject it; the chord never dispatches a doomed
    /// create). `Some` is the dispatch payload: the title and body
    /// the create carries.
    pub fn begin(&mut self, body: String, fallback_title: &str) -> Option<(String, String)> {
        if matches!(self.state, QuickCaptureState::InFlight) {
            return None;
        }
        let title = capture_title(&body, fallback_title);
        if title.trim().is_empty() || body.trim().is_empty() {
            return None;
        }
        self.state = QuickCaptureState::InFlight;
        self.pending_body = Some(body.clone());
        Some((title, body))
    }

    /// The create landed: the banner holds the note as stored (the
    /// title renders; the id is the Edit affordance's handle).
    pub fn landed(&mut self, note: NoteSummary) {
        self.state = QuickCaptureState::Landed {
            title: note.title.clone(),
            id: note.id.clone(),
        };
        self.pending_body = None;
    }

    /// The create failed typed: the reason renders; the body is
    /// kept for a retry (the chord never loses the user's text).
    pub fn failed(&mut self, reason: String) {
        self.state = QuickCaptureState::Failed { reason };
    }

    /// Dismiss the banner (the landed or failed state clears; a
    /// retry after a failure starts fresh).
    pub fn dismissed(&mut self) {
        self.state = QuickCaptureState::Idle;
        self.pending_body = None;
    }

    /// The kept draft of a failed capture (the retry's body).
    pub fn pending_body(&self) -> Option<&str> {
        self.pending_body.as_deref()
    }

    /// Whether the banner should render (landed or failed).
    pub fn is_visible(&self) -> bool {
        matches!(
            self.state,
            QuickCaptureState::Landed { .. } | QuickCaptureState::Failed { .. }
        )
    }

    /// The banner's typed content, `Some` exactly when visible — the
    /// shell renders from this, never from the raw state.
    pub fn banner(&self) -> Option<CaptureBanner> {
        match &self.state {
            QuickCaptureState::Landed { title, .. } => Some(CaptureBanner::Landed {
                title: title.clone(),
            }),
            QuickCaptureState::Failed { reason } => Some(CaptureBanner::Failed {
                reason: reason.clone(),
            }),
            _ => None,
        }
    }

    /// The landed note's id — the Edit affordance's handle (`None`
    /// unless a capture has landed and not been dismissed).
    pub fn landed_id(&self) -> Option<&str> {
        match &self.state {
            QuickCaptureState::Landed { id, .. } => Some(id),
            _ => None,
        }
    }
}

impl Default for QuickCapture {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATE: &str = "2026-12-05";

    // ---- templates: golden, versioned, deterministic ----

    /// D1.6 acceptance (golden): each template's rendered markdown is
    /// pinned byte for byte — what the editor opens with is exactly
    /// what these functions render, and a content change without a
    /// version bump fails here.
    #[test]
    fn template_markdown_is_golden() {
        assert_eq!(
            meeting_note_markdown(DATE, &["Ada".to_string(), "Grace".to_string()]),
            "# Meeting\n\n## Date\n\n2026-12-05\n\n## Agenda\n\n- \n\n\
             ## Attendees\n\nAda, Grace\n\n## Decisions\n\n- \n\n\
             ## Follow-ups\n\n- [ ] \n"
        );
        assert_eq!(
            reading_note_markdown("~/books/the-design-of-everyday-things.pdf"),
            "# Reading\n\n## Source\n\n~/books/the-design-of-everyday-things.pdf\n\n\
             ## Summary\n\n\n## Quotes\n\n> \n\n## What changed my mind\n\n\n"
        );
        assert_eq!(
            daily_scratch_markdown(DATE),
            "# Scratch — 2026-12-05\n\n## Now\n\n\n## Later\n\n- [ ] \n"
        );
    }

    /// The empty-attendees meeting renders the honest "none yet", not
    /// an empty bullet pretending content is there.
    #[test]
    fn an_empty_attendee_list_renders_none_yet() {
        let note = meeting_note_markdown(DATE, &[]);
        assert!(note.contains("## Attendees\n\nnone yet"));
    }

    /// D1.6 acceptance (deterministic + versioned): the same inputs
    /// render the same seed byte for byte, every template carries a
    /// version, and the seeded tags/title/body agree with the
    /// markdown functions (one source of truth per body).
    #[test]
    fn template_seeds_are_deterministic_versioned_and_consistent() {
        for kind in NoteTemplateKind::ALL {
            let first = template_seed(kind, DATE, &["Ada".to_string()]);
            let second = template_seed(kind, DATE, &["Ada".to_string()]);
            assert_eq!(first, second, "{} must be deterministic", kind.key());
            assert!(kind.version() >= 1, "{} must carry a version", kind.key());
            assert!(!first.title.trim().is_empty());
            assert!(!first.body.trim().is_empty());
            assert!(!first.tags.is_empty());
        }

        // The seeds' bodies are exactly the markdown functions' output
        // (the golden test above pins the bytes; this pins the wiring).
        let meeting = template_seed(NoteTemplateKind::Meeting, DATE, &[]);
        assert_eq!(meeting.body, meeting_note_markdown(DATE, &[]));
        assert_eq!(meeting.title, format!("Meeting — {DATE}"));
        let reading = template_seed(NoteTemplateKind::Reading, DATE, &[]);
        assert_eq!(reading.body, reading_note_markdown(""));
        let scratch = template_seed(NoteTemplateKind::DailyScratch, DATE, &[]);
        assert_eq!(scratch.body, daily_scratch_markdown(DATE));
    }

    /// The key round-trip is exact; an unknown key is `None`, never a
    /// fallback template.
    #[test]
    fn template_keys_round_trip_and_unknown_keys_fail_typed() {
        for kind in NoteTemplateKind::ALL {
            assert_eq!(NoteTemplateKind::from_key(kind.key()), Some(kind));
        }
        assert_eq!(NoteTemplateKind::from_key("no-such-template"), None);
        assert_eq!(NoteTemplateKind::from_key(""), None);
    }

    // ---- capture context ----

    /// The context's body is the chat draft, the search query, or
    /// the palette query — the first real one wins; whitespace-only
    /// drafts are absent; no context is the empty scratch body.
    #[test]
    fn capture_context_prefers_the_first_real_draft() {
        let chat = CaptureContext {
            chat_draft: Some("  ship the 0.5 notes stage  ".to_string()),
            search_query: Some("invoices".to_string()),
            palette_query: Some("note".to_string()),
        };
        assert_eq!(chat.capture_body(), "ship the 0.5 notes stage");
        assert!(chat.has_context());

        let blank_chat = CaptureContext {
            chat_draft: Some("   ".to_string()),
            search_query: Some("invoices".to_string()),
            palette_query: None,
        };
        assert_eq!(blank_chat.capture_body(), "invoices");

        let palette_only = CaptureContext {
            palette_query: Some("  templates  ".to_string()),
            ..CaptureContext::default()
        };
        assert_eq!(palette_only.capture_body(), "templates");

        let none = CaptureContext::default();
        assert_eq!(none.capture_body(), "");
        assert!(!none.has_context());
    }

    // ---- capture title ----

    /// The title is the body's first real line, trimmed to a human
    /// length; an empty body falls back to the supplied stamp.
    #[test]
    fn capture_title_takes_the_first_line_and_falls_back() {
        assert_eq!(
            capture_title("first line\nsecond", "2026-12-05"),
            "first line"
        );
        assert_eq!(capture_title("   \n  second  ", "2026-12-05"), "second");
        assert_eq!(capture_title("", "2026-12-05"), "2026-12-05");
        assert_eq!(capture_title("   ", "2026-12-05"), "2026-12-05");
        let long = "x".repeat(100);
        let title = capture_title(&long, "fallback");
        assert_eq!(title.chars().count(), 58, "57 chars + the ellipsis");
        assert!(title.ends_with('…'));
    }

    // ---- the capture state machine ----

    /// D1.6 acceptance (the chord's contract): a capture dispatches
    /// once, lands into the banner, and a second chord while one is
    /// in flight is a no-op — one create at a time, no double notes.
    #[test]
    fn a_capture_dispatches_once_and_lands_into_the_banner() {
        let mut capture = QuickCapture::new();
        assert!(!capture.is_visible());

        let dispatch = capture.begin("milk and eggs".to_string(), "2026-12-05");
        assert_eq!(
            dispatch.expect("the chord dispatches"),
            ("milk and eggs".to_string(), "milk and eggs".to_string())
        );
        assert_eq!(capture.state(), &QuickCaptureState::InFlight);

        // A second chord while in flight: no-op, no second create.
        assert!(capture.begin("bread".to_string(), "2026-12-05").is_none());

        // The landing: the banner holds the STORED title and id.
        capture.landed(NoteSummary {
            id: "note-1".into(),
            title: "milk and eggs".into(),
            body: "milk and eggs".into(),
            tags: Vec::new(),
            anchor_kind: crate::view::notes::NoteAnchorKind::File,
            anchor_label: "milk and eggs".into(),
            anchor_start_ms: None,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        });
        assert!(capture.is_visible());
        assert_eq!(
            capture.banner(),
            Some(CaptureBanner::Landed {
                title: "milk and eggs".into()
            })
        );
        assert_eq!(capture.landed_id(), Some("note-1"));

        // Dismiss clears the banner.
        capture.dismissed();
        assert!(!capture.is_visible());
        assert_eq!(capture.state(), &QuickCaptureState::Idle);
        assert_eq!(capture.landed_id(), None);
    }

    /// A failed capture keeps the draft (the retry never retypes) and
    /// renders the typed reason; the dismiss clears it.
    #[test]
    fn a_failed_capture_keeps_the_draft_and_shows_the_reason() {
        let mut capture = QuickCapture::new();
        capture.begin("the good idea".to_string(), "2026-12-05");
        capture.failed("notes store not attached".to_string());

        assert!(capture.is_visible());
        assert_eq!(
            capture.banner(),
            Some(CaptureBanner::Failed {
                reason: "notes store not attached".into()
            })
        );
        assert_eq!(capture.pending_body(), Some("the good idea"));

        capture.dismissed();
        assert!(!capture.is_visible());
        assert_eq!(capture.pending_body(), None);
    }

    /// A chord with nothing to say (no context, no fallback) is a
    /// no-op — the store never sees a doomed empty create.
    #[test]
    fn an_empty_capture_is_a_no_op() {
        let mut capture = QuickCapture::new();
        assert!(capture.begin(String::new(), "").is_none());
        assert!(capture.begin("   ".to_string(), "  ").is_none());
        assert_eq!(capture.state(), &QuickCaptureState::Idle);
    }
}
