//! The iced shell: widgets over the view-models, nothing smarter.
//!
//! All state logic lives in `crate::view`; this module projects it into
//! elements and routes messages. The scene layer is imported read-only —
//! the shell never renders it, per the two-renderer split.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use iced::widget::{
    button, checkbox, column, container, row, scrollable, stack, text, text_editor, text_input,
};
use iced::{
    keyboard, theme, Background, Border, Color, Element, Length, Subscription, Task, Theme,
};

use crate::backend::{
    parse_chat_response, parse_usage_timings, AutomationDryRun, BackendError, ChatResponse,
    NoteSaveOutcome, PaletteCapabilityState, PermissionState, PlanPreviewSnapshot,
    PluginCatalogSnapshot, PluginInstallOutcome, SearchBacklinks, SearchResponse, ShellBackend,
    TierStateSnapshot,
};
use crate::view::automation_editor::{
    invocation_line, AutomationEditor, DryRunReport, EditorError, FileEventKindDraft, TriggerField,
    TriggerKind,
};
use crate::view::catalog::{CatalogPanel, InstallState};
use crate::view::chat::ChatSession;
use crate::view::note_templates::{
    CaptureBanner, CaptureContext, NoteTemplateKind, QuickCapture, TemplateSeed,
};
use crate::view::notes::NotesLibrary;
use crate::view::ocr::{IndexOutcome, OcrSession, SaveOutcome as OcrSaveOutcome};
use crate::view::palette::{
    recent_line, slowest_line, CommandPalette, PaletteAction, PaletteEntry, PaletteOutcome,
};
use crate::view::plan_preview::{permission_label, PlanPreview};
use crate::view::plan_strip::{PlanStrip, StripStatus};
use crate::view::quick_actions::{DerivedKind, QuickActionKind, QuickActionsModel};
use crate::view::search::{
    group_hits, preview_line, reason_line, semantic_band_rows, ungrouped_reason, FilterField,
    SearchState, SearchStatus,
};
use crate::view::settings::{ReindexUiState, SettingsSection, SettingsView, TransferState};
use crate::view::theme::{self as theme_vm, THEME_NAMES};
use crate::view::tier::TierPanel;
use crate::view::transcribe::{
    RunOutcome, SaveOutcome as TranscriptSaveOutcome, TranscribeSession,
};
use crate::view::usage::{now_ms, UsageLog};
use crate::view::vision::{SaveOutcome, VisionSession};
use serde_json::{json, Value};
use soryn_core::streaming::StreamEvent;
use soryn_core::{CapabilityMetadata, ExecutionReport, Principal};

const INK: Color = Color::from_rgb(0.88, 0.90, 0.96);
const MUTED: Color = Color::from_rgb(0.55, 0.58, 0.68);
const ERROR: Color = Color::from_rgb(0.90, 0.38, 0.38);
const SURFACE: Color = Color::from_rgb(0.07, 0.08, 0.12);
const SURFACE_RAISED: Color = Color::from_rgb(0.11, 0.12, 0.18);
const ACCENT: Color = Color::from_rgb(0.45, 0.62, 0.98);

/// The whole window's state; widgets are a projection of this.
pub struct ShellState {
    backend: Arc<dyn ShellBackend>,
    principal: Principal,
    intent_draft: String,
    chat: ChatSession,
    search: SearchState,
    palette: CommandPalette,
    strip: Option<PlanStrip>,
    /// The pending plan awaiting approval (D1.2): `Some` while the
    /// preview overlay is open — nothing executes until the user
    /// approves; a rejection disposes the whole struct.
    plan_preview: Option<PlanPreview>,
    /// The capability catalog as loaded — the tier panel's included-lists
    /// derive from its `required_tier` metadata (D6.4), never hardcoded.
    catalog: Vec<CapabilityMetadata>,
    /// Tier panel state (D6.4); `None` until the first backend read lands.
    tier: Option<TierPanel>,
    tier_panel_open: bool,
    /// Plugin catalog panel state (D7.4); `None` until the first browse
    /// lands. Browsing is press-triggered, not boot — the one network
    /// touch happens only when the user opens the panel.
    plugins: Option<CatalogPanel>,
    plugin_panel_open: bool,
    /// Session usage events (D6.2): every completed capability
    /// invocation the shell drives, feeding the palette's quick
    /// actions. Session-local — no persistence, no network.
    usage: UsageLog,
    /// The quick-action row as data (D4.4): pins restored from the
    /// settings store at boot, toggled by the palette's pin buttons,
    /// lab-derivation state fed by `lab.usage_timings` outcomes.
    quick_actions: QuickActionsModel,
    /// The active scene theme (stage 8, D8.1/D8.2): the built-in preset
    /// name the user last applied — set by a theme press or a boot
    /// restore, never derived from the scene's internal style fields, so
    /// the status line cannot drift from the user's actual choice.
    /// `false` in the tuple marks a live switch; the boot restore marks
    /// itself with `restored`.
    active_theme: String,
    /// How the active theme arrived: a live switch (false) or the boot
    /// restore (true) — the status line distinguishes the two honestly.
    theme_restored: bool,
    /// The last failed theme apply, if any — the status line keeps the
    /// typed error visible until the next successful apply.
    theme_error: Option<String>,
    /// The indexed settings view (stage 9, D9.1/D9.2): sections,
    /// deep-link state, the backend snapshot, and the transfer
    /// outcomes. Projection in `settings_overlay`.
    settings: SettingsView,
    /// D6.4: the privacy dashboard's rows — the backend's live read
    /// of every persistence surface, refreshed on section entry and
    /// after every clear. Empty until the first read lands.
    privacy_rows: Vec<crate::view::settings::PrivacyRowSnapshot>,
    /// The resolved usage-recording stop (D9.1): the boot snapshot and
    /// every toggle/import refresh keep this in sync with the store;
    /// the record sites read this field, never the file. Starts on —
    /// the default the store also resolves to.
    usage_recording: bool,
    /// D1.4: handle to the in-flight chat stream task — the Stop
    /// button aborts it, dropping the event stream and cancelling
    /// generation structurally.
    chat_stream_handle: Option<iced::task::Handle>,
    /// D3.2: the automation editor (overlay + drafts). `None` until
    /// the editor opens; drafts persist for the next open.
    automation_editor: Option<crate::view::automation_editor::AutomationEditor>,
    /// D3.2: the script pane's buffer. The text_editor widget owns
    /// its own edit state; this is the projection the widget reads
    /// and the edit actions mutate, synced to the view-model's
    /// script draft on every action.
    automation_script_content: iced::widget::text_editor::Content,
    /// D4.1: the ask-about-image session — the loaded image (memory
    /// only), the question draft, and the grounded answer. Projection
    /// in `vision_overlay`.
    vision: VisionSession,
    /// D4.1: whether the vision overlay is open.
    vision_open: bool,
    /// D4.2: the OCR capture flow — capture (or load), recognize, edit,
    /// index, save. Projection in `ocr_overlay`.
    ocr: OcrSession,
    /// D4.2: whether the OCR overlay is open.
    ocr_open: bool,
    /// D4.2: the editable text panel's buffer. The text_editor widget
    /// owns its edit state; this is the projection it reads, synced to
    /// the view-model's draft on every action (the script pane's
    /// pattern).
    ocr_text_content: iced::widget::text_editor::Content,
    /// D4.3: the transcribe session — the picked media file, the
    /// streaming segments, and the finished transcript. Projection in
    /// `transcribe_overlay`.
    transcribe: TranscribeSession,
    /// D4.3: whether the transcribe overlay is open.
    transcribe_open: bool,
    /// D4.3: handle to the in-flight transcription stream task — the
    /// Cancel button aborts it, dropping the event stream and
    /// cancelling the chunk loop structurally (the D1.4 pattern).
    transcribe_stream_handle: Option<iced::task::Handle>,
    /// D1.1: the notes library — the knowledge notes store's
    /// first-class surface: list, anchor filter, sort, full-text
    /// search, and the preview pane. Projection in `notes_overlay`.
    notes_library: NotesLibrary,
    /// D1.4: the backlink answers for the current search result set —
    /// notes anchored to the query and to each hit path. Empty until
    /// a fetch lands; a failed fetch is the empty state (logged),
    /// never a stale answer.
    note_backlinks: SearchBacklinks,
    /// D1.1: whether the notes overlay is open.
    notes_open: bool,
    /// D1.2: the note editor — create/edit/delete a knowledge note in
    /// a dedicated pane, with debounced autosave, typed conflict
    /// handling, and the session-scoped delete undo. Projection in
    /// `notes_overlay`'s editor mode.
    note_editor: crate::view::note_editor::NoteEditor,
    /// D1.2: the editor body's buffer — the text_editor projection
    /// pattern (`ocr_text_content`): the view-model holds the typed
    /// text, this holds the widget's cursor and selection.
    note_body_content: iced::widget::text_editor::Content,
    /// D1.3: the anchor panel — re-anchoring the selected note (kind,
    /// value, transcript offset). `Some` while open; Escape and the
    /// Cancel button discard the draft (re-anchoring is explicit).
    note_anchor_panel: Option<crate::view::note_anchor::AnchorPanel>,
    /// D1.6: the global quick capture — the chord's one-create state
    /// machine and its landed/failed banner. Session-scoped; the
    /// banner survives overlay closes until dismissed.
    quick_capture: QuickCapture,
    /// 0.4 D7.4: the first-run tour, `Some` while it is open. The
    /// boot snapshot decides (`should_start`): a completed tour never
    /// opens. Dropped on finish or skip — completion persists in the
    /// settings store, not here.
    first_run: Option<crate::view::first_run::FirstRun>,
    /// 0.4 D7.4: whether this session's boot snapshot has already
    /// decided the tour question. The snapshot refreshes on every
    /// settings open — only the first load of a session may start the
    /// tour, or an uncompleted flag would re-open it mid-session over
    /// other overlays.
    first_run_checked: bool,
    /// D2.4: handle to the in-flight reindex stream task — the Cancel
    /// button aborts it, dropping the stream; the engine's own rule
    /// (build copy discarded, live index untouched) does the rest.
    reindex_stream_handle: Option<iced::task::Handle>,
}

impl ShellState {
    /// Settle a chat reply: the streamed body becomes the message, or
    /// the failure surfaces inline. Shared by the streaming terminal
    /// event and the one-shot fallback path (D1.4) — one transcript
    /// shape either way.
    fn settle_chat(state: &mut Self, result: Result<ChatResponse, BackendError>) -> Task<Message> {
        match &result {
            Ok(response) => {
                state.chat.reply_completed(response);
                if state.usage_recording {
                    state.usage.record("chat.respond", now_ms());
                }
            }
            Err(error) => state.chat.reply_failed(&error.to_string()),
        }
        Task::none()
    }

    /// The host grants the shell principal its scope before handing the
    /// state over — permissions never mutate through the trait.
    pub fn new(backend: Arc<dyn ShellBackend>, principal: Principal) -> Self {
        Self {
            backend,
            principal,
            intent_draft: String::new(),
            chat: ChatSession::new(),
            search: SearchState::new(),
            palette: CommandPalette::new(),
            strip: None,
            plan_preview: None,
            catalog: Vec::new(),
            tier: None,
            tier_panel_open: false,
            plugins: None,
            plugin_panel_open: false,
            usage: UsageLog::new(),
            quick_actions: QuickActionsModel::new(Vec::new()),
            // Stage 8: the shell starts on the default look; the boot
            // task's restore replaces this when a theme is persisted.
            active_theme: theme_vm::DEFAULT_THEME.to_string(),
            theme_restored: false,
            theme_error: None,
            settings: SettingsView::new(),
            privacy_rows: Vec::new(),
            usage_recording: true,
            chat_stream_handle: None,
            automation_editor: None,
            automation_script_content: iced::widget::text_editor::Content::new(),
            vision: VisionSession::new(),
            vision_open: false,
            ocr: OcrSession::new(),
            ocr_open: false,
            ocr_text_content: iced::widget::text_editor::Content::new(),
            transcribe: TranscribeSession::new(),
            transcribe_open: false,
            transcribe_stream_handle: None,
            notes_library: NotesLibrary::new(),
            note_backlinks: SearchBacklinks::default(),
            notes_open: false,
            note_editor: crate::view::note_editor::NoteEditor::new(),
            note_body_content: iced::widget::text_editor::Content::new(),
            note_anchor_panel: None,
            quick_capture: QuickCapture::new(),
            // D7.4: the tour starts closed — the boot snapshot's
            // completion flag decides whether it opens at all.
            first_run: None,
            first_run_checked: false,
            reindex_stream_handle: None,
        }
    }

    pub fn boot_task(&self) -> Task<Message> {
        // Catalog feeds the tier panel's included-lists; the palette
        // snapshot (D6.1) feeds the palette with typed permission
        // states; tier state feeds the badge and panel; the theme
        // restore (stage 8) re-applies the persisted scene look.
        // Independent loads.
        let catalog_backend = Arc::clone(&self.backend);
        let tier_backend = Arc::clone(&self.backend);
        let palette_backend = Arc::clone(&self.backend);
        let theme_backend = Arc::clone(&self.backend);
        // D7.2: the saved searches ride the same boot batch — one local
        // settings read, no network.
        let saved_backend = Arc::clone(&self.backend);
        let saved = Task::perform(saved_backend.saved_searches(), |result| match result {
            Ok(saved) => Message::SavedSearchesLoaded(saved),
            Err(_) => Message::SavedSearchesLoaded(Vec::new()),
        });
        // D5.4: the recent searches ride the boot batch too — one local
        // settings read; the affordance and the usage-log seeding (the
        // analytics persistence gap, closed) both draw on it.
        let history_backend = Arc::clone(&self.backend);
        let history = Task::perform(history_backend.search_history(), |result| match result {
            Ok(history) => Message::SearchHistoryLoaded(history),
            Err(_) => Message::SearchHistoryLoaded(Vec::new()),
        });
        // Stage 9 (D9.1): the settings view's snapshot rides the boot
        // batch too — one local file/env read; a failure leaves the
        // sections on their honest loading state, never a wrong value.
        let settings_backend = Arc::clone(&self.backend);
        let settings = Task::perform(settings_backend.settings_snapshot(), |result| {
            Message::SettingsSnapshotLoaded(result)
        });
        let catalog = Task::perform(catalog_backend.catalog(), |result| match result {
            Ok(catalog) => Message::CatalogLoaded(catalog),
            Err(error) => Message::CatalogFailed(error.to_string()),
        });
        let tier = Task::perform(tier_backend.tier_state(), Message::TierStateLoaded);
        let palette = Task::perform(palette_backend.palette_state(), |result| match result {
            Ok(entries) => Message::PaletteStateLoaded(entries),
            Err(error) => Message::CatalogFailed(error.to_string()),
        });
        let theme = Task::perform(theme_backend.restore_theme(), Message::ThemeRestored);
        Task::batch([catalog, tier, palette, theme, saved, history, settings])
    }
}

/// Every interaction the shell can receive.
#[derive(Debug, Clone)]
pub enum Message {
    /// Ctrl+K toggles the palette; opening it focuses the command
    /// input so typing lands immediately — keyboard-first by design.
    TogglePalette,
    /// A key the shell ignores — the focus task's no-op map target.
    Noop,
    /// Escape closes whichever overlay is open (palette first, then
    /// the tier panel) — one key, one exit, no modal traps.
    CloseOverlay,
    ClosePalette,
    PaletteQuery(String),
    PaletteMove(isize),
    PaletteChoose,
    /// D6.1: the palette snapshot landed — every capability with its
    /// typed permission state.
    PaletteStateLoaded(Vec<PaletteCapabilityState>),
    /// 0.4 D6.2: a palette permission-label refresh failed — the
    /// previously loaded labels stay displayed until the next open,
    /// and nothing else changes. Inert by design: a missing refresh
    /// must never be mistaken for fresh state.
    PaletteStale,
    /// D6.2/D4.4: a derived quick action was pressed (lab-timing
    /// analytics).
    QuickActionPressed(DerivedKind),
    /// D6.2/D4.4: the quick action's `lab.usage_timings` outcome landed.
    QuickActionDone {
        kind: DerivedKind,
        result: Result<Value, BackendError>,
    },
    /// D4.4: a pinned quick action was pressed — same dispatch as
    /// choosing the capability's palette entry.
    QuickActionInvoke(String),
    /// D4.4: a palette entry's pin toggled — the model updates
    /// optimistically, the row persists to the settings store.
    QuickActionPinToggled(String),
    /// D4.4: the pin row's save landed. Carries the pre-toggle row so
    /// a failed save reverts the model to what the store actually
    /// holds.
    QuickActionPinPersisted {
        previous: Vec<String>,
        result: Result<(), BackendError>,
    },
    SearchInput(String),
    SearchSubmit,
    SearchDone(Result<SearchResponse, BackendError>),
    /// D7.2: a scoped-filter input changed (directory / type / after).
    SearchFilterInput(FilterField, String),
    /// D7.2: the saved searches loaded from the local settings store
    /// (pane start, and after each save).
    SavedSearchesLoaded(Vec<soryn_core::SavedSearch>),
    /// D5.4: the recent searches loaded from the local settings store
    /// (boot batch) — populates the affordance and seeds the usage log
    /// so the analytics loop sees prior sessions' queries.
    SearchHistoryLoaded(Vec<soryn_core::SearchHistoryEntry>),
    /// D5.4: run a recent search — refill the query and submit (the
    /// saved-search flow's shape).
    RecentSearchPressed(String),
    /// D5.4: clear the whole search history — the store, the in-memory
    /// usage log, and the affordance, in one user action.
    SearchHistoryClear,
    /// D5.4: the clear's outcome landed from the store.
    SearchHistoryCleared(Result<Vec<soryn_core::SearchHistoryEntry>, BackendError>),
    /// D7.2: run the named saved search — restores query + filters and
    /// submits.
    SavedSearchRun(String),
    /// D7.2: save the current query + filters under the query's name.
    SavedSearchSave,
    /// D7.2: the save's outcome landed (updated list, or typed error).
    SavedSearchSaved(Result<Vec<soryn_core::SavedSearch>, BackendError>),
    /// D2.4: the index-health read landed (or failed typed).
    IndexHealthLoaded(Result<crate::view::settings::IndexHealthSnapshot, BackendError>),
    /// D2.4: the user pressed Rebuild — start the streaming full
    /// reindex.
    IndexReindexStarted,
    /// D2.4: one event from the reindex stream — a progress chunk or
    /// the terminal Final/Failed.
    IndexReindexEvent(Result<StreamEvent, BackendError>),
    /// D2.4: the user pressed Cancel — abort the reindex stream task;
    /// the engine discards the build copy, the live index is untouched.
    IndexReindexStop,
    ChatInput(String),
    ChatSubmit,
    ChatDone(Result<ChatResponse, BackendError>),
    /// D1.4: one event from the streaming transport — a token chunk,
    /// or the terminal Final/Failed.
    ChatEvent(Result<StreamEvent, BackendError>),
    /// D1.4: the streaming transport closed — the terminal event
    /// (Final with the composed response, or Failed) landed.
    ChatStreamDone(Result<ChatResponse, BackendError>),
    /// D1.4: the user pressed Stop — abort the stream task; the
    /// partial body settles into the transcript as-is.
    ChatStop,
    IntentInput(String),
    IntentSubmit,
    IntentDone(Result<ExecutionReport, BackendError>),
    /// D1.2: the intent's plan preview landed — the shell opens the
    /// approve / reorder / reject overlay, or reports the typed
    /// planning failure in the strip.
    IntentPreviewed(Result<PlanPreviewSnapshot, BackendError>),
    /// D1.2: the previewed plan was approved — run it through the
    /// executor, in the order the user left it.
    PlanApproved,
    /// D1.2: the previewed plan was rejected — dispose it cleanly,
    /// nothing executed, no residue.
    PlanRejected,
    /// D1.2: move the selected step (Alt+↑/↓) — reorder the pending
    /// plan before approval.
    PlanStepMove(isize),
    CatalogLoaded(Vec<CapabilityMetadata>),
    CatalogFailed(String),
    /// D6.4: toggle the tier panel (badge press or palette entry).
    TierPanelToggled,
    /// D6.4: the backend's tier-state read landed.
    TierStateLoaded(Result<TierStateSnapshot, BackendError>),
    /// D6.4: the upgrade action was pressed — the backend resolves the
    /// configured external checkout (D6.5) and opens it in the user's
    /// default browser; the outcome renders in the panel.
    UpgradeRequested,
    /// D6.5: the checkout-open outcome landed.
    CheckoutOpened(Result<soryn_core::CheckoutOutcome, BackendError>),
    /// D6.5: the user picked a license file to import — the backend
    /// reads it, validates it offline, and flips the tier on success.
    LicenseFilePicked(Option<PathBuf>),
    /// D6.5: a license import's outcome landed.
    LicenseImported(Result<soryn_core::ImportOutcome, BackendError>),
    /// D6.5: the paste-a-license input changed.
    LicensePasteInput(String),
    /// D6.5: the pasted license was submitted for validation.
    LicensePasteSubmitted,
    /// D7.4: toggle the plugin catalog panel (status-bar press or
    /// palette entry). First open starts the one network touch.
    PluginPanelToggled,
    /// D7.4: the catalog browse landed.
    PluginCatalogLoaded(Result<PluginCatalogSnapshot, BackendError>),
    /// D7.4: the panel's filter draft changed.
    PluginFilterInput(String),
    /// D7.4: an install (or update) press for the named plugin.
    PluginInstallRequested(String),
    /// D7.4: the named plugin's install outcome landed.
    PluginInstallDone {
        name: String,
        result: Result<PluginInstallOutcome, BackendError>,
    },
    /// Stage 8 (D8.1): a theme button press — the apply goes through
    /// the registry capability and the choice persists.
    ThemePressed(String),
    /// Stage 8 (D8.1): the theme apply's outcome landed.
    ThemeApplied(Result<String, BackendError>),
    /// Stage 8 (D8.1): the boot restore of the persisted theme landed.
    ThemeRestored(Result<Option<String>, BackendError>),
    /// Stage 9 (D9.1): the settings view's backend snapshot landed.
    SettingsSnapshotLoaded(Result<crate::view::settings::SettingsSnapshot, BackendError>),
    /// Stage 9 (D9.1): a deep link landed on the indexed settings view
    /// at the named section (tier badge, catalog panel, theme row,
    /// usage pane, lab config row — any surface can point here).
    SettingsDeepLink(SettingsSection),
    /// Stage 9 (D9.1): the status-bar Settings press toggled the view.
    SettingsToggled,
    /// Stage 9 (D9.1): the user selected a section in the index.
    SettingsSectionSelected(SettingsSection),
    /// Stage 9 (D9.1): the analytics-privacy stop was pressed — the
    /// opposite of the current resolved state.
    UsageRecordingToggled,
    /// Stage 9 (D9.1): the stop's persist outcome landed.
    UsageRecordingSet(Result<(), BackendError>),
    /// Stage 9 (D9.2): the export press — backend signs, then the
    /// bytes are written to the user-picked destination.
    SettingsExportRequested,
    /// Stage 9 (D9.2): the signed export bytes landed (or the typed
    /// failure did).
    SettingsExportDone(Result<Vec<u8>, BackendError>),
    /// D6.4: the privacy dashboard's rows landed — one per persistence
    /// surface, with live counts and locations.
    PrivacyRowsLoaded(Result<Vec<crate::view::settings::PrivacyRowSnapshot>, BackendError>),
    /// D6.4: a row's clear press — the backend deletes the underlying
    /// data (the analytics row is cleared synchronously in the shell).
    PrivacyClearPressed(String),
    /// D6.4: the clear's outcome landed — the summary renders beside
    /// the rows and the rows re-read so the count shows the deletion.
    PrivacyClearDone {
        surface: String,
        result: Result<String, BackendError>,
    },
    /// Stage 9 (D9.2): the user picked a settings-backup file to
    /// import (`None` is the picker cancel — no state change).
    SettingsImportFilePicked(Option<PathBuf>),
    /// Stage 9 (D9.2): the import's verify+apply outcome landed.
    SettingsImportDone(Result<String, BackendError>),
    /// D2.3: the user typed in the Folders section's path draft.
    FolderDraftChanged(String),
    /// D2.3: the Folders section's Add press (draft path).
    FolderAddPressed,
    /// D2.3: a folder row's Remove press.
    FolderRemovePressed(String),
    /// D2.3: a folder row's Pause/Resume press (path, next paused state).
    FolderPausePressed(String, bool),
    /// D2.3: a folder operation's outcome landed — the fresh folder
    /// list on success, the typed rejection otherwise.
    FolderOpDone(Result<Vec<crate::view::settings::FolderSnapshot>, BackendError>),
    /// D6.3: a grant row's Approve press (the subject's open prompt
    /// — or a revoked grant's re-approval — remembered).
    PermissionPromptApprovePressed(String),
    /// D6.3: a grant row's Revoke press (the grant becomes a
    /// tombstone; the run gate blocks with a typed denial).
    PermissionGrantRevokePressed(String),
    /// D6.3: a grant operation's outcome landed — the fresh grant
    /// rows on success, the typed rejection otherwise.
    PermissionGrantDone(Result<Vec<crate::backend::PermissionGrantRow>, BackendError>),
    /// 0.4 D6.2: the user typed in the Capabilities section's name
    /// draft.
    PolicyDraftChanged(String),
    /// 0.4 D6.2: an effect press — the draft's or a row's capability
    /// set (upsert) to this effect.
    PolicyEffectPressed {
        capability: String,
        effect: soryn_core::PolicyEffect,
    },
    /// 0.4 D6.2: a policy row's Remove press.
    PolicyRemovePressed(String),
    /// 0.4 D6.2: a policy operation's outcome landed — the fresh
    /// policy list on success, the typed rejection otherwise.
    PolicyOpDone(Result<Vec<crate::view::settings::PolicyRowSnapshot>, BackendError>),
    /// D3.2: open the automation editor (palette entry / status-bar
    /// press) — blank drafts, or the last session's work in progress.
    AutomationEditorOpened,
    /// D3.2: Tab inside the editor overlay — iced's built-in widgets
    /// have no focus traversal, so the shell cycles focus itself.
    AutomationFocusNext,
    /// D3.2: the editor's name draft changed.
    AutomationNameChanged(String),
    /// D3.2: cycle the trigger picker forward (`]`).
    AutomationTriggerCycled,
    /// D3.2: cycle the trigger picker backward (`[`).
    AutomationTriggerCycledBack,
    /// D3.2: a trigger field draft changed (schedule expression,
    /// watched path, capability-event subscription).
    AutomationTriggerFieldChanged(crate::view::automation_editor::TriggerField, String),
    /// D3.2: toggle a file-event kind checkbox (file-event trigger).
    AutomationEventKindToggled(crate::view::automation_editor::FileEventKindDraft),
    /// D3.2: move the permission-checklist cursor (Alt+↑/↓ in the
    /// editor) or toggle the row under it (Space).
    AutomationPermissionCursorMoved(isize),
    AutomationPermissionToggledAtCursor,
    AutomationPermissionToggled(soryn_automation::Capability),
    /// D3.2: the script pane's content changed (the TextEditor's
    /// action stream, coalesced to the full draft).
    AutomationScriptChanged(String),
    /// D3.2: Save (Ctrl+S) — build + persist; the outcome lands as
    /// the notice line.
    AutomationSavePressed,
    /// D3.2: the save's outcome landed.
    AutomationSaveDone(Result<(), BackendError>),
    /// D3.2: Dry-run (Ctrl+D) — build + execute against the stubbed
    /// capability environment; the report lands as the report panel.
    AutomationDryRunPressed,
    /// D3.2: the dry run's report landed.
    AutomationDryRunDone(Result<AutomationDryRun, BackendError>),
    /// D3.2: close the editor (Escape) — drafts persist.
    AutomationEditorClosed,
    /// D3.2: the script pane's edit action (the text_editor's action
    /// stream). The buffer performs it, then the view-model's script
    /// draft syncs from the buffer.
    AutomationScriptEdited(iced::widget::text_editor::Action),
    /// D3.2: New — reset every draft to the blank automation.
    AutomationNewPressed,
    /// D4.1: toggle the vision surface (badge press or Ctrl+Shift+V).
    VisionOverlayToggled,
    /// D4.1: the OS image picker returned (`None` is the user
    /// cancelling — no state change).
    VisionImagePicked(Option<PathBuf>),
    /// D4.1: an image was dropped onto the window — the same load
    /// path the picker uses.
    VisionImageDropped(PathBuf),
    /// D4.1: the clipboard was read for a pasted image path.
    VisionPasteRequested,
    /// D4.1: the clipboard text landed — treated as an image file
    /// path; an unreadable path degrades typed.
    VisionImagePasted(String),
    /// D4.1: clear the loaded image (and its answer with it).
    VisionImageCleared,
    /// D4.1: the question draft changed.
    VisionQuestionChanged(String),
    /// D4.1: ask — the grounded answer (or typed failure) lands.
    VisionAskPressed,
    VisionAnswerLanded(Result<crate::view::vision::VisionAnswer, BackendError>),
    /// D4.1: save the exchange — the user's explicit persist action,
    /// the only path that writes anything.
    VisionSavePressed,
    /// D4.1: the save's outcome landed (the indexed note path, or the
    /// typed failure).
    VisionSaveDone(Result<String, BackendError>),
    /// D4.2: toggle the OCR surface (badge press or Ctrl+Shift+O).
    OcrOverlayToggled,
    /// D4.2: the region entry changed (`x,y,w,h`; empty = whole
    /// screen).
    OcrRegionChanged(String),
    /// D4.2: capture — the region entry (or the whole screen when
    /// empty) becomes the flow's image.
    OcrCapturePressed,
    /// D4.2: the capture landed (or its typed failure did).
    OcrCaptureDone(Result<crate::view::ocr::CapturedImage, BackendError>),
    /// D4.2: the OS image picker returned (`None` is the user
    /// cancelling — no state change). The fallback path where the
    /// platform capture backend is absent.
    OcrImagePicked(Option<PathBuf>),
    /// D4.2: run OCR on the captured image — the lines (or typed
    /// failure) land.
    OcrRunPressed,
    OcrLinesLanded(Result<Vec<String>, BackendError>),
    /// D4.2: the text panel's edit action (the text_editor's action
    /// stream). The buffer performs it, then the view-model's draft
    /// syncs from the buffer.
    OcrTextEdited(iced::widget::text_editor::Action),
    /// D4.2: index the panel's text — a searchable document lands.
    OcrIndexPressed,
    OcrIndexDone(Result<String, BackendError>),
    /// D4.2: save the panel's text as a note — the user's explicit
    /// persist action, the only path that writes anything.
    OcrSavePressed,
    OcrSaveDone(Result<String, BackendError>),
    /// D1.1: toggle the notes library (badge press or Ctrl+Shift+N).
    /// Opening fires a fresh notes read — the list is always the
    /// store's current state, never a stale snapshot.
    NotesOverlayToggled,
    /// D1.1: the notes list landed (or its typed failure did — the
    /// degraded state renders the reason, never a silent empty list).
    NotesLoaded(Result<Vec<crate::view::notes::NoteSummary>, BackendError>),
    /// D1.2: open the note editor on a new note (the New button).
    NoteEditorOpened,
    /// D1.2: open the note editor on the selected note (the Edit
    /// button or Ctrl+Shift+E). A no-op without an open library
    /// selection.
    NoteEditStarted,
    /// D1.2: the editor's Done button — a dirty draft dispatches its
    /// save on the way out; Escape rides CloseOverlay first.
    NoteEditorClosed,
    /// D1.2: the editor title's draft changed.
    NoteTitleChanged(String),
    /// D1.2: a text_editor action on the body buffer (the
    /// `OcrTextEdited` pattern — the buffer projects into the
    /// view-model's typed body).
    NoteBodyEdited(iced::widget::text_editor::Action),
    /// D1.2: the tags draft changed (comma-separated; the store
    /// normalizes, the editor's `parse_tags` mirrors it).
    NoteTagsChanged(String),
    /// D1.2: cycle the new note's anchor kind (file → search →
    /// transcript). Create-only; an edit preserves the stored anchor
    /// (anchor management is D1.3).
    NoteAnchorKindCycled,
    /// D1.2: the new note's anchor value changed (a path or a query,
    /// per the cycled kind).
    NoteAnchorValueChanged(String),
    /// D1.2: a save landed — the note as stored, or a typed conflict
    /// carrying the store's current copy (nothing overwritten).
    NoteSaved(Result<NoteSaveOutcome, BackendError>),
    /// D1.2: resolve the typed conflict by overwriting with the
    /// editor's draft, re-based on the store's current stamp.
    NoteConflictKeepMine,
    /// D1.2: resolve the typed conflict by abandoning the draft for
    /// the store's copy.
    NoteConflictReload,
    /// D1.2: the Delete press — arms the once-ask; nothing deletes
    /// yet.
    NoteDeletePressed,
    /// D1.2: the once-asked delete's Cancel.
    NoteDeleteCancelled,
    /// D1.2: the once-asked delete's confirm — the real dispatch.
    NoteDeleteConfirmed,
    /// D1.2: the delete landed (the pane closes onto the undo
    /// banner) or failed typed (the pane stays open).
    NoteDeleted(Result<crate::view::note_editor::DeletedNote, BackendError>),
    /// D1.2: the Undo press on the session-scoped delete banner.
    NoteUndoPressed,
    /// D1.2: the restore landed (the undo is spent) or failed typed
    /// (the buffer survives, the button lives).
    NoteRestored(Result<crate::view::notes::NoteSummary, BackendError>),
    /// D1.3: open the anchor panel on the selected note — re-anchor
    /// it (kind, value, transcript offset). A no-op without an open
    /// library selection.
    NoteAnchorPanelOpened,
    /// D1.3: the anchor panel's Cancel (or Escape) — the draft is
    /// discarded, nothing saved.
    NoteAnchorPanelClosed,
    /// D1.3: cycle the panel's anchor kind (file → search →
    /// transcript), the editor's create-time order.
    NoteAnchorPanelKindCycled,
    /// D1.3: the panel's anchor value changed (a path or a query,
    /// per the cycled kind).
    NoteAnchorPanelValueChanged(String),
    /// D1.3: the panel's transcript offset draft changed (blank =
    /// start of the media).
    NoteAnchorPanelStartMsChanged(String),
    /// D1.3: the panel's Apply — a validated draft dispatches the
    /// re-anchor; a draft that fails validation answers typed and
    /// nothing dispatches.
    NoteAnchorPanelApplyPressed,
    /// D1.3: the re-anchor landed — the note as stored, or a typed
    /// conflict carrying the store's current copy (nothing
    /// overwritten).
    NoteAnchorSaved(Result<NoteSaveOutcome, BackendError>),
    /// D1.3: the store's file-move repair journal landed — the
    /// banner and row markers surface what moved.
    NoteRepairsDrained(Result<Vec<crate::view::notes::AnchorRepairNotice>, BackendError>),
    /// D1.6: the global quick-capture chord (Ctrl+Shift+C) — the
    /// capture composes from the topmost surface's draft (chat,
    /// search, palette) and lands through the editor's create path;
    /// focus never moves.
    QuickCapturePressed,
    /// D1.6: the capture's create landed (the banner) or failed
    /// typed (the reason renders, the draft is kept).
    QuickCaptureDone(Result<crate::view::notes::NoteSummary, BackendError>),
    /// D1.6: dismiss the capture banner.
    QuickCaptureDismissed,
    /// D1.6: open the editor on the landed capture (the banner's
    /// Edit affordance) — a no-op without a landed capture.
    QuickCaptureEditStarted,
    /// D1.6: open the editor on a template's seeded draft (the
    /// editor's template row).
    NoteTemplateChosen(NoteTemplateKind),
    /// D1.1: cycle the anchor-kind filter (all → file → search →
    /// transcript → all).
    NotesAnchorFilterCycled,
    /// D1.1: cycle the sort order (updated → created → title).
    NotesSortCycled,
    /// D1.1: the search box's draft changed. A blank draft clears the
    /// ranked results — the list returns to show-all immediately.
    NotesQueryChanged(String),
    /// D1.1: run the full-text search (Enter in the box, or the
    /// button) — the `search.query` capability, scoped to knowledge.
    NotesSearchPressed,
    /// D1.1: the search's ranked note ids landed (or the typed
    /// failure did — the previous list order is kept).
    NotesSearched(Result<Vec<String>, BackendError>),
    /// D1.1: select a note row — the preview pane follows.
    NoteSelected(String),
    /// D1.4: the backlink answers for the current search landed —
    /// notes anchored to the query and to each hit path.
    NoteBacklinksLoaded(Result<SearchBacklinks, BackendError>),
    /// D1.4: a backlink row was pressed (search card or preview) —
    /// the library opens on that note.
    NoteBacklinkOpened(String),
    /// D1.4: "Find in search" — run the selected note's anchor
    /// target through the search pane (the note→target direction).
    NoteAnchorFindPressed,
    /// D4.3: toggle the transcribe surface (badge press or Ctrl+Shift+T).
    TranscribeOverlayToggled,
    /// D4.3: the OS file picker returned (`None` is the user
    /// cancelling — no state change).
    TranscribeFilePicked(Option<PathBuf>),
    /// D4.3: a media file was dropped onto the window — the same
    /// path the picker uses.
    TranscribeFileDropped(PathBuf),
    /// D4.3: clear the loaded file (and its run with it).
    TranscribeFileCleared,
    /// D4.3: transcribe — the stream opens; segments arrive as events.
    TranscribeStartPressed,
    /// D4.3: one progress chunk from the streaming transport — a
    /// finished timestamped segment.
    TranscribeEvent(Result<StreamEvent, BackendError>),
    /// D4.3: the transcription stream's transport failed before the
    /// stream existed — the terminal settle. (Run-level Final/Failed
    /// arrive as [`Message::TranscribeEvent`]s; this only carries the
    /// transport error the future resolves with.)
    TranscribeStreamDone(BackendError),
    /// D4.3: cancel the in-flight run — the partial stays on screen,
    /// nothing is persisted.
    TranscribeCancelPressed,
    /// D4.3: save the finished transcript — the user's explicit
    /// persist action, the only path that writes anything.
    TranscribeSavePressed,
    /// D4.3: the save's outcome landed (the indexed note path, or the
    /// typed failure).
    TranscribeSaveDone(Result<String, BackendError>),
    // ── 0.4 D7.4: the first-run tour ─────────────────────────────────
    /// Enter (or the Next button) on the tour — advance; on the last
    /// step this finishes the tour and persists the completion flag.
    FirstRunNext,
    /// The per-step skip — the step is recorded as skipped and the
    /// tour moves on; skipping the last step finishes the tour.
    FirstRunStepSkipped,
    /// Skip the whole tour from any step (Esc or the button). Ends
    /// the tour with the same persisted completion as finishing it —
    /// a skip is a decision, not a deferral.
    FirstRunSkipAll,
    /// A step's call-to-action: follow the pointer to the surface and
    /// complete the tour in the same press — engagement is the most
    /// honest completion there is, and a finished tour never nags.
    FirstRunOpenTarget(crate::view::first_run::CtaTarget),
    /// The completion persist landed. An error is logged and the tour
    /// stays closed — the flag staying unset is the honest state (the
    /// tour may open again next boot), never a re-open mid-session.
    FirstRunPersisted(Result<(), BackendError>),
}

/// D7.4: end the tour — drop it from the shell and persist the
/// completion flag. Every exit path (finish, skip-step on the last
/// step, skip-all, CTA) funnels here, so the "re-run never forced"
/// promise has exactly one implementation.
fn complete_first_run(state: &mut ShellState) -> Task<Message> {
    state.first_run = None;
    let backend = Arc::clone(&state.backend);
    Task::perform(backend.complete_first_run(), Message::FirstRunPersisted)
}

/// The update loop: pure state transitions plus at most one Task spawn.
pub fn update(state: &mut ShellState, message: Message) -> Task<Message> {
    match message {
        Message::TogglePalette => {
            // The preview is the topmost overlay: Ctrl+K disposes it —
            // redirecting to the palette rejects the pending plan, it
            // never leaves it pending behind another overlay.
            // D7.4: the tour is topmost while open — Ctrl+K would open
            // the palette underneath it, unseen; inert instead, the
            // same one-overlay-at-a-time rule every surface follows.
            if state.first_run.is_some() {
                Task::none()
            } else {
                state.plan_preview = None;
                if state.palette.is_open() {
                    state.palette.close();
                    Task::none()
                } else {
                    state.palette.open();
                    // 0.4 D6.2: the labels must predict the gate at open
                    // time — a policy authored since boot re-arms it live,
                    // so the permission snapshot re-reads on every open.
                    // A failed refresh keeps the previous labels until the
                    // next open; it never renders a wrong "allowed".
                    let refresh_backend = Arc::clone(&state.backend);
                    let refresh =
                        Task::perform(refresh_backend.palette_state(), |result| match result {
                            Ok(entries) => Message::PaletteStateLoaded(entries),
                            Err(_) => Message::PaletteStale,
                        });
                    Task::batch([
                        text_input::focus::<Message>(PALETTE_INPUT_ID).map(|_| Message::Noop),
                        refresh,
                    ])
                }
            }
        }
        Message::Noop => Task::none(),
        Message::CloseOverlay => {
            // One key, one exit: the topmost overlay closes first. On
            // the preview, Escape is a rejection — nothing executed.
            // D7.4: on the tour, Escape skips the whole tour (the
            // completion persists) — Escape never leaves the user
            // stuck, and never defers the tour to the next boot.
            if state.first_run.is_some() {
                return update(state, Message::FirstRunSkipAll);
            } else if state.plan_preview.is_some() {
                state.plan_preview = None;
            } else if state.automation_editor.is_some() {
                // The editor is an overlay like the others: Escape
                // closes it without saving, but the drafts survive —
                // a re-open shows the work in progress, matching the
                // view-model's keep-drafts contract.
                if let Some(editor) = state.automation_editor.as_mut() {
                    editor.close();
                }
            } else if state.palette.is_open() {
                state.palette.close();
            } else if state.tier_panel_open {
                state.tier_panel_open = false;
            } else if state.plugin_panel_open {
                state.plugin_panel_open = false;
            } else if state.settings.is_open() {
                state.settings.close();
            } else if state.vision_open {
                state.vision_open = false;
            } else if state.ocr_open {
                state.ocr_open = false;
            } else if state.transcribe_open {
                state.transcribe_open = false;
            } else if state.notes_open {
                // D1.2: Escape's first job inside the notes overlay
                // is the editor's — cancel the armed delete confirm,
                // then close the editor (a dirty draft dispatches its
                // save on the way out); only then does the overlay
                // itself close. D1.3: the anchor panel is the
                // innermost surface — Escape discards its draft
                // first.
                if state.note_anchor_panel.is_some() {
                    state.note_anchor_panel = None;
                } else if state.note_editor.confirm_delete() {
                    state.note_editor.cancel_delete();
                } else if state.note_editor.is_open() {
                    if let Some(save) = state.note_editor.close() {
                        return dispatch_note_save(state, save);
                    }
                } else {
                    state.notes_open = false;
                }
            }
            Task::none()
        }
        Message::ClosePalette => {
            state.palette.close();
            Task::none()
        }
        Message::PaletteQuery(query) => {
            state.palette.query_changed(query);
            Task::none()
        }
        Message::PaletteMove(delta) => {
            if state.notes_open {
                // The notes library owns the arrows while it is open:
                // the selection cursor walks the visible list.
                state.notes_library.move_selection(delta);
            } else if let Some(preview) = state.plan_preview.as_mut() {
                // The preview owns the arrows while it is open: move
                // the step cursor.
                preview.move_selection(delta);
            } else if state.palette.is_open() {
                state.palette.move_selection(delta);
            }
            Task::none()
        }
        Message::PlanStepMove(delta) => {
            // Alt+arrows belong to the topmost overlay that consumes
            // them: the editor's permission-checklist cursor when the
            // editor is open, otherwise the previewed plan's step.
            // Modifier combos only — unmodified arrows must keep
            // reaching the script pane's text cursor.
            if let Some(editor) = state.automation_editor.as_mut() {
                editor.move_permission_cursor(delta);
            } else if let Some(preview) = state.plan_preview.as_mut() {
                preview.move_step(delta);
            }
            Task::none()
        }
        Message::PaletteChoose => {
            // The preview owns Enter while it is open: approve the plan.
            if state.plan_preview.is_some() {
                return update(state, Message::PlanApproved);
            }
            // D7.4: the tour owns Enter while it is open — advance
            // (finishing on the last step). Enter reaches here through
            // the shared key map; the routing stays with the topmost
            // overlay, the same rule the preview follows.
            if state.first_run.is_some() {
                return update(state, Message::FirstRunNext);
            }
            if !state.palette.is_open() {
                return Task::none();
            }
            match state.palette.choose() {
                Some(action) => run_palette_action(state, action),
                None => Task::none(),
            }
        }
        Message::PaletteStateLoaded(entries) => {
            state
                .palette
                .set_entries(entries.into_iter().map(PaletteEntry::from).collect());
            Task::none()
        }
        // Inert: the stale labels stay until the next palette open
        // re-reads the snapshot — a failed refresh clears nothing.
        Message::PaletteStale => Task::none(),
        Message::QuickActionPressed(kind) => {
            // Inert until the session has usage events — no fake data.
            if state.usage.is_empty() || state.palette.in_flight().is_some() {
                return Task::none();
            }
            state.palette.invocation_started("lab.usage_timings");
            let input = state.usage.request_input(now_ms(), 0);
            let backend = Arc::clone(&state.backend);
            Task::perform(
                backend.invoke_capability("lab.usage_timings".to_string(), input),
                move |result| Message::QuickActionDone { kind, result },
            )
        }
        Message::QuickActionDone { kind, result } => {
            match &result {
                Ok(output) => {
                    // Same gate (D9.1): the quick action's own
                    // invocation is usage too.
                    if state.usage_recording {
                        state.usage.record("lab.usage_timings", now_ms());
                    }
                    let parsed = parse_usage_timings(output.clone());
                    state.palette.invocation_finished(match parsed {
                        Ok(rows) => match kind {
                            DerivedKind::Slowest => slowest_line(&rows),
                            DerivedKind::Recent => recent_line(&rows),
                        }
                        .map(|summary| PaletteOutcome::Invoked {
                            capability: "lab.usage_timings".to_string(),
                            summary,
                        })
                        .unwrap_or_else(|| PaletteOutcome::Denied {
                            capability: "lab.usage_timings".to_string(),
                            detail: format!(
                                "no {} data in the lab output — the pipeline ran but returned no rows",
                                if kind == DerivedKind::Slowest {
                                    "slowest-capability"
                                } else {
                                    "recent-use"
                                }
                            ),
                        }),
                        Err(error) => PaletteOutcome::Denied {
                            capability: "lab.usage_timings".to_string(),
                            detail: error.to_string(),
                        },
                    });
                }
                Err(error) => state.palette.invocation_finished(PaletteOutcome::Denied {
                    capability: "lab.usage_timings".to_string(),
                    detail: error.to_string(),
                }),
            }
            Task::none()
        }
        Message::QuickActionInvoke(id) => {
            // D4.4: a pinned quick action pressed — the same dispatch
            // as choosing the capability's palette entry (pane flows,
            // plan preview, permission bridge), and the palette closes
            // like any choose.
            if state.palette.in_flight().is_some() {
                return Task::none();
            }
            state.palette.close();
            run_palette_action(state, CommandPalette::action_for_capability(&id))
        }
        Message::QuickActionPinToggled(id) => {
            // D4.4: toggle in the model first (the row responds
            // immediately), then persist the whole row optimistically —
            // the usage-recording pattern. A failed save reverts the
            // model to the pre-toggle row.
            let previous = state.quick_actions.pins().to_vec();
            let was_pinned = state.quick_actions.is_pinned(&id);
            let changed = if was_pinned {
                state.quick_actions.unpin(&id)
            } else {
                state.quick_actions.pin(&id)
            };
            if !changed {
                return Task::none();
            }
            let pins = state.quick_actions.pins().to_vec();
            let backend = Arc::clone(&state.backend);
            Task::perform(backend.set_quick_action_pins(pins), move |result| {
                Message::QuickActionPinPersisted {
                    previous: previous.clone(),
                    result,
                }
            })
        }
        Message::QuickActionPinPersisted { previous, result } => {
            if let Err(error) = result {
                // The save failed: the model shows what the store
                // actually holds — the pre-toggle row.
                eprintln!("quick-action pin save failed: {error}");
                state.quick_actions = QuickActionsModel::new(previous);
            }
            Task::none()
        }
        Message::SearchInput(query) => {
            state.search.query_changed(query);
            Task::none()
        }
        Message::SearchSubmit => submit_search(state),
        Message::SearchFilterInput(field, value) => {
            state.search.filter_changed(field, value);
            Task::none()
        }
        Message::SavedSearchesLoaded(saved) => {
            state.search.saved_searches_loaded(saved);
            Task::none()
        }
        Message::SearchHistoryLoaded(history) => {
            state.search.recent_searches_loaded(history.clone());
            // D5.4, the analytics gap closed: the in-memory usage log
            // starts from the persisted history, so quick actions and
            // the lab's usage-timing pipeline see prior sessions'
            // queries — never an amnesiac first session. Seeded
            // entries carry the recorded timestamps verbatim.
            for entry in &history {
                state.usage.record("search.query", entry.timestamp_ms);
            }
            Task::none()
        }
        Message::RecentSearchPressed(query) => {
            state.search.query_changed(query);
            update(state, Message::SearchSubmit)
        }
        Message::SearchHistoryClear => {
            let backend = Arc::clone(&state.backend);
            Task::perform(
                backend.clear_search_history(),
                Message::SearchHistoryCleared,
            )
        }
        Message::SearchHistoryCleared(result) => match result {
            Ok(cleared) => {
                state.search.recent_searches_loaded(cleared);
                // Honored by analytics: the in-memory log empties too,
                // so a lab usage-timings request built afterwards
                // carries no search.query events — the pipeline's view
                // of history agrees with the user's clear.
                state.usage = crate::view::usage::UsageLog::new();
                Task::none()
            }
            Err(error) => {
                state.search.failed(format!("clear failed: {error}"));
                Task::none()
            }
        },
        Message::SavedSearchRun(name) => {
            // Restores query + filters, then the normal submit path —
            // one permission bridge, no second search path.
            if state.search.run_saved_search(&name).is_some() {
                submit_search(state)
            } else {
                Task::none()
            }
        }
        Message::SavedSearchSave => {
            if !state.search.can_save() {
                return Task::none();
            }
            let request = state.search.current_request();
            let name = request.query.clone();
            let backend = Arc::clone(&state.backend);
            Task::perform(backend.save_search(name, request), |result| {
                Message::SavedSearchSaved(result)
            })
        }
        Message::SavedSearchSaved(result) => match result {
            Ok(saved) => {
                state.search.saved_searches_loaded(saved);
                Task::none()
            }
            // A failed save is visible, not silent — same honesty rule
            // as every other pane error.
            Err(error) => {
                state.search.failed(format!("save failed: {error}"));
                Task::none()
            }
        },
        Message::SearchDone(result) => {
            match &result {
                Ok(response) => {
                    state.search.results_arrived(response.clone());
                    if state.usage_recording {
                        state.usage.record("search.query", now_ms());
                    }
                    // D5.4: the affordance refreshes from the store —
                    // the backend recorded this query; the pane shows
                    // it on the next render.
                    let history_backend = Arc::clone(&state.backend);
                    let history_task =
                        Task::perform(history_backend.search_history(), |result| match result {
                            Ok(history) => Message::SearchHistoryLoaded(history),
                            // The recording already happened (or
                            // already failed, logged); a read failure
                            // here never erases pane results.
                            Err(_) => Message::Noop,
                        });
                    // D1.4: the target→note answers for this result
                    // set — one batched read over the store (query
                    // plus hit paths); the cards render what the
                    // store actually holds. Distinct paths only —
                    // grouped display repeats paths.
                    let mut paths: Vec<String> = Vec::new();
                    for hit in &response.hits {
                        if !paths.contains(&hit.path) {
                            paths.push(hit.path.clone());
                        }
                    }
                    let links_backend = Arc::clone(&state.backend);
                    let query = response.query.clone();
                    let links_task = Task::perform(
                        links_backend.notes_backlinks(query, paths),
                        Message::NoteBacklinksLoaded,
                    );
                    return Task::batch([history_task, links_task]);
                }
                Err(error) => state.search.failed(error.to_string()),
            }
            Task::none()
        }
        // D2.4: the index-health read landed — the section renders the
        // indexer's own counters. A failure degrades typed: the panel
        // keeps its last data (or the honest empty state) and the error
        // is logged; the rest of the view is unaffected.
        Message::IndexHealthLoaded(result) => match result {
            Ok(health) => {
                state.settings.health_loaded(health);
                Task::none()
            }
            Err(error) => {
                eprintln!("index health read failed: {error}");
                Task::none()
            }
        },
        // D2.4: the Rebuild press — stream the full reindex, one
        // message per progress event. Abortable: Cancel drops the
        // stream and the engine discards its build copy.
        Message::IndexReindexStarted => {
            state.settings.reindex_started();
            let backend = Arc::clone(&state.backend);
            let stream_task = Task::future(backend.index_reindex()).then(|result| match result {
                Ok(events) => Task::run(events, Message::IndexReindexEvent),
                Err(error) => Task::done(Message::IndexReindexEvent(Err(error))),
            });
            let (abortable, handle) = stream_task.abortable();
            state.reindex_stream_handle = Some(handle);
            abortable
        }
        Message::IndexReindexEvent(event) => match event {
            Ok(StreamEvent::Chunk { data }) => {
                let processed = data.get("processed").and_then(Value::as_u64);
                let total = data.get("total").and_then(Value::as_u64);
                if let (Some(processed), Some(total)) = (processed, total) {
                    state.settings.reindex_progress(processed, total);
                }
                Task::none()
            }
            Ok(StreamEvent::Final { output }) => {
                state.reindex_stream_handle = None;
                let cancelled = output
                    .get("cancelled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let documents = output.get("documents").and_then(Value::as_u64).unwrap_or(0);
                state.settings.reindex_finished(cancelled, documents);
                // The counts just changed: refresh the health read so
                // the panel's numbers match the new index, not the old.
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.index_health(), |result| {
                    Message::IndexHealthLoaded(result)
                })
            }
            Ok(StreamEvent::Failed { message }) => {
                state.reindex_stream_handle = None;
                state.settings.reindex_failed(message);
                Task::none()
            }
            Err(error) => {
                state.reindex_stream_handle = None;
                state.settings.reindex_failed(error.to_string());
                Task::none()
            }
        },
        Message::IndexReindexStop => {
            // Abort drops the event stream → the CapabilityStream's
            // producer future drops → the engine exits at the next
            // document boundary, discards the build copy, and lands
            // the cancelled terminal record. The live index is what
            // it was before the run.
            if let Some(handle) = state.reindex_stream_handle.take() {
                handle.abort();
            }
            Task::none()
        }
        Message::ChatInput(text) => {
            state.chat.draft_changed(text);
            Task::none()
        }
        Message::ChatSubmit => match state.chat.send() {
            Some(message) => {
                // D1.4: stream over the D1.3 transport — each event
                // becomes a message as it arrives, so tokens render
                // progressively. The task is abortable: the Stop
                // button drops the stream, cancelling generation.
                let backend = Arc::clone(&state.backend);
                let stream_task =
                    Task::future(backend.chat_streaming(message)).then(|result| match result {
                        Ok(events) => Task::run(events, Message::ChatEvent),
                        Err(error) => Task::done(Message::ChatStreamDone(Err(error))),
                    });
                let (abortable, handle) = stream_task.abortable();
                state.chat_stream_handle = Some(handle);
                abortable
            }
            None => Task::none(),
        },
        // D1.4: a chunk or terminal event from the streaming transport.
        Message::ChatEvent(event) => match event {
            Ok(StreamEvent::Chunk { data }) => {
                // Token chunks are plain strings from the chat handler.
                let token = data.as_str().unwrap_or_default().to_string();
                state.chat.reply_chunk(&token);
                Task::none()
            }
            Ok(StreamEvent::Final { output }) => {
                state.chat_stream_handle = None;
                let result = parse_chat_response(output);
                ShellState::settle_chat(state, result)
            }
            Ok(StreamEvent::Failed { message }) => {
                state.chat_stream_handle = None;
                ShellState::settle_chat(
                    state,
                    Err(BackendError::CapabilityFailed {
                        capability: "chat.respond".to_string(),
                        message,
                    }),
                )
            }
            // A transport-level failure (denial before the stream
            // existed, or a dropped producer) — same settle path.
            Err(error) => {
                state.chat_stream_handle = None;
                ShellState::settle_chat(state, Err(error))
            }
        },
        Message::ChatStreamDone(result) => {
            state.chat_stream_handle = None;
            ShellState::settle_chat(state, result)
        }
        Message::ChatStop => {
            // Abort drops the event stream → the CapabilityStream's
            // producer future drops → the generator thread's next
            // token send fails → its stop flag flips → the loop ends.
            // The partial body settles into the transcript as-is.
            if let Some(handle) = state.chat_stream_handle.take() {
                handle.abort();
            }
            state.chat.reply_stopped();
            Task::none()
        }
        Message::ChatDone(result) => ShellState::settle_chat(state, result),
        Message::IntentInput(text) => {
            state.intent_draft = text;
            Task::none()
        }
        Message::IntentSubmit => {
            let text = state.intent_draft.trim().to_string();
            if text.is_empty() {
                return Task::none();
            }
            state.intent_draft = String::new();
            // D1.2: an intent plans first and previews — nothing runs
            // until the plan is approved.
            let backend = Arc::clone(&state.backend);
            let principal = state.principal.clone();
            Task::perform(
                backend.preview_intent(text, Value::Null, principal),
                Message::IntentPreviewed,
            )
        }
        Message::IntentPreviewed(result) => {
            match result {
                Ok(snapshot) => {
                    // The plan renders before anything executes.
                    state.plan_preview = Some(PlanPreview::from_snapshot(snapshot));
                }
                Err(error) => {
                    // An unplannable intent never opens a preview: the
                    // strip shows why, nothing guessed, nothing run.
                    state.plan_preview = None;
                    state.strip = Some(PlanStrip {
                        steps: Vec::new(),
                        status: StripStatus::Interrupted(error.to_string()),
                    });
                }
            }
            Task::none()
        }
        Message::PlanApproved => {
            // Approval is the executor's job: the previewed steps, in
            // the order the user left them, through the full registry
            // gate per step. The preview closes now; the strip reports.
            if let Some(preview) = state.plan_preview.take() {
                let steps = preview.approved_plan().steps;
                let backend = Arc::clone(&state.backend);
                let principal = state.principal.clone();
                Task::perform(backend.execute_plan(steps, principal), Message::IntentDone)
            } else {
                Task::none()
            }
        }
        Message::PlanRejected => {
            // A rejection disposes the plan cleanly: no execution, no
            // residue — the state dump is exactly what it was before.
            state.plan_preview = None;
            Task::none()
        }
        Message::IntentDone(result) => {
            match result {
                Ok(report) => {
                    state.strip = Some(PlanStrip::from_report(&report));
                    // D1.2: an approved plan's executed capabilities are
                    // usage like any other — the quick actions read the
                    // session log, so the record follows the run.
                    if state.usage_recording {
                        for record in &report.trace {
                            if matches!(record.outcome, soryn_core::StepOutcome::Executed { .. }) {
                                state.usage.record(&record.capability, now_ms());
                            }
                        }
                    }
                }
                Err(error) => {
                    // An unplannable intent is honest empty output: the
                    // strip shows why, nothing guessed.
                    state.strip = Some(PlanStrip {
                        steps: Vec::new(),
                        status: StripStatus::Interrupted(error.to_string()),
                    });
                }
            }
            Task::none()
        }
        Message::CatalogLoaded(catalog) => {
            // The tier panel's included-lists derive from the same
            // catalog — refresh them when it lands or changes. (The
            // palette has its own snapshot: PaletteStateLoaded.)
            if let Some(tier) = &mut state.tier {
                *tier = tier.clone().with_contents(&catalog);
            }
            state.catalog = catalog;
            Task::none()
        }
        Message::CatalogFailed(error) => {
            // Palette without a catalog stays openable but empty — the
            // error surfaces in the status line instead of a crash.
            eprintln!("catalog load failed: {error}");
            Task::none()
        }
        Message::TierPanelToggled => {
            state.tier_panel_open = !state.tier_panel_open;
            // Reopening re-reads tier state so the panel shows what is
            // true now, not what was true at boot.
            if state.tier_panel_open {
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.tier_state(), Message::TierStateLoaded)
            } else {
                Task::none()
            }
        }
        Message::TierStateLoaded(result) => match result {
            Ok(snapshot) => {
                let panel =
                    TierPanel::from_entitlements(&snapshot.entitlements, snapshot.settings_tier)
                        .with_contents(&state.catalog);
                state.tier = Some(panel);
                Task::none()
            }
            Err(error) => {
                // No tier display rather than a wrong one; the failure
                // is logged, the rest of the shell is unaffected.
                eprintln!("tier state load failed: {error}");
                Task::none()
            }
        },
        Message::UpgradeRequested => {
            // D6.5: the reserved integration point, now live — resolve
            // the configured external checkout and open it in the
            // user's default browser. The app makes no connection
            // itself; the OS launcher is the only network touch.
            let backend = Arc::clone(&state.backend);
            Task::perform(backend.open_checkout(), |result| {
                Message::CheckoutOpened(result)
            })
        }
        Message::CheckoutOpened(result) => {
            match result {
                Ok(outcome) => {
                    if let Some(tier) = &mut state.tier {
                        tier.checkout_opened(outcome);
                    }
                }
                Err(error) => {
                    if let Some(tier) = &mut state.tier {
                        tier.checkout_opened(soryn_core::CheckoutOutcome::Failed(
                            soryn_core::CheckoutError::BrowserLaunch(error.to_string()),
                        ));
                    }
                }
            }
            Task::none()
        }
        Message::LicenseFilePicked(picked) => {
            // The native file dialog returned: `None` is the user
            // cancelling — no state change, no error. A picked path is
            // read here (small file, one-shot) and handed to the
            // backend's offline validator.
            match picked {
                Some(path) => match std::fs::read(&path) {
                    Ok(bytes) => {
                        let backend = Arc::clone(&state.backend);
                        Task::perform(backend.import_license(bytes), |result| {
                            Message::LicenseImported(result)
                        })
                    }
                    Err(error) => {
                        if let Some(tier) = &mut state.tier {
                            tier.import_unreadable(error.to_string());
                        }
                        Task::none()
                    }
                },
                None => Task::none(),
            }
        }
        Message::LicenseImported(result) => {
            match result {
                Ok(outcome) => {
                    if let Some(tier) = &mut state.tier {
                        tier.import_finished(&outcome);
                    }
                    // A successful install changed enforcement state on
                    // the registry — re-read so the badge and panel show
                    // what is true now.
                    if matches!(&outcome, soryn_core::ImportOutcome::Installed { .. }) {
                        let backend = Arc::clone(&state.backend);
                        Task::perform(backend.tier_state(), Message::TierStateLoaded)
                    } else {
                        Task::none()
                    }
                }
                Err(error) => {
                    if let Some(tier) = &mut state.tier {
                        tier.import_unreadable(error.to_string());
                    }
                    Task::none()
                }
            }
        }
        Message::LicensePasteInput(draft) => {
            if let Some(tier) = &mut state.tier {
                tier.paste_changed(draft);
            }
            Task::none()
        }
        Message::LicensePasteSubmitted => {
            // Same import path as the file picker — the validator takes
            // bytes, so paste and file need no second code path.
            match state.tier.as_ref().and_then(|tier| tier.pasted_bytes()) {
                Some(bytes) => {
                    let backend = Arc::clone(&state.backend);
                    Task::perform(backend.import_license(bytes), |result| {
                        Message::LicenseImported(result)
                    })
                }
                None => Task::none(),
            }
        }
        Message::PluginPanelToggled => {
            state.plugin_panel_open = !state.plugin_panel_open;
            let needs_first_browse = state
                .plugins
                .as_ref()
                .is_none_or(CatalogPanel::should_rebrowse);
            if state.plugin_panel_open && needs_first_browse {
                // First open — or the retry after a failed read — starts
                // the browse: the one network touch, on the user's press.
                let backend = Arc::clone(&state.backend);
                state.plugins = Some(CatalogPanel::browsing());
                Task::perform(backend.plugin_catalog(), Message::PluginCatalogLoaded)
            } else {
                Task::none()
            }
        }
        Message::PluginCatalogLoaded(result) => {
            // The panel closed before the browse landed: drop the
            // result, the next open browses again.
            if let Some(panel) = state.plugins.as_mut() {
                match result {
                    Ok(snapshot) => *panel = CatalogPanel::from_snapshot(snapshot),
                    Err(error) => *panel = CatalogPanel::browse_failed(error.to_string()),
                }
            }
            Task::none()
        }
        Message::PluginFilterInput(draft) => {
            if let Some(panel) = state.plugins.as_mut() {
                panel.filter_changed(draft);
            }
            Task::none()
        }
        Message::PluginInstallRequested(name) => {
            let backend = Arc::clone(&state.backend);
            if let Some(panel) = state.plugins.as_mut() {
                panel.install_started(&name);
            }
            Task::perform(
                backend.plugin_catalog_install(name.clone()),
                move |result| Message::PluginInstallDone {
                    name: name.clone(),
                    result,
                },
            )
        }
        Message::PluginInstallDone { name, result } => {
            match (state.plugins.as_mut(), result) {
                (Some(panel), Ok(outcome)) => panel.install_finished(&name, &outcome),
                (Some(panel), Err(error)) => panel.install_failed(&name, error.to_string()),
                (None, _) => {}
            }
            Task::none()
        }
        // Stage 8 (D8.1): a theme press routes through the backend's
        // permission bridge — the registry gate (policy, scope, tier)
        // decides, then the choice persists. The press clears any prior
        // apply failure; the outcome message records the result.
        Message::ThemePressed(name) => {
            state.theme_error = None;
            let backend = Arc::clone(&state.backend);
            Task::perform(backend.apply_theme(name), Message::ThemeApplied)
        }
        Message::ThemeApplied(result) => match result {
            Ok(theme) => {
                state.active_theme = theme;
                state.theme_restored = false;
                state.theme_error = None;
                Task::none()
            }
            Err(error) => {
                // A denied or failed apply keeps the previous look and
                // renders the typed error in the status line — never a
                // silent failure, never an unapplied-but-claimed theme.
                state.theme_error = Some(error.to_string());
                Task::none()
            }
        },
        Message::ThemeRestored(result) => match result {
            // Nothing persisted or the persisted name did not apply:
            // stay on the default look, honestly unmarked. A backend
            // error reads the same way — a restore failure must never
            // block startup.
            Ok(Some(theme)) => {
                state.active_theme = theme;
                state.theme_restored = true;
                state.theme_error = None;
                Task::none()
            }
            Ok(None) | Err(_) => Task::none(),
        },
        // Stage 9 (D9.1): the settings snapshot landed — the sections
        // render what is true now, and the recording gate syncs with
        // the store's resolved value (file value, SORYN_USAGE_OFF
        // applied).
        Message::SettingsSnapshotLoaded(result) => match result {
            Ok(snapshot) => {
                state.usage_recording = snapshot.usage_recording;
                // D4.4: the pin row rides the same snapshot — pins are
                // settings, restored at boot like every other store
                // value. A fresh model, never a merge: the store holds
                // the truth.
                state.quick_actions = QuickActionsModel::new(snapshot.quick_action_pins.clone());
                // D7.4: the session's first snapshot decides the tour —
                // completed machines never see it again. Later snapshot
                // refreshes (every settings open) are inert for the
                // tour: an uncompleted flag must not re-open the tour
                // mid-session over other overlays.
                if !state.first_run_checked {
                    state.first_run_checked = true;
                    state.first_run =
                        crate::view::first_run::FirstRun::should_start(snapshot.first_run_complete);
                }
                state.settings.snapshot_loaded(snapshot);
                Task::none()
            }
            Err(error) => {
                // No snapshot rather than a wrong one; the failure is
                // logged, the rest of the shell is unaffected.
                eprintln!("settings snapshot load failed: {error}");
                Task::none()
            }
        },
        // ── 0.4 D7.4: the first-run tour ────────────────────────────
        // Enter / Next: the machine advances; finishing persists the
        // completion flag (the "re-run never forced" contract) and
        // drops the tour. A failed persist is logged, the tour stays
        // closed — the flag staying unset means the tour may open
        // again next boot, which is the honest failure state.
        Message::FirstRunNext => match state.first_run.as_mut() {
            Some(tour) => {
                if tour.advance() {
                    complete_first_run(state)
                } else {
                    Task::none()
                }
            }
            // Inert when closed — a stray message must never reopen
            // the tour (the routing guarantees it, the arm confirms).
            None => Task::none(),
        },
        // Skip this step: recorded on the model, same completion
        // semantics as advancing.
        Message::FirstRunStepSkipped => match state.first_run.as_mut() {
            Some(tour) => {
                if tour.skip_step() {
                    complete_first_run(state)
                } else {
                    Task::none()
                }
            }
            None => Task::none(),
        },
        // Skip the whole tour from any step — Escape's action. Ends
        // the tour with the same persisted completion as finishing
        // it: a skip is a decision, not a deferral.
        Message::FirstRunSkipAll => {
            if state.first_run.is_some() {
                complete_first_run(state)
            } else {
                Task::none()
            }
        }
        // A step's CTA: complete the tour in the same press (no
        // returning to it — engagement is the honest completion),
        // then route to the surface the step pointed at.
        Message::FirstRunOpenTarget(target) => {
            if state.first_run.take().is_none() {
                return Task::none();
            }
            match target {
                crate::view::first_run::CtaTarget::FolderSettings => {
                    update(state, Message::SettingsDeepLink(SettingsSection::Folders))
                }
                crate::view::first_run::CtaTarget::AutomationEditor => {
                    update(state, Message::AutomationEditorOpened)
                }
                crate::view::first_run::CtaTarget::PrivacyDashboard => {
                    update(state, Message::SettingsDeepLink(SettingsSection::Privacy))
                }
            }
        }
        Message::FirstRunPersisted(result) => {
            if let Err(error) = result {
                eprintln!("first-run completion could not be persisted: {error}");
            }
            Task::none()
        }
        // The deep-link entry: open the indexed view at the requested
        // section, closing any other overlay first (one overlay at a
        // time, same rule the palette presses follow). A fresh
        // snapshot rides every open so the sections never show a stale
        // value.
        Message::SettingsDeepLink(section) => {
            state.palette.close();
            state.tier_panel_open = false;
            state.plugin_panel_open = false;
            state.settings.deep_link(section);
            let backend = Arc::clone(&state.backend);
            let health_backend = Arc::clone(&state.backend);
            Task::batch([
                Task::perform(backend.settings_snapshot(), |result| {
                    Message::SettingsSnapshotLoaded(result)
                }),
                Task::perform(health_backend.index_health(), |result| {
                    Message::IndexHealthLoaded(result)
                }),
            ])
        }
        Message::SettingsToggled => {
            state.settings.toggle();
            if state.settings.is_open() {
                let backend = Arc::clone(&state.backend);
                let health_backend = Arc::clone(&state.backend);
                Task::batch([
                    Task::perform(backend.settings_snapshot(), |result| {
                        Message::SettingsSnapshotLoaded(result)
                    }),
                    // D2.4: the panel opens on the indexer's own
                    // counters, fresh every open — never a stale read.
                    Task::perform(health_backend.index_health(), |result| {
                        Message::IndexHealthLoaded(result)
                    }),
                ])
            } else {
                Task::none()
            }
        }
        Message::SettingsSectionSelected(section) => {
            state.settings.select(section);
            // D6.4: entering the Privacy section re-reads the rows —
            // the counts must reflect the live surfaces, not what
            // they were when the overlay last opened.
            if section == SettingsSection::Privacy {
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.privacy_snapshot(), |result| {
                    Message::PrivacyRowsLoaded(result)
                })
            } else {
                Task::none()
            }
        }
        // D6.4: the privacy dashboard's rows landed (or the read
        // failed — the section renders the typed reason and the rows
        // stay whatever they last were).
        Message::PrivacyRowsLoaded(result) => {
            match result {
                Ok(rows) => state.privacy_rows = rows,
                Err(error) => eprintln!("privacy snapshot failed: {error}"),
            }
            Task::none()
        }
        // D6.4: a row's clear press. The analytics row is the shell's
        // own in-memory state — cleared synchronously; everything
        // else routes to the backend's real deletion.
        Message::PrivacyClearPressed(surface) => {
            if surface == "analytics" {
                state.usage.clear();
                state.settings.privacy_clear_finished(
                    crate::view::settings::PrivacyClearState::Cleared(
                        "cleared session usage events".to_string(),
                    ),
                );
                Task::none()
            } else {
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.privacy_clear(surface.clone()), move |result| {
                    Message::PrivacyClearDone {
                        surface: surface.clone(),
                        result,
                    }
                })
            }
        }
        // D6.4: the clear's outcome landed — record it for the row's
        // outcome line, then re-read the rows so the counts show the
        // deletion (a clear that leaves a stale count is a lie).
        Message::PrivacyClearDone { surface, result } => {
            match &result {
                Ok(summary) => state.settings.privacy_clear_finished(
                    crate::view::settings::PrivacyClearState::Cleared(format!(
                        "{surface}: {summary}"
                    )),
                ),
                Err(error) => state.settings.privacy_clear_finished(
                    crate::view::settings::PrivacyClearState::Failed(error.to_string()),
                ),
            }
            let backend = Arc::clone(&state.backend);
            Task::perform(backend.privacy_snapshot(), |rows| {
                Message::PrivacyRowsLoaded(rows)
            })
        }
        Message::UsageRecordingToggled => {
            let next = !state.usage_recording;
            state.usage_recording = next;
            let backend = Arc::clone(&state.backend);
            Task::perform(backend.set_usage_recording(next), move |result| {
                Message::UsageRecordingSet(result)
            })
        }
        Message::UsageRecordingSet(result) => {
            if let Err(error) = result {
                // The save failed: revert the optimistic flip so the
                // stop shows what the store actually holds.
                state.usage_recording = !state.usage_recording;
                eprintln!("usage-recording save failed: {error}");
            }
            Task::none()
        }
        // D2.3: the Folders section's draft and operations. Every
        // operation goes through the backend's folders.manage path and
        // lands as a FolderOpDone — success is the fresh list (the
        // notice clears, the add draft resets), failure is the typed
        // reason as the section's notice.
        Message::FolderDraftChanged(draft) => {
            state.settings.set_folder_draft(draft);
            Task::none()
        }
        Message::FolderAddPressed => {
            let path = state.settings.folder_draft().trim().to_string();
            if path.is_empty() {
                state
                    .settings
                    .set_folder_notice(Some("Enter a folder path to add.".to_string()));
                Task::none()
            } else {
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.add_folder(path), Message::FolderOpDone)
            }
        }
        Message::FolderRemovePressed(path) => {
            let backend = Arc::clone(&state.backend);
            Task::perform(backend.remove_folder(path), Message::FolderOpDone)
        }
        Message::FolderPausePressed(path, paused) => {
            let backend = Arc::clone(&state.backend);
            Task::perform(
                backend.set_folder_paused(path, paused),
                Message::FolderOpDone,
            )
        }
        Message::FolderOpDone(result) => match result {
            Ok(folders) => {
                state.settings.set_folder_notice(None);
                state.settings.set_folder_draft(String::new());
                state.settings.folders_updated(folders);
                Task::none()
            }
            Err(error) => {
                state.settings.set_folder_notice(Some(error.to_string()));
                Task::none()
            }
        },
        // D6.3: the Permissions section's approve/revoke presses.
        // Every op returns the refreshed grant rows — success is the
        // fresh list (the notice clears), failure the typed reason.
        Message::PermissionPromptApprovePressed(subject) => {
            let backend = Arc::clone(&state.backend);
            Task::perform(
                backend.permission_prompt_approve(subject),
                Message::PermissionGrantDone,
            )
        }
        Message::PermissionGrantRevokePressed(subject) => {
            let backend = Arc::clone(&state.backend);
            Task::perform(
                backend.permission_grant_revoke(subject),
                Message::PermissionGrantDone,
            )
        }
        Message::PermissionGrantDone(result) => match result {
            Ok(rows) => {
                state.settings.set_grant_notice(None);
                let snapshots = rows
                    .into_iter()
                    .map(|row| crate::view::settings::GrantRowSnapshot {
                        subject: row.subject,
                        scopes: row.scopes,
                        status: row.status,
                    })
                    .collect();
                state.settings.grants_updated(snapshots);
                Task::none()
            }
            Err(error) => {
                state.settings.set_grant_notice(Some(error.to_string()));
                Task::none()
            }
        },
        // 0.4 D6.2: the Capabilities section's editor — the same draft
        // and outcome discipline as the Folders section. An effect
        // press is an upsert through the backend's policy path, so the
        // gate re-arms without a restart; the fresh list is the
        // success display, the typed reason the failure's.
        Message::PolicyDraftChanged(draft) => {
            state.settings.set_policy_draft(draft);
            Task::none()
        }
        Message::PolicyEffectPressed { capability, effect } => {
            let capability = capability.trim().to_string();
            if capability.is_empty() {
                state.settings.set_policy_notice(Some(
                    "Enter a capability name (or a trailing-* glob) to set.".to_string(),
                ));
                Task::none()
            } else {
                let backend = Arc::clone(&state.backend);
                Task::perform(
                    backend.set_capability_policy(capability, effect),
                    Message::PolicyOpDone,
                )
            }
        }
        Message::PolicyRemovePressed(capability) => {
            let backend = Arc::clone(&state.backend);
            Task::perform(
                backend.remove_capability_policy(capability),
                Message::PolicyOpDone,
            )
        }
        Message::PolicyOpDone(result) => match result {
            Ok(policies) => {
                state.settings.set_policy_notice(None);
                state.settings.set_policy_draft(String::new());
                state.settings.policies_updated(policies);
                // 0.4 D6.2: the edit re-armed the gate live — refresh
                // the palette's permission labels so they predict it
                // without a reopen. A failed refresh keeps the previous
                // labels (PaletteStale), never a rendered "allowed".
                let refresh_backend = Arc::clone(&state.backend);
                Task::perform(refresh_backend.palette_state(), |result| match result {
                    Ok(entries) => Message::PaletteStateLoaded(entries),
                    Err(_) => Message::PaletteStale,
                })
            }
            Err(error) => {
                state.settings.set_policy_notice(Some(error.to_string()));
                Task::none()
            }
        },
        // D3.2: the automation editor. Every arm is a pure state
        // transition plus at most one Task; the editor's own
        // validation runs before the backend ever sees a draft.
        Message::AutomationEditorOpened => {
            let editor = state
                .automation_editor
                .get_or_insert_with(AutomationEditor::new);
            editor.open();
            // The script buffer is the widget's projection of the
            // draft: reloaded on every open, so a re-opened editor
            // (drafts persist) shows the work in progress.
            state.automation_script_content =
                iced::widget::text_editor::Content::with_text(editor.script());
            // Keyboard-first: opening the editor lands focus in the
            // name field, the first thing an author types.
            text_input::focus::<Message>(AUTOMATION_NAME_INPUT_ID).map(|_| Message::Noop)
        }
        Message::AutomationFocusNext => {
            // Tab anywhere in the shell cycles widget focus; the
            // editor is where it matters — name field, trigger
            // fields, permission checkboxes, script pane, actions —
            // the full authoring loop without the pointer.
            iced::widget::focus_next::<Message>()
        }
        Message::AutomationNameChanged(name) => {
            if let Some(editor) = &mut state.automation_editor {
                editor.set_name(name);
            }
            Task::none()
        }
        Message::AutomationTriggerCycled => {
            if let Some(editor) = &mut state.automation_editor {
                editor.cycle_trigger();
            }
            Task::none()
        }
        Message::AutomationTriggerCycledBack => {
            if let Some(editor) = &mut state.automation_editor {
                editor.cycle_trigger_back();
            }
            Task::none()
        }
        Message::AutomationTriggerFieldChanged(field, value) => {
            if let Some(editor) = &mut state.automation_editor {
                editor.set_trigger_field(field, value);
            }
            Task::none()
        }
        Message::AutomationEventKindToggled(kind) => {
            if let Some(editor) = &mut state.automation_editor {
                editor.toggle_event_kind(kind);
            }
            Task::none()
        }
        Message::AutomationPermissionCursorMoved(delta) => {
            if let Some(editor) = &mut state.automation_editor {
                editor.move_permission_cursor(delta);
            }
            Task::none()
        }
        Message::AutomationPermissionToggledAtCursor => {
            if let Some(editor) = &mut state.automation_editor {
                editor.toggle_permission_at_cursor();
            }
            Task::none()
        }
        Message::AutomationPermissionToggled(capability) => {
            if let Some(editor) = &mut state.automation_editor {
                editor.toggle_permission(capability);
            }
            Task::none()
        }
        Message::AutomationScriptChanged(script) => {
            if let Some(editor) = &mut state.automation_editor {
                editor.set_script(script);
            }
            Task::none()
        }
        Message::AutomationSavePressed => {
            let Some(editor) = &mut state.automation_editor else {
                return Task::none();
            };
            match editor.build() {
                Ok(automation) => {
                    let backend = Arc::clone(&state.backend);
                    Task::perform(
                        backend.automation_save(automation),
                        Message::AutomationSaveDone,
                    )
                }
                Err(error) => {
                    editor.save_finished(Err(error));
                    Task::none()
                }
            }
        }
        Message::AutomationSaveDone(result) => {
            if let Some(editor) = &mut state.automation_editor {
                // One outcome, one landing: success carries the name
                // the automation saved under; failure carries the
                // backend's typed reason.
                let outcome = match result {
                    Ok(()) => Ok(editor.name().to_string()),
                    Err(error) => Err(EditorError::SaveRejected(error.to_string())),
                };
                editor.save_finished(outcome);
            }
            Task::none()
        }
        Message::AutomationDryRunPressed => {
            let Some(editor) = &mut state.automation_editor else {
                return Task::none();
            };
            match editor.build() {
                Ok(automation) => {
                    let backend = Arc::clone(&state.backend);
                    Task::perform(
                        backend.automation_dry_run(automation),
                        |result| match result {
                            Ok(run) => Message::AutomationDryRunDone(Ok(run)),
                            Err(error) => Message::AutomationDryRunDone(Err(error)),
                        },
                    )
                }
                Err(error) => {
                    editor.dry_run_finished(Err(error));
                    Task::none()
                }
            }
        }
        Message::AutomationDryRunDone(result) => {
            if let Some(editor) = &mut state.automation_editor {
                // Map the backend error into the editor's typed one
                // first, so the report lands in exactly one shape.
                let report = result
                    .map_err(|error| EditorError::DryRunFailed(error.to_string()))
                    .map(|run| {
                        let invocations = run
                            .invocations
                            .iter()
                            .map(|(capability, action, outcome)| {
                                invocation_line(capability, action, outcome)
                            })
                            .collect();
                        if run.completed {
                            DryRunReport::Completed {
                                invocations,
                                result: run.result.clone(),
                            }
                        } else {
                            DryRunReport::Failed {
                                reason: run.result.clone(),
                            }
                        }
                    });
                editor.dry_run_finished(report);
            }
            Task::none()
        }
        Message::AutomationEditorClosed => {
            if let Some(editor) = &mut state.automation_editor {
                editor.close();
            }
            Task::none()
        }
        Message::AutomationScriptEdited(action) => {
            // The buffer performs the edit, then the view-model's
            // draft syncs from it — one source of truth per direction:
            // the widget owns the buffer while typing, the draft owns
            // it everywhere else (build, tests, persistence).
            state.automation_script_content.perform(action);
            if let Some(editor) = &mut state.automation_editor {
                let script = script_from_buffer(&state.automation_script_content);
                editor.set_script(script);
            }
            Task::none()
        }
        Message::AutomationNewPressed => {
            if let Some(editor) = &mut state.automation_editor {
                editor.reset();
                state.automation_script_content =
                    iced::widget::text_editor::Content::with_text(editor.script());
            }
            Task::none()
        }
        // D4.1: the vision surface. The image is read here (one-shot,
        // small file — the same pattern the license import uses) and
        // held in memory only; an unreadable file says so instead of
        // guessing. The answer and the save go through the backend,
        // which goes through the registry — the one gate.
        Message::VisionOverlayToggled => {
            state.vision_open = !state.vision_open;
            Task::none()
        }
        Message::VisionImagePicked(picked) => match picked {
            Some(path) => match std::fs::read(&path) {
                Ok(bytes) => {
                    state.vision.image_loaded(path, bytes);
                    Task::none()
                }
                Err(error) => {
                    state
                        .vision
                        .load_failed(format!("image could not be read: {error}"));
                    Task::none()
                }
            },
            None => Task::none(),
        },
        Message::VisionImageDropped(path) => match std::fs::read(&path) {
            Ok(bytes) => {
                state.vision.image_loaded(path, bytes);
                Task::none()
            }
            Err(error) => {
                state
                    .vision
                    .load_failed(format!("image could not be read: {error}"));
                Task::none()
            }
        },
        Message::VisionPasteRequested => {
            // The clipboard read is async; the text lands as
            // VisionImagePasted. An empty clipboard lands as an empty
            // string and fails typed there.
            iced::clipboard::read().map(|text| Message::VisionImagePasted(text.unwrap_or_default()))
        }
        Message::VisionImagePasted(text) => {
            // A file manager's "copy as path" often wraps in quotes;
            // trim them before judging the path.
            let path = PathBuf::from(text.trim().trim_matches('"'));
            match std::fs::read(&path) {
                Ok(bytes) => {
                    state.vision.image_loaded(path, bytes);
                    Task::none()
                }
                Err(_) => {
                    state.vision.load_failed(
                        "the clipboard does not hold a readable image path".to_string(),
                    );
                    Task::none()
                }
            }
        }
        Message::VisionImageCleared => {
            state.vision.image_cleared();
            Task::none()
        }
        Message::VisionQuestionChanged(draft) => {
            state.vision.question_changed(draft);
            Task::none()
        }
        Message::VisionAskPressed => {
            // The session guards the preconditions (image + question,
            // one ask at a time); an ineligible press is a no-op.
            match state.vision.ask() {
                Some(image_bytes) => {
                    let question = state.vision.question().trim().to_string();
                    let backend = Arc::clone(&state.backend);
                    Task::perform(backend.vision_ask(image_bytes, question), |result| {
                        Message::VisionAnswerLanded(result)
                    })
                }
                None => Task::none(),
            }
        }
        Message::VisionAnswerLanded(result) => {
            // The view-model speaks in plain strings; the backend
            // error's Display is the typed reason the pane shows.
            state
                .vision
                .answer_landed(result.map_err(|error| error.to_string()));
            Task::none()
        }
        Message::VisionSavePressed => {
            match state.vision.save() {
                Some((question, answer, citations, image_path)) => {
                    let backend = Arc::clone(&state.backend);
                    Task::perform(
                        backend.save_vision_exchange(question, answer, citations, image_path),
                        Message::VisionSaveDone,
                    )
                }
                // Nothing answered (or already saved): no-op, the
                // surface never fakes a write.
                None => Task::none(),
            }
        }
        Message::VisionSaveDone(result) => {
            state.vision.save_finished(match result {
                Ok(path) => SaveOutcome::Saved(path),
                Err(error) => SaveOutcome::Failed(error.to_string()),
            });
            Task::none()
        }
        // D4.2: the OCR capture flow. The capture (or image load) is
        // memory-only; the capability drives recognition; index and
        // save are the explicit persistence actions on the editable
        // draft.
        Message::OcrOverlayToggled => {
            state.ocr_open = !state.ocr_open;
            if state.ocr_open && state.ocr.text() != ocr_text_from_buffer(&state.ocr_text_content) {
                // Reopening shows the session's current draft (the
                // panel follows the view-model, never the reverse).
                state.ocr_text_content =
                    iced::widget::text_editor::Content::with_text(state.ocr.text());
            }
            Task::none()
        }
        Message::OcrRegionChanged(entry) => {
            state.ocr.region_changed(entry);
            Task::none()
        }
        Message::OcrCapturePressed => {
            let entry = state.ocr.region_entry().to_string();
            // A malformed entry reports typed now — the capture never
            // runs on a region that could not be parsed.
            if let Some(Err(reason)) = state.ocr.region() {
                state.ocr.capture_failed(reason);
                return Task::none();
            }
            let backend = Arc::clone(&state.backend);
            Task::perform(backend.capture_screen(entry), Message::OcrCaptureDone)
        }
        Message::OcrCaptureDone(result) => match result {
            Ok(image) => {
                state.ocr.capture_ready(image);
                state.ocr_text_content = iced::widget::text_editor::Content::new();
                Task::none()
            }
            Err(error) => {
                state.ocr.capture_failed(error.to_string());
                Task::none()
            }
        },
        Message::OcrImagePicked(picked) => match picked {
            Some(path) => match crate::capture::load_image_file(&path) {
                Ok(frame) => match crate::view::ocr::CapturedImage::from_frame(&frame, None) {
                    Ok(image) => {
                        state.ocr.capture_ready(image);
                        state.ocr_text_content = iced::widget::text_editor::Content::new();
                        Task::none()
                    }
                    Err(reason) => {
                        state.ocr.capture_failed(reason);
                        Task::none()
                    }
                },
                Err(error) => {
                    state.ocr.capture_failed(error.to_string());
                    Task::none()
                }
            },
            // Cancelled: no state change, nothing judged.
            None => Task::none(),
        },
        Message::OcrRunPressed => match state.ocr.run() {
            Some(png) => {
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.ocr_extract(png), Message::OcrLinesLanded)
            }
            // Nothing captured (or already running): no-op, the
            // surface never fakes a run.
            None => Task::none(),
        },
        Message::OcrLinesLanded(result) => {
            // The view-model speaks in plain strings; the backend
            // error's Display is the typed reason the pane shows.
            state
                .ocr
                .lines_landed(result.map_err(|error| error.to_string()));
            state.ocr_text_content =
                iced::widget::text_editor::Content::with_text(state.ocr.text());
            Task::none()
        }
        Message::OcrTextEdited(action) => {
            state.ocr_text_content.perform(action);
            state
                .ocr
                .text_changed(ocr_text_from_buffer(&state.ocr_text_content));
            Task::none()
        }
        Message::OcrIndexPressed => match state.ocr.index() {
            Some(text) => {
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.index_ocr_result(text), Message::OcrIndexDone)
            }
            None => Task::none(),
        },
        Message::OcrIndexDone(result) => {
            state.ocr.index_finished(match result {
                Ok(doc_id) => IndexOutcome::Indexed(doc_id),
                Err(error) => IndexOutcome::Failed(error.to_string()),
            });
            Task::none()
        }
        Message::OcrSavePressed => match state.ocr.save() {
            Some((text, source)) => {
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.save_ocr_note(text, source), Message::OcrSaveDone)
            }
            None => Task::none(),
        },
        Message::OcrSaveDone(result) => {
            state.ocr.save_finished(match result {
                Ok(path) => OcrSaveOutcome::Saved(path),
                Err(error) => OcrSaveOutcome::Failed(error.to_string()),
            });
            Task::none()
        }

        // D1.1: the notes library. Every read rides the backend
        // trait — the store itself never leaks into the shell — and
        // every failure lands typed in the view-model.
        Message::NotesOverlayToggled => {
            state.notes_open = !state.notes_open;
            if state.notes_open {
                let backend = Arc::clone(&state.backend);
                Task::batch([
                    Task::perform(backend.notes_list(), Message::NotesLoaded),
                    // D1.3: surface the moves that landed while the
                    // overlay was closed — the repair banner's source.
                    Task::perform(backend.notes_repairs(), Message::NoteRepairsDrained),
                    // Keyboard-first: the search box is focused on
                    // open, the palette's pattern.
                    text_input::focus::<Message>(NOTES_SEARCH_INPUT_ID).map(|_| Message::Noop),
                ])
            } else {
                Task::none()
            }
        }
        Message::NotesLoaded(result) => match result {
            Ok(notes) => {
                state.notes_library.notes_loaded(notes);
                Task::none()
            }
            Err(error) => {
                state.notes_library.load_failed(error.to_string());
                Task::none()
            }
        },
        Message::NotesAnchorFilterCycled => {
            state.notes_library.cycle_anchor_filter();
            Task::none()
        }
        Message::NotesSortCycled => {
            state.notes_library.cycle_sort();
            Task::none()
        }
        Message::NotesQueryChanged(query) => {
            state.notes_library.search_changed(query);
            Task::none()
        }
        Message::NotesSearchPressed => {
            if state.notes_library.begin_search() {
                let backend = Arc::clone(&state.backend);
                let query = state.notes_library.search_draft().to_string();
                Task::perform(backend.notes_search(query), Message::NotesSearched)
            } else {
                Task::none()
            }
        }
        Message::NotesSearched(result) => match result {
            Ok(ranked) => {
                state.notes_library.search_landed(ranked);
                Task::none()
            }
            Err(error) => {
                state.notes_library.search_failed(error.to_string());
                Task::none()
            }
        },
        Message::NoteSelected(id) => {
            state.notes_library.select(&id);
            Task::none()
        }
        Message::NoteEditorOpened => {
            state.note_editor.start_new();
            state.note_body_content = iced::widget::text_editor::Content::new();
            Task::none()
        }
        Message::NoteEditStarted => {
            let Some(note) = state.notes_library.selected_note().cloned() else {
                return Task::none();
            };
            state.note_editor.start_edit(note.clone());
            state.note_body_content = iced::widget::text_editor::Content::with_text(&note.body);
            Task::none()
        }
        Message::NoteEditorClosed => match state.note_editor.close() {
            Some(save) => dispatch_note_save(state, save),
            None => Task::none(),
        },
        Message::NoteTitleChanged(title) => {
            state.note_editor.title_changed(title);
            note_autosave_check(state)
        }
        Message::NoteBodyEdited(action) => {
            state.note_body_content.perform(action);
            state
                .note_editor
                .body_changed(note_body_from_buffer(&state.note_body_content));
            note_autosave_check(state)
        }
        Message::NoteTagsChanged(tags) => {
            state.note_editor.tags_changed(tags);
            note_autosave_check(state)
        }
        Message::NoteAnchorKindCycled => {
            state.note_editor.anchor_kind_cycled();
            Task::none()
        }
        Message::NoteAnchorValueChanged(value) => {
            state.note_editor.anchor_value_changed(value);
            note_autosave_check(state)
        }
        Message::NoteSaved(result) => match result {
            Ok(NoteSaveOutcome::Saved(note)) => {
                state.note_editor.save_landed(&note);
                // The list follows the store (a created note joins
                // it, an edit's metadata row updates), and the
                // trailing edge saves whatever was typed during the
                // just-landed save.
                Task::batch([refresh_notes_list(state), note_autosave_check(state)])
            }
            Ok(NoteSaveOutcome::Conflict(theirs)) => {
                state.note_editor.conflict_detected(theirs);
                Task::none()
            }
            Err(error) => {
                state.note_editor.save_failed(error.to_string());
                Task::none()
            }
        },
        Message::NoteConflictKeepMine => match state.note_editor.keep_mine() {
            Some(save) => dispatch_note_save(state, save),
            None => Task::none(),
        },
        Message::NoteConflictReload => {
            if state.note_editor.reload_theirs() {
                state.note_body_content =
                    iced::widget::text_editor::Content::with_text(state.note_editor.body());
            }
            Task::none()
        }
        Message::NoteDeletePressed => {
            state.note_editor.begin_delete();
            Task::none()
        }
        Message::NoteDeleteCancelled => {
            state.note_editor.cancel_delete();
            Task::none()
        }
        Message::NoteDeleteConfirmed => match state.note_editor.delete_dispatch() {
            Some(id) => {
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.notes_delete(id), Message::NoteDeleted)
            }
            None => Task::none(),
        },
        Message::NoteDeleted(result) => match result {
            Ok(deleted) => {
                state.note_editor.deleted(deleted);
                refresh_notes_list(state)
            }
            Err(error) => {
                state.note_editor.delete_failed(error.to_string());
                Task::none()
            }
        },
        Message::NoteUndoPressed => match state.note_editor.undo_dispatch() {
            Some(deleted) => {
                let backend = Arc::clone(&state.backend);
                Task::perform(backend.notes_restore(deleted), Message::NoteRestored)
            }
            None => Task::none(),
        },
        Message::NoteRestored(result) => match result {
            Ok(_note) => {
                state.note_editor.restored();
                refresh_notes_list(state)
            }
            Err(error) => {
                state.note_editor.undo_failed(error.to_string());
                Task::none()
            }
        },

        // ── D1.3: anchor management — the panel and the repairs ────
        Message::NoteAnchorPanelOpened => {
            if state.note_editor.is_open() {
                return Task::none(); // the editor owns the right pane
            }
            if let Some(note) = state.notes_library.selected_note() {
                state.note_anchor_panel =
                    Some(crate::view::note_anchor::AnchorPanel::open_for(note));
            }
            Task::none()
        }
        Message::NoteAnchorPanelClosed => {
            if let Some(panel) = state.note_anchor_panel.as_mut() {
                panel.close();
            }
            state.note_anchor_panel = None;
            Task::none()
        }
        Message::NoteAnchorPanelKindCycled => {
            if let Some(panel) = state.note_anchor_panel.as_mut() {
                panel.kind_cycled();
            }
            Task::none()
        }
        Message::NoteAnchorPanelValueChanged(value) => {
            if let Some(panel) = state.note_anchor_panel.as_mut() {
                panel.value_changed(value);
            }
            Task::none()
        }
        Message::NoteAnchorPanelStartMsChanged(draft) => {
            if let Some(panel) = state.note_anchor_panel.as_mut() {
                panel.start_ms_changed(draft);
            }
            Task::none()
        }
        Message::NoteAnchorPanelApplyPressed => match state.note_anchor_panel.as_mut() {
            Some(panel) => match panel.dispatch() {
                Some(request) => {
                    let backend = Arc::clone(&state.backend);
                    Task::perform(backend.notes_reanchor(request), Message::NoteAnchorSaved)
                }
                None => Task::none(), // the typed reason renders inline
            },
            None => Task::none(),
        },
        Message::NoteAnchorSaved(result) => match result {
            Ok(NoteSaveOutcome::Saved(note)) => {
                if let Some(panel) = state.note_anchor_panel.as_mut() {
                    panel.saved(&note);
                }
                refresh_notes_list(state)
            }
            Ok(NoteSaveOutcome::Conflict(theirs)) => {
                if let Some(panel) = state.note_anchor_panel.as_mut() {
                    panel.failed(format!(
                        "the note changed since you opened the panel — it is now anchored to {} (re-open the panel to try again)",
                        theirs.anchor_label
                    ));
                }
                Task::none()
            }
            Err(error) => {
                if let Some(panel) = state.note_anchor_panel.as_mut() {
                    panel.failed(error.to_string());
                }
                Task::none()
            }
        },
        Message::NoteRepairsDrained(result) => {
            if let Ok(repairs) = result {
                state.notes_library.repairs_landed(repairs);
            }
            Task::none()
        }
        Message::NoteBacklinksLoaded(result) => {
            match result {
                Ok(backlinks) => state.note_backlinks = backlinks,
                // The typed degraded state: no store attached (or a
                // failed read) renders no backlink lines — the cards
                // show the store's answer only when it landed. The
                // reason is logged, never invented into the pane.
                Err(error) => {
                    state.note_backlinks = SearchBacklinks::default();
                    tracing::warn!("note backlinks unavailable: {error}");
                }
            }
            Task::none()
        }
        Message::NoteBacklinkOpened(id) => {
            // The target→note→target loop closes here: the library
            // opens on the pressed note (selection applies on load
            // when the list was never read), and the repairs banner
            // drains with it — the overlay's own open batch.
            state.notes_open = true;
            state.notes_library.request_select(&id);
            let backend = Arc::clone(&state.backend);
            Task::batch([
                Task::perform(backend.notes_list(), Message::NotesLoaded),
                Task::perform(backend.notes_repairs(), Message::NoteRepairsDrained),
            ])
        }
        Message::NoteAnchorFindPressed => {
            // The note→target direction: the selected note's anchor
            // target runs through the search pane. An unanchored
            // selection cannot happen (every note has an anchor),
            // but a stale press is a no-op, not an error.
            let Some(note) = state.notes_library.selected_note() else {
                return Task::none();
            };
            let target = note.anchor_label.clone();
            state.notes_open = false;
            state.search.query_changed(target);
            submit_search(state)
        }

        // D1.6: the global quick capture. The chord composes from the
        // topmost surface's draft — palette query, chat draft, search
        // query, whichever is open — and lands through the editor's
        // create path (the same NoteDraft → notes_create transport
        // every note passes). Focus never moves: no overlay opens,
        // the palette closes if it was open, and the banner reports
        // the landing wherever the user was.
        Message::QuickCapturePressed => {
            let context = CaptureContext {
                chat_draft: Some(state.chat.draft().to_string()),
                search_query: Some(state.search.query().to_string()),
                palette_query: if state.palette.is_open() {
                    Some(state.palette.query().to_string())
                } else {
                    None
                },
            };
            // The fallback title is today's UTC stamp — the same
            // civil-from-days math the list's date labels read.
            let fallback = crate::view::notes::date_label(now_ms());
            match state.quick_capture.begin(context.capture_body(), &fallback) {
                Some((title, body)) => {
                    state.palette.close();
                    let backend = Arc::clone(&state.backend);
                    Task::perform(
                        backend.notes_create(crate::view::note_editor::NoteDraft {
                            title,
                            body: body.clone(),
                            // The capture's provenance tag — the
                            // library's filter finds every chorded
                            // note under it.
                            tags: vec!["captured".to_string()],
                            anchor_kind: crate::view::notes::NoteAnchorKind::Search,
                            // A capture anchors to its own text —
                            // the store's search anchor finds it
                            // again by its own words.
                            anchor_value: body.clone(),
                            // A capture never anchors to a transcript
                            // offset — the search anchor carries it.
                            anchor_start_ms: None,
                        }),
                        Message::QuickCaptureDone,
                    )
                }
                // Nothing to say (no context, no stamp) or one
                // already in flight: a no-op, never a doomed create.
                None => Task::none(),
            }
        }
        Message::QuickCaptureDone(result) => match result {
            Ok(note) => {
                state.quick_capture.landed(note);
                // The library follows the store (a created note
                // joins it) — the D1.2 save path's refresh.
                refresh_notes_list(state)
            }
            Err(error) => {
                state.quick_capture.failed(error.to_string());
                Task::none()
            }
        },
        Message::QuickCaptureDismissed => {
            state.quick_capture.dismissed();
            Task::none()
        }
        Message::QuickCaptureEditStarted => {
            // The banner's Edit affordance: reopen the editor on the
            // landed note. The read goes through the library's
            // loaded list — the same store truth the refresh just
            // fetched; an id that is not in it (dismissed, or the
            // list not yet refreshed) is a no-op, never a guess.
            let Some(id) = state.quick_capture.landed_id().map(str::to_owned) else {
                return Task::none();
            };
            let Some(note) = state
                .notes_library
                .notes()
                .iter()
                .find(|note| note.id == id)
            else {
                return Task::none();
            };
            state.notes_open = true;
            state.note_editor.start_edit(note.clone());
            state.note_body_content = iced::widget::text_editor::Content::with_text(&note.body);
            Task::none()
        }
        Message::NoteTemplateChosen(kind) => {
            // The editor's template row: seed the open new-note draft
            // with the template's versioned content. A template on an
            // existing note's edit would clobber typed content — the
            // row renders on a new note only, and the arm enforces it.
            if !state.note_editor.is_new() {
                return Task::none();
            }
            let date = crate::view::notes::date_label(now_ms());
            let TemplateSeed { title, body, tags } =
                crate::view::note_templates::template_seed(kind, &date, &[]);
            state.note_editor.title_changed(title);
            state.note_editor.body_changed(body);
            state.note_editor.tags_changed(tags.join(", "));
            state.note_body_content =
                iced::widget::text_editor::Content::with_text(state.note_editor.body());
            note_autosave_check(state)
        }

        // D4.3: the transcribe surface. The media file is picked by
        // path only — the bytes flow through the capability (the
        // registry is the one gate), never through the shell. The
        // stream rides the D1.4 chat pattern: an abortable Task whose
        // events land one by one; dropping it cancels the run
        // structurally.
        Message::TranscribeOverlayToggled => {
            state.transcribe_open = !state.transcribe_open;
            Task::none()
        }
        Message::TranscribeFilePicked(picked) => match picked {
            Some(path) => {
                // The existence judge is honest and cheap: the path
                // must name a file. Bytes are never read here — the
                // capability decodes; an unreadable file fails typed
                // at run time, not guessed at load time.
                if path.is_file() {
                    state.transcribe.file_loaded(path);
                } else {
                    state
                        .transcribe
                        .load_failed("the picked path is not a file".to_string());
                }
                Task::none()
            }
            None => Task::none(),
        },
        Message::TranscribeFileDropped(path) => {
            if path.is_file() {
                state.transcribe.file_loaded(path);
            } else {
                state
                    .transcribe
                    .load_failed("the dropped path is not a file".to_string());
            }
            Task::none()
        }
        Message::TranscribeFileCleared => {
            state.transcribe.file_cleared();
            Task::none()
        }
        Message::TranscribeStartPressed => match state.transcribe.start() {
            Some(path) => {
                let backend = Arc::clone(&state.backend);
                let stream_task = Task::future(backend.transcribe_file_streaming(path)).then(
                    |result| match result {
                        Ok(events) => Task::run(events, Message::TranscribeEvent),
                        Err(error) => Task::done(Message::TranscribeStreamDone(error)),
                    },
                );
                let (abortable, handle) = stream_task.abortable();
                state.transcribe_stream_handle = Some(handle);
                abortable
            }
            None => Task::none(),
        },
        // D4.3: one event from the streaming transport — a segment
        // chunk renders live; Final settles the run; Failed and
        // transport errors degrade typed. The shapes are the chat
        // stream's (D1.4), with the transcribe capability's payload.
        Message::TranscribeEvent(event) => match event {
            Ok(StreamEvent::Chunk { data }) => {
                let timestamp = data["timestamp"].as_str().unwrap_or_default().to_string();
                let text = data["text"].as_str().unwrap_or_default().to_string();
                state.transcribe.segment_chunk(timestamp, text);
                Task::none()
            }
            Ok(StreamEvent::Final { output }) => {
                state.transcribe_stream_handle = None;
                // The composed transcript the capability guarantees
                // identical to the one-shot path's — the save action's
                // input.
                let text = output["text"].as_str().unwrap_or_default().to_string();
                state.transcribe.finished(Ok(text));
                Task::none()
            }
            Ok(StreamEvent::Failed { message }) => {
                state.transcribe_stream_handle = None;
                state.transcribe.finished(Err(message));
                Task::none()
            }
            Err(error) => {
                state.transcribe_stream_handle = None;
                state.transcribe.finished(Err(error.to_string()));
                Task::none()
            }
        },
        Message::TranscribeStreamDone(error) => {
            state.transcribe_stream_handle = None;
            state.transcribe.finished(Err(error.to_string()));
            Task::none()
        }
        Message::TranscribeCancelPressed => {
            // Abort drops the event stream → the CapabilityStream's
            // producer future drops → the forwarder's send fails →
            // the runner stops before the next chunk — the D1.4
            // structural path, with the capability guaranteeing no
            // artifacts: decoding and inference are in-memory and
            // persistence is the explicit Save action only.
            if let Some(handle) = state.transcribe_stream_handle.take() {
                handle.abort();
            }
            state.transcribe.cancelled();
            Task::none()
        }
        Message::TranscribeSavePressed => {
            match state.transcribe.save() {
                Some((source, text, segments_json)) => {
                    let backend = Arc::clone(&state.backend);
                    Task::perform(
                        backend.save_transcript(source, text, segments_json),
                        Message::TranscribeSaveDone,
                    )
                }
                // Nothing finished (or already saved): no-op, the
                // surface never fakes a write.
                None => Task::none(),
            }
        }
        Message::TranscribeSaveDone(result) => {
            state.transcribe.save_finished(match result {
                Ok(path) => TranscriptSaveOutcome::Saved(path),
                Err(error) => TranscriptSaveOutcome::Failed(error.to_string()),
            });
            Task::none()
        }
        // Stage 9 (D9.2): the export press — the backend produces the
        // signed bytes, then a save dialog picks the destination.
        Message::SettingsExportRequested => {
            let backend = Arc::clone(&state.backend);
            Task::perform(backend.export_settings(), |result| {
                Message::SettingsExportDone(result)
            })
        }
        Message::SettingsExportDone(result) => {
            match result {
                Ok(bytes) => {
                    // `show_save_single_file` answers
                    // `Ok(Some(path))` (chosen), `Ok(None)` (the user
                    // cancelled — nothing attempted, nothing judged)
                    // or `Err` (the picker itself failed; same
                    // degrade-to-cancel rule as the open dialog).
                    let destination = native_dialog::FileDialog::new()
                        .add_filter("SORYN settings backup", &["json"])
                        .set_filename("soryn-settings-backup.json")
                        .show_save_single_file();
                    match destination {
                        // The write is small and one-shot; a failure
                        // here is I/O (disk, permissions), reported
                        // typed in the Backup section — the signed
                        // bytes were correct, the destination was not.
                        Ok(Some(path)) => match std::fs::write(&path, bytes) {
                            Ok(()) => state.settings.transfer_finished(TransferState::Exported(
                                path.display().to_string(),
                            )),
                            Err(error) => state
                                .settings
                                .transfer_finished(TransferState::ExportFailed(error.to_string())),
                        },
                        Ok(None) | Err(_) => {
                            state
                                .settings
                                .transfer_finished(TransferState::ExportFailed(
                                    "export cancelled — destination not chosen".to_string(),
                                ));
                        }
                    }
                }
                Err(error) => state
                    .settings
                    .transfer_finished(TransferState::ExportFailed(error.to_string())),
            }
            Task::none()
        }
        Message::SettingsImportFilePicked(picked) => match picked {
            Some(path) => match std::fs::read(&path) {
                Ok(bytes) => {
                    let backend = Arc::clone(&state.backend);
                    Task::perform(backend.import_settings(bytes), |result| {
                        Message::SettingsImportDone(result)
                    })
                }
                Err(error) => {
                    state
                        .settings
                        .transfer_finished(TransferState::ImportUnreadable(error.to_string()));
                    Task::none()
                }
            },
            None => Task::none(),
        },
        Message::SettingsImportDone(result) => {
            match result {
                Ok(summary) => {
                    state
                        .settings
                        .transfer_finished(TransferState::Imported(summary));
                    // The import may have changed the usage-recording
                    // stop, the catalog URL, or the theme preference —
                    // refresh the snapshot so the sections show the
                    // imported truth, not the pre-import one. (The
                    // theme preference does not re-apply here: the
                    // stage-8 restore path owns application; the next
                    // boot or theme press honors the imported value.)
                    let backend = Arc::clone(&state.backend);
                    Task::perform(backend.settings_snapshot(), |result| {
                        Message::SettingsSnapshotLoaded(result)
                    })
                }
                Err(error) => {
                    state
                        .settings
                        .transfer_finished(TransferState::ImportRejected(error.to_string()));
                    Task::none()
                }
            }
        }
    }
}

/// The script buffer's projection into the view-model's draft.
/// iced's document model renders terminator artifacts the draft must
/// not inherit: an empty document reads as `"\n"` and typed lines
/// carry a trailing `"\n"`. Normalize both back to plain script text
/// so persistence and comparison never embed widget conventions.
fn script_from_buffer(content: &iced::widget::text_editor::Content) -> String {
    let text = content.text();
    if text.trim().is_empty() {
        String::new()
    } else {
        text.trim_end_matches(['\n', '\r']).to_string()
    }
}

/// The OCR panel's projection out of the text_editor buffer — the same
/// normalization the script pane applies (an empty document reads as
/// `"\n"`; typed lines carry a trailing `"\n"`). The draft never
/// inherits widget conventions.
fn ocr_text_from_buffer(content: &iced::widget::text_editor::Content) -> String {
    script_from_buffer(content)
}

/// D1.2: the note editor's body projection out of the buffer — the
/// same normalization the script and OCR panes apply: an empty
/// document reads as `"\n"` and the widget's document model carries
/// a trailing newline the draft must not inherit, or the first save
/// would persist a keystroke that was never typed and the reopened
/// note would never match its stored copy.
fn note_body_from_buffer(content: &iced::widget::text_editor::Content) -> String {
    script_from_buffer(content)
}

/// D1.2: the editor's save — create or optimistic-concurrency
/// update, both answered through `Message::NoteSaved`. The one
/// dispatch for the autosave tick, the Done button, and Escape's
/// close-with-save.
fn dispatch_note_save(
    state: &ShellState,
    save: crate::view::note_editor::EditorSave,
) -> Task<Message> {
    use crate::view::note_editor::EditorSave;
    let backend = Arc::clone(&state.backend);
    match save {
        EditorSave::Create(draft) => Task::perform(backend.notes_create(draft), |result| {
            Message::NoteSaved(result.map(NoteSaveOutcome::Saved))
        }),
        EditorSave::Update {
            id,
            base_updated_at_ms,
            draft,
        } => Task::perform(
            backend.notes_update(id, base_updated_at_ms, draft),
            Message::NoteSaved,
        ),
    }
}

/// D1.2: the autosave — leading-edge on change, trailing-edge on
/// landing. A keystroke dispatches a save the moment none is in
/// flight (the view-model's one-save-at-a-time rule is the only
/// pacing), and a landing save that finds the draft dirty again
/// re-dispatches immediately. Every keystroke is therefore either
/// persisted or inside the in-flight save — a crash loses at most
/// the keystroke being written. Runtime-agnostic by design: iced's
/// default executor has no timer, and the store write is small.
fn note_autosave_check(state: &mut ShellState) -> Task<Message> {
    match state.note_editor.autosave_due() {
        Some(save) => dispatch_note_save(state, save),
        None => Task::none(),
    }
}

/// D1.2: a notes store write landed — re-read the list so the
/// library shows the store's truth (the D1.1 load path; the
/// selection-preserving refresh comes with it).
fn refresh_notes_list(state: &ShellState) -> Task<Message> {
    let backend = Arc::clone(&state.backend);
    Task::perform(backend.notes_list(), Message::NotesLoaded)
}

fn submit_search(state: &mut ShellState) -> Task<Message> {
    if state.search.submit().is_some() {
        // D1.4: the answers belong to the previous result set — a new
        // query starts empty, never showing the old search's notes.
        state.note_backlinks = SearchBacklinks::default();
        // The request carries the query plus the current scoped filters
        // (D7.2) — exactly what the pane shows, nothing hidden.
        let request = state.search.current_request();
        let backend = Arc::clone(&state.backend);
        Task::perform(backend.search(request), Message::SearchDone)
    } else {
        Task::none()
    }
}

/// One dispatch for every route into a palette action — choosing a
/// catalog entry (D6.1) or pressing a pinned quick action (D4.4): the
/// pane flows close the palette and hand off; every other capability
/// plans first (D1.2) — the shell previews the step (capability,
/// description, permission requirements) and nothing executes until
/// approval. The gate still runs per step at execution; the preview
/// only predicts it, computed in the same registry gate order the
/// palette rows show.
fn run_palette_action(state: &mut ShellState, action: PaletteAction) -> Task<Message> {
    match action {
        PaletteAction::PromptSearch(id) => {
            // The pane flow routes through the permission bridge
            // inside submit_search; the palette just hands off.
            state.palette.close();
            state.search.query_changed(id);
            submit_search(state)
        }
        PaletteAction::PromptChat(id) => {
            state.palette.close();
            state.chat.draft_changed(format!("Use {id} to answer: "));
            Task::none()
        }
        PaletteAction::Invoke(name) => {
            state.palette.close();
            let backend = Arc::clone(&state.backend);
            let principal = state.principal.clone();
            Task::perform(
                backend.preview_intent(format!("run {name}"), json!({}), principal),
                Message::IntentPreviewed,
            )
        }
    }
}

/// Ctrl+K toggles the palette (opening it focuses the command input),
/// Enter executes the selection, arrows move it, Escape closes the
/// topmost overlay — the plan preview first (a rejection), then the
/// palette or panels. With the preview open, Alt+↑/↓ reorder the
/// selected step. Everything else passes through to focused widgets.
pub fn keyboard_subscription() -> Subscription<Message> {
    keyboard::on_key_press(map_key_to_message)
}

/// D4.1: window-level file drops land on the vision surface — the
/// dropped path takes the same load path the picker uses (read in
/// the update arm; an unreadable drop says so, nothing guessed).
pub fn file_drop_subscription() -> Subscription<Message> {
    iced::event::listen_with(|event, _status, _window| match event {
        iced::Event::Window(iced::window::Event::FileDropped(path)) => {
            // D4.1: an image drop feeds the vision surface; D4.3: a
            // media drop (audio/video extension) feeds the transcribe
            // surface. The extension decides the sink — a non-media
            // image extension is the vision surface's, everything
            // else audio/video lands on transcribe; unknown
            // extensions let the vision load path report them typed
            // (a wav "image" fails its read judge honestly).
            if is_media_extension(&path) {
                Some(Message::TranscribeFileDropped(path))
            } else {
                Some(Message::VisionImageDropped(path))
            }
        }
        _ => None,
    })
}

/// The extensions the transcribe surface accepts — the media decode
/// front end's supported set, case-insensitive.
fn is_media_extension(path: &Path) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .is_some_and(|e| matches!(e.as_str(), "wav" | "mp3"))
}

/// The subscription's pure key map — one match, shared by the runtime
/// subscription and the keyboard tests, so a binding and its test can
/// never drift apart.
fn map_key_to_message(key: keyboard::Key, modifiers: keyboard::Modifiers) -> Option<Message> {
    if let keyboard::Key::Named(named) = &key {
        return match named {
            // D1.2 + D3.2: Alt+arrows move the selected thing —
            // the previewed plan's step when the preview is open,
            // the editor's permission-checklist cursor when the
            // editor is open. The update loop routes by what is
            // open; the two overlays never coexist.
            keyboard::key::Named::ArrowUp if modifiers.alt() => Some(Message::PlanStepMove(-1)),
            keyboard::key::Named::ArrowDown if modifiers.alt() => Some(Message::PlanStepMove(1)),
            // D3.2: Alt+Left/Right cycle the editor's trigger
            // picker (no character typed, so they are safe while
            // a text field has focus).
            keyboard::key::Named::ArrowLeft if modifiers.alt() => {
                Some(Message::AutomationTriggerCycledBack)
            }
            keyboard::key::Named::ArrowRight if modifiers.alt() => {
                Some(Message::AutomationTriggerCycled)
            }
            // D3.2: Alt+Space toggles the permission row under the
            // checklist cursor — a modifier combo, so it cannot
            // fire while the user is typing in a draft field.
            keyboard::key::Named::Space if modifiers.alt() => {
                Some(Message::AutomationPermissionToggledAtCursor)
            }
            keyboard::key::Named::ArrowUp => Some(Message::PaletteMove(-1)),
            keyboard::key::Named::ArrowDown => Some(Message::PaletteMove(1)),
            keyboard::key::Named::Enter => Some(Message::PaletteChoose),
            keyboard::key::Named::Escape => Some(Message::CloseOverlay),
            // D3.2: Tab cycles widget focus — the editor's fields,
            // checkboxes, script pane, and actions are all reachable
            // without the pointer.
            keyboard::key::Named::Tab => Some(Message::AutomationFocusNext),
            _ => None,
        };
    }
    if let keyboard::Key::Character(character) = &key {
        if modifiers.control() {
            return match character.as_str() {
                "k" => Some(Message::TogglePalette),
                // D3.2: Save (Ctrl+S) and Dry-run (Ctrl+D). The
                // update arms are inert unless the editor is open.
                "s" => Some(Message::AutomationSavePressed),
                "d" => Some(Message::AutomationDryRunPressed),
                // D3.2: the editor itself is keyboard-openable —
                // Ctrl+Shift+A, a combo no text field consumes.
                // Shift reports the character uppercase ("A"); match
                // both spellings.
                "a" | "A" if modifiers.shift() => Some(Message::AutomationEditorOpened),
                // D4.1: the vision surface is keyboard-openable —
                // Ctrl+Shift+V, a combo no text field consumes.
                "v" | "V" if modifiers.shift() => Some(Message::VisionOverlayToggled),
                // D4.2: the OCR surface is keyboard-openable —
                // Ctrl+Shift+O, a combo no text field consumes.
                "o" | "O" if modifiers.shift() => Some(Message::OcrOverlayToggled),
                // D4.3: the transcribe surface is keyboard-openable —
                // Ctrl+Shift+T, a combo no text field consumes.
                "t" | "T" if modifiers.shift() => Some(Message::TranscribeOverlayToggled),
                // D1.1: the notes library is keyboard-openable —
                // Ctrl+Shift+N, a combo no text field consumes.
                "n" | "N" if modifiers.shift() => Some(Message::NotesOverlayToggled),
                // D1.2: the note editor opens on the selected note —
                // Ctrl+Shift+E, a combo no text field consumes. The
                // update arm no-ops without an open library selection.
                "e" | "E" if modifiers.shift() => Some(Message::NoteEditStarted),
                // D1.6: the global quick capture — Ctrl+Shift+C, a
                // combo no text field consumes. Works from any
                // context: the topmost surface's draft (chat, search,
                // palette) becomes the note's body, the note lands
                // through the store, and focus never moves.
                "c" | "C" if modifiers.shift() => Some(Message::QuickCapturePressed),
                _ => None,
            };
        }
    }
    None
}

/// The view: dark, restrained, panes over the (external) scene layer.
pub fn view(state: &ShellState) -> Element<'_, Message> {
    // D1.6: the quick capture's banner rides the base shell — the
    // chord lands wherever the user was, overlay or not, and the
    // report is visible without opening anything.
    let base_column = column![
        status_bar(state),
        intent_bar(state),
        plan_strip_view(state),
        row![chat_pane(state), search_pane(state)]
            .spacing(12)
            .height(Length::Fill),
    ]
    .spacing(12)
    .padding(16);
    let base_column = if state.quick_capture.is_visible() {
        let banner = state
            .quick_capture
            .banner()
            .expect("visible means a banner");
        base_column.push(quick_capture_banner(banner))
    } else {
        base_column
    };
    let base: Element<Message> = container(base_column)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(SURFACE)),
            ..container::Style::default()
        })
        .into();

    if state.first_run.is_some() {
        // D7.4: the tour is the topmost overlay while open — it owns
        // the keyboard (Enter next, Esc skip-all) and nothing shows
        // through it. Every path out is a user decision, persisted.
        let overlay: Element<Message> = first_run_overlay(state);
        stack![base, overlay].into()
    } else if state.plan_preview.is_some() {
        // The plan preview is the topmost overlay: nothing executes
        // behind it, and it owns the keyboard.
        let overlay: Element<Message> = plan_preview_overlay(state);
        stack![base, overlay].into()
    } else if state.automation_editor.is_some() {
        // D3.2: the automation editor is an overlay like the others —
        // it owns the keyboard while open (Escape closes, Alt+arrows
        // walk the permission checklist, Ctrl+S saves, Ctrl+D dry-runs).
        let overlay: Element<Message> = automation_editor_overlay(state);
        stack![base, overlay].into()
    } else if state.palette.is_open() {
        let overlay: Element<Message> = palette_overlay(state);
        stack![base, overlay].into()
    } else if state.tier_panel_open {
        let overlay: Element<Message> = tier_panel_overlay(state);
        stack![base, overlay].into()
    } else if state.plugin_panel_open {
        let overlay: Element<Message> = plugin_panel_overlay(state);
        stack![base, overlay].into()
    } else if state.settings.is_open() {
        let overlay: Element<Message> = settings_overlay(state);
        stack![base, overlay].into()
    } else if state.vision_open {
        // D4.1: the ask-about-image overlay — Escape closes, drops and
        // picks load the image, Save is the only persistence path.
        let overlay: Element<Message> = vision_overlay(state);
        stack![base, overlay].into()
    } else if state.ocr_open {
        // D4.2: the OCR capture overlay — Escape closes, the region
        // entry (or a picked image) captures, index/save persist.
        let overlay: Element<Message> = ocr_overlay(state);
        stack![base, overlay].into()
    } else if state.transcribe_open {
        // D4.3: the transcribe overlay — Escape closes, drops and
        // picks load the media file, Save is the only persistence
        // path.
        let overlay: Element<Message> = transcribe_overlay(state);
        stack![base, overlay].into()
    } else if state.notes_open {
        // D1.1: the notes library overlay — Escape closes, the search
        // box runs the knowledge-scoped full-text search, arrows walk
        // the visible list.
        let overlay: Element<Message> = notes_overlay(state);
        stack![base, overlay].into()
    } else {
        base
    }
}

fn status_bar(state: &ShellState) -> Element<'_, Message> {
    let mut bar = row![
        text("SORYN")
            .size(20)
            .style(|_| text::Style { color: Some(INK) }),
        text("·").style(|_| text::Style { color: Some(MUTED) }),
        text("All local · no network")
            .size(13)
            .style(|_| text::Style { color: Some(MUTED) }),
        text("Ctrl+K for commands")
            .size(13)
            .style(|_| text::Style { color: Some(MUTED) }),
    ]
    .spacing(8)
    .push(iced::widget::horizontal_space());
    // Stage 8 (D8.2): the active scene theme, honestly labeled — the
    // preset name plus where the look came from ("local preset"; no
    // inference produced it). A failed apply keeps the typed error
    // visible until the next successful one.
    {
        let label = match &state.theme_error {
            Some(error) => theme_vm::failed_status_line(&state.active_theme, error),
            None => theme_vm::status_line(&state.active_theme, state.theme_restored),
        };
        bar = bar.push(
            text(label)
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }
    // D6.4: the tier badge — a press opens the tier panel. Rendered
    // only once a backend read has landed; no tier display rather than
    // a wrong one.
    if let Some(tier) = &state.tier {
        let label = tier.badge_label();
        let is_pro = matches!(
            tier.display,
            crate::view::tier::TierDisplay::Pro { .. }
                | crate::view::tier::TierDisplay::Business { .. }
        );
        bar = bar.push(
            button(text(label).size(13).style(move |_| text::Style {
                color: Some(if is_pro { ACCENT } else { MUTED }),
            }))
            .on_press(Message::TierPanelToggled)
            .padding(6),
        );
    }
    // D4.1: the Vision badge — a press opens the ask-about-image
    // surface (drop, pick, or paste an image path; ask; save).
    bar = bar.push(
        button(
            text("Vision")
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::VisionOverlayToggled)
        .padding(6),
    );
    // D4.2: the OCR badge — a press opens the capture flow (region
    // entry or a picked image; read; edit; index or save).
    bar = bar.push(
        button(
            text("OCR")
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::OcrOverlayToggled)
        .padding(6),
    );
    // D4.3: the Transcribe badge — a press opens the transcription
    // surface (drop or pick a media file; run; save).
    bar = bar.push(
        button(
            text("Transcribe")
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::TranscribeOverlayToggled)
        .padding(6),
    );
    // D1.1: the Notes badge — a press opens the knowledge notes
    // library (list, filter, sort, full-text search, preview).
    bar = bar.push(
        button(
            text("Notes")
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::NotesOverlayToggled)
        .padding(6),
    );
    // D7.4: the Plugins badge — a press opens the catalog panel and,
    // on first open, starts the one documented network touch.
    bar = bar.push(
        button(
            text("Plugins")
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::PluginPanelToggled)
        .padding(6),
    );
    // D3.2: the Automations badge — a press opens the automation
    // editor (blank drafts, or the last session's work in progress).
    bar = bar.push(
        button(
            text("Automations")
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::AutomationEditorOpened)
        .padding(6),
    );
    // Stage 9 (D9.1): the Settings badge — a press opens the indexed
    // settings view at its index (deep links land on sections from
    // anywhere; the badge is the plain entry).
    bar = bar.push(
        button(
            text("Settings")
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::SettingsToggled)
        .padding(6),
    );
    bar.push(
        text(format!("core {}", soryn_core::version()))
            .size(13)
            .style(|_| text::Style { color: Some(MUTED) }),
    )
    .width(Length::Fill)
    .into()
}

fn intent_bar(state: &ShellState) -> Element<'_, Message> {
    row![
        text_input("Tell SORYN an outcome…", &state.intent_draft)
            .on_input(Message::IntentInput)
            .on_submit(Message::IntentSubmit)
            .size(15)
            .width(Length::Fill),
        button(text("Plan").style(|_| text::Style { color: Some(INK) }))
            .on_press(Message::IntentSubmit)
            .padding(8),
    ]
    .spacing(8)
    .width(Length::Fill)
    .into()
}

fn plan_strip_view(state: &ShellState) -> Element<'_, Message> {
    let Some(strip) = &state.strip else {
        return column![].into();
    };
    if strip.steps.is_empty() && strip.status == StripStatus::Completed {
        return column![].into();
    }

    let status_line = match &strip.status {
        StripStatus::Completed => text("Plan · completed").style(|_| text::Style {
            color: Some(ACCENT),
        }),
        StripStatus::Interrupted(reason) => {
            text(format!("Plan · interrupted: {reason}")).style(|_| text::Style {
                color: Some(Color::from_rgb(0.95, 0.55, 0.45)),
            })
        }
    };

    let mut rows = column![status_line.size(13)].spacing(4);
    for step in &strip.steps {
        rows = rows.push(text(format!(
            "{} · {} · {}ms · {}",
            step.capability, step.kind, step.duration_ms, step.detail
        )))
    }

    surface(rows.spacing(2))
}

fn chat_pane(state: &ShellState) -> Element<'_, Message> {
    let mut messages = column![].spacing(8);
    if state.chat.is_empty() {
        messages = messages.push(
            text("Ask about your files — answers cite the paths they came from.")
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }
    for message in state.chat.messages() {
        let label = match message.role {
            crate::view::chat::Role::User => "you",
            crate::view::chat::Role::Assistant => "soryn",
        };
        messages = messages
            .push(
                text(label)
                    .size(11)
                    .style(|_| text::Style { color: Some(MUTED) }),
            )
            .push(text(&message.body))
            .push({
                let citations: Vec<Element<Message>> = message
                    .citations
                    .iter()
                    .map(|path| {
                        text(format!("§ {path}"))
                            .size(11)
                            .style(|_| text::Style {
                                color: Some(ACCENT),
                            })
                            .into()
                    })
                    .collect();
                column(citations).spacing(2)
            });
    }
    if state.chat.in_flight() {
        let streaming = state.chat.streaming_body();
        messages = messages.push(
            text(if streaming.is_empty() {
                "thinking…"
            } else {
                streaming
            })
            .style(|_| text::Style { color: Some(MUTED) }),
        );
        // D1.4: a streaming reply can be stopped — the abort drops the
        // event stream, which drops the CapabilityStream, which stops
        // generation at the next token boundary.
        messages = messages.push(
            button(text("Stop").size(11))
                .on_press(Message::ChatStop)
                .padding(4),
        );
    }

    column![
        pane_title("Chat"),
        scrollable(messages).height(Length::Fill),
        text_input("Message SORYN…", state.chat.draft())
            .on_input(Message::ChatInput)
            .on_submit(Message::ChatSubmit),
    ]
    .spacing(8)
    .into()
}

/// D1.4: one backlink line — a muted label plus pressable note
/// titles, each opening the library on that note. Empty row sets
/// never reach here (callers gate on `is_empty`).
fn backlink_line(
    label: &str,
    rows: &[crate::view::notes::BacklinkRow],
) -> Element<'static, Message> {
    let mut line = row![text(label.to_string())
        .size(11)
        .style(|_| text::Style { color: Some(MUTED) }),]
    .spacing(6);
    for note in rows {
        line = line.push(
            button(text(note.title.clone()).size(11).style(|_| text::Style {
                color: Some(ACCENT),
            }))
            .on_press(Message::NoteBacklinkOpened(note.id.clone()))
            .padding(2),
        );
    }
    line.into()
}

fn search_pane(state: &ShellState) -> Element<'_, Message> {
    let mut body = column![].spacing(8);
    match state.search.status() {
        SearchStatus::Idle => {
            body = body.push(
                text("Search your indexed folder — queries hit BM25 plus local vectors.")
                    .style(|_| text::Style { color: Some(MUTED) }),
            )
        }
        SearchStatus::Loading => {
            body = body.push(text("Searching…").style(|_| text::Style { color: Some(MUTED) }))
        }
        SearchStatus::Results => {
            // D7.2 honesty: a date-scoped query says what it could not
            // verify — skipped undated docs are counted, never hidden.
            if state.search.date_unknown_skipped() > 0 {
                body = body.push(
                    text(format!(
                        "{} file(s) had no recorded date and were skipped by the date filter.",
                        state.search.date_unknown_skipped()
                    ))
                    .size(12)
                    .style(|_| text::Style { color: Some(MUTED) }),
                );
            }
            let hits = state.search.hits();
            if hits.is_empty() {
                body = body.push(
                    text("No matches. Try a shorter query.")
                        .style(|_| text::Style { color: Some(MUTED) }),
                );
            }
            // D5.2: semantic-group summary band above the content-type
            // sections — pure display over real grouping data; older
            // payloads and typed degradation render nothing here.
            for (label, preview) in semantic_band_rows(state.search.grouping()) {
                body = body.push(
                    text(format!("{} — {}", label, preview))
                        .size(12)
                        .style(|_| text::Style {
                            color: Some(Color::from_rgb(0.55, 0.75, 0.6)),
                        }),
                );
            }
            if let Some(reason) = ungrouped_reason(state.search.grouping()) {
                body = body.push(
                    text(format!("Grouping: {reason}"))
                        .size(11)
                        .style(|_| text::Style { color: Some(MUTED) }),
                );
            }
            // D1.4: the notes anchored to this query — the
            // query→note direction; each title opens the library on
            // the note. Empty until the batched fetch lands.
            if !state.note_backlinks.query_notes.is_empty() {
                body = body.push(backlink_line(
                    "Notes anchored to this search:",
                    &state.note_backlinks.query_notes,
                ));
            }
            // D7.1: grouped by content type in display order; within a
            // group the ranking order is untouched — grouping is
            // presentation, never re-scoring.
            for group in group_hits(hits) {
                body = body.push(
                    text(format!(
                        "{} · {}",
                        group.content_type.label(),
                        group.hits.len()
                    ))
                    .size(12)
                    .style(|_| text::Style {
                        color: Some(ACCENT),
                    }),
                );
                for hit in &group.hits {
                    // D7.1 preview: the extracted snippet, or the honest
                    // statement that extraction never ran.
                    let mut card = column![
                        text(hit.path.clone()).style(|_| text::Style {
                            color: Some(ACCENT)
                        }),
                        text(preview_line(hit))
                            .size(12)
                            .style(|_| text::Style { color: Some(MUTED) }),
                    ]
                    .spacing(2);
                    // D7.1 reason line: which index side matched and
                    // which terms scored — only from real scoring
                    // inputs; absent data renders nothing.
                    if let Some(reason) = reason_line(hit) {
                        card = card.push(text(reason).size(11).style(|_| text::Style {
                            color: Some(Color::from_rgb(0.55, 0.75, 0.6)),
                        }));
                    }
                    card = card.push(
                        text(format!("score {:.2}", hit.score))
                            .size(11)
                            .style(|_| text::Style { color: Some(MUTED) }),
                    );
                    // D1.4: the notes anchored to this hit (as a file
                    // or transcript target) — the target→note
                    // direction, pressable into the library.
                    if let Some((_, rows)) = state
                        .note_backlinks
                        .path_notes
                        .iter()
                        .find(|(path, _)| path == &hit.path)
                    {
                        if !rows.is_empty() {
                            card = card.push(backlink_line("Notes:", rows));
                        }
                    }
                    body = body.push(surface(card));
                }
            }
        }
        SearchStatus::Error(message) => {
            body = body.push(
                column![
                    text(format!("Search failed: {message}")).style(|_| text::Style {
                        color: Some(Color::from_rgb(0.95, 0.55, 0.45))
                    }),
                    text("Press Enter to retry.")
                        .size(12)
                        .style(|_| text::Style { color: Some(MUTED) }),
                ]
                .spacing(4),
            )
        }
    }

    // D7.2 scoped filters: three small inputs under the query. The
    // strings go to the capability as typed; unknown type keys and bad
    // dates fail typed there and render in the pane's error state.
    let filter_row = row![
        text_input("Directory…", &state.search.filters().directory)
            .size(12)
            .width(Length::Fill)
            .on_input(|value| Message::SearchFilterInput(FilterField::Directory, value)),
        text_input(
            "Type (document/note/image/code/other)…",
            &state.search.filters().content_type
        )
        .size(12)
        .width(Length::Fill)
        .on_input(|value| Message::SearchFilterInput(FilterField::Type, value)),
        text_input("After (YYYY-MM-DD)…", &state.search.filters().after)
            .size(12)
            .width(Length::Fill)
            .on_input(|value| Message::SearchFilterInput(FilterField::After, value)),
    ]
    .spacing(6);

    // D7.2 saved searches: one button per saved entry plus save. The
    // save button appears only when there is something meaningfully new
    // to save (state.can_save); the list is the settings store's.
    let mut saved_row = row![].spacing(6);
    for saved in state.search.saved_searches() {
        saved_row = saved_row.push(
            button(text(saved.name.clone()).size(12))
                .on_press(Message::SavedSearchRun(saved.name.clone()))
                .padding(6),
        );
    }
    if state.search.can_save() {
        saved_row = saved_row.push(
            button(text("Save this search").size(12))
                .on_press(Message::SavedSearchSave)
                .padding(6),
        );
    }

    // D5.4 recent searches: one button per recent query, newest first,
    // capped at RECENT_ROW_CAP; a press refills the query and submits.
    // Renders nothing when history is empty — no fake entries. The
    // clear button wipes the store, the affordance, and the in-memory
    // usage log in one action.
    let mut recent_row = row![].spacing(6);
    for query in state.search.recent_query_buttons() {
        recent_row = recent_row.push(
            button(text(query.clone()).size(12))
                .on_press(Message::RecentSearchPressed(query))
                .padding(6),
        );
    }
    if !state.search.recent_searches().is_empty() {
        recent_row = recent_row.push(
            button(text("Clear history").size(12))
                .on_press(Message::SearchHistoryClear)
                .padding(6),
        );
    }

    column![
        pane_title("Search"),
        scrollable(body).height(Length::Fill),
        text_input("Search…", state.search.query())
            .on_input(Message::SearchInput)
            .on_submit(Message::SearchSubmit),
        filter_row,
        saved_row,
        recent_row,
    ]
    .spacing(8)
    .into()
}

/// The palette's command-input widget id — focused when the palette
/// opens, so keystrokes land in the filter immediately.
const PALETTE_INPUT_ID: &str = "palette-command-input";
/// D3.2: the automation editor's name field — focused on open so
/// authoring starts keyboard-first.
const AUTOMATION_NAME_INPUT_ID: &str = "automation-name-input";
/// D1.1: the notes library's search box — focused on open so browsing
/// starts keyboard-first.
const NOTES_SEARCH_INPUT_ID: &str = "notes-search-input";
/// D1.2: the note editor's title and tags fields.
const NOTE_TITLE_INPUT_ID: &str = "note-title-input";
const NOTE_TAGS_INPUT_ID: &str = "note-tags-input";

/// Palette entry button style: quiet surface normally, a subtle
/// accent highlight on the selected row — never the default filled
/// blue, which painted whole scroll rows.
fn palette_entry_style(selected: bool) -> button::Style {
    button::Style {
        background: Some(Background::Color(if selected {
            Color::from_rgba(0.35, 0.45, 0.95, 0.20)
        } else {
            Color::from_rgba(0.0, 0.0, 0.0, 0.0)
        })),
        border: Border {
            radius: 6.0.into(),
            width: if selected { 1.0 } else { 0.0 },
            color: ACCENT,
        },
        text_color: INK,
        ..button::Style::default()
    }
}

fn palette_overlay(state: &ShellState) -> Element<'_, Message> {
    let filtered = state.palette.filtered();
    let no_matches = filtered.is_empty();
    let selected = state.palette.selected_index();
    let in_flight = state.palette.in_flight().is_some();

    // D4.4: the quick-action row is the model rendered — derived
    // entries (the lab usage-timings rankings) plus the user's pins,
    // in that order. Inert — honest empty state — until the session
    // has recorded events and the lab has answered once; disabled
    // while an invocation is in flight (one gate round at a time).
    // The privacy stop (D9.1) deep-links from here: "no usage
    // recorded" is often a choice, and the choice lives in the
    // settings view.
    let quick_actions = state.quick_actions.actions(!state.usage.is_empty());
    let quick_row: Element<'_, Message> = if quick_actions.is_empty() {
        if !state.usage_recording {
            // Recording is off — say that plainly instead of implying
            // nothing has run yet.
            row![
                text("Usage recording is off — quick actions stay empty until it resumes.")
                    .size(12)
                    .style(|_| text::Style { color: Some(MUTED) }),
                button(
                    text("Settings → analytics privacy")
                        .size(12)
                        .style(|_| text::Style { color: Some(MUTED) }),
                )
                .on_press(Message::SettingsDeepLink(SettingsSection::AnalyticsPrivacy))
                .padding(4),
            ]
            .spacing(8)
            .into()
        } else {
            text("No usage recorded this session yet — quick actions appear once capabilities run.")
                .size(12)
                .style(|_| text::Style { color: Some(MUTED) })
                .into()
        }
    } else {
        let mut quick = row![].spacing(8);
        for action in &quick_actions {
            // The two widget shapes unify at Element, not before — the
            // match's result is annotated, or `push`'s Into bound is
            // ambiguous.
            let entry_button: Element<'_, Message> = match &action.kind {
                // Derived rankings run the lab pipeline summary (the
                // D6.2 flow, now model-driven).
                QuickActionKind::Derived(kind) => button(text(action.label.clone()).size(12))
                    .on_press_maybe((!in_flight).then_some(Message::QuickActionPressed(*kind)))
                    .padding(6)
                    .into(),
                // Pins invoke the capability through the same dispatch
                // as its palette entry — one bridge, no second path.
                QuickActionKind::Pinned(id) => button(text(format!("★ {}", action.label)).size(12))
                    .on_press_maybe((!in_flight).then_some(Message::QuickActionInvoke(id.clone())))
                    .padding(6)
                    .into(),
            };
            quick = quick.push(entry_button);
        }
        quick.into()
    };

    // Stage 8 (D8.1): the theme row — the four first-party scene presets,
    // each pressed through the registry's permission bridge. The active
    // theme's button is disabled (it is the live look); while any
    // capability invocation is in flight, theme presses pause with the
    // quick actions — one gate round at a time.
    let mut theme_buttons = row![text("theme")
        .size(12)
        .style(|_| text::Style { color: Some(MUTED) })]
    .spacing(8);
    for name in THEME_NAMES {
        let is_active = state.active_theme == name && state.theme_error.is_none();
        theme_buttons = theme_buttons.push(
            button(text(theme_vm::button_label(name)).size(12))
                .on_press_maybe(
                    (!in_flight && !is_active).then_some(Message::ThemePressed(name.to_string())),
                )
                .padding(6),
        );
    }
    let theme_row: Element<'_, Message> = theme_buttons.into();

    let mut entries = column![].spacing(2);
    for (index, entry) in filtered.iter().enumerate() {
        let marker = if index == selected { "▸" } else { " " };
        // D6.1: the typed permission state inline — computed in the
        // registry's own gate order, so the label predicts the gate.
        let (state_line, state_color) = match &entry.state {
            PermissionState::Allowed => (None, MUTED),
            PermissionState::NeedsApproval { scope } => {
                (Some(format!("needs approval · {scope}")), MUTED)
            }
            PermissionState::TierLocked { required_tier } => (
                Some(format!("tier-locked · requires {required_tier}")),
                MUTED,
            ),
            PermissionState::DeniedByPolicy { policy_id } => {
                (Some(format!("denied by policy · {policy_id}")), ERROR)
            }
            // 0.4 D6.2: the user's own policy, distinct wording so the
            // row points at the editor, not the signed admin file.
            PermissionState::DeniedByUserPolicy { pattern } => {
                (Some(format!("denied by your policy · {pattern}")), ERROR)
            }
            PermissionState::AsksApproval => (
                Some("asks for approval · set in Settings".to_string()),
                MUTED,
            ),
        };
        // Two compact lines per entry: id + inline permission label,
        // then the description. Width-bound buttons, custom styling —
        // the default filled style paints whole scroll rows blue.
        let mut header_row = row![
            text(format!("{marker} {}", entry.id)).style(|_| text::Style { color: Some(INK) })
        ]
        .spacing(8);
        if let Some(line) = state_line {
            header_row = header_row.push(text(line).size(11).style(move |_| text::Style {
                color: Some(state_color),
            }));
        }
        // D4.4: the pin toggle — a filled star marks a pinned quick
        // action; pressing it toggles and persists the row (optimistic,
        // reverted on a failed save).
        let pin_label = if state.quick_actions.is_pinned(&entry.id) {
            "★"
        } else {
            "☆"
        };
        header_row = header_row.push(
            button(text(pin_label).size(11))
                .on_press_maybe(
                    (!in_flight).then_some(Message::QuickActionPinToggled(entry.id.clone())),
                )
                .padding(2),
        );
        entries = entries.push(
            button(
                column![
                    header_row,
                    text(entry.description.clone())
                        .size(11)
                        .style(|_| { text::Style { color: Some(MUTED) } }),
                    // D4.5: the capability's typed parameter prompt —
                    // only when the card declares a schema (an absent
                    // contract renders nothing, never a guess).
                    match entry.parameter_line() {
                        Some(line) => Element::<Message>::from(
                            text(line)
                                .size(11)
                                .style(|_| text::Style { color: Some(MUTED) }),
                        ),
                        None => Element::<Message>::from(column![]),
                    },
                ]
                .spacing(2)
                .width(Length::Fill),
            )
            .width(Length::Fill)
            .on_press_maybe((!in_flight).then_some(Message::PaletteChoose))
            .padding(6)
            .style(move |_, _| palette_entry_style(index == selected)),
        );
    }
    if no_matches {
        entries = entries
            .push(text("No matching commands.").style(|_| text::Style { color: Some(MUTED) }));
    }

    // D6.1: the invocation outcome line — in-flight, typed summary,
    // or the typed denial verbatim (scope named, tier named, or the
    // policy rule quoted). A denial keeps the palette open.
    let outcome_line: Option<Element<'_, Message>> = if let Some(name) = state.palette.in_flight() {
        Some(
            text(format!("invoking {name}…"))
                .size(12)
                .style(|_| text::Style { color: Some(MUTED) })
                .into(),
        )
    } else {
        state.palette.outcome().map(|outcome| match outcome {
            PaletteOutcome::Invoked { summary, .. } => text(summary.clone())
                .size(12)
                .style(|_| text::Style {
                    color: Some(ACCENT),
                })
                .into(),
            PaletteOutcome::Denied { detail, .. } => text(detail.clone())
                .size(12)
                .style(|_| text::Style { color: Some(ERROR) })
                .into(),
        })
    };

    // Dimmed full-size backdrop with the palette box on top; Escape and
    // Ctrl+K close it (keyboard subscription).
    let mut box_column = column![
        text_input("Type a command…", state.palette.query())
            .on_input(Message::PaletteQuery)
            // The focused input consumes Enter for submit — the palette's
            // execute key lives here, not only in the key subscription.
            .on_submit(Message::PaletteChoose)
            .id(text_input::Id::new(PALETTE_INPUT_ID))
            .width(Length::Fill),
        theme_row,
        quick_row,
        scrollable(entries).height(Length::Fixed(280.0)),
    ]
    .spacing(8);
    if let Some(line) = outcome_line {
        box_column = box_column.push(line);
    }
    container(
        container(box_column)
            .padding(12)
            .max_width(480)
            .style(|_| container::Style {
                background: Some(Background::Color(SURFACE_RAISED)),
                border: Border {
                    radius: 10.0.into(),
                    width: 1.0,
                    color: ACCENT,
                },
                ..container::Style::default()
            }),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

/// The plan preview overlay (D1.2): the plan's steps — capability,
/// description, permission requirements — rendered before anything
/// executes. Keyboard-first: ↑/↓ move the cursor, Alt+↑/↓ reorder the
/// selected step, Enter approves, Escape rejects. Buttons carry the
/// same two decisions for pointer users; the keyboard never needs them.
fn plan_preview_overlay(state: &ShellState) -> Element<'_, Message> {
    let Some(preview) = &state.plan_preview else {
        return column![].into();
    };
    let selected = preview.selected_index();

    let mut rows = column![].spacing(2);
    for (index, step) in preview.steps().iter().enumerate() {
        let marker = if index == selected { "▸" } else { " " };
        let mut header = row![text(format!("{marker} {}", step.capability))
            .style(|_| text::Style { color: Some(INK) })]
        .spacing(8);
        // The typed permission state inline — same wording, same gate
        // order as the palette rows; a policy denial reads as an error.
        if let Some(line) = permission_label(&step.permission) {
            let denied = matches!(step.permission, PermissionState::DeniedByPolicy { .. });
            header = header.push(text(line).size(11).style(move |_| text::Style {
                color: Some(if denied { ERROR } else { MUTED }),
            }));
        }
        rows = rows.push(
            column![
                header,
                text(step.description.clone())
                    .size(11)
                    .style(|_| text::Style { color: Some(MUTED) })
            ]
            .spacing(2),
        );
    }

    container(
        container(
            column![
                text(format!(
                    "Plan · {} step(s) · nothing runs until you approve",
                    preview.steps().len()
                ))
                .size(14)
                .style(|_| text::Style { color: Some(INK) }),
                scrollable(rows).height(Length::Fixed(280.0)),
                row![
                    button(text("Approve (Enter)"))
                        .on_press(Message::PlanApproved)
                        .padding(6),
                    button(text("Reject (Esc)"))
                        .on_press(Message::PlanRejected)
                        .padding(6),
                ]
                .spacing(8),
                text("↑/↓ select · Alt+↑/↓ move step · Enter approve · Escape reject")
                    .size(11)
                    .style(|_| text::Style { color: Some(MUTED) }),
            ]
            .spacing(8),
        )
        .padding(12)
        .max_width(480)
        .style(|_| container::Style {
            background: Some(Background::Color(SURFACE_RAISED)),
            border: Border {
                radius: 10.0.into(),
                width: 1.0,
                color: ACCENT,
            },
            ..container::Style::default()
        }),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

fn pane_title(title: &str) -> Element<'_, Message> {
    text(title.to_string())
        .size(13)
        .style(|_| text::Style { color: Some(MUTED) })
        .into()
}

/// The tier panel (D6.4): current tier, why, what each tier includes,
/// and the upgrade action. Same overlay construction as the palette —
/// dimmed backdrop, raised surface, Escape closes (keyboard
/// subscription).
fn tier_panel_overlay(state: &ShellState) -> Element<'_, Message> {
    let Some(tier) = &state.tier else {
        // Opened before the first read landed: nothing guessed.
        return container(
            text("Loading tier state…").style(|_| text::Style { color: Some(MUTED) }),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .center(Length::Fill)
        .style(|_| container::Style {
            background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
            ..container::Style::default()
        })
        .into();
    };

    let (headline, headline_color) = match &tier.display {
        crate::view::tier::TierDisplay::Pro { .. } => ("Pro".to_string(), ACCENT),
        crate::view::tier::TierDisplay::Business { .. } => ("Business".to_string(), ACCENT),
        crate::view::tier::TierDisplay::Free { .. } => ("Free tier".to_string(), INK),
    };

    let mut body = column![].spacing(10).max_width(560);
    body = body.push(text(headline).size(24).style(move |_| text::Style {
        color: Some(headline_color),
    }));
    if let Some(line) = tier.reason_line() {
        body = body.push(
            text(line)
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }
    if let Some(label) = tier.license_label() {
        body = body.push(
            text(label)
                .size(12)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }
    if tier.is_ci_override() {
        body = body.push(
            text("CI override — enforcement follows the license file, not this label.")
                .size(12)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }

    // Included-lists, derived from the live catalog's tier metadata.
    let mut free_list = column![].spacing(2);
    free_list = free_list.push(
        text("Included in Free")
            .size(13)
            .style(|_| text::Style { color: Some(INK) }),
    );
    for name in &tier.contents.free {
        free_list = free_list.push(
            text(format!("· {name}"))
                .size(12)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }
    let mut pro_list = column![].spacing(2);
    pro_list = pro_list.push(
        text("Included in Pro")
            .size(13)
            .style(|_| text::Style { color: Some(INK) }),
    );
    for name in &tier.contents.pro {
        pro_list = pro_list.push(
            text(format!("· {name}"))
                .size(12)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }
    body = body.push(row![free_list, pro_list].spacing(24).width(Length::Fill));

    // The upgrade action: absent on Pro (no upsell to a paying
    // customer); on free it opens the configured external checkout in
    // the user's default browser (D6.5) — the app never sees payment
    // data, only the signed license file the purchase fulfills, which
    // the import action below activates.
    if !matches!(tier.display, crate::view::tier::TierDisplay::Free { .. }) {
        // Pro: no upgrade affordance at all.
    } else {
        let mut upgrade_row = row![].spacing(8);
        upgrade_row = upgrade_row.push(
            button(text("Upgrade to Pro").style(|_| text::Style { color: Some(INK) }))
                .on_press(Message::UpgradeRequested)
                .padding(8),
        );
        upgrade_row = upgrade_row.push(
            button(text("Import license…").style(|_| text::Style { color: Some(INK) }))
                .on_press(Message::LicenseFilePicked(
                    // The OS picker runs synchronously here (iced runs
                    // `view` on the UI thread); `None` is the user
                    // cancelling, which is not an error. A picker
                    // failure degrades to the same cancel — the user
                    // can retry, nothing was judged.
                    native_dialog::FileDialog::new()
                        .add_filter("SORYN license", &["json"])
                        .show_open_single_file()
                        .unwrap_or(None),
                ))
                .padding(8),
        );
        body = body.push(upgrade_row);

        // Optional paste path: the same validator takes bytes, so a
        // pasted license activates exactly like a picked one.
        body = body.push(
            row![
                text_input("…or paste a license file's contents", &tier.paste_draft)
                    .on_input(Message::LicensePasteInput)
                    .on_submit(Message::LicensePasteSubmitted)
                    .size(13)
                    .width(Length::Fill),
                button(text("Activate").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::LicensePasteSubmitted)
                    .padding(8),
            ]
            .spacing(8)
            .width(Length::Fill),
        );
        if let Some(line) = tier.upgrade_status_line() {
            body = body.push(
                text(line)
                    .size(12)
                    .style(|_| text::Style { color: Some(MUTED) }),
            );
        }
    }

    // Stage 9 (D9.1): the tier panel's settings deep link — checkout
    // and license configuration live in the indexed settings view.
    body = body.push(
        button(
            text("Settings → tier & upgrade")
                .size(11)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::SettingsDeepLink(SettingsSection::TierUpgrade))
        .padding(4),
    );

    body = body.push(
        text("Escape to close")
            .size(11)
            .style(|_| text::Style { color: Some(MUTED) }),
    );

    container(container(body).padding(16).style(|_| container::Style {
        background: Some(Background::Color(SURFACE_RAISED)),
        border: Border {
            radius: 10.0.into(),
            width: 1.0,
            color: ACCENT,
        },
        ..container::Style::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

/// The first-run tour overlay (0.4 D7.4): one centered card per step —
/// the progress label, the step's honest copy, and the three exits
/// (CTA, next, skip) plus Esc. Keyboard-first by construction: the
/// shell routes Enter and Escape here, and the hint line names exactly
/// those bindings. No step blocks anything else — the tour is the
/// shell's welcome, never its gate.
fn first_run_overlay(state: &ShellState) -> Element<'_, Message> {
    let Some(tour) = &state.first_run else {
        // The view stack only routes here while the tour is open;
        // nothing guessed rather than a wrong card if that changes.
        return container(text("").size(0)).into();
    };
    let step = tour.step();

    let mut body = column![].spacing(12).max_width(560);
    body = body.push(
        text(tour.progress())
            .size(12)
            .style(|_| text::Style { color: Some(MUTED) }),
    );
    body = body.push(
        text(step.title())
            .size(24)
            .style(|_| text::Style { color: Some(INK) }),
    );
    for line in step.body() {
        body = body.push(
            text(line)
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }

    // The actions: the CTA (when the step points at a surface), then
    // the always-present exits. Skipping is one calm press, never a
    // guilt trip — two plain buttons, same weight.
    let mut actions = row![].spacing(8);
    if let Some((label, target)) = step.cta_label().zip(step.cta()) {
        actions = actions.push(
            button(text(label).style(|_| text::Style { color: Some(INK) }))
                .on_press(Message::FirstRunOpenTarget(target))
                .padding(8),
        );
    }
    actions = actions.push(iced::widget::horizontal_space());
    actions = actions.push(
        button(
            text("Skip the tour")
                .size(12)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::FirstRunSkipAll)
        .padding(8),
    );
    actions = actions.push(
        button(
            text("Skip this step")
                .size(12)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::FirstRunStepSkipped)
        .padding(8),
    );
    let next_label = if tour.is_last() { "Finish" } else { "Next" };
    actions = actions.push(
        button(text(next_label).style(|_| text::Style {
            color: Some(ACCENT),
        }))
        .on_press(Message::FirstRunNext)
        .padding(8),
    );
    body = body.push(actions);
    body = body.push(
        text(step.keyboard_hint())
            .size(11)
            .style(|_| text::Style { color: Some(MUTED) }),
    );

    container(container(body).padding(24).style(|_| container::Style {
        background: Some(Background::Color(SURFACE_RAISED)),
        border: Border {
            radius: 10.0.into(),
            width: 1.0,
            color: ACCENT,
        },
        ..container::Style::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

/// The ask-about-image overlay (D4.1): drop, pick, or paste an image,
/// ask, get the grounded answer. The image lives in memory only — the
/// surface says so on its face; Save is the only path that persists
/// anything (a searchable note, never the image bytes).
fn vision_overlay(state: &ShellState) -> Element<'_, Message> {
    let session = &state.vision;
    let mut body = column![].spacing(10).max_width(640);

    body = body.push(text("Ask about an image").size(24).style(|_| text::Style {
        color: Some(ACCENT),
    }));
    body = body.push(
        text(
            "The image stays on this machine — never written to disk, never sent anywhere. \
             Saving the exchange below is the only persistence path.",
        )
        .size(12)
        .style(|_| text::Style { color: Some(MUTED) }),
    );

    // The loaded image, or the three ways to bring one.
    match session.image() {
        Some(image) => {
            body = body.push(
                text(format!("Image: {}", image.label()))
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) }),
            );
            body = body.push(
                button(text("Clear image").style(|_| text::Style { color: Some(MUTED) }))
                    .on_press(Message::VisionImageCleared)
                    .padding(6),
            );
        }
        None => {
            body = body.push(
                text("Drop an image anywhere on this window, or pick one:")
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) }),
            );
            body = body.push(
                row![
                    button(text("Pick image…").style(|_| text::Style { color: Some(INK) }))
                        .on_press(Message::VisionImagePicked(
                            // The OS picker runs synchronously here
                            // (the license import's pattern); `None`
                            // is the user cancelling — no state change.
                            native_dialog::FileDialog::new()
                                .add_filter(
                                    "Images",
                                    &["png", "jpg", "jpeg", "webp", "bmp", "tiff"],
                                )
                                .show_open_single_file()
                                .unwrap_or(None),
                        ))
                        .padding(8),
                    button(text("Paste image path").style(|_| text::Style { color: Some(INK) }),)
                        .on_press(Message::VisionPasteRequested)
                        .padding(8),
                ]
                .spacing(8),
            );
        }
    }
    if let Some(error) = session.load_error() {
        body = body.push(
            text(error)
                .size(12)
                .style(|_| text::Style { color: Some(ERROR) }),
        );
    }

    // The question, and the ask action (guarded by the session — an
    // ineligible press is a no-op).
    body = body.push(
        text_input("Ask a question about this image…", session.question())
            .on_input(Message::VisionQuestionChanged)
            .on_submit(Message::VisionAskPressed)
            .size(14)
            .width(Length::Fill),
    );
    let ask_label = if session.in_flight() {
        "Asking…"
    } else {
        "Ask"
    };
    let ask = button(text(ask_label).style(|_| text::Style { color: Some(INK) })).padding(8);
    body = body.push(if session.image().is_some() && !session.in_flight() {
        ask.on_press(Message::VisionAskPressed)
    } else {
        ask
    });

    // The grounded answer — or its typed failure.
    match session.answer() {
        Some(Ok(answer)) => {
            body = body.push(
                text("Answer")
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) }),
            );
            body = body.push(
                text(&answer.answer)
                    .size(14)
                    .style(|_| text::Style { color: Some(INK) }),
            );
            if answer.image_text_chars > 0 {
                body = body.push(
                    text(format!(
                        "Grounded in {} characters of text read from the image.",
                        answer.image_text_chars
                    ))
                    .size(12)
                    .style(|_| text::Style { color: Some(MUTED) }),
                );
            }
            for citation in &answer.citations {
                body = body.push(
                    text(format!("· {citation}"))
                        .size(12)
                        .style(|_| text::Style { color: Some(MUTED) }),
                );
            }
            match session.save_outcome() {
                Some(SaveOutcome::Saved(path)) => {
                    body = body.push(text(format!("Saved: {path} (searchable)")).size(12).style(
                        |_| text::Style {
                            color: Some(ACCENT),
                        },
                    ))
                }
                Some(SaveOutcome::Failed(error)) => {
                    body = body.push(
                        text(error)
                            .size(12)
                            .style(|_| text::Style { color: Some(ERROR) }),
                    )
                }
                // Answered and not yet saved: the one persist action.
                None => {
                    body = body.push(
                        button(text("Save exchange").style(|_| text::Style { color: Some(INK) }))
                            .on_press(Message::VisionSavePressed)
                            .padding(8),
                    );
                }
            }
        }
        Some(Err(failure)) => {
            body = body.push(
                text(failure)
                    .size(13)
                    .style(|_| text::Style { color: Some(ERROR) }),
            );
        }
        None => {}
    }

    body = body.push(
        text("Escape to close")
            .size(11)
            .style(|_| text::Style { color: Some(MUTED) }),
    );

    container(container(body).padding(16).style(|_| container::Style {
        background: Some(Background::Color(SURFACE_RAISED)),
        border: Border {
            radius: 10.0.into(),
            width: 1.0,
            color: ACCENT,
        },
        ..container::Style::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

/// The OCR capture overlay (D4.2): region entry (or a picked image) →
/// `vision.extract_text` → editable text panel → index/save. Every
/// step is keyboard-reachable: the region field takes Enter as
/// capture, the panel is a real text editor, and the actions are the
/// two buttons in order.
fn ocr_overlay(state: &ShellState) -> Element<'_, Message> {
    let session = &state.ocr;
    let mut body = column![].spacing(10).max_width(640);

    body = body.push(
        text("Read text from the screen")
            .size(24)
            .style(|_| text::Style {
                color: Some(ACCENT),
            }),
    );
    body = body.push(
        text(
            "The captured pixels stay on this machine — never written to disk, never sent \
             anywhere. Indexing or saving below is the only persistence path.",
        )
        .size(12)
        .style(|_| text::Style { color: Some(MUTED) }),
    );

    // The captured image, or the two ways to bring one: the region
    // entry (keyboard-first) and the image picker (the fallback path
    // where the platform capture backend is absent).
    match session.captured() {
        Some(image) => {
            body = body.push(
                text(format!("Image: {}", image.label))
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) }),
            );
        }
        None => {
            body = body.push(
                text("Enter a screen region as x,y,w,h (empty = whole screen):")
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) }),
            );
            body = body.push(
                text_input("x,y,w,h — Enter captures", session.region_entry())
                    .on_input(Message::OcrRegionChanged)
                    .on_submit(Message::OcrCapturePressed)
                    .size(14)
                    .width(Length::Fill),
            );
            body = body.push(
                button(text("Load image…").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::OcrImagePicked(
                        // The OS picker runs synchronously here (the
                        // vision surface's pattern); `None` is the
                        // user cancelling — no state change.
                        native_dialog::FileDialog::new()
                            .add_filter("Images", &["png", "jpg", "jpeg", "webp", "bmp", "tiff"])
                            .show_open_single_file()
                            .unwrap_or(None),
                    ))
                    .padding(8),
            );
        }
    }
    if let Some(error) = session.capture_error() {
        body = body.push(
            text(error)
                .size(12)
                .style(|_| text::Style { color: Some(ERROR) }),
        );
    }

    // The read action (guarded by the session — an ineligible press is
    // a no-op).
    let run_label = if session.in_flight() {
        "Reading…"
    } else {
        "Read text"
    };
    let run = button(text(run_label).style(|_| text::Style { color: Some(INK) })).padding(8);
    body = body.push(if session.captured().is_some() && !session.in_flight() {
        run.on_press(Message::OcrRunPressed)
    } else {
        run
    });

    // The typed recognition failure, or the editable panel with its
    // two persistence actions.
    match session.recognition() {
        Some(Err(failure)) => {
            body = body.push(
                text(failure)
                    .size(13)
                    .style(|_| text::Style { color: Some(ERROR) }),
            );
        }
        Some(Ok(_)) => {
            body = body.push(
                text("Recognized text (editable — fix what the model misread):")
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) }),
            );
            body = body.push(
                text_editor(&state.ocr_text_content)
                    .on_action(Message::OcrTextEdited)
                    .height(Length::FillPortion(2))
                    .padding(8)
                    .style(|_theme, _status| text_editor::Style {
                        background: Background::Color(Color::from_rgb(0.05, 0.06, 0.09)),
                        border: Border::default(),
                        icon: Color::TRANSPARENT,
                        placeholder: MUTED,
                        value: INK,
                        selection: Color::from_rgba(0.45, 0.62, 0.98, 0.35),
                    }),
            );
            // The two actions, each honest about its outcome.
            match session.index_outcome() {
                Some(IndexOutcome::Indexed(doc_id)) => {
                    body = body.push(
                        text(format!("Indexed: {doc_id} (searchable)"))
                            .size(12)
                            .style(|_| text::Style {
                                color: Some(ACCENT),
                            }),
                    );
                }
                Some(IndexOutcome::Failed(error)) => {
                    body = body.push(
                        text(error)
                            .size(12)
                            .style(|_| text::Style { color: Some(ERROR) }),
                    );
                }
                None => {
                    body = body.push(
                        button(text("Index result").style(|_| text::Style { color: Some(INK) }))
                            .on_press(Message::OcrIndexPressed)
                            .padding(8),
                    );
                }
            }
            match session.save_outcome() {
                Some(OcrSaveOutcome::Saved(path)) => {
                    body = body.push(text(format!("Saved: {path} (searchable)")).size(12).style(
                        |_| text::Style {
                            color: Some(ACCENT),
                        },
                    ));
                }
                Some(OcrSaveOutcome::Failed(error)) => {
                    body = body.push(
                        text(error)
                            .size(12)
                            .style(|_| text::Style { color: Some(ERROR) }),
                    );
                }
                None => {
                    body = body.push(
                        button(text("Save as note").style(|_| text::Style { color: Some(INK) }))
                            .on_press(Message::OcrSavePressed)
                            .padding(8),
                    );
                }
            }
        }
        None => {}
    }

    body = body.push(
        text("Escape to close")
            .size(11)
            .style(|_| text::Style { color: Some(MUTED) }),
    );

    container(container(body).padding(16).style(|_| container::Style {
        background: Some(Background::Color(SURFACE_RAISED)),
        border: Border {
            radius: 10.0.into(),
            width: 1.0,
            color: ACCENT,
        },
        ..container::Style::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

/// D1.6: the quick capture's banner — the chord's landing report.
/// A landed capture names the note and offers Edit (opens the D1.2
/// editor on it); a failed capture shows the typed reason (the
/// draft is kept for a retry). Dismiss clears either.
fn quick_capture_banner(banner: CaptureBanner) -> Element<'static, Message> {
    let mut row = row![].spacing(8);
    match banner {
        CaptureBanner::Landed { title } => {
            row = row.push(
                text(format!("Captured “{title}”"))
                    .size(12)
                    .style(|_| text::Style {
                        color: Some(ACCENT),
                    }),
            );
            row = row.push(
                button(text("Edit"))
                    .on_press(Message::QuickCaptureEditStarted)
                    .padding(6),
            );
        }
        CaptureBanner::Failed { reason } => {
            row = row.push(
                text(format!("Capture failed — {reason} (draft kept)"))
                    .size(12)
                    .style(|_| text::Style { color: Some(ERROR) }),
            );
        }
    }
    row = row.push(
        button(text("Dismiss"))
            .on_press(Message::QuickCaptureDismissed)
            .padding(6),
    );
    row.into()
}

/// D1.1: the notes library overlay — the knowledge notes store's list
/// (anchor filter, sort, knowledge-scoped full-text search) beside a
/// preview pane for the selected note. The projection is thin: the
/// [`NotesLibrary`] owns every decision; a failed store read renders
/// its typed reason, never a silent empty list.
fn notes_overlay(state: &ShellState) -> Element<'_, Message> {
    let library = &state.notes_library;
    let mut body = column![].spacing(10).width(Length::Fill);

    body = body.push(text("Notes").size(24).style(|_| text::Style {
        color: Some(ACCENT),
    }));
    body = body.push(
        text(
            "Every note in the knowledge store — filtered by anchor kind, ordered by \
             your sort, searchable full-text. Everything stays on this machine.",
        )
        .size(12)
        .style(|_| text::Style { color: Some(MUTED) }),
    );

    // The typed degraded state: the store is not attached (or the
    // read failed) — the reason renders, nothing else pretends.
    if let Some(reason) = library.load_error() {
        body = body.push(
            text(format!("Notes unavailable — {reason}"))
                .size(13)
                .style(|_| text::Style { color: Some(ERROR) }),
        );
        return overlay_shell(body);
    }

    // The controls: filter and sort are cycle buttons (keyboard-only
    // friendly — one press walks the whole vocabulary), the search
    // box runs the knowledge-scoped full-text search on Enter.
    let filter_label = match library.anchor_filter() {
        Some(kind) => format!("Anchor: {}", kind.label()),
        None => "Anchor: all".to_string(),
    };
    body = body.push(
        row![
            button(text(filter_label).style(|_| text::Style { color: Some(INK) }))
                .on_press(Message::NotesAnchorFilterCycled)
                .padding(6),
            button(
                text(format!("Sort: {}", library.sort().label()))
                    .style(|_| text::Style { color: Some(INK) }),
            )
            .on_press(Message::NotesSortCycled)
            .padding(6),
            // D1.2: create in place — the editor opens in the preview
            // pane's slot; a dirty draft autosaves on close.
            button(text("+ New note").style(|_| text::Style {
                color: Some(ACCENT)
            }))
            .on_press(Message::NoteEditorOpened)
            .padding(6),
        ]
        .spacing(8),
    );
    // D1.2: the session-scoped delete undo — the banner outlives the
    // editor pane and the overlay closing; a failed restore keeps it
    // alive (the button lives), a landed one spends it.
    if let Some(deleted) = state.note_editor.deleted_note() {
        let tail = if state.note_editor.is_undo_in_flight() {
            "restoring…"
        } else {
            "undo available"
        };
        body = body.push(
            row![
                text(format!("Deleted “{}” — {tail}", deleted.title))
                    .size(12)
                    .style(|_| text::Style {
                        color: Some(ACCENT)
                    }),
                button(text("Undo"))
                    .on_press(Message::NoteUndoPressed)
                    .padding(6),
            ]
            .spacing(8),
        );
    }
    // D1.6: the quick capture's banner — the chord's landing report,
    // rendered wherever the notes overlay is open (and in the base
    // shell, below). A landed capture offers Edit; a failed one kept
    // its draft for a retry.
    if let Some(banner) = state.quick_capture.banner() {
        body = body.push(quick_capture_banner(banner));
    }
    body = body.push(
        text_input(
            "Search notes — Enter runs the full-text search",
            library.search_draft(),
        )
        .on_input(Message::NotesQueryChanged)
        .on_submit(Message::NotesSearchPressed)
        .id(text_input::Id::new(NOTES_SEARCH_INPUT_ID))
        .size(14)
        .width(Length::Fill),
    );
    // The search's honest states: in-flight, failed, or ranked.
    if library.is_searching() {
        body = body.push(
            text("Searching…")
                .size(12)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }
    if let Some(error) = library.search_error() {
        body = body.push(
            text(format!("Search failed — {error}"))
                .size(12)
                .style(|_| text::Style { color: Some(ERROR) }),
        );
    }
    if library.is_ranked() {
        body = body.push(
            text(format!(
                "Full-text results for “{}” — clear the box to show all",
                library.search_draft().trim()
            ))
            .size(12)
            .style(|_| text::Style { color: Some(MUTED) }),
        );
    }

    // D1.3: the repair banner — every file-move repair the journal
    // surfaced this session, oldest first. The note's anchor in the
    // list and preview is already the new path (the store retargeted
    // it); the banner names both paths so the move is never silent.
    if !library.repairs().is_empty() {
        let mut banner = column![].spacing(2);
        for repair in library.repairs() {
            banner = banner.push(
                text(format!(
                    "Anchor repaired: {} moved — {} → {}",
                    repair.note_title, repair.from_label, repair.to_label
                ))
                .size(12)
                .style(|_| text::Style {
                    color: Some(ACCENT),
                }),
            );
        }
        body = body.push(banner);
    }

    // Two panes: the list (every visible note, cursor-highlighted)
    // and the selected note's preview.
    let mut list = column![].spacing(4);
    let visible = library.visible();
    if visible.is_empty() {
        list = list.push(
            text("No notes match — adjust the filter or clear the search")
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }
    for note in &visible {
        let selected = library.selected_id() == Some(note.id.as_str());
        let marker = if selected { "▸ " } else { "  " };
        // D1.3: a moved note's row names the repair — the anchor is
        // the new path; the meta line shows where it came from.
        let meta = match library.repair_for(&note.id) {
            Some(repair) => format!(
                "{} · {} · moved from {} · updated {}",
                note.anchor_kind.label(),
                crate::view::notes::anchor_display(note),
                repair.from_label,
                crate::view::notes::date_label(note.updated_at_ms),
            ),
            None => format!(
                "{} · {} · updated {}",
                note.anchor_kind.label(),
                crate::view::notes::anchor_display(note),
                crate::view::notes::date_label(note.updated_at_ms),
            ),
        };
        list = list.push(
            button(
                column![
                    text(format!("{marker}{}", note.title))
                        .size(14)
                        .style(move |_| text::Style {
                            color: Some(if selected { ACCENT } else { INK }),
                        }),
                    text(meta)
                        .size(11)
                        .style(|_| text::Style { color: Some(MUTED) }),
                ]
                .spacing(2),
            )
            .on_press(Message::NoteSelected(note.id.clone()))
            .padding(6),
        );
    }

    let mut preview = column![].spacing(8);
    match library.selected_note() {
        Some(note) => {
            preview = preview.push(
                text(note.title.clone())
                    .size(20)
                    .style(|_| text::Style { color: Some(INK) }),
            );
            preview = preview.push(
                text(format!(
                    "Anchored to {} · {} | created {} · updated {} | id {}",
                    note.anchor_kind.label(),
                    crate::view::notes::anchor_display(note),
                    crate::view::notes::date_label(note.created_at_ms),
                    crate::view::notes::date_label(note.updated_at_ms),
                    note.id,
                ))
                .size(12)
                .style(|_| text::Style { color: Some(MUTED) }),
            );
            if !note.tags.is_empty() {
                preview = preview.push(
                    text(format!("tags: {}", note.tags.join(", ")))
                        .size(12)
                        .style(|_| text::Style { color: Some(MUTED) }),
                );
            }
            // D1.4: the notes also anchored to this target — the
            // target→note direction over the loaded library (the
            // selected note is excluded from its own row set; the
            // "Find in search" action below is the note→target one).
            let siblings = crate::view::notes::backlink_rows(
                library.notes(),
                note.anchor_kind,
                &note.anchor_label,
                Some(&note.id),
            );
            if !siblings.is_empty() {
                preview = preview.push(backlink_line("Also anchored here:", &siblings));
            }
            preview = preview.push(
                text(note.body.clone())
                    .size(14)
                    .style(|_| text::Style { color: Some(INK) }),
            );
            // D1.2: edit opens the editor in this pane's slot (the
            // dedicated pane, not an in-place mutation of the
            // preview); delete is the editor's once-asked flow.
            // D1.3: Anchor… opens the re-anchor panel below.
            preview = preview.push(
                row![
                    button(text("Edit").style(|_| text::Style {
                        color: Some(ACCENT)
                    }))
                    .on_press(Message::NoteEditStarted)
                    .padding(6),
                    button(text("Anchor…").style(|_| text::Style {
                        color: Some(ACCENT)
                    }))
                    .on_press(Message::NoteAnchorPanelOpened)
                    .padding(6),
                    // D1.4: the note→target direction — the anchor's
                    // target runs through the search pane, whose hit
                    // cards carry the backlinks back.
                    button(text("Find in search").style(|_| text::Style {
                        color: Some(ACCENT)
                    }))
                    .on_press(Message::NoteAnchorFindPressed)
                    .padding(6),
                ]
                .spacing(8),
            );
            // D1.3: the anchor panel — kind, value, and (transcripts)
            // the offset, the typed error inline. Apply is explicit;
            // Escape and Cancel discard the draft.
            if let Some(panel) = state.note_anchor_panel.as_ref() {
                preview = preview.push(
                    text("Re-anchor this note")
                        .size(13)
                        .style(|_| text::Style { color: Some(MUTED) }),
                );
                preview = preview.push(
                    button(
                        text(format!("Kind: {}", panel.kind().label()))
                            .style(|_| text::Style { color: Some(INK) }),
                    )
                    .on_press(Message::NoteAnchorPanelKindCycled)
                    .padding(6),
                );
                preview = preview.push(
                    text_input("Path or query", panel.value())
                        .on_input(Message::NoteAnchorPanelValueChanged)
                        .padding(6),
                );
                if panel.kind() == crate::view::notes::NoteAnchorKind::Transcript {
                    preview = preview.push(
                        text_input("Start offset in ms (blank = start)", panel.start_ms_draft())
                            .on_input(Message::NoteAnchorPanelStartMsChanged)
                            .padding(6),
                    );
                }
                if let Some(error) = panel.error() {
                    preview = preview.push(
                        text(error.to_string())
                            .size(12)
                            .style(|_| text::Style { color: Some(ERROR) }),
                    );
                }
                preview = preview.push(
                    row![
                        button(text("Apply").style(|_| text::Style {
                            color: Some(ACCENT)
                        }))
                        .on_press(Message::NoteAnchorPanelApplyPressed)
                        .padding(6),
                        button(text("Cancel").style(|_| text::Style { color: Some(INK) }))
                            .on_press(Message::NoteAnchorPanelClosed)
                            .padding(6),
                    ]
                    .spacing(8),
                );
            }
        }
        None => {
            preview = preview.push(
                text("Select a note to preview it")
                    .size(13)
                    .style(|_| text::Style { color: Some(MUTED) }),
            );
        }
    }

    // D1.2: the editor owns the right pane while it is open — the
    // preview yields; the list stays for context and selection.
    let right_pane: Element<'_, Message> = if state.note_editor.is_open() {
        note_editor_pane(state)
    } else {
        preview.into()
    };

    body = body.push(
        row![
            container(column![list].height(Length::Fill))
                .width(Length::FillPortion(2))
                .height(Length::Fill),
            container(right_pane)
                .padding(12)
                .style(|_| container::Style {
                    background: Some(Background::Color(Color::from_rgb(0.05, 0.06, 0.09))),
                    border: Border {
                        radius: 8.0.into(),
                        width: 1.0,
                        color: MUTED,
                    },
                    ..container::Style::default()
                })
                .width(Length::FillPortion(3))
                .height(Length::Fill),
        ]
        .spacing(12)
        .height(Length::Fill),
    );

    body = body.push(
        text("↑/↓ move · Enter search · Ctrl+Shift+E edit · Escape to close")
            .size(11)
            .style(|_| text::Style { color: Some(MUTED) }),
    );

    overlay_shell(body)
}

/// D1.2: the note editor pane — title, tags, and a byte-exact body
/// buffer (the text_editor projection), a create-only anchor row,
/// the autosave/conflict/delete states, and the Done button whose
/// close never drops a store-valid draft. Every state is honest:
/// saving, unsaved, failed, conflicted, delete-armed.
fn note_editor_pane(state: &ShellState) -> Element<'_, Message> {
    let editor = &state.note_editor;
    let mut pane = column![].spacing(8);

    pane = pane.push(
        text(if editor.is_new() {
            "New note"
        } else {
            "Edit note"
        })
        .size(20)
        .style(|_| text::Style {
            color: Some(ACCENT),
        }),
    );
    pane = pane.push(
        text_input("Title", editor.title())
            .on_input(Message::NoteTitleChanged)
            .id(text_input::Id::new(NOTE_TITLE_INPUT_ID))
            .size(16)
            .width(Length::Fill),
    );
    pane = pane.push(
        text_input("Tags — comma-separated", editor.tags_draft())
            .on_input(Message::NoteTagsChanged)
            .id(text_input::Id::new(NOTE_TAGS_INPUT_ID))
            .size(12)
            .width(Length::Fill),
    );
    // The body is a real buffer (cursor, selection, key handling) —
    // the typed text projects into the view-model on every action,
    // the ocr pane's pattern.
    pane = pane.push(
        text_editor(&state.note_body_content)
            .on_action(Message::NoteBodyEdited)
            .height(Length::FillPortion(2))
            .padding(8)
            .style(|_theme, _status| text_editor::Style {
                background: Background::Color(Color::from_rgb(0.05, 0.06, 0.09)),
                border: Border::default(),
                icon: Color::TRANSPARENT,
                placeholder: MUTED,
                value: INK,
                selection: Color::from_rgba(0.45, 0.62, 0.98, 0.35),
            }),
    );
    // The anchor belongs to a new note only (a note must be anchored;
    // the store has no unanchored variant). An edit preserves the
    // stored anchor — anchor management is D1.3.
    if editor.is_new() {
        pane = pane.push(
            row![
                button(
                    text(format!("Anchor: {}", editor.anchor_kind().label()))
                        .style(|_| text::Style { color: Some(INK) }),
                )
                .on_press(Message::NoteAnchorKindCycled)
                .padding(6),
                text_input("Path or query", editor.anchor_value())
                    .on_input(Message::NoteAnchorValueChanged)
                    .size(12)
                    .width(Length::Fill),
            ]
            .spacing(8),
        );
        // D1.6: the first-party templates — one press seeds the
        // draft with the versioned content. New-note only: a
        // template on an edit would clobber typed content.
        let mut templates = row![text("Template:")
            .size(12)
            .style(|_| text::Style { color: Some(MUTED) })]
        .spacing(8);
        for kind in NoteTemplateKind::ALL {
            templates = templates.push(
                button(text(kind.label()).style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::NoteTemplateChosen(kind))
                    .padding(6),
            );
        }
        pane = pane.push(templates);
    }

    // The autosave's honest states: in flight, pending, or landed.
    let status = if editor.is_saving() {
        "Saving…"
    } else if editor.is_dirty() {
        "Unsaved changes — autosave pending"
    } else {
        "Saved"
    };
    pane = pane.push(
        text(status)
            .size(11)
            .style(|_| text::Style { color: Some(MUTED) }),
    );
    if let Some(error) = editor.error() {
        pane = pane.push(
            text(error.to_string())
                .size(12)
                .style(|_| text::Style { color: Some(ERROR) }),
        );
    }
    // The typed conflict: the store's copy moved under the draft —
    // nothing was overwritten; the user keeps theirs or reloads.
    if let Some(theirs) = editor.conflict() {
        pane = pane.push(
            column![
                text(format!(
                    "Changed elsewhere — the store's copy was saved {}",
                    crate::view::notes::date_label(theirs.updated_at_ms),
                ))
                .size(12)
                .style(|_| text::Style {
                    color: Some(ACCENT)
                }),
                row![
                    button(text("Keep mine"))
                        .on_press(Message::NoteConflictKeepMine)
                        .padding(6),
                    button(text("Reload theirs"))
                        .on_press(Message::NoteConflictReload)
                        .padding(6),
                ]
                .spacing(8),
            ]
            .spacing(4),
        );
    }
    // Delete asks once: the confirm row replaces the button row,
    // Escape cancels, the landing closes onto the undo banner.
    if editor.confirm_delete() {
        pane = pane.push(
            row![
                text("Delete this note? It stays undoable within this session.")
                    .size(12)
                    .style(|_| text::Style { color: Some(ERROR) }),
                button(text("Delete"))
                    .on_press(Message::NoteDeleteConfirmed)
                    .padding(6),
                button(text("Cancel"))
                    .on_press(Message::NoteDeleteCancelled)
                    .padding(6),
            ]
            .spacing(8),
        );
    } else {
        let mut buttons = row![button(text("Done").style(|_| text::Style {
            color: Some(ACCENT)
        }))
        .on_press(Message::NoteEditorClosed)
        .padding(6),]
        .spacing(8);
        // A brand-new note has nothing to delete yet.
        if !editor.is_new() {
            buttons = buttons.push(
                button(text("Delete").style(|_| text::Style { color: Some(ERROR) }))
                    .on_press(Message::NoteDeletePressed)
                    .padding(6),
            );
        }
        pane = pane.push(buttons);
    }

    pane.into()
}

/// The notes overlay's shared wrapper: the raised, accent-bordered
/// panel over the dimmed base — the ocr/transcribe overlay's frame,
/// factored so the degraded early-return renders identically.
fn overlay_shell(body: iced::widget::Column<'_, Message>) -> Element<'_, Message> {
    container(container(body).padding(16).style(|_| container::Style {
        background: Some(Background::Color(SURFACE_RAISED)),
        border: Border {
            radius: 10.0.into(),
            width: 1.0,
            color: ACCENT,
        },
        ..container::Style::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

/// D4.3: the transcribe overlay — pick/drop a media file, run the
/// machine-local transcription, watch the timestamped segments arrive,
/// save the finished transcript as a searchable note. The projection
/// is thin: the session owns every decision.
fn transcribe_overlay(state: &ShellState) -> Element<'_, Message> {
    let session = &state.transcribe;
    let mut body = column![].spacing(10).max_width(640);

    body = body.push(
        text("Transcribe a recording")
            .size(24)
            .style(|_| text::Style {
                color: Some(ACCENT),
            }),
    );
    body = body.push(
        text(
            "The audio stays on this machine — transcription runs locally, nothing is sent anywhere. \
             Saving the transcript below is the only persistence path.",
        )
        .size(12)
        .style(|_| text::Style { color: Some(MUTED) }),
    );

    // The loaded file, or the two ways to bring one.
    match session.file() {
        Some(path) => {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string_lossy().to_string());
            body = body.push(
                text(format!("File: {name}"))
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) }),
            );
            body = body.push(
                button(text("Clear file").style(|_| text::Style { color: Some(MUTED) }))
                    .on_press(Message::TranscribeFileCleared)
                    .padding(6),
            );
        }
        None => {
            body = body.push(
                text("Drop a WAV or MP3 anywhere on this window, or pick one:")
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) }),
            );
            body = body.push(
                button(text("Pick audio…").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::TranscribeFilePicked(
                        // The OS picker runs synchronously here (the
                        // vision overlay's pattern); `None` is the user
                        // cancelling — no state change.
                        native_dialog::FileDialog::new()
                            .add_filter("Audio", &["wav", "mp3"])
                            .show_open_single_file()
                            .unwrap_or(None),
                    ))
                    .padding(8),
            );
        }
    }
    if let Some(error) = session.load_error() {
        body = body.push(
            text(error)
                .size(12)
                .style(|_| text::Style { color: Some(ERROR) }),
        );
    }

    // The run action: start, or — while a run is in flight — cancel.
    // The Cancel button aborts the stream task; the partial segments
    // stay on screen and nothing is persisted.
    if session.running() {
        body = body.push(
            button(
                text("Cancel")
                    .size(14)
                    .style(|_| text::Style { color: Some(INK) }),
            )
            .on_press(Message::TranscribeCancelPressed)
            .padding(8),
        );
    } else {
        let start = button(
            text("Transcribe")
                .size(14)
                .style(|_| text::Style { color: Some(INK) }),
        )
        .padding(8);
        body = body.push(if session.file().is_some() {
            start.on_press(Message::TranscribeStartPressed)
        } else {
            start
        });
    }

    // The segments as they stream in — the long-file progress surface.
    // Each finished 30 s chunk lands with its coarse timestamp label.
    let mut segments_view = column![].spacing(4);
    for segment in session.segments() {
        segments_view = segments_view.push(
            text(format!("{} {}", segment.timestamp, segment.text))
                .size(13)
                .style(|_| text::Style { color: Some(INK) }),
        );
    }
    if !session.segments().is_empty() {
        body = body.push(segments_view);
    }

    // The run's outcome: the composed transcript (with save), the
    // typed failure, or the honest cancelled line over the partial.
    match session.outcome() {
        Some(RunOutcome::Done) | None => {}
        Some(RunOutcome::Cancelled) => {
            body = body.push(
                text("Cancelled — the partial transcript above was kept; nothing was saved.")
                    .size(12)
                    .style(|_| text::Style { color: Some(MUTED) }),
            );
        }
        Some(RunOutcome::Failed(failure)) => {
            body = body.push(
                text(failure)
                    .size(13)
                    .style(|_| text::Style { color: Some(ERROR) }),
            );
        }
    }
    if let Some(final_text) = session.final_text() {
        body = body.push(
            text("Transcript")
                .size(13)
                .style(|_| text::Style { color: Some(INK) }),
        );
        body = body.push(
            text(final_text)
                .size(14)
                .style(|_| text::Style { color: Some(INK) }),
        );
        match session.save_outcome() {
            Some(TranscriptSaveOutcome::Saved(path)) => {
                body = body.push(
                    text(format!("Saved: {path} (searchable)"))
                        .size(12)
                        .style(|_| text::Style {
                            color: Some(ACCENT),
                        }),
                )
            }
            Some(TranscriptSaveOutcome::Failed(error)) => {
                body = body.push(
                    text(error)
                        .size(12)
                        .style(|_| text::Style { color: Some(ERROR) }),
                )
            }
            // Finished and not yet saved: the one persist action.
            None => {
                body = body.push(
                    button(
                        text("Save transcript")
                            .size(14)
                            .style(|_| text::Style { color: Some(INK) }),
                    )
                    .on_press(Message::TranscribeSavePressed)
                    .padding(8),
                );
            }
        }
    }

    body = body.push(
        text("Escape to close")
            .size(11)
            .style(|_| text::Style { color: Some(MUTED) }),
    );

    container(container(body).padding(16).style(|_| container::Style {
        background: Some(Background::Color(SURFACE_RAISED)),
        border: Border {
            radius: 10.0.into(),
            width: 1.0,
            color: ACCENT,
        },
        ..container::Style::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}
fn plugin_panel_overlay(state: &ShellState) -> Element<'_, Message> {
    let Some(panel) = &state.plugins else {
        // Opened before the first browse started: nothing guessed.
        return container(text("Loading catalog…").style(|_| text::Style { color: Some(MUTED) }))
            .width(Length::Fill)
            .height(Length::Fill)
            .center(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
                ..container::Style::default()
            })
            .into();
    };

    let mut body = column![].spacing(10).max_width(640);
    body = body.push(
        text("Plugins")
            .size(24)
            .style(|_| text::Style { color: Some(INK) }),
    );
    if let Some(line) = panel.status_line() {
        body = body.push(
            text(line)
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }

    // The filter box: only useful with a listing to filter.
    if matches!(
        panel.browse,
        crate::view::catalog::BrowseState::Loaded { .. }
    ) {
        body = body.push(
            text_input("Search the catalog…", &panel.filter)
                .on_input(Message::PluginFilterInput)
                .size(14)
                .width(Length::Fill),
        );
    }

    // Rows built first, then wrapped in the scroll — the panel lists
    // every entry the filter lets through, manifest order.
    let mut rows = column![].spacing(8).width(Length::Fill);
    for entry in panel.visible_entries() {
        let name = entry.name.clone();
        let installed_line = match panel.installed_version(&name) {
            Some(version) => format!("installed {version}"),
            None => "not installed".to_string(),
        };
        // The action label is honest about state: an in-flight or
        // finished install renders a status, not a pressable route.
        let (action_label, actionable) = match panel.install_state(&name) {
            InstallState::Idle | InstallState::Failed(_) => {
                if panel.update_available(&name) {
                    ("Update", true)
                } else if panel.installed_version(&name).is_some() {
                    ("Reinstall", true)
                } else {
                    ("Install", true)
                }
            }
            InstallState::InFlight => ("Installing…", false),
            InstallState::Done { updated, .. } => (
                if updated {
                    "Updated ✓"
                } else {
                    "Installed ✓"
                },
                false,
            ),
        };
        let mut row_widget = row![]
            .spacing(12)
            .width(Length::Fill)
            .align_y(iced::Alignment::Center);
        // Owned strings: the surface helper requires 'static elements,
        // and the panel's data outlives this frame by clone, not borrow.
        row_widget = row_widget.push(
            column![
                text(entry.display_name.clone())
                    .size(14)
                    .style(|_| text::Style { color: Some(INK) }),
                text(entry.description.clone())
                    .size(12)
                    .style(|_| text::Style { color: Some(MUTED) }),
                text(format!(
                    "v{} · {} · publisher {}",
                    entry.version, installed_line, "soryn-first-party"
                ))
                .size(11)
                .style(|_| text::Style { color: Some(MUTED) }),
            ]
            .spacing(2)
            .width(Length::Fill),
        );
        // The per-row install outcome line, when one exists.
        if let InstallState::Failed(reason) = panel.install_state(&name) {
            row_widget = row_widget.push(text(reason).size(11).style(|_| text::Style {
                color: Some(ACCENT),
            }));
        }
        let label = text(action_label).style(|_| text::Style { color: Some(INK) });
        let action_button = if actionable {
            button(label)
                .on_press(Message::PluginInstallRequested(name.clone()))
                .padding(6)
        } else {
            button(label).padding(6)
        };
        row_widget = row_widget.push(action_button);
        rows = rows.push(surface(row_widget));
    }
    let list = scrollable(rows).height(Length::Fill).width(Length::Fill);
    body = body.push(list);

    // Stage 9 (D9.1): the catalog panel's settings deep link — the
    // catalog URL's configuration lives in the indexed settings view.
    body = body.push(
        button(
            text("Settings → plugin catalog")
                .size(11)
                .style(|_| text::Style { color: Some(MUTED) }),
        )
        .on_press(Message::SettingsDeepLink(SettingsSection::Catalog))
        .padding(4),
    );

    body = body.push(
        text("Escape to close — the catalog read is SORYN's one network touch; no user data leaves the device")
            .size(11)
            .style(|_| text::Style { color: Some(MUTED) }),
    );

    container(container(body).padding(16).style(|_| container::Style {
        background: Some(Background::Color(SURFACE_RAISED)),
        border: Border {
            radius: 10.0.into(),
            width: 1.0,
            color: ACCENT,
        },
        ..container::Style::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

/// The indexed settings view (stage 9, D9.1/D9.2): the one surface
/// where every configuration deep-link target resolves. The index runs
/// down the left; the active section renders on the right, its env
/// override documented inline. Nothing here decides anything — the
/// snapshot is a backend read, actions route through the same backend
/// bridge as every other pane, and the transfer states render what
/// soryn-core's verify/apply path reported.
/// D3.2: the automation editor overlay — script pane with Lua syntax
/// highlighting, the trigger picker, the permission checklist mapped
/// to the real policy model, and the dry-run report. Every value
/// rendered comes from the view-model's drafts or outcomes; nothing
/// here decides anything. Keyboard-first: the checklist is
/// cursor-navigable (Alt+↑/↓ + Alt+Space), the trigger cycles
/// (Alt+←/→), Save is Ctrl+S, Dry-run Ctrl+D, Escape closes.
fn automation_editor_overlay(state: &ShellState) -> Element<'_, Message> {
    // The overlay only renders while the editor is open; the view
    // stack guarantees the Some, never guesses it.
    let Some(editor) = state.automation_editor.as_ref() else {
        return container(text(""))
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
    };

    let mut body = column![].spacing(10).max_width(860);

    body = body.push(
        text("Automation editor")
            .size(24)
            .style(|_| text::Style { color: Some(INK) }),
    );

    // Name draft — the file stem the store saves under. Its id lets
    // the open arm focus it: opening the editor lands the keyboard in
    // the first field, so authoring never needs the pointer.
    body = body.push(
        text_input(
            "Automation name (letters, digits, '-' or '_')",
            editor.name(),
        )
        .on_input(Message::AutomationNameChanged)
        .id(text_input::Id::new(AUTOMATION_NAME_INPUT_ID))
        .size(14)
        .width(Length::Fill),
    );

    // The trigger picker: the selected kind, its hint, the kind's
    // fields, and the cycle keys. The picker is a button row — press
    // cycles forward, the keyboard cycles both directions.
    let trigger = editor.trigger();
    let mut trigger_row = row![].spacing(8).align_y(iced::Alignment::Center);
    for kind in TriggerKind::ALL {
        let selected = trigger.kind == kind;
        trigger_row = trigger_row.push(
            button(text(kind.label()).size(13).style(move |_| text::Style {
                color: Some(if selected { ACCENT } else { MUTED }),
            }))
            .on_press_maybe(selected.then_some(Message::AutomationTriggerCycled))
            .padding(4),
        );
    }
    body = body.push(
        column![
            row![
                text("Trigger")
                    .size(14)
                    .style(|_| text::Style { color: Some(INK) }),
                trigger_row,
            ]
            .spacing(12),
            text(
                TriggerKind::ALL
                    .iter()
                    .find(|k| **k == trigger.kind)
                    .map(|k| k.hint())
                    .unwrap_or("")
            )
            .size(12)
            .style(|_| text::Style { color: Some(MUTED) }),
        ]
        .spacing(4),
    );
    match trigger.kind {
        TriggerKind::Manual => {}
        TriggerKind::Schedule => {
            body = body.push(
                text_input("Schedule expression, e.g. 0 9 * * *", &trigger.schedule)
                    .on_input(|value| {
                        Message::AutomationTriggerFieldChanged(TriggerField::Schedule, value)
                    })
                    .size(14)
                    .width(Length::Fill),
            );
        }
        TriggerKind::FileEvent => {
            body = body.push(
                text_input("Watched path", &trigger.path)
                    .on_input(|value| {
                        Message::AutomationTriggerFieldChanged(TriggerField::Path, value)
                    })
                    .size(14)
                    .width(Length::Fill),
            );
            let mut kinds = row![].spacing(12);
            for kind in FileEventKindDraft::ALL {
                let checked = trigger.event_kinds.contains(&kind);
                kinds = kinds.push(
                    checkbox(kind.label(), checked)
                        .on_toggle(move |_| Message::AutomationEventKindToggled(kind)),
                );
            }
            body = body.push(kinds);
        }
        TriggerKind::CapabilityEvent => {
            body = body.push(
                row![
                    text_input("Capability", &trigger.capability)
                        .on_input(|value| Message::AutomationTriggerFieldChanged(
                            TriggerField::CapabilityEventCapability,
                            value
                        ))
                        .size(14),
                    text_input("Action", &trigger.action)
                        .on_input(|value| Message::AutomationTriggerFieldChanged(
                            TriggerField::CapabilityEventAction,
                            value
                        ))
                        .size(14),
                ]
                .spacing(8)
                .width(Length::Fill),
            );
        }
    }

    // The permission checklist — the policy model's surface. A checked
    // row is a declared capability in the manifest; the bridge denies
    // any call outside the grant at run time. The cursor row renders
    // highlighted; Space toggles it.
    let mut permissions = column![].spacing(2);
    for (index, row) in editor.permissions().iter().enumerate() {
        let cursor = index == editor.permission_cursor();
        let capability = row.capability;
        permissions = permissions.push(
            container(
                checkbox(format!("{capability}"), row.checked)
                    .on_toggle(move |_| Message::AutomationPermissionToggled(capability)),
            )
            .style(move |_| container::Style {
                background: cursor
                    .then_some(Background::Color(Color::from_rgba(0.45, 0.62, 0.98, 0.15))),
                border: Border {
                    radius: 4.0.into(),
                    ..Border::default()
                },
                ..container::Style::default()
            })
            .padding(2),
        );
    }
    body = body.push(
        column![
            text("Permissions (Alt+↑/↓ move the cursor, Alt+Space toggles)")
                .size(14)
                .style(|_| text::Style { color: Some(INK) }),
            scrollable(permissions).height(Length::Shrink),
        ]
        .spacing(4),
    );

    // The script pane: a real text editor with Lua syntax
    // highlighting (the built-in highlighter, dark theme to match
    // the shell's fixed dark look).
    body = body.push(
        column![
            text("Script (Lua)")
                .size(14)
                .style(|_| text::Style { color: Some(INK) }),
            text_editor(&state.automation_script_content)
                .highlight("lua", iced::highlighter::Theme::Base16Mocha)
                .on_action(Message::AutomationScriptEdited)
                .height(Length::FillPortion(2))
                .padding(8)
                .style(|_theme, _status| text_editor::Style {
                    background: Background::Color(Color::from_rgb(0.05, 0.06, 0.09)),
                    border: Border::default(),
                    icon: Color::TRANSPARENT,
                    placeholder: MUTED,
                    value: INK,
                    selection: Color::from_rgba(0.45, 0.62, 0.98, 0.35),
                }),
        ]
        .spacing(4)
        .height(Length::Fill),
    );

    // The dry-run report — what WOULD run, never what did.
    if let Some(report) = editor.dry_run() {
        let report_body =
            match report {
                DryRunReport::Completed {
                    invocations,
                    result,
                } => {
                    let mut lines = column![].spacing(2);
                    for line in invocations {
                        lines = lines.push(
                            text(line.clone())
                                .size(12)
                                .style(|_| text::Style { color: Some(MUTED) }),
                        );
                    }
                    lines = lines.push(text(format!("result: {result}")).size(12).style(|_| {
                        text::Style {
                            color: Some(ACCENT),
                        }
                    }));
                    lines
                }
                DryRunReport::Failed { reason } => column![text(format!("failed: {reason}"))
                    .size(12)
                    .style(|_| text::Style { color: Some(ERROR) })],
            };
        body = body.push(
            column![
                text("Dry run (stubbed environment — nothing executed)")
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) }),
                scrollable(report_body).height(Length::Shrink),
            ]
            .spacing(4),
        );
    }

    // The notice line: the last save's outcome, typed.
    if let Some(outcome) = editor.last_save() {
        let (label, color) = match outcome {
            Ok(name) => (format!("saved {name}"), ACCENT),
            Err(error) => (error.to_string(), ERROR),
        };
        body = body.push(
            text(label)
                .size(12)
                .style(move |_| text::Style { color: Some(color) }),
        );
    }

    // The action row: New, Save, Dry-run. Every one is also
    // keyboard-reachable (Ctrl+S / Ctrl+D); the buttons are the
    // pointer path, not the only path.
    body = body.push(
        row![
            button(
                text("New")
                    .size(13)
                    .style(|_| text::Style { color: Some(MUTED) })
            )
            .on_press(Message::AutomationNewPressed)
            .padding(6),
            button(
                text("Save (Ctrl+S)")
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) })
            )
            .on_press_maybe(
                editor
                    .last_save()
                    .map(|outcome| outcome.is_err())
                    .unwrap_or(true)
                    .then_some(Message::AutomationSavePressed),
            )
            .padding(6),
            button(
                text("Dry run (Ctrl+D)")
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) })
            )
            .on_press(Message::AutomationDryRunPressed)
            .padding(6),
        ]
        .spacing(8),
    );

    body = body.push(
        text("Escape to close — drafts persist")
            .size(11)
            .style(|_| text::Style { color: Some(MUTED) }),
    );

    container(container(body).padding(16).style(|_| container::Style {
        background: Some(Background::Color(SURFACE_RAISED)),
        border: Border {
            radius: 10.0.into(),
            width: 1.0,
            color: ACCENT,
        },
        ..container::Style::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

fn settings_overlay(state: &ShellState) -> Element<'_, Message> {
    let mut body = column![].spacing(10).max_width(720);

    body = body.push(
        text("Settings")
            .size(24)
            .style(|_| text::Style { color: Some(INK) }),
    );

    // The index: every section, one press per deep-link target.
    let mut index = column![].spacing(2);
    for section in SettingsSection::ALL {
        let active = state.settings.active_section() == section;
        index = index.push(
            button(
                text(format!("{}. {}", section.index_number(), section.title()))
                    .size(13)
                    .style(move |_| text::Style {
                        color: Some(if active { ACCENT } else { MUTED }),
                    }),
            )
            .on_press(Message::SettingsSectionSelected(section))
            .padding(4),
        );
    }

    let mut detail = column![].spacing(8).width(Length::Fill);
    let section = state.settings.active_section();
    detail = detail.push(
        text(section.title())
            .size(18)
            .style(|_| text::Style { color: Some(INK) }),
    );
    // What the deep link resolves to — the same line the linking
    // surfaces' tooltips name, from one source.
    detail = detail.push(
        text(section.resolves_to())
            .size(13)
            .style(|_| text::Style { color: Some(MUTED) }),
    );
    // The env override, documented inline per the D9.1 acceptance.
    detail = detail.push(
        text(format!("Environment: {}", section.env_override()))
            .size(12)
            .style(|_| text::Style { color: Some(MUTED) }),
    );

    // The section body — honest loading state until a snapshot lands,
    // then the live values the backend read.
    match state.settings.snapshot() {
        None => {
            detail = detail.push(
                text("Reading settings…")
                    .size(13)
                    .style(|_| text::Style { color: Some(MUTED) }),
            )
        }
        Some(snapshot) => detail = detail.push(settings_section_body(state, section, snapshot)),
    }

    body = body.push(row![index, detail].spacing(24).width(Length::Fill));

    body = body.push(
        text("Escape to close")
            .size(11)
            .style(|_| text::Style { color: Some(MUTED) }),
    );

    container(container(body).padding(16).style(|_| container::Style {
        background: Some(Background::Color(SURFACE_RAISED)),
        border: Border {
            radius: 10.0.into(),
            width: 1.0,
            color: ACCENT,
        },
        ..container::Style::default()
    }))
    .width(Length::Fill)
    .height(Length::Fill)
    .center(Length::Fill)
    .style(|_| container::Style {
        background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
        ..container::Style::default()
    })
    .into()
}

/// One section's body from the live snapshot: the values, the action
/// that resolves the deep link, and — for Backup — the transfer state.
/// Every value rendered is from the backend read; nothing is invented.
fn settings_section_body<'a>(
    state: &'a ShellState,
    section: SettingsSection,
    snapshot: &'a crate::view::settings::SettingsSnapshot,
) -> Element<'a, Message> {
    let lines = match section {
        SettingsSection::TierUpgrade => {
            let tier_line = if snapshot.checkout_configured {
                "Checkout is configured — the tier panel's Upgrade action opens it."
            } else {
                "Checkout is not configured — the tier panel's Upgrade action reports that honestly."
            };
            vec![tier_line.to_string()]
        }
        SettingsSection::Catalog => match &snapshot.catalog_url {
            Some(url) => vec![format!("Catalog source: {url}")],
            None => vec![
                "No catalog URL is set — the catalog panel shows the honest empty state."
                    .to_string(),
            ],
        },
        SettingsSection::Presets => match &snapshot.theme {
            Some(theme) => vec![format!("Active theme: {theme} (persisted)")],
            None => vec!["Default look — no theme persisted yet.".to_string()],
        },
        SettingsSection::AnalyticsPrivacy => {
            // The live gate, not the boot snapshot: the toggle updates
            // `state.usage_recording` synchronously, so the section
            // text says what the gate holds right now.
            let recording = state.usage_recording;
            vec![format!(
                "Usage recording is {}. Session events {}.",
                if recording { "ON" } else { "OFF" },
                if recording {
                    "feed the palette's quick actions"
                } else {
                    "are not recorded at all"
                }
            )]
        }
        SettingsSection::Folders => {
            // The rows render interactively below (draft input,
            // per-folder controls); the text lines carry the notice
            // and the honest empty state. The typed folder-limit
            // denial (D6.1) is the one case that pairs its notice
            // with the upgrade affordance — one calm link, only when
            // the tier block is the reason the add failed.
            match (snapshot.folders.is_empty(), state.settings.folder_notice()) {
                (true, _) => vec![
                    "No folders indexed yet — add one below to give search its scope.".to_string(),
                ],
                (false, None) => Vec::new(),
                (false, Some(notice)) => vec![format!("Folder update rejected: {notice}")],
            }
        }
        SettingsSection::LabEndpoint => {
            vec![if snapshot.lab_endpoint_configured {
                "A lab endpoint is configured — the analytics pipelines register behind it."
                    .to_string()
            } else {
                "No lab endpoint is configured — lab capabilities report the honest unavailable state."
                    .to_string()
            }]
        }
        SettingsSection::Backup => {
            vec![match state.settings.transfer() {
                TransferState::Idle => "No export or import attempted this session.".to_string(),
                TransferState::Exported(path) => format!("Exported to {path}."),
                TransferState::ExportFailed(reason) => format!("Export failed: {reason}"),
                TransferState::Imported(summary) => format!("Import applied: {summary}."),
                TransferState::ImportRejected(reason) => {
                    format!("Import rejected — nothing applied: {reason}")
                }
                TransferState::ImportUnreadable(reason) => {
                    format!("Import file could not be read: {reason}")
                }
            }]
        }
        SettingsSection::AutomationAudit => {
            // The rows render below; the text lines carry the honest
            // empty state. Every row's values come from the backend's
            // read of the machine-local log — nothing invented here.
            if snapshot.audit.is_empty() {
                vec![
                    "No automation runs recorded yet — runs, failures, and denials land here."
                        .to_string(),
                ]
            } else {
                Vec::new()
            }
        }
        SettingsSection::PermissionGrants => {
            // The rows render below; the text lines carry the honest
            // empty state and the one-line explanation of what a grant
            // is (D6.3): a remembered approval per automation/plugin.
            if snapshot.grants.is_empty() {
                vec![
                    "No permissions remembered yet — the first run of an automation or plugin asks, and its approval lands here.".to_string(),
                ]
            } else {
                Vec::new()
            }
        }
        SettingsSection::Capabilities => {
            // The rows render below; the text lines carry the notice
            // and the honest zero-policy state — no policy authored
            // means the ordinary gates alone govern every capability,
            // exactly as before this editor existed.
            match (snapshot.policies.is_empty(), state.settings.policy_notice()) {
                (true, _) => vec![
                    "No capability policies set — every capability is governed by its scopes, tier, and any signed admin policy."
                        .to_string(),
                    "Effects: allow grants nothing new (ordinary gates still apply) · deny blocks everywhere · ask requires a session approval each run."
                        .to_string(),
                ],
                (false, None) => Vec::new(),
                (false, Some(notice)) => vec![format!("Policy update rejected: {notice}")],
            }
        }
        SettingsSection::Privacy => {
            // D6.4: the rows render below; the text lines carry the
            // clear outcome (a clear is never silent) and the honest
            // not-loaded state before the first read lands.
            match state.settings.privacy_clear() {
                crate::view::settings::PrivacyClearState::Idle if state.privacy_rows.is_empty() => {
                    vec!["Reading what SORYN stores…".to_string()]
                }
                crate::view::settings::PrivacyClearState::Idle => Vec::new(),
                crate::view::settings::PrivacyClearState::Cleared(summary) => {
                    vec![format!("Cleared: {summary}")]
                }
                crate::view::settings::PrivacyClearState::Failed(reason) => {
                    vec![format!("Clear failed — nothing deleted: {reason}")]
                }
            }
        }
        // D2.4: the indexer's own counters, rendered verbatim — the
        // state-dump contract (AC 1). Before the first read lands the
        // panel says so honestly rather than showing zeros.
        SettingsSection::IndexHealth => {
            let mut lines = match state.settings.health() {
                Some(health) => {
                    let last_update = health
                        .last_update_unix
                        .map(|at| format!("{at} (unix seconds)"))
                        .unwrap_or_else(|| "never (fresh index)".to_string());
                    let mut lines = vec![
                        format!("Documents indexed: {}", health.document_count),
                        format!("Pending embeddings: {}", health.pending_count),
                        format!("Last update: {last_update}"),
                    ];
                    if health.errors.is_empty() {
                        lines.push("No recent index errors.".to_string());
                    } else {
                        lines.push(format!("Recent errors ({}):", health.errors.len()));
                        for error in &health.errors {
                            lines.push(format!(
                                "  · [{}] {} — {}",
                                error.source, error.message, error.at_unix
                            ));
                        }
                    }
                    lines
                }
                None => vec!["Reading index health…".to_string()],
            };
            lines.push(match state.settings.reindex() {
                ReindexUiState::Idle => {
                    "Full reindex: not attempted this session.".to_string()
                }
                ReindexUiState::Running { processed, total } => format!(
                    "Full reindex running: {processed} of {total} documents built…"
                ),
                ReindexUiState::Completed { documents } => format!(
                    "Full reindex completed: {documents} documents in the rebuilt index."
                ),
                ReindexUiState::Cancelled { documents } => format!(
                    "Full reindex cancelled after {documents} documents — the live index was left untouched."
                ),
                ReindexUiState::Failed(reason) => {
                    format!("Full reindex failed: {reason}")
                }
            });
            lines
        }
    };

    let mut body = column![].spacing(6);
    for line in lines {
        body = body.push(
            text(line)
                .size(13)
                .style(|_| text::Style { color: Some(MUTED) }),
        );
    }

    // D2.3: the Folders section's interactive controls — the path
    // draft with its Add press, then one row per indexed folder with
    // the indexer-reported status and its Pause/Remove presses. Every
    // value rendered comes from the backend snapshot or the draft; a
    // paused row says so beside its status.
    if section == SettingsSection::Folders {
        // D6.1: the upgrade affordance rides the typed denial — when
        // the add failed because the tier's folder limit is full, the
        // section offers exactly one calm deep link to the tier
        // surface (upgrade or import a license). No toast, no badge,
        // no repeat: it exists only on this screen, only under this
        // notice, and it clears with the notice on a clean op.
        if state.settings.folder_limit_denied() {
            body = body.push(
                button(
                    text("Upgrade to Pro for unlimited folders")
                        .style(|_| text::Style { color: Some(INK) }),
                )
                .on_press(Message::SettingsDeepLink(SettingsSection::TierUpgrade))
                .padding(6),
            );
        }
        body = body.push(
            row![
                text_input("Directory to index…", state.settings.folder_draft())
                    .on_input(Message::FolderDraftChanged)
                    .on_submit(Message::FolderAddPressed)
                    .width(Length::Fill),
                button(text("Add folder").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::FolderAddPressed)
                    .padding(8),
            ]
            .spacing(8),
        );
        for folder in &snapshot.folders {
            let pause_label = if folder.paused { "Resume" } else { "Pause" };
            let paused_suffix = if folder.paused { " · paused" } else { "" };
            body = body.push(
                row![
                    text(format!(
                        "{} · {}{}",
                        folder.path, folder.status, paused_suffix
                    ))
                    .size(13)
                    .style(|_| text::Style { color: Some(MUTED) }),
                    button(text(pause_label).style(|_| text::Style { color: Some(INK) }))
                        .on_press(Message::FolderPausePressed(
                            folder.path.clone(),
                            !folder.paused,
                        ))
                        .padding(6),
                    button(text("Remove").style(|_| text::Style { color: Some(INK) }))
                        .on_press(Message::FolderRemovePressed(folder.path.clone()))
                        .padding(6),
                ]
                .spacing(8),
            );
        }
    }

    // 0.4 D6.2: the Capabilities section's editor — the name draft
    // with one effect button each, then one row per authored policy
    // with its effect switches and Remove. Every press is an upsert
    // through the backend's policy path, so the gate re-arms without
    // a restart; the fresh list is the success display.
    if section == SettingsSection::Capabilities {
        body = body.push(
            row![
                text_input(
                    "Capability name or trailing-* glob…",
                    state.settings.policy_draft()
                )
                .on_input(Message::PolicyDraftChanged)
                .width(Length::Fill),
                button(text("Allow").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::PolicyEffectPressed {
                        capability: state.settings.policy_draft().to_string(),
                        effect: soryn_core::PolicyEffect::Allow,
                    })
                    .padding(6),
                button(text("Deny").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::PolicyEffectPressed {
                        capability: state.settings.policy_draft().to_string(),
                        effect: soryn_core::PolicyEffect::Deny,
                    })
                    .padding(6),
                button(text("Ask").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::PolicyEffectPressed {
                        capability: state.settings.policy_draft().to_string(),
                        effect: soryn_core::PolicyEffect::Ask,
                    })
                    .padding(6),
            ]
            .spacing(8),
        );
        for policy in &snapshot.policies {
            let effect_label = |effect: soryn_core::PolicyEffect| {
                let marker = if policy.effect == effect.as_str() {
                    "•"
                } else {
                    " "
                };
                format!("{marker} {effect:?}")
            };
            body = body.push(
                row![
                    text(format!("{} · {}", policy.capability, policy.effect))
                        .size(13)
                        .style(|_| text::Style { color: Some(MUTED) }),
                    button(
                        text(effect_label(soryn_core::PolicyEffect::Allow))
                            .style(|_| text::Style { color: Some(INK) })
                    )
                    .on_press(Message::PolicyEffectPressed {
                        capability: policy.capability.clone(),
                        effect: soryn_core::PolicyEffect::Allow,
                    })
                    .padding(6),
                    button(
                        text(effect_label(soryn_core::PolicyEffect::Deny))
                            .style(|_| text::Style { color: Some(INK) })
                    )
                    .on_press(Message::PolicyEffectPressed {
                        capability: policy.capability.clone(),
                        effect: soryn_core::PolicyEffect::Deny,
                    })
                    .padding(6),
                    button(
                        text(effect_label(soryn_core::PolicyEffect::Ask))
                            .style(|_| text::Style { color: Some(INK) })
                    )
                    .on_press(Message::PolicyEffectPressed {
                        capability: policy.capability.clone(),
                        effect: soryn_core::PolicyEffect::Ask,
                    })
                    .padding(6),
                    button(text("Remove").style(|_| text::Style { color: Some(INK) }))
                        .on_press(Message::PolicyRemovePressed(policy.capability.clone()))
                        .padding(6),
                ]
                .spacing(8),
            );
        }
    }

    // D3.5: the AutomationAudit section's rows — one per recorded run,
    // oldest first, each naming the automation, trigger, status,
    // invoked capabilities, and duration. Rendered from the snapshot;
    // the section is read-only (the trail is the record, not a queue).
    if section == SettingsSection::AutomationAudit {
        for run in &snapshot.audit {
            let mut line = format!(
                "{} · {} · {} · {} ms",
                run.automation, run.trigger, run.status, run.duration_ms
            );
            for step in &run.steps {
                line.push_str(&format!("\n    {step}"));
            }
            body = body.push(
                text(line)
                    .size(13)
                    .style(|_| text::Style { color: Some(MUTED) }),
            );
        }
    }

    // D6.3: the Permissions section's rows — one per subject, the
    // reported status rendered as reported, with the action the state
    // allows: an open prompt approves, a grant revokes, a revocation
    // re-approves (restores the remembered set). The typed failure of
    // the last op renders once, above the rows, and clears on a
    // clean op — same discipline as the Folders section's notice.
    if section == SettingsSection::PermissionGrants {
        if let Some(notice) = state.settings.grant_notice() {
            body = body.push(
                text(notice.to_string())
                    .size(13)
                    .style(|_| text::Style { color: Some(ERROR) }),
            );
        }
        for grant in &snapshot.grants {
            let scopes = if grant.scopes.is_empty() {
                "no scopes".to_string()
            } else {
                grant.scopes.join(", ")
            };
            let mut line = row![
                text(grant.subject.clone())
                    .size(13)
                    .style(|_| text::Style { color: Some(INK) }),
                text(format!("{scopes} · {}", grant.status))
                    .size(12)
                    .style(|_| text::Style { color: Some(MUTED) }),
            ]
            .spacing(8);
            match grant.status.as_str() {
                "prompt-open" => {
                    line = line.push(
                        button(text("Approve").style(|_| text::Style { color: Some(INK) }))
                            .on_press(Message::PermissionPromptApprovePressed(
                                grant.subject.clone(),
                            ))
                            .padding(4),
                    );
                }
                "granted" => {
                    line = line.push(
                        button(text("Revoke").style(|_| text::Style { color: Some(INK) }))
                            .on_press(Message::PermissionGrantRevokePressed(grant.subject.clone()))
                            .padding(4),
                    );
                }
                _ => {
                    // Revoked: the re-approval restores the remembered
                    // set; a manifest that changed since simply
                    // re-prompts on the next run.
                    line = line.push(
                        button(text("Approve again").style(|_| text::Style { color: Some(INK) }))
                            .on_press(Message::PermissionPromptApprovePressed(
                                grant.subject.clone(),
                            ))
                            .padding(4),
                    );
                }
            }
            body = body.push(line);
        }
    }
    // D6.4: the privacy dashboard's rows — one per persistence
    // surface, each with its live usage, its on-disk location, and
    // its own clear press. Every value rendered comes from the
    // backend's read; the row never invents a number.
    if section == SettingsSection::Privacy {
        for row_state in &state.privacy_rows {
            let is_analytics = row_state.surface == "analytics";
            let press = if is_analytics {
                // Session-local state: the shell clears it directly.
                Some(Message::PrivacyClearPressed("analytics".to_string()))
            } else if row_state.surface.starts_with("models:") {
                // All model-directory rows share one deletion — the
                // config's directories are deleted together.
                Some(Message::PrivacyClearPressed("models".to_string()))
            } else {
                Some(Message::PrivacyClearPressed(row_state.surface.clone()))
            };
            let mut row_line = format!("{} · {}", row_state.label, row_state.usage);
            if !row_state.location.is_empty() {
                row_line.push_str(&format!("\n    {}", row_state.location));
            }
            let mut row_body = column![].spacing(4);
            row_body = row_body.push(
                text(row_line)
                    .size(13)
                    .style(|_| text::Style { color: Some(MUTED) }),
            );
            if let Some(press) = press {
                row_body = row_body.push(
                    button(text("Clear").style(|_| text::Style { color: Some(INK) }))
                        .on_press(press)
                        .padding(4),
                );
            }
            body = body.push(row_body);
        }
    }

    // The actions that resolve the section's deep link — the same
    // presses the linking surfaces offer, one bridge each.
    let mut actions = row![].spacing(8);
    match section {
        SettingsSection::TierUpgrade => {
            actions = actions.push(
                button(text("Open tier panel").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::TierPanelToggled)
                    .padding(8),
            );
        }
        SettingsSection::Catalog => {
            actions = actions.push(
                button(text("Open catalog panel").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::PluginPanelToggled)
                    .padding(8),
            );
        }
        SettingsSection::Presets => {
            for name in THEME_NAMES {
                actions = actions.push(
                    button(text(name).style(|_| text::Style { color: Some(INK) }))
                        .on_press(Message::ThemePressed(name.to_string()))
                        .padding(6),
                );
            }
        }
        SettingsSection::AnalyticsPrivacy => {
            let label = if state.usage_recording {
                "Stop recording usage"
            } else {
                "Resume recording usage"
            };
            actions = actions.push(
                button(text(label).style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::UsageRecordingToggled)
                    .padding(8),
            );
        }
        SettingsSection::LabEndpoint => {
            // Configuration only — the endpoint is read at assembly;
            // the docs line is the runbook, there is no live swap.
        }
        SettingsSection::Folders => {
            // The interactive controls (draft input, per-folder rows)
            // render above — no deep-link action button; the section
            // IS the surface.
        }
        SettingsSection::Capabilities => {
            // Same as Folders: the editor above IS the surface. The
            // export/import of the policies rides the Backup section's
            // signed transfer (a deep link away, one button below).
            actions = actions.push(
                button(
                    text("Export/import policies via Backup")
                        .style(|_| text::Style { color: Some(INK) }),
                )
                .on_press(Message::SettingsDeepLink(SettingsSection::Backup))
                .padding(8),
            );
        }
        SettingsSection::Backup => {
            actions = actions.push(
                button(text("Export settings…").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::SettingsExportRequested)
                    .padding(8),
            );
            actions = actions.push(
                button(text("Import settings…").style(|_| text::Style { color: Some(INK) }))
                    .on_press(Message::SettingsImportFilePicked(
                        // Same synchronous-picker rule as the license
                        // import: `None` is the user cancelling, and a
                        // picker failure degrades to the same cancel.
                        native_dialog::FileDialog::new()
                            .add_filter("SORYN settings backup", &["json"])
                            .show_open_single_file()
                            .unwrap_or(None),
                    ))
                    .padding(8),
            );
        }
        SettingsSection::AutomationAudit => {
            // Read-only — the trail is the record. The export action
            // lives in Backup, where the signed file is assembled.
        }
        SettingsSection::PermissionGrants => {
            // The interactive controls (per-grant rows) render above —
            // no deep-link action button; the section IS the surface.
        }
        SettingsSection::Privacy => {
            // The rows carry their own Clear presses — no section
            // level action; a refresh is the section re-entry.
        }
        SettingsSection::IndexHealth => {
            // The one-command reindex with progress. While a run is in
            // flight the button becomes Cancel — aborting the stream is
            // the engine's cancellation trigger, the same structural
            // rule the chat Stop uses.
            let running = matches!(state.settings.reindex(), ReindexUiState::Running { .. });
            if running {
                actions = actions.push(
                    button(text("Cancel reindex").style(|_| text::Style { color: Some(ERROR) }))
                        .on_press(Message::IndexReindexStop)
                        .padding(8),
                );
            } else {
                actions = actions.push(
                    button(text("Rebuild index").style(|_| text::Style { color: Some(INK) }))
                        .on_press(Message::IndexReindexStarted)
                        .padding(8),
                );
            }
        }
    }
    body = body.push(actions);

    surface(body)
}

fn surface(content: impl Into<Element<'static, Message>>) -> Element<'static, Message> {
    container(content)
        .padding(10)
        .style(|_| container::Style {
            background: Some(Background::Color(SURFACE_RAISED)),
            border: Border {
                radius: 8.0.into(),
                ..Border::default()
            },
            ..container::Style::default()
        })
        .into()
}

/// The theme is fixed dark; the scene layer carries the light.
pub fn theme() -> Theme {
    theme::Theme::Dark
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::settings::SettingsSnapshot;
    use std::sync::Arc;

    /// A minimal backend over an empty registry — the state-dump tests
    /// drive pure shell transitions, no capability invocation, no
    /// network, no settings file I/O.
    fn shell() -> ShellState {
        let registry = Arc::new(soryn_core::CapabilityRegistry::new());
        let backend = crate::backend::core_bridge::CoreBackend::new(
            registry,
            Arc::new(soryn_core::FallbackPlanner),
            Principal::new("test.shell"),
        );
        ShellState::new(Arc::new(backend), Principal::new("test.shell"))
    }

    /// One update step, discarding the returned task — the state-dump
    /// tests drive shell transitions, not side effects.
    fn step(state: &mut ShellState, message: Message) {
        let _ = update(state, message);
    }

    /// D9.1 acceptance: every deep-link target resolves — the view
    /// opens on the requested section for every section in the index.
    #[test]
    fn every_deep_link_target_resolves() {
        for section in SettingsSection::ALL {
            let mut state = shell();
            let task = update(&mut state, Message::SettingsDeepLink(section));
            // A deep link opens a snapshot refresh (the task is that
            // refresh); the view is open and on the requested section.
            let _ = task;
            assert!(
                state.settings.is_open(),
                "{section:?} did not open the view"
            );
            assert_eq!(
                state.settings.active_section(),
                section,
                "deep link landed on the wrong section"
            );
            // The other overlays stayed closed — one overlay at a time.
            assert!(!state.tier_panel_open);
            assert!(!state.plugin_panel_open);
        }
    }

    /// A settings snapshot carrying the tour's completion flag — the
    /// boot gate's only input for the D7.4 tests.
    fn first_run_snapshot(complete: bool) -> Message {
        Message::SettingsSnapshotLoaded(Ok(SettingsSnapshot {
            theme: None,
            checkout_configured: false,
            catalog_url: None,
            usage_recording: true,
            quick_action_pins: Vec::new(),
            lab_endpoint_configured: false,
            folders: Vec::new(),
            audit: Vec::new(),
            grants: Vec::new(),
            policies: Vec::new(),
            first_run_complete: complete,
        }))
    }

    /// D7.4 acceptance (boot gate): an incomplete tour opens on the
    /// session's first snapshot; a completed tour never opens — and a
    /// later snapshot refresh (every settings open re-reads the
    /// store) never re-opens a tour mid-session either way.
    #[test]
    fn first_run_opens_on_boot_when_incomplete_and_never_when_complete() {
        // Incomplete: the tour opens once, at the first step.
        let mut state = shell();
        step(&mut state, first_run_snapshot(false));
        assert!(
            state.first_run.is_some(),
            "an uncompleted tour opens on boot"
        );
        assert_eq!(
            state.first_run.as_ref().unwrap().step(),
            crate::view::first_run::FirstRunStep::PickFolder
        );
        // A later snapshot refresh (settings open) is inert.
        step(&mut state, first_run_snapshot(false));
        assert!(state.first_run.is_some(), "no mid-session re-open");

        // Completed: the tour never opens, on any load.
        let mut state = shell();
        step(&mut state, first_run_snapshot(true));
        assert!(state.first_run.is_none(), "re-run never forced");
        step(&mut state, first_run_snapshot(true));
        assert!(state.first_run.is_none());
    }

    /// D7.4 acceptance (walk + persistence): Enter walks the tour;
    /// finishing closes it and spawns the completion persist (the
    /// task the shell would run — the flag write itself is the
    /// backend test's subject).
    #[test]
    fn first_run_enter_walks_the_tour_and_finish_persists() {
        let mut state = shell();
        step(&mut state, first_run_snapshot(false));
        for _ in 0..3 {
            step(&mut state, Message::FirstRunNext);
            assert!(state.first_run.is_some(), "only the last Enter finishes");
        }
        // The last step: Enter finishes the tour and the shell spawns
        // the completion persist (the write itself is the backend
        // test's subject — first_run_completion_persists_across_restart).
        assert!(state
            .first_run
            .as_ref()
            .expect("tour open on the last step")
            .is_last());
        step(&mut state, Message::FirstRunNext);
        assert!(state.first_run.is_none(), "finished tour is dropped");
    }

    /// D7.4 acceptance (each step skippable): "Skip this step" walks
    /// from any position and skipping the last step finishes; Escape
    /// (CloseOverlay) skips the whole tour from anywhere, with the
    /// same persisted completion — never a trap, never a deferral.
    #[test]
    fn first_run_steps_are_skippable_and_escape_skips_all() {
        // Per-step skip: recorded and walked, finished on the last.
        let mut state = shell();
        step(&mut state, first_run_snapshot(false));
        for _ in 0..4 {
            step(&mut state, Message::FirstRunStepSkipped);
        }
        assert!(state.first_run.is_none(), "skipping everything finishes");

        // Escape on step 2 skips the whole tour in one press.
        let mut state = shell();
        step(&mut state, first_run_snapshot(false));
        step(&mut state, Message::FirstRunNext);
        step(&mut state, Message::CloseOverlay);
        assert!(state.first_run.is_none(), "Escaped tour is done");

        // Escape after the tour closed is the ordinary overlay exit —
        // it must not reopen or re-complete anything.
        step(&mut state, Message::CloseOverlay);
        assert!(state.first_run.is_none());
    }

    /// D7.4 acceptance (CTA pointers): each step's CTA completes the
    /// tour and lands on the surface it pointed at — folder settings,
    /// the automation editor, the privacy dashboard — one overlay at
    /// a time, the tour never returning.
    #[test]
    fn first_run_cta_routes_to_its_surface_and_completes() {
        use crate::view::first_run::{CtaTarget, FIRST_RUN_STEPS};

        for (first_step, target) in FIRST_RUN_STEPS
            .iter()
            .filter_map(|s| s.cta().map(|target| (*s, target)))
        {
            let mut state = shell();
            step(&mut state, first_run_snapshot(false));
            // Walk to the step under test.
            for _ in 0..first_step.index() {
                step(&mut state, Message::FirstRunNext);
            }
            step(&mut state, Message::FirstRunOpenTarget(target));
            assert!(state.first_run.is_none(), "CTA completes the tour");
            match target {
                CtaTarget::FolderSettings => {
                    assert!(state.settings.is_open());
                    assert_eq!(state.settings.active_section(), SettingsSection::Folders);
                }
                CtaTarget::AutomationEditor => {
                    assert!(state.automation_editor.is_some());
                }
                CtaTarget::PrivacyDashboard => {
                    assert!(state.settings.is_open());
                    assert_eq!(state.settings.active_section(), SettingsSection::Privacy);
                }
            }
        }
    }

    /// D7.4 acceptance (keyboard-first): the shared key map still
    /// routes Enter/Escape through the same messages the tour's
    /// buttons press — the routing, not the widget, owns the action.
    #[test]
    fn first_run_keyboard_routes_like_the_buttons() {
        use crate::view::first_run::FirstRunStep;

        let mut state = shell();
        step(&mut state, first_run_snapshot(false));
        // Enter routes to the tour while it is open (the palette
        // underneath stays closed — one overlay at a time).
        step(&mut state, Message::PaletteChoose);
        assert_eq!(
            state.first_run.as_ref().unwrap().step(),
            FirstRunStep::PlannerIntro,
            "Enter advanced the tour"
        );
        assert!(!state.palette.is_open(), "the palette stayed closed");
        // Escape skips the whole tour.
        step(&mut state, Message::CloseOverlay);
        assert!(state.first_run.is_none());
    }

    /// D7.4 acceptance (visual QA): render the real shell view for
    /// every first-run step offscreen — the tiny-skia backend raster
    /// into an in-memory pixmap, no window, no GPU, no X server — and
    /// write one PNG per step when `SORYN_FIRST_RUN_CAPTURE` points
    /// at a directory. Without the env var the render path still runs
    /// (one in-memory frame) so CI keeps exercising it; only the
    /// write is capture-run-only.
    #[test]
    fn first_run_renders_each_step_offscreen() {
        use crate::view::first_run::FIRST_RUN_STEPS;

        let capture_dir = std::env::var("SORYN_FIRST_RUN_CAPTURE").ok();

        for (index, step_def) in FIRST_RUN_STEPS.iter().enumerate() {
            let mut state = shell();
            step(&mut state, first_run_snapshot(false));
            for _ in 0..step_def.index() {
                step(&mut state, Message::FirstRunNext);
            }

            let png = first_run_capture_frame(&state);
            if let Some(dir) = &capture_dir {
                std::fs::create_dir_all(dir).expect("create capture dir");
                let path = format!("{dir}/tc-{}-step{}.png", index + 1, index + 1);
                std::fs::write(&path, &png).expect("write capture PNG");
            }
        }
    }

    /// One offscreen frame of the shell with the first-run overlay
    /// open: iced's tiny-skia backend drives the same `view` the
    /// window runs, so the evidence pixels are the real surface.
    fn first_run_capture_frame(state: &ShellState) -> Vec<u8> {
        use iced_runtime::user_interface::{Cache, UserInterface};

        // The tiny-skia font system ships iced's icon font only; load
        // a system sans so the tour's copy renders as text, not tofu.
        let font_path = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
        if let Ok(bytes) = std::fs::read(font_path) {
            iced_tiny_skia::graphics::text::font_system()
                .write()
                .expect("font system lock")
                .load_font(std::borrow::Cow::Owned(bytes));
        }

        let (width, height) = (1440u32, 900u32);
        let mut renderer = iced::Renderer::Secondary(iced_tiny_skia::Renderer::new(
            iced::Font::default(),
            iced::Pixels(13.0),
        ));
        let mut ui = UserInterface::build(
            crate::shell::view(state),
            iced::Size::new(width as f32, height as f32),
            Cache::default(),
            &mut renderer,
        );
        ui.draw(
            &mut renderer,
            &iced::Theme::Dark,
            &iced_tiny_skia::core::renderer::Style::default(),
            iced::mouse::Cursor::Unavailable,
        );

        let mut pixmap = tiny_skia::Pixmap::new(width, height).expect("pixmap");
        let mut clip_mask = tiny_skia::Mask::new(width, height).expect("clip mask");
        let viewport = iced_tiny_skia::graphics::Viewport::with_physical_size(
            iced::Size::new(width, height),
            1.0,
        );
        // The fallback enum's tiny-skia arm is the only renderer we
        // built — the draw that rasterizes lives on the inner type.
        // Full-frame damage: the rasterizer only redraws these rects.
        let damage = &[iced::Rectangle::with_size(iced::Size::new(
            width as f32,
            height as f32,
        ))];
        let overlay: &[&str] = &[];
        let mut pixels = pixmap.as_mut();
        match &mut renderer {
            iced::Renderer::Secondary(r) => r.draw(
                &mut pixels,
                &mut clip_mask,
                &viewport,
                damage,
                iced::Color::BLACK,
                overlay,
            ),
            iced::Renderer::Primary(_) => unreachable!("capture builds the tiny-skia backend only"),
        }

        // The background is opaque, so premultiplied == straight alpha.
        let frame = crate::capture::CapturedFrame {
            width,
            height,
            rgba: pixmap.data().to_vec(),
        };
        crate::capture::encode_png(&frame).expect("encode capture PNG")
    }

    /// D1.3: the anchor surfaces render offscreen — the same
    /// convention as the first-run capture: the tiny-skia backend
    /// drives the real `view`, and the PNGs are written only when
    /// `SORYN_NOTES_CAPTURE` points at a directory (the render still
    /// runs in CI; only the write is capture-run-only).
    #[test]
    fn notes_anchor_surfaces_render_offscreen() {
        let capture_dir = std::env::var("SORYN_NOTES_CAPTURE").ok();

        // tc-1: the repair surface — banner line plus the moved
        // note's row marker, over a selected note with its anchor.
        let mut moved = shell();
        step(&mut moved, Message::NotesOverlayToggled);
        step(&mut moved, Message::NotesLoaded(Ok(notes_fixture())));
        step(
            &mut moved,
            Message::NoteRepairsDrained(Ok(vec![crate::view::notes::AnchorRepairNotice {
                note_id: "n1".into(),
                note_title: "Invoice follow-up".into(),
                from_label: "~/scans/invoice.pdf".into(),
                to_label: "~/2026/invoice.pdf".into(),
                at_ms: 1_700_000_030_000,
            }])),
        );
        step(&mut moved, Message::NoteSelected("n1".into()));

        // tc-2: the re-anchor panel open mid-edit — kind cycled to
        // transcript so the offset field renders, the typed error
        // slot empty (a clean draft).
        let mut panel = shell();
        step(&mut panel, Message::NotesOverlayToggled);
        step(&mut panel, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut panel, Message::NoteSelected("n1".into()));
        step(&mut panel, Message::NoteAnchorPanelOpened);
        step(&mut panel, Message::NoteAnchorPanelKindCycled);
        step(&mut panel, Message::NoteAnchorPanelKindCycled);
        step(
            &mut panel,
            Message::NoteAnchorPanelValueChanged("~/media/interview.wav".into()),
        );
        step(
            &mut panel,
            Message::NoteAnchorPanelStartMsChanged("90_000".into()),
        );

        for (name, state) in [
            ("tc-1-repair-banner", &moved),
            ("tc-2-reanchor-panel", &panel),
        ] {
            let png = first_run_capture_frame(state);
            if let Some(dir) = &capture_dir {
                std::fs::create_dir_all(dir).expect("create capture dir");
                let path = format!("{dir}/{name}.png");
                std::fs::write(&path, &png).expect("write capture PNG");
            }
        }
    }

    /// D6.4: the analytics row is the shell's own in-memory state —
    /// its clear press drops every recorded usage event synchronously
    /// (no backend round-trip) and records the outcome.
    #[test]
    fn privacy_analytics_clear_drops_session_events() {
        let mut state = shell();
        state.usage.record("search.query", 1);
        state.usage.record("chat.respond", 2);
        assert_eq!(state.usage.len(), 2, "precondition: two events");

        step(
            &mut state,
            Message::PrivacyClearPressed("analytics".to_string()),
        );

        // State dump: the log itself is empty — not a display filter.
        assert_eq!(state.usage.len(), 0);
        assert!(state.usage.is_empty());
        assert!(matches!(
            state.settings.privacy_clear(),
            crate::view::settings::PrivacyClearState::Cleared(_)
        ));
    }

    /// D6.4: entering the Privacy section issues the rows refresh —
    /// the counts must be live reads, not what the last open saw.
    #[test]
    fn privacy_section_entry_requests_a_fresh_snapshot() {
        let mut state = shell();
        step(
            &mut state,
            Message::SettingsSectionSelected(SettingsSection::Privacy),
        );
        // The rows land through the normal message path; the shell
        // state accepts them and the section renders from them.
        step(
            &mut state,
            Message::PrivacyRowsLoaded(Ok(vec![crate::view::settings::PrivacyRowSnapshot {
                surface: "index".to_string(),
                label: "Indexed documents".to_string(),
                location: "/data (index.json)".to_string(),
                usage: "3 documents".to_string(),
            }])),
        );
        assert_eq!(state.privacy_rows.len(), 1);
        assert_eq!(state.privacy_rows[0].surface, "index");

        // A failed read keeps the last good rows (logged, not wiped).
        step(
            &mut state,
            Message::PrivacyRowsLoaded(Err(BackendError::Unavailable {
                reason: "backend gone".to_string(),
            })),
        );
        assert_eq!(
            state.privacy_rows.len(),
            1,
            "a failed read keeps the last rows"
        );
    }

    /// D6.4: the clear outcome records the summary and triggers the
    /// rows re-read — a clear that leaves a stale count is a lie.
    #[test]
    fn privacy_clear_outcome_records_and_refreshes() {
        let mut state = shell();
        step(
            &mut state,
            Message::PrivacyClearDone {
                surface: "index".to_string(),
                result: Ok("cleared 3 documents".to_string()),
            },
        );
        assert!(matches!(
            state.settings.privacy_clear(),
            crate::view::settings::PrivacyClearState::Cleared(summary)
                if summary.contains("index") && summary.contains("cleared 3 documents")
        ));

        step(
            &mut state,
            Message::PrivacyClearDone {
                surface: "audit".to_string(),
                result: Err(BackendError::Unavailable {
                    reason: "audit log could not be deleted: permission denied".to_string(),
                }),
            },
        );
        assert!(matches!(
            state.settings.privacy_clear(),
            crate::view::settings::PrivacyClearState::Failed(reason)
                if reason.contains("permission denied")
        ));
    }

    /// The snapshot landing populates the view and syncs the
    /// recording gate (the file/env-resolved value, not a guess).
    #[test]
    fn snapshot_load_populates_sections_and_recording_gate() {
        let mut state = shell();
        assert!(state.settings.snapshot().is_none());
        step(
            &mut state,
            Message::SettingsSnapshotLoaded(Ok(SettingsSnapshot {
                theme: Some("calm".to_string()),
                checkout_configured: true,
                catalog_url: Some("https://catalog.example.test/catalog.json".to_string()),
                usage_recording: false,
                quick_action_pins: Vec::new(),
                lab_endpoint_configured: false,
                folders: Vec::new(),
                audit: Vec::new(),
                grants: Vec::new(),
                policies: Vec::new(),
                first_run_complete: false,
            })),
        );
        let snapshot = state.settings.snapshot().expect("snapshot loaded");
        assert_eq!(snapshot.theme.as_deref(), Some("calm"));
        assert!(snapshot.checkout_configured);
        // The gate synced with the snapshot — recording is off.
        assert!(!state.usage_recording);
    }

    /// D2.3: a folder operation's outcome updates the settings state —
    /// success patches the snapshot's folder list, clears the notice
    /// and the add draft; failure records the typed reason as the
    /// notice and leaves the draft for the user to fix.
    #[test]
    fn folder_op_outcomes_update_the_settings_state() {
        let mut state = shell();
        // The boot snapshot is present (it always is once settings
        // open); the op results patch it.
        step(
            &mut state,
            Message::SettingsSnapshotLoaded(Ok(SettingsSnapshot {
                theme: None,
                checkout_configured: false,
                catalog_url: None,
                usage_recording: true,
                quick_action_pins: Vec::new(),
                lab_endpoint_configured: false,
                folders: Vec::new(),
                audit: Vec::new(),
                grants: Vec::new(),
                policies: Vec::new(),
                first_run_complete: false,
            })),
        );
        state
            .settings
            .set_folder_draft("/home/user/scans".to_string());
        state
            .settings
            .set_folder_notice(Some("stale failure".to_string()));

        let folders = vec![crate::view::settings::FolderSnapshot {
            path: "/home/user/scans".to_string(),
            paused: false,
            status: "indexed".to_string(),
        }];
        step(&mut state, Message::FolderOpDone(Ok(folders.clone())));
        let snapshot = state.settings.snapshot().expect("snapshot present");
        assert_eq!(snapshot.folders, folders);
        assert!(state.settings.folder_notice().is_none());
        assert_eq!(state.settings.folder_draft(), "");
        // A failure keeps the draft and surfaces the reason.
        state
            .settings
            .set_folder_draft("/home/user/notes".to_string());
        step(
            &mut state,
            Message::FolderOpDone(Err(BackendError::CapabilityFailed {
                capability: soryn_ai::FOLDERS_CAPABILITY.to_string(),
                message: "indexed folder '/nope' is not in the indexed-folder list".to_string(),
            })),
        );
        assert_eq!(state.settings.folder_draft(), "/home/user/notes");
        assert!(state
            .settings
            .folder_notice()
            .expect("failure notice")
            .contains("not in the indexed-folder list"));
    }

    /// D6.1 AC 1, the affordance half: the typed folder-limit denial
    /// sets the Folders section's upgrade-affordance flag (the button
    /// the section renders under this notice), and a clean op clears
    /// it with the notice — the affordance never outlives its reason.
    #[test]
    fn folder_limit_denial_sets_and_clears_the_upgrade_affordance() {
        let mut state = shell();
        assert!(
            !state.settings.folder_limit_denied(),
            "no notice, no affordance"
        );

        // The typed denial lands (the same shape the backend maps the
        // settings error into) — the affordance flag flips on.
        state.settings.set_folder_notice(Some(
            "capability 'folders.manage' failed: indexed-folder limit reached: the \
             free tier grants 1 indexed folder(s); remove one or upgrade to add more"
                .to_string(),
        ));
        assert!(state.settings.folder_limit_denied());

        // Any other failure keeps the notice but not the affordance —
        // the link is tied to the tier block, not to failure generally.
        state.settings.set_folder_notice(Some(
            "capability 'folders.manage' failed: indexed folder '/nope' is not in \
             the indexed-folder list"
                .to_string(),
        ));
        assert!(
            !state.settings.folder_limit_denied(),
            "non-tier failures get no upsell"
        );

        // A clean op clears both (the refreshed list is the display).
        state.settings.set_folder_notice(None);
        assert!(!state.settings.folder_limit_denied());
    }

    /// D2.3: the Folders section is reachable in the settings index —
    /// selection is a pure view-state move.
    #[test]
    fn folders_section_is_selectable() {
        let mut state = shell();
        step(
            &mut state,
            Message::SettingsSectionSelected(SettingsSection::Folders),
        );
        assert_eq!(state.settings.active_section(), SettingsSection::Folders);
    }

    /// D3.5: the audit section is reachable in the settings index, and
    /// the snapshot's audit rows land in the view — the state dump
    /// afterwards carries exactly the backend-read records, nothing
    /// invented by the shell.
    #[test]
    fn audit_section_is_selectable_and_rows_land_with_the_snapshot() {
        let mut state = shell();
        step(
            &mut state,
            Message::SettingsDeepLink(SettingsSection::AutomationAudit),
        );
        assert!(state.settings.is_open());
        assert_eq!(
            state.settings.active_section(),
            SettingsSection::AutomationAudit
        );

        let rows = vec![crate::view::settings::AuditRowSnapshot {
            automation: "tidy-downloads".to_string(),
            trigger: "file-event".to_string(),
            status: "ok".to_string(),
            steps: vec!["files/watch · ok".to_string()],
            duration_ms: 12,
            recorded_at_unix: 1_700_000_000,
        }];
        step(
            &mut state,
            Message::SettingsSnapshotLoaded(Ok(SettingsSnapshot {
                theme: None,
                checkout_configured: false,
                catalog_url: None,
                usage_recording: true,
                quick_action_pins: Vec::new(),
                lab_endpoint_configured: false,
                folders: Vec::new(),
                audit: rows.clone(),
                grants: Vec::new(),
                policies: Vec::new(),
                first_run_complete: false,
            })),
        );
        let snapshot = state.settings.snapshot().expect("snapshot loaded");
        assert_eq!(
            snapshot.audit, rows,
            "the rendered rows are the recorded ones"
        );
    }

    /// The analytics-privacy stop: pressing it flips the gate
    /// immediately and persists (the persist task is spawned); a
    /// failed save reverts the flip.
    #[test]
    fn usage_recording_stop_flips_then_reverts_on_failure() {
        let mut state = shell();
        assert!(state.usage_recording);
        step(&mut state, Message::UsageRecordingToggled);
        assert!(!state.usage_recording, "the stop is optimistic-persisted");
        // The failed save reverts — the gate shows what the store
        // holds, not what a failed write claimed.
        step(
            &mut state,
            Message::UsageRecordingSet(Err(BackendError::Unavailable {
                reason: "disk full".to_string(),
            })),
        );
        assert!(state.usage_recording, "a failed save must revert the flip");
    }

    /// With recording stopped, completed invocations record nothing —
    /// the session usage log stays empty (the quick actions' honest
    /// empty state).
    #[test]
    fn stopped_recording_records_no_usage_events() {
        let mut state = shell();
        state.usage_recording = false;
        step(
            &mut state,
            Message::SearchDone(Ok(SearchResponse {
                query: "q".to_string(),
                hits: Vec::new(),
                date_unknown_skipped: 0,
                grouping: None,
            })),
        );
        assert!(state.usage.is_empty(), "no events while recording is off");
        // And on: the same result records.
        state.usage_recording = true;
        step(
            &mut state,
            Message::SearchDone(Ok(SearchResponse {
                query: "q".to_string(),
                hits: Vec::new(),
                date_unknown_skipped: 0,
                grouping: None,
            })),
        );
        assert_eq!(state.usage.len(), 1);
    }

    // D5.4 fixtures ------------------------------------------------------

    fn history_fixture() -> Vec<soryn_core::SearchHistoryEntry> {
        vec![
            soryn_core::SearchHistoryEntry {
                query: "invoice total".to_string(),
                timestamp_ms: 1_000,
            },
            soryn_core::SearchHistoryEntry {
                query: "ocr notes".to_string(),
                timestamp_ms: 2_000,
            },
        ]
    }

    /// D5.4 acceptance: the boot-loaded history populates the
    /// affordance AND seeds the in-memory usage log — the stage-2
    /// analytics persistence gap, closed. A fresh session's lab
    /// requests carry prior sessions' query events.
    #[test]
    fn search_history_load_seeds_the_usage_log_and_the_row() {
        let mut state = shell();
        step(&mut state, Message::SearchHistoryLoaded(history_fixture()));
        // The affordance: newest first.
        let buttons = state.search.recent_query_buttons();
        assert_eq!(
            buttons,
            vec!["ocr notes".to_string(), "invoice total".to_string()]
        );
        // The log: one search.query event per persisted entry, with the
        // recorded timestamps verbatim.
        assert_eq!(state.usage.len(), 2);
        let input = state.usage.request_input(10_000, 0);
        let events = input["events"].as_array().expect("events array");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["kind"], "search.query");
        assert_eq!(events[0]["timestamp_ms"], 1_000);
        assert_eq!(events[1]["timestamp_ms"], 2_000);
    }

    /// D5.4 acceptance: clear-history is honored by analytics — after
    /// the clear lands, the usage log is empty and a lab request built
    /// from it carries no search.query events; the affordance row is
    /// empty too.
    #[test]
    fn clearing_history_empties_the_log_and_is_honored_by_analytics() {
        let mut state = shell();
        step(&mut state, Message::SearchHistoryLoaded(history_fixture()));
        step(&mut state, Message::SearchHistoryCleared(Ok(Vec::new())));
        assert!(state.search.recent_query_buttons().is_empty());
        assert!(state.usage.is_empty());
        let input = state.usage.request_input(10_000, 0);
        let events = input["events"].as_array().expect("events array");
        assert!(
            !events.iter().any(|e| e["kind"] == "search.query"),
            "cleared history must not reach the lab pipeline"
        );
    }

    /// D5.4: pressing a recent entry refills the query and stages the
    /// submit — the saved-search flow's shape, no second search path.
    #[test]
    fn pressing_a_recent_entry_refills_and_stages_the_submit() {
        let mut state = shell();
        step(&mut state, Message::SearchHistoryLoaded(history_fixture()));
        step(
            &mut state,
            Message::RecentSearchPressed("invoice total".to_string()),
        );
        assert_eq!(state.search.query(), "invoice total");
        assert!(matches!(state.search.status(), SearchStatus::Loading));
    }

    /// A rejected import renders the typed reason and nothing else
    /// changed — the transfer state is the record, no partial apply.
    #[test]
    fn import_rejection_renders_typed_and_applies_nothing() {
        let mut state = shell();
        step(
            &mut state,
            Message::SettingsImportDone(Err(BackendError::CapabilityFailed {
                capability: "settings.import".to_string(),
                message: "settings export failed signature verification — the file was modified or corrupted"
                    .to_string(),
            })),
        );
        match state.settings.transfer() {
            TransferState::ImportRejected(reason) => {
                assert!(reason.contains("signature verification"));
            }
            other => panic!("expected ImportRejected, got {other:?}"),
        }
    }
    // D1.2 fixtures ------------------------------------------------------

    use crate::backend::PlanPreviewStep;
    use soryn_core::{ExecutionRecord, Plan, PlanStep, RunStatus, StepOutcome};

    /// A two-step preview snapshot: the second capability behind an
    /// ungranted scope, so the permission-requirements row is exercised.
    fn preview_snapshot() -> PlanPreviewSnapshot {
        PlanPreviewSnapshot {
            steps: vec![
                PlanPreviewStep {
                    capability: "a.first".to_string(),
                    description: "the first step".to_string(),
                    input: serde_json::json!({"which": "a"}),
                    permission: PermissionState::Allowed,
                },
                PlanPreviewStep {
                    capability: "b.second".to_string(),
                    description: "the second step".to_string(),
                    input: serde_json::json!({"which": "b"}),
                    permission: PermissionState::NeedsApproval {
                        scope: "fs.read".to_string(),
                    },
                },
            ],
        }
    }

    /// A completed two-step report matching the fixture's capabilities,
    /// for the strip side of the approval flow.
    fn report_fixture() -> ExecutionReport {
        ExecutionReport {
            plan: Plan {
                steps: vec![
                    PlanStep {
                        capability: "a.first".to_string(),
                        input: serde_json::json!({"which": "a"}),
                    },
                    PlanStep {
                        capability: "b.second".to_string(),
                        input: serde_json::json!({"which": "b"}),
                    },
                ],
            },
            status: RunStatus::Completed,
            trace: vec![
                ExecutionRecord {
                    step: 0,
                    capability: "a.first".to_string(),
                    outcome: StepOutcome::Executed {
                        output: serde_json::json!({"ok": true}),
                    },
                    duration_ms: 2,
                },
                ExecutionRecord {
                    step: 1,
                    capability: "b.second".to_string(),
                    outcome: StepOutcome::Executed {
                        output: serde_json::json!({"ok": true}),
                    },
                    duration_ms: 3,
                },
            ],
        }
    }

    /// D1.2 acceptance: the preview renders for a planned intent, and a
    /// rejection disposes cleanly — the state dump afterwards is exactly
    /// what it was before the preview existed: no pending plan, no
    /// strip, nothing executed.
    #[test]
    fn plan_preview_renders_and_rejection_disposes_cleanly() {
        let mut state = shell();
        step(&mut state, Message::IntentPreviewed(Ok(preview_snapshot())));
        let preview = state.plan_preview.as_ref().expect("preview opened");
        assert_eq!(preview.steps().len(), 2);
        assert_eq!(
            preview.steps()[1].permission,
            PermissionState::NeedsApproval {
                scope: "fs.read".to_string()
            }
        );
        // Escape (CloseOverlay) is a rejection: dispose, run nothing.
        step(&mut state, Message::CloseOverlay);
        assert!(state.plan_preview.is_none(), "rejection disposes the plan");
        assert!(state.strip.is_none(), "a rejection runs no strip");
    }

    /// D1.2 acceptance: approval closes the preview and the report lands
    /// in the existing strip path — approve runs the plan.
    #[test]
    fn approved_plan_closes_the_preview_and_lands_in_the_strip() {
        let mut state = shell();
        step(&mut state, Message::IntentPreviewed(Ok(preview_snapshot())));
        // Approval spawns the execution task; the state dump records the
        // transition, the task is discarded (no capability runs here —
        // the executor's contract is tested in core).
        let task = update(&mut state, Message::PlanApproved);
        let _ = task;
        assert!(state.plan_preview.is_none(), "approval closes the preview");
        step(&mut state, Message::IntentDone(Ok(report_fixture())));
        let strip = state.strip.as_ref().expect("strip rendered");
        assert_eq!(strip.status, StripStatus::Completed);
        assert_eq!(strip.steps.len(), 2);
        // Executed capabilities are usage like any other invocation.
        assert_eq!(state.usage.len(), 2);
    }

    /// D1.2 acceptance: reordering keys move the pending plan's steps
    /// within bounds — honored order changes, out-of-bounds are inert.
    #[test]
    fn reorder_keys_move_steps_within_bounds() {
        let mut state = shell();
        step(&mut state, Message::IntentPreviewed(Ok(preview_snapshot())));
        step(&mut state, Message::PlanStepMove(1));
        let order: Vec<_> = state
            .plan_preview
            .as_ref()
            .unwrap()
            .steps()
            .iter()
            .map(|s| s.capability.as_str())
            .collect();
        assert_eq!(order, vec!["b.second", "a.first"]);
        // The cursor followed the moved step to row 1. Moving up swaps
        // it back (the cursor follows again, landing on row 0); a
        // further move up is out of bounds — inert, never a panic.
        step(&mut state, Message::PlanStepMove(-1));
        step(&mut state, Message::PlanStepMove(-1));
        let order: Vec<_> = state
            .plan_preview
            .as_ref()
            .unwrap()
            .steps()
            .iter()
            .map(|s| s.capability.as_str())
            .collect();
        assert_eq!(order, vec!["a.first", "b.second"]);
        assert_eq!(state.plan_preview.as_ref().unwrap().selected_index(), 0);
    }

    /// A failed preview never opens the overlay — the typed planning
    /// error lands in the strip, nothing guessed.
    #[test]
    fn failed_preview_opens_nothing_and_reports_typed() {
        let mut state = shell();
        step(
            &mut state,
            Message::IntentPreviewed(Err(BackendError::UnknownIntent)),
        );
        assert!(state.plan_preview.is_none());
        let strip = state.strip.as_ref().expect("typed failure rendered");
        assert!(matches!(strip.status, StripStatus::Interrupted(_)));
    }

    /// D3.2: opening the editor loads the script buffer from the
    /// draft; closing via Escape (CloseOverlay) closes the editor and
    /// keeps the drafts — a re-open shows the work in progress.
    #[test]
    fn editor_open_close_keeps_drafts_and_syncs_the_buffer() {
        let mut state = shell();
        step(&mut state, Message::AutomationEditorOpened);
        let editor = state.automation_editor.as_ref().expect("editor opened");
        assert!(editor.is_open());
        // The buffer is read through the same projection the update
        // loop uses: iced renders an empty document as one empty line.
        assert_eq!(
            script_from_buffer(&state.automation_script_content),
            editor.script(),
            "the buffer starts as the draft's projection"
        );

        // Type into the script pane: the buffer performs the edit and
        // the draft syncs from it.
        for character in "return 1".chars() {
            step(
                &mut state,
                Message::AutomationScriptEdited(text_editor::Action::Edit(
                    text_editor::Edit::Insert(character),
                )),
            );
        }
        let editor = state.automation_editor.as_ref().expect("still open");
        assert_eq!(editor.script(), "return 1");
        assert_eq!(
            script_from_buffer(&state.automation_script_content),
            "return 1"
        );

        // Escape closes; drafts persist.
        step(&mut state, Message::CloseOverlay);
        assert!(
            !state
                .automation_editor
                .as_ref()
                .expect("kept for re-open")
                .is_open(),
            "Escape closed the overlay"
        );

        // Re-open: the draft (and the buffer) show the work in
        // progress.
        step(&mut state, Message::AutomationEditorOpened);
        let editor = state.automation_editor.as_ref().expect("re-opened");
        assert!(editor.is_open());
        assert_eq!(editor.script(), "return 1", "drafts persist");
        assert_eq!(
            script_from_buffer(&state.automation_script_content),
            "return 1"
        );
    }

    /// D3.2: the editor's keyboard path — Alt+arrows walk the
    /// permission checklist (the PlanStepMove arm routes to the
    /// editor when it is open), Alt+Space toggles the row under the
    /// cursor, Alt+Left/Right cycle the trigger picker.
    #[test]
    fn editor_keyboard_routing_moves_cursor_and_cycles_trigger() {
        let mut state = shell();
        step(&mut state, Message::AutomationEditorOpened);

        // Alt+Up from row 0 wraps to the last checklist row.
        step(&mut state, Message::PlanStepMove(-1));
        let editor = state.automation_editor.as_ref().expect("open");
        assert_eq!(
            editor.permission_cursor(),
            soryn_automation::Capability::ALL.len() - 1,
            "Alt+Up from the top wraps to the last row"
        );

        // Alt+Space toggles the row under the cursor.
        step(&mut state, Message::AutomationPermissionToggledAtCursor);
        let editor = state.automation_editor.as_ref().expect("open");
        let last = editor.permissions().last().expect("non-empty checklist");
        assert!(last.checked, "Alt+Space checked the row under the cursor");

        // Alt+Right cycles the trigger picker forward.
        step(&mut state, Message::AutomationTriggerCycled);
        let editor = state.automation_editor.as_ref().expect("open");
        assert_eq!(
            editor.trigger().kind,
            crate::view::automation_editor::TriggerKind::Schedule,
            "Alt+Right cycled manual -> schedule"
        );

        // Alt+Left cycles it back.
        step(&mut state, Message::AutomationTriggerCycledBack);
        let editor = state.automation_editor.as_ref().expect("open");
        assert_eq!(
            editor.trigger().kind,
            crate::view::automation_editor::TriggerKind::Manual,
            "Alt+Left cycled schedule -> manual"
        );
    }

    /// D3.2: the editor itself is keyboard-openable — Ctrl+Shift+A
    /// opens it from the main shell, no pointer required.
    #[test]
    fn ctrl_shift_a_opens_the_editor() {
        use keyboard::key;
        let with_ctrl_shift = keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT;
        let ctrl_only = keyboard::Modifiers::CTRL;

        assert!(
            matches!(
                map_key_to_message(keyboard::Key::Character("a".into()), with_ctrl_shift),
                Some(Message::AutomationEditorOpened)
            ),
            "Ctrl+Shift+A opens the editor"
        );
        // Shift reports the character uppercase — same binding.
        assert!(
            matches!(
                map_key_to_message(keyboard::Key::Character("A".into()), with_ctrl_shift),
                Some(Message::AutomationEditorOpened)
            ),
            "Ctrl+Shift+A opens the editor (uppercase spelling)"
        );
        // Without shift it is a plain Ctrl+A — no binding, so a text
        // field's select-all is never shadowed by the editor open.
        assert!(
            map_key_to_message(keyboard::Key::Character("a".into()), ctrl_only).is_none(),
            "plain Ctrl+A stays unbound"
        );
        // The named-key path still routes: Escape closes overlays.
        assert!(matches!(
            map_key_to_message(
                keyboard::Key::Named(key::Named::Escape),
                keyboard::Modifiers::empty()
            ),
            Some(Message::CloseOverlay)
        ));
    }

    // ---- D4.4: the quick-action row is data -------------------------

    /// The boot snapshot restores the pin row — pins are settings, so
    /// the restart test is: toggle persists to the store's value shape,
    /// and a fresh state's snapshot load brings the pins back.
    #[test]
    fn pin_row_restores_from_the_boot_snapshot() {
        let mut state = shell();
        assert!(state.quick_actions.pins().is_empty());
        step(
            &mut state,
            Message::SettingsSnapshotLoaded(Ok(SettingsSnapshot {
                theme: None,
                checkout_configured: false,
                catalog_url: None,
                usage_recording: true,
                quick_action_pins: vec!["search.query".to_string(), "chat.respond".to_string()],
                lab_endpoint_configured: false,
                folders: Vec::new(),
                audit: Vec::new(),
                grants: Vec::new(),
                policies: Vec::new(),
                first_run_complete: false,
            })),
        );
        assert_eq!(
            state.quick_actions.pins(),
            ["search.query", "chat.respond"],
            "pins survive restart via the boot snapshot"
        );
        // The row renders them, in pin order. Pins are user data —
        // they render with or without session usage, so isolate them
        // by asking for the no-usage composition.
        let keys: Vec<String> = state
            .quick_actions
            .actions(false)
            .into_iter()
            .map(|action| action.key)
            .collect();
        assert_eq!(keys, ["pinned:search.query", "pinned:chat.respond"]);
    }

    /// A pin toggle updates the model optimistically; a failed save
    /// reverts the model to the pre-toggle row.
    #[test]
    fn pin_toggle_persists_optimistically_and_reverts_on_failure() {
        let mut state = shell();
        let task = update(
            &mut state,
            Message::QuickActionPinToggled("search.query".into()),
        );
        let _ = task;
        assert!(state.quick_actions.is_pinned("search.query"));

        // The save failed: the model shows what the store holds — the
        // pre-toggle (empty) row.
        step(
            &mut state,
            Message::QuickActionPinPersisted {
                previous: Vec::new(),
                result: Err(BackendError::Unavailable {
                    reason: "disk full".to_string(),
                }),
            },
        );
        assert!(
            !state.quick_actions.is_pinned("search.query"),
            "a failed save reverts the optimistic toggle"
        );

        // Toggling is symmetric: pin, then toggle again to unpin.
        let task = update(
            &mut state,
            Message::QuickActionPinToggled("search.query".into()),
        );
        let _ = task;
        assert!(state.quick_actions.is_pinned("search.query"));
        let task = update(
            &mut state,
            Message::QuickActionPinToggled("search.query".into()),
        );
        let _ = task;
        assert!(
            !state.quick_actions.is_pinned("search.query"),
            "a second toggle unpins"
        );
    }

    /// The lab derivation degrades typed: a run that returns no rows
    /// answers with a typed denial that names the missing derivation —
    /// never a silent nothing, never fabricated numbers.
    #[test]
    fn lab_derivation_degrades_typed_without_rows() {
        let mut state = shell();
        // One capability ran this session, so the row is live.
        state.usage.record("search.query", now_ms());
        // The lab pipeline answered — with an empty kinds array.
        step(
            &mut state,
            Message::QuickActionDone {
                kind: DerivedKind::Slowest,
                result: Ok(serde_json::json!({ "kinds": [] })),
            },
        );
        match state.palette.outcome() {
            Some(PaletteOutcome::Denied { detail, .. }) => {
                assert!(
                    detail.contains("no slowest-capability data"),
                    "the denial names the missing derivation, got: {detail}"
                );
            }
            other => panic!("expected a typed denial, got {other:?}"),
        }
        // And nothing was invented: the denial is the whole answer.
    }

    /// A lab run with real rows produces the derived summaries —
    /// computed from the lab rows, rendered through the D6.2 lines,
    /// with the derived entries on the row the whole time.
    #[test]
    fn lab_rows_feed_the_model_and_the_derived_entries_render() {
        let mut state = shell();
        state.usage.record("search.query", now_ms());
        step(
            &mut state,
            Message::QuickActionDone {
                kind: DerivedKind::Slowest,
                result: Ok(serde_json::json!({
                    "kinds": [
                        { "kind": "chat.respond", "count": 12, "last_ms": 900,
                          "gap_median_ms": 42000.0, "gap_p90_ms": 61000.0 },
                        { "kind": "search.query", "count": 30, "last_ms": 1500,
                          "gap_median_ms": 5000.0, "gap_p90_ms": 9000.0 }
                    ]
                })),
            },
        );
        // The outcome is the D6.2 line, computed from the lab rows.
        match state.palette.outcome() {
            Some(PaletteOutcome::Invoked { summary, .. }) => {
                assert!(summary.starts_with("slowest capability: chat.respond"));
            }
            other => panic!("expected an invoked summary, got {other:?}"),
        }
        // The row now carries the derived entries.
        let keys: Vec<String> = state
            .quick_actions
            .actions(true)
            .into_iter()
            .map(|action| action.key)
            .collect();
        assert_eq!(keys, ["derived:slowest", "derived:recent"]);
    }

    /// A pinned quick action invokes through the same dispatch as its
    /// palette entry: a pinned search capability opens the search pane
    /// flow, and the palette closes like any choose.
    #[test]
    fn pinned_invoke_routes_through_the_palette_dispatch() {
        let mut state = shell();
        state.quick_actions = QuickActionsModel::new(vec!["search.query".to_string()]);
        state.palette.open();
        let task = update(
            &mut state,
            Message::QuickActionInvoke("search.query".into()),
        );
        assert!(
            !state.palette.is_open(),
            "a pinned invoke closes the palette like any choose"
        );
        let _ = task;
        assert_eq!(state.search.query(), "search.query");
    }

    /// D4.2: the OCR surface is keyboard-openable — Ctrl+Shift+O from
    /// the main shell, no pointer required (the AC 3 keyboard-only
    /// chain starts here; the rest of the flow's keys are the region
    /// field's Enter, the text panel, and the action buttons).
    #[test]
    fn ctrl_shift_o_opens_the_ocr_surface() {
        let with_ctrl_shift = keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT;
        let ctrl_only = keyboard::Modifiers::CTRL;

        assert!(
            matches!(
                map_key_to_message(keyboard::Key::Character("o".into()), with_ctrl_shift),
                Some(Message::OcrOverlayToggled)
            ),
            "Ctrl+Shift+O opens the OCR surface"
        );
        // Shift reports the character uppercase — same binding.
        assert!(
            matches!(
                map_key_to_message(keyboard::Key::Character("O".into()), with_ctrl_shift),
                Some(Message::OcrOverlayToggled)
            ),
            "Ctrl+Shift+O opens the OCR surface (uppercase spelling)"
        );
        // Without shift it is a plain Ctrl+O — no binding, so nothing
        // a text field does is shadowed.
        assert!(
            map_key_to_message(keyboard::Key::Character("o".into()), ctrl_only).is_none(),
            "plain Ctrl+O stays unbound"
        );
    }

    /// D4.2 AC 3 (keyboard-only flow, state level): open with the
    /// binding, type a malformed region, press Enter — the capture
    /// fails typed and the error is what the overlay renders. The
    /// pane's own buttons are the remaining presses.
    #[test]
    fn the_ocr_flow_is_keyboard_driven_and_fails_typed() {
        let mut state = shell();
        // Ctrl+Shift+O (the binding the map produced) opens the
        // overlay; the drafts start empty.
        step(&mut state, Message::OcrOverlayToggled);
        assert!(state.ocr_open, "the overlay is open");
        assert!(state.ocr.captured().is_none());
        assert!(state.ocr.text().is_empty());

        // A malformed region entry, then Enter: typed failure, no
        // capture task spawned.
        step(&mut state, Message::OcrRegionChanged("10,20".to_string()));
        step(&mut state, Message::OcrCapturePressed);
        assert!(
            state.ocr.capture_error().is_some(),
            "the malformed region reports typed"
        );
        assert!(state.ocr.captured().is_none(), "nothing captured");

        // Read with nothing captured: a no-op, no fake run.
        step(&mut state, Message::OcrRunPressed);
        assert!(state.ocr.recognition().is_none());

        // Escape closes; reopening keeps the draft (the region entry).
        step(&mut state, Message::CloseOverlay);
        assert!(!state.ocr_open, "Escape closes the overlay");
        step(&mut state, Message::OcrOverlayToggled);
        assert!(state.ocr_open, "reopened");
        assert_eq!(
            state.ocr.region_entry(),
            "10,20",
            "the draft survives close/reopen"
        );
        step(&mut state, Message::CloseOverlay);
        assert!(!state.ocr_open);
    }

    /// D4.2: the recognized text lands in the editable buffer, edits
    /// flow back into the draft, and the actions follow the edited
    /// draft (the state-level half of the panel contract; the backend
    /// half lives in tests/ocr_flow.rs).
    #[test]
    fn recognized_text_lands_editable_and_the_actions_follow() {
        let mut state = shell();
        // The backend landed lines (the task's terminal message): the
        // buffer shows them, joined in reading order.
        step(
            &mut state,
            Message::OcrLinesLanded(Ok(vec![
                "Invoice 0012".to_string(),
                "Total due: 1500 USD".to_string(),
            ])),
        );
        assert_eq!(
            ocr_text_from_buffer(&state.ocr_text_content),
            "Invoice 0012\nTotal due: 1500 USD",
            "the buffer carries the recognized text"
        );

        // The user fixes a misread digit — the edit action performs on
        // the buffer and the draft follows.
        step(
            &mut state,
            Message::OcrTextEdited(iced::widget::text_editor::Action::Edit(
                iced::widget::text_editor::Edit::Insert('0'),
            )),
        );
        // (The exact edit shape matters less than the round trip: the
        // action performed, the projection synced, the draft moved.)
        assert_eq!(
            state.ocr.text(),
            ocr_text_from_buffer(&state.ocr_text_content),
            "the draft tracks the buffer"
        );

        // The actions route to the backend with the edited draft —
        // index produces a task (the backend call), and the outcome
        // lands back on the session.
        let task = update(&mut state, Message::OcrIndexPressed);
        let _ = task; // the backend call — discarded in the state test
        step(&mut state, Message::OcrIndexDone(Ok("ocr://1".to_string())));
        assert_eq!(
            state.ocr.index_outcome(),
            Some(&IndexOutcome::Indexed("ocr://1".to_string()))
        );
    }

    /// D4.3: the transcribe surface is keyboard-openable —
    /// Ctrl+Shift+T opens it from the main shell, no pointer
    /// required, and plain Ctrl+T stays unbound (no terminal tab
    /// shadowing).
    #[test]
    fn ctrl_shift_t_opens_transcribe() {
        let with_ctrl_shift = keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT;
        let ctrl_only = keyboard::Modifiers::CTRL;

        assert!(
            matches!(
                map_key_to_message(keyboard::Key::Character("t".into()), with_ctrl_shift),
                Some(Message::TranscribeOverlayToggled)
            ),
            "Ctrl+Shift+T opens the transcribe surface"
        );
        assert!(
            matches!(
                map_key_to_message(keyboard::Key::Character("T".into()), with_ctrl_shift),
                Some(Message::TranscribeOverlayToggled)
            ),
            "Ctrl+Shift+T opens the transcribe surface (uppercase spelling)"
        );
        assert!(
            map_key_to_message(keyboard::Key::Character("t".into()), ctrl_only).is_none(),
            "plain Ctrl+T stays unbound"
        );
    }

    /// D4.3: media drops route to the transcribe surface by
    /// extension; everything else keeps the vision surface — the
    /// pure router, one match, tested directly.
    #[test]
    fn media_drops_route_to_transcribe() {
        use std::path::PathBuf;
        assert!(is_media_extension(&PathBuf::from("meeting.WAV")));
        assert!(is_media_extension(&PathBuf::from("lecture.mp3")));
        assert!(!is_media_extension(&PathBuf::from("receipt.png")));
        assert!(!is_media_extension(&PathBuf::from("notes.txt")));
        assert!(!is_media_extension(&PathBuf::from("no-extension")));
    }

    // ---- D2.4: index health panel and the one-command reindex ----

    /// A health snapshot with distinctive values — the shell tests'
    /// fixture, matching the capability's JSON shape field for field.
    fn health_fixture() -> crate::view::settings::IndexHealthSnapshot {
        crate::view::settings::IndexHealthSnapshot {
            document_count: 7,
            pending_count: 2,
            last_update_unix: Some(1_700_000_000),
            errors: vec![crate::view::settings::IndexErrorLine {
                source: "~/missing.pdf".to_string(),
                message: "read failed: permission denied".to_string(),
                at_unix: 1_700_000_000,
            }],
        }
    }

    /// AC 1, shell side: the health read landing populates the
    /// panel's data verbatim — the view holds exactly the indexer's
    /// counters it was handed, no re-derivation, no staleness.
    #[test]
    fn health_read_lands_verbatim_in_the_panel() {
        let mut state = shell();
        assert!(state.settings.health().is_none());
        step(&mut state, Message::IndexHealthLoaded(Ok(health_fixture())));
        let health = state.settings.health().expect("health loaded");
        assert_eq!(health.document_count, 7);
        assert_eq!(health.pending_count, 2);
        assert_eq!(health.last_update_unix, Some(1_700_000_000));
        assert_eq!(health.errors.len(), 1);
        assert_eq!(health.errors[0].source, "~/missing.pdf");

        // A failed read keeps the last good data (typed degradation,
        // not a silent zeroing).
        step(
            &mut state,
            Message::IndexHealthLoaded(Err(BackendError::Unavailable {
                reason: "registry unavailable".to_string(),
            })),
        );
        assert!(
            state.settings.health().is_some(),
            "a failed read must not clear the panel"
        );
    }

    /// AC 2, shell side: a reindex run streams progress into the
    /// panel and the terminal Final lands the completed outcome —
    /// the same shape the engine's own contract tests assert, driven
    /// here through the shell's message path.
    #[test]
    fn reindex_streams_progress_and_completes() {
        let mut state = shell();
        step(&mut state, Message::IndexReindexStarted);
        assert_eq!(
            state.settings.reindex(),
            &ReindexUiState::Running {
                processed: 0,
                total: 0
            }
        );
        assert!(state.reindex_stream_handle.is_some());

        // Progress chunks update the running line.
        step(
            &mut state,
            Message::IndexReindexEvent(Ok(StreamEvent::Chunk {
                data: json!({ "processed": 3, "total": 12 }),
            })),
        );
        assert_eq!(
            state.settings.reindex(),
            &ReindexUiState::Running {
                processed: 3,
                total: 12
            }
        );

        // The terminal Final lands the outcome and clears the handle.
        step(
            &mut state,
            Message::IndexReindexEvent(Ok(StreamEvent::Final {
                output: json!({ "cancelled": false, "documents": 12 }),
            })),
        );
        assert_eq!(
            state.settings.reindex(),
            &ReindexUiState::Completed { documents: 12 }
        );
        assert!(
            state.reindex_stream_handle.is_none(),
            "the terminal event releases the stream handle"
        );
    }

    /// AC 2, cancellation path: the Final arrives with `cancelled:
    /// true` — the engine discarded the build copy and the live index
    /// is untouched — and the panel records the count actually built.
    /// (The engine-side consistency test — the index identical before
    /// and after — lives in soryn-ai's cancellation contract tests;
    /// this asserts the surface records that outcome faithfully.)
    #[test]
    fn reindex_cancellation_lands_the_cancelled_outcome() {
        let mut state = shell();
        step(&mut state, Message::IndexReindexStarted);
        step(
            &mut state,
            Message::IndexReindexEvent(Ok(StreamEvent::Chunk {
                data: json!({ "processed": 4, "total": 12 }),
            })),
        );
        step(
            &mut state,
            Message::IndexReindexEvent(Ok(StreamEvent::Final {
                output: json!({ "cancelled": true, "documents": 4 }),
            })),
        );
        assert_eq!(
            state.settings.reindex(),
            &ReindexUiState::Cancelled { documents: 4 }
        );
    }

    /// A typed failure (denial, transport) renders as Failed — never
    /// a silent no-op — and releases the stream handle.
    #[test]
    fn reindex_failure_is_typed_and_releases_the_handle() {
        let mut state = shell();
        step(&mut state, Message::IndexReindexStarted);
        step(
            &mut state,
            Message::IndexReindexEvent(Err(BackendError::CapabilityMissing {
                name: "index.reindex".to_string(),
            })),
        );
        assert!(matches!(
            state.settings.reindex(),
            ReindexUiState::Failed(_)
        ));
        assert!(state.reindex_stream_handle.is_none());
    }

    /// The IndexHealth section renders offscreen for QA evidence —
    /// the same convention as the first-run capture: the tiny-skia
    /// backend drives the real `view`, and the PNGs are written only
    /// when `SORYN_INDEX_HEALTH_CAPTURE` points at a directory (the
    /// render still runs in CI; only the write is capture-run-only).
    #[test]
    fn index_health_section_renders_offscreen() {
        // tc-1: the panel with a landed health read — the indexer's
        // own counters, one error line. The boot snapshot lands first
        // (the section body renders from it); the tour is marked
        // complete so the settings overlay is the topmost surface.
        let mut state = shell();
        step(&mut state, first_run_snapshot(true));
        step(
            &mut state,
            Message::SettingsDeepLink(SettingsSection::IndexHealth),
        );
        step(&mut state, Message::IndexHealthLoaded(Ok(health_fixture())));

        // tc-2: a reindex run in progress — the live progress line.
        let mut running = shell();
        step(&mut running, first_run_snapshot(true));
        step(
            &mut running,
            Message::SettingsDeepLink(SettingsSection::IndexHealth),
        );
        step(
            &mut running,
            Message::IndexHealthLoaded(Ok(health_fixture())),
        );
        step(&mut running, Message::IndexReindexStarted);
        step(
            &mut running,
            Message::IndexReindexEvent(Ok(StreamEvent::Chunk {
                data: json!({ "processed": 3, "total": 12 }),
            })),
        );
        assert!(
            matches!(
                running.settings.reindex(),
                ReindexUiState::Running {
                    processed: 3,
                    total: 12
                }
            ),
            "the progress capture must show the running state"
        );

        if let Ok(dir) = std::env::var("SORYN_INDEX_HEALTH_CAPTURE") {
            std::fs::create_dir_all(&dir).expect("create capture dir");
            std::fs::write(
                format!("{dir}/tc-1-index-health-panel.png"),
                first_run_capture_frame(&state),
            )
            .expect("write capture PNG");
            std::fs::write(
                format!("{dir}/tc-2-reindex-progress.png"),
                first_run_capture_frame(&running),
            )
            .expect("write capture PNG");
        }
    }

    /// D1.1: the notes fixture — two knowledge notes with different
    /// anchor kinds and created/updated times, so list order, the
    /// anchor filter, and the sort are all observable.
    fn notes_fixture() -> Vec<crate::view::notes::NoteSummary> {
        vec![
            crate::view::notes::NoteSummary {
                id: "n1".into(),
                title: "Invoice follow-up".into(),
                body: "check the total".into(),
                tags: vec!["invoices".into()],
                anchor_kind: crate::view::notes::NoteAnchorKind::File,
                anchor_label: "~/scans/invoice.pdf".into(),
                anchor_start_ms: None,
                created_at_ms: 1_700_000_000_000,
                updated_at_ms: 1_700_000_010_000,
            },
            crate::view::notes::NoteSummary {
                id: "n2".into(),
                title: "Standup".into(),
                body: "weekly notes".into(),
                tags: Vec::new(),
                anchor_kind: crate::view::notes::NoteAnchorKind::Transcript,
                anchor_label: "~/media/interview.wav".into(),
                anchor_start_ms: Some(90_000),
                created_at_ms: 1_700_000_100_000,
                updated_at_ms: 1_700_000_001_000,
            },
        ]
    }

    /// D1.1 acceptance (state-dump): the list renders every stored
    /// note with correct metadata — the load step lands every fixture
    /// note in the view-model with its anchor kind, labels, and
    /// timestamps intact; selection moves the preview.
    #[test]
    fn notes_library_lists_every_note_with_its_metadata() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        assert!(state.notes_open, "the overlay is open");
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));

        let visible = state.notes_library.visible();
        assert_eq!(
            visible.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            vec!["n1", "n2"],
            "the show-all order is the updated-desc sort (n1 edited last)"
        );
        assert_eq!(visible[0].title, "Invoice follow-up");
        assert_eq!(
            visible[0].anchor_kind,
            crate::view::notes::NoteAnchorKind::File
        );
        assert_eq!(
            visible[1].anchor_kind,
            crate::view::notes::NoteAnchorKind::Transcript
        );
        assert_eq!(visible[1].anchor_label, "~/media/interview.wav");
        assert_eq!(visible[1].anchor_start_ms, Some(90_000));
        // The decorated transcript text is render-time: the display
        // helper composes the raw label with the offset.
        assert_eq!(
            crate::view::notes::anchor_display(visible[1]),
            "~/media/interview.wav @ 90000 ms"
        );
        assert_eq!(visible[1].title, "Standup");
        assert_eq!(visible[1].created_at_ms, 1_700_000_100_000);
        assert_eq!(visible[1].updated_at_ms, 1_700_000_001_000);

        // Selecting a note moves the preview pane.
        step(&mut state, Message::NoteSelected("n1".into()));
        let preview = state.notes_library.selected_note().expect("preview");
        assert_eq!(preview.id, "n1");
        assert_eq!(preview.title, "Invoice follow-up");
        assert_eq!(preview.body, "check the total");
        assert_eq!(
            preview.anchor_kind,
            crate::view::notes::NoteAnchorKind::File
        );
    }

    /// D1.2 (state-dump): the editor flow — open on a selected note,
    /// type, close-then-save. The shell's buffer projection carries
    /// the fixture body into the text editor, the typed edits land in
    /// the view-model's draft, and closing a dirty pane dispatches
    /// the save (the task carries it; the state keeps the durable
    /// autosave snapshot the backend save is built from).
    #[test]
    fn note_editor_flow_opens_types_and_saves_on_close() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut state, Message::NoteSelected("n1".into()));

        step(&mut state, Message::NoteEditStarted);
        assert!(state.note_editor.is_open(), "the editor pane opened");
        assert_eq!(state.note_editor.target_id(), Some("n1"));
        assert!(!state.note_editor.is_new());
        assert_eq!(state.note_editor.title(), "Invoice follow-up");
        assert_eq!(state.note_editor.body(), "check the total");
        // The raw buffer carries iced's trailing-newline convention;
        // the draft (what saves) is the normalized projection.
        assert_eq!(
            note_body_from_buffer(&state.note_body_content),
            "check the total"
        );
        assert_eq!(state.note_editor.tags_draft(), "invoices");
        assert!(!state.note_editor.is_dirty());

        // A keystroke: the draft updates and goes dirty (the save
        // dispatch is a task — the view-model holds the durable
        // snapshot the dispatch is built from).
        step(
            &mut state,
            Message::NoteTitleChanged("Invoice follow-up v2".into()),
        );
        assert_eq!(state.note_editor.title(), "Invoice follow-up v2");
        assert!(state.note_editor.is_dirty());

        // Closing a dirty pane saves: the pane closes; the snapshot
        // survives for the in-flight save.
        step(&mut state, Message::NoteEditorClosed);
        assert!(!state.note_editor.is_open());
        assert_eq!(
            state
                .note_editor
                .autosave_snapshot()
                .expect("the durable snapshot")
                .title,
            "Invoice follow-up v2"
        );
    }

    /// D1.2 (state-dump): the new-note flow — a blank draft, no
    /// delete target, and Escape closes the pane before the overlay
    /// (the editor pane is inside the notes overlay).
    #[test]
    fn note_editor_new_note_flow_starts_blank_and_escape_closes_it_first() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));

        step(&mut state, Message::NoteEditorOpened);
        assert!(state.note_editor.is_open());
        assert!(state.note_editor.is_new());
        assert_eq!(state.note_editor.target_id(), None);
        assert_eq!(state.note_editor.title(), "");
        assert_eq!(state.note_editor.body(), "");
        assert_eq!(note_body_from_buffer(&state.note_body_content), "");
        assert!(state.notes_open, "the library stayed open behind the pane");

        // A keystroke dirties the draft (the store rejects empty
        // fields, so the save fires only on real content).
        step(&mut state, Message::NoteTitleChanged("Groceries".into()));
        step(
            &mut state,
            Message::NoteBodyEdited(iced::widget::text_editor::Action::Edit(
                iced::widget::text_editor::Edit::Paste("milk".to_owned().into()),
            )),
        );
        assert!(state.note_editor.is_dirty());
        assert_eq!(state.note_editor.body(), "milk");

        // Escape: the pane closes first, the overlay second.
        step(&mut state, Message::CloseOverlay);
        assert!(!state.note_editor.is_open(), "the pane closed first");
        assert!(state.notes_open, "the overlay stayed open");
        step(&mut state, Message::CloseOverlay);
        assert!(!state.notes_open, "then the overlay closed");
    }

    /// D1.2 acceptance (state-dump): delete asks once — the confirm
    /// is a state, cancellable — and the landed delete leaves the
    /// session-scoped undo buffer, whose restore spends it. The
    /// backend round-trip itself is pinned in the core-bridge tests;
    /// this walks the shell states.
    #[test]
    fn note_delete_asks_once_and_the_undo_restores_within_the_session() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut state, Message::NoteSelected("n1".into()));
        step(&mut state, Message::NoteEditStarted);

        // Ask once: the confirm is a cancellable state, not a window.
        step(&mut state, Message::NoteDeletePressed);
        assert!(state.note_editor.confirm_delete(), "the pane asks once");
        step(&mut state, Message::NoteDeleteCancelled);
        assert!(!state.note_editor.confirm_delete());

        // Confirm: the dispatch carries the id; the pane closes only
        // when the delete lands.
        step(&mut state, Message::NoteDeletePressed);
        step(&mut state, Message::NoteDeleteConfirmed);
        assert!(!state.note_editor.confirm_delete());
        assert!(
            state.note_editor.is_open(),
            "the pane stays until the delete lands"
        );

        // The delete lands (the backend fixture carries exactly what
        // was deleted): the pane closes onto the undo state.
        let deleted = crate::view::note_editor::DeletedNote {
            id: "n1".into(),
            title: "Invoice follow-up".into(),
            body: "check the total".into(),
            tags: vec!["invoices".into()],
            notebook: Some("scans".into()),
            created_at_ms: 1_700_000_000_000,
            anchor_json: serde_json::json!({"kind": "file", "path": "~/scans/invoice.pdf"}),
        };
        step(&mut state, Message::NoteDeleted(Ok(deleted)));
        assert!(!state.note_editor.is_open());
        assert!(
            state.note_editor.deleted_note().is_some(),
            "the undo buffer holds the deleted note"
        );
        assert!(!state.note_editor.is_undo_in_flight());

        // Undo: dispatch, land, spent.
        step(&mut state, Message::NoteUndoPressed);
        assert!(state.note_editor.is_undo_in_flight());
        let restored = crate::view::notes::NoteSummary {
            id: "n1".into(),
            title: "Invoice follow-up".into(),
            body: "check the total".into(),
            tags: vec!["invoices".into()],
            anchor_kind: crate::view::notes::NoteAnchorKind::File,
            anchor_label: "~/scans/invoice.pdf".into(),
            anchor_start_ms: None,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000,
        };
        step(&mut state, Message::NoteRestored(Ok(restored)));
        assert!(!state.note_editor.is_undo_in_flight());
        assert!(
            state.note_editor.deleted_note().is_none(),
            "the undo is spent after the restore lands"
        );
    }

    /// D1.2 (state-dump): the typed conflict path at the shell — a
    /// conflicting save arms the banner state (the store's copy in
    /// the view-model), Keep-mine re-dispatches the overwrite,
    /// Reload-theirs swaps the draft and buffer to the store's copy.
    #[test]
    fn note_conflict_states_walk_keep_mine_and_reload_theirs() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut state, Message::NoteSelected("n1".into()));
        step(&mut state, Message::NoteEditStarted);

        // A conflicting save lands: the store's copy arms the banner.
        let theirs = crate::view::notes::NoteSummary {
            body: "the store's copy".into(),
            updated_at_ms: 1_700_000_020_000,
            ..notes_fixture().remove(0)
        };
        step(
            &mut state,
            Message::NoteSaved(Ok(NoteSaveOutcome::Conflict(theirs))),
        );
        let conflict = state.note_editor.conflict().expect("the armed conflict");
        assert_eq!(conflict.body, "the store's copy");
        assert!(state.note_editor.is_open());

        // Reload theirs: the draft and the shell's buffer take the
        // store's copy, the conflict clears, the pane stays open.
        step(&mut state, Message::NoteConflictReload);
        assert!(state.note_editor.conflict().is_none());
        assert_eq!(state.note_editor.body(), "the store's copy");
        assert_eq!(
            note_body_from_buffer(&state.note_body_content),
            "the store's copy"
        );
        assert!(!state.note_editor.is_dirty());

        // Keep-mine: the overwrite dispatch carries the conflict's
        // stamp as the new base (the re-based save).
        step(&mut state, Message::NoteTitleChanged("mine".into()));
        step(
            &mut state,
            Message::NoteSaved(Ok(NoteSaveOutcome::Conflict(
                crate::view::notes::NoteSummary {
                    updated_at_ms: 1_700_000_030_000,
                    ..notes_fixture().remove(0)
                },
            ))),
        );
        step(&mut state, Message::NoteConflictKeepMine);
        assert!(state.note_editor.conflict().is_none());
        assert!(
            state.note_editor.is_dirty() || state.note_editor.is_saving(),
            "the re-based overwrite is on its way"
        );
    }

    /// D1.1: the anchor filter and the sort cycle — the state machine
    /// walks its typed vocabulary, and the visible list follows.
    #[test]
    fn notes_filter_and_sort_cycles_reorder_the_visible_list() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));

        // The anchor filter narrows to the transcript note.
        step(&mut state, Message::NotesAnchorFilterCycled);
        step(&mut state, Message::NotesAnchorFilterCycled);
        step(&mut state, Message::NotesAnchorFilterCycled); // all → file → search → transcript
        assert_eq!(
            state.notes_library.anchor_filter(),
            Some(crate::view::notes::NoteAnchorKind::Transcript)
        );
        assert_eq!(
            state
                .notes_library
                .visible()
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            vec!["n2"],
            "only the transcript-anchored note stays visible"
        );

        // A fourth cycle wraps back to all; the sort cycles too.
        step(&mut state, Message::NotesAnchorFilterCycled);
        assert!(state.notes_library.anchor_filter().is_none());
        step(&mut state, Message::NotesSortCycled); // updated → created
        assert_eq!(
            state.notes_library.sort(),
            crate::view::notes::NoteSort::CreatedDesc
        );
        assert_eq!(
            state
                .notes_library
                .visible()
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            vec!["n2", "n1"],
            "created-desc: n2 was created later"
        );
    }

    /// D1.1: the full-text search flow — a draft, the run, the ranked
    /// landing; the typed failure keeps the previous order and shows
    /// its reason; clearing the draft returns to show-all.
    #[test]
    fn notes_search_ranks_lands_and_fails_typed() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));

        // An empty draft never fires the backend.
        step(&mut state, Message::NotesQueryChanged("   ".into()));
        assert!(!state.notes_library.is_searching());

        step(&mut state, Message::NotesQueryChanged("total".into()));
        step(&mut state, Message::NotesSearchPressed);
        assert!(state.notes_library.is_searching(), "the run is in-flight");
        step(&mut state, Message::NotesSearched(Ok(vec!["n1".into()])));
        assert!(!state.notes_library.is_searching());
        assert_eq!(
            state
                .notes_library
                .visible()
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            vec!["n1"],
            "the ranked result is the only visible note"
        );

        // Clearing the draft returns the list to show-all.
        step(&mut state, Message::NotesQueryChanged(String::new()));
        assert_eq!(state.notes_library.visible().len(), 2);
        assert!(!state.notes_library.is_ranked());

        // A typed failure keeps the previous order and records why.
        step(&mut state, Message::NotesQueryChanged("total".into()));
        step(&mut state, Message::NotesSearchPressed);
        step(
            &mut state,
            Message::NotesSearched(Err(BackendError::Unavailable {
                reason: "search capability missing".into(),
            })),
        );
        assert!(state.notes_library.search_error().is_some());
        assert_eq!(state.notes_library.visible().len(), 2);
    }

    /// D1.3 (state-dump): the re-anchor flow at the shell — the
    /// panel opens on the selected note pre-filled with its current
    /// anchor, edits mark it dirty, Apply dispatches (the backend
    /// call is the store's concurrency-checked update), and the
    /// landing moves the panel's base to the stored note. Escape
    /// discards the draft before the overlay itself closes.
    #[test]
    fn reanchor_panel_walks_open_edit_apply_and_lands() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut state, Message::NoteSelected("n1".into()));
        assert!(state.note_anchor_panel.is_none());

        // Open: the draft starts as the note's current anchor.
        step(&mut state, Message::NoteAnchorPanelOpened);
        let panel = state.note_anchor_panel.as_ref().expect("panel open");
        assert_eq!(panel.note_id(), "n1");
        assert_eq!(panel.value(), "~/scans/invoice.pdf");
        assert!(!panel.is_dirty());

        // Edit: re-anchor to a search query.
        step(
            &mut state,
            Message::NoteAnchorPanelValueChanged("invoice total".into()),
        );
        step(&mut state, Message::NoteAnchorPanelKindCycled); // file → search
        assert!(state
            .note_anchor_panel
            .as_ref()
            .is_some_and(|p| p.is_dirty()));

        // Escape discards the draft, the overlay stays.
        step(&mut state, Message::CloseOverlay);
        assert!(state.note_anchor_panel.is_none());
        assert!(state.notes_open, "only the panel closed");

        // Re-open, edit again, apply — the request is in flight.
        step(&mut state, Message::NoteAnchorPanelOpened);
        step(&mut state, Message::NoteAnchorPanelKindCycled); // file → search
        step(
            &mut state,
            Message::NoteAnchorPanelValueChanged("invoice total".into()),
        );
        step(&mut state, Message::NoteAnchorPanelApplyPressed);
        assert!(state
            .note_anchor_panel
            .as_ref()
            .is_some_and(crate::view::note_anchor::AnchorPanel::is_saving));

        // The re-anchor lands: the stored note (later stamp, new
        // anchor) resolves the draft and refreshes the list.
        let stored = crate::view::notes::NoteSummary {
            anchor_kind: crate::view::notes::NoteAnchorKind::Search,
            anchor_label: "invoice total".into(),
            anchor_start_ms: None,
            updated_at_ms: 1_700_000_020_000,
            ..notes_fixture().remove(0)
        };
        step(
            &mut state,
            Message::NoteAnchorSaved(Ok(NoteSaveOutcome::Saved(stored))),
        );
        let panel = state.note_anchor_panel.as_ref().expect("still open");
        assert!(!panel.is_saving());
        assert!(!panel.is_dirty(), "the draft matches what was stored");
        assert!(panel.error().is_none());
    }

    /// D1.3 (state-dump): a failed re-anchor answers typed — the
    /// reason renders, the draft survives for the retry — and a
    /// drained repair journal marks the moved note across list
    /// refreshes (the banner's state, never a silent dangling
    /// anchor).
    #[test]
    fn reanchor_failure_and_repair_markers_survive_refresh() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut state, Message::NoteSelected("n1".into()));
        step(&mut state, Message::NoteAnchorPanelOpened);
        step(
            &mut state,
            Message::NoteAnchorPanelValueChanged("~/2026/invoice.pdf".into()),
        );
        step(&mut state, Message::NoteAnchorPanelApplyPressed);

        // A typed failure: the reason lands in the panel, the draft
        // stays dirty for the retry.
        step(
            &mut state,
            Message::NoteAnchorSaved(Err(BackendError::CapabilityFailed {
                capability: "notes.manage".into(),
                message: "registry down".into(),
            })),
        );
        let panel = state.note_anchor_panel.as_ref().expect("panel open");
        assert_eq!(
            panel.error(),
            Some("capability 'notes.manage' failed: registry down"),
            "the backend's typed failure reaches the panel verbatim"
        );
        assert!(panel.is_dirty());

        // The move's repair journal lands: the note is marked.
        step(
            &mut state,
            Message::NoteRepairsDrained(Ok(vec![crate::view::notes::AnchorRepairNotice {
                note_id: "n1".into(),
                note_title: "Invoice follow-up".into(),
                from_label: "~/scans/invoice.pdf".into(),
                to_label: "~/2026/invoice.pdf".into(),
                at_ms: 1_700_000_030_000,
            }])),
        );
        assert!(state.notes_library.repair_for("n1").is_some());

        // A list refresh (an edit's reload) keeps the marker — the
        // repair surface outlives reloads within the session.
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        let marked = state
            .notes_library
            .repair_for("n1")
            .expect("the marker survives the refresh");
        assert_eq!(marked.to_label, "~/2026/invoice.pdf");
    }

    /// D1.1: the overlay joins the CloseOverlay ladder (Escape
    /// closes it) and owns the arrow keys while open — the keyboard
    /// cursor walks the visible list with wraparound.
    #[test]
    fn notes_overlay_joins_the_close_ladder_and_owns_the_arrows() {
        use keyboard::key;
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));

        // The arrows walk the visible list, with wraparound — the
        // load pre-selected the first row (the preview is live on
        // open), so down moves to the second.
        step(&mut state, Message::PaletteMove(1));
        assert_eq!(state.notes_library.selected_id(), Some("n2"));
        step(&mut state, Message::PaletteMove(1));
        assert_eq!(state.notes_library.selected_id(), Some("n1"));
        step(&mut state, Message::PaletteMove(1));
        assert_eq!(
            state.notes_library.selected_id(),
            Some("n2"),
            "the cursor wraps past the last row"
        );

        // Escape closes the overlay — the ladder's notes arm.
        step(
            &mut state,
            map_key_to_message(
                keyboard::Key::Named(key::Named::Escape),
                keyboard::Modifiers::empty(),
            )
            .expect("Escape maps"),
        );
        assert!(!state.notes_open, "Escape closed the notes overlay");
    }

    /// D1.1: the notes library is keyboard-openable — Ctrl+Shift+N
    /// from the main shell, no pointer required (the D4.2 pattern).
    #[test]
    fn ctrl_shift_n_opens_the_notes_library() {
        let with_ctrl_shift = keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT;
        let ctrl_only = keyboard::Modifiers::CTRL;

        assert!(
            matches!(
                map_key_to_message(keyboard::Key::Character("n".into()), with_ctrl_shift),
                Some(Message::NotesOverlayToggled)
            ),
            "Ctrl+Shift+N opens the notes library"
        );
        assert!(
            matches!(
                map_key_to_message(keyboard::Key::Character("N".into()), with_ctrl_shift),
                Some(Message::NotesOverlayToggled)
            ),
            "Ctrl+Shift+N opens the notes library (uppercase spelling)"
        );
        assert!(
            map_key_to_message(keyboard::Key::Character("n".into()), ctrl_only).is_none(),
            "plain Ctrl+N stays unbound"
        );
    }

    /// D1.1 acceptance (visual QA): render the real shell view with
    /// the notes library open — the tiny-skia backend rasterizes the
    /// same `view` the window runs — and write one PNG per state when
    /// `SORYN_NOTES_CAPTURE` points at a directory. Without the env
    /// var the render path still runs (one in-memory frame) so CI
    /// keeps exercising it; only the write is capture-run-only.
    #[test]
    fn notes_library_renders_offscreen() {
        let capture_dir = std::env::var("SORYN_NOTES_CAPTURE").ok();

        // The populated library: list, selection, and preview live.
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut state, Message::NoteSelected("n1".into()));
        let png = first_run_capture_frame(&state);
        if let Some(dir) = &capture_dir {
            std::fs::create_dir_all(dir).expect("create capture dir");
            std::fs::write(format!("{dir}/tc-3-notes-library.png"), &png)
                .expect("write capture PNG");
        }

        // The typed degraded state: no store attached.
        let mut degraded = shell();
        step(&mut degraded, Message::NotesOverlayToggled);
        step(
            &mut degraded,
            Message::NotesLoaded(Err(BackendError::Unavailable {
                reason: "notes store not attached to the shell backend".into(),
            })),
        );
        let degraded_png = first_run_capture_frame(&degraded);
        if let Some(dir) = &capture_dir {
            std::fs::write(format!("{dir}/tc-4-notes-degraded.png"), &degraded_png)
                .expect("write capture PNG");
        }
        assert!(state.notes_library.selected_note().is_some());
        assert!(degraded.notes_library.load_error().is_some());
    }

    // ---- D1.6: templates & quick capture ----

    /// D1.6 acceptance (keyboard binding): the quick capture is
    /// Ctrl+Shift+C — a combo no text field consumes — with both
    /// spellings of the letter; plain Ctrl+C stays unbound (no
    /// clipboard shadowing).
    #[test]
    fn ctrl_shift_c_is_the_quick_capture_chord() {
        let with_ctrl_shift = keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT;
        let ctrl_only = keyboard::Modifiers::CTRL;

        assert!(
            matches!(
                map_key_to_message(keyboard::Key::Character("c".into()), with_ctrl_shift),
                Some(Message::QuickCapturePressed)
            ),
            "Ctrl+Shift+C is the quick-capture chord"
        );
        assert!(
            matches!(
                map_key_to_message(keyboard::Key::Character("C".into()), with_ctrl_shift),
                Some(Message::QuickCapturePressed)
            ),
            "Ctrl+Shift+C works with the uppercase spelling too"
        );
        assert!(
            map_key_to_message(keyboard::Key::Character("c".into()), ctrl_only).is_none(),
            "plain Ctrl+C stays unbound"
        );
    }

    /// D1.6 acceptance (state-dump): the chord from each context —
    /// the chat draft, the search query, the open palette's query —
    /// becomes the capture's body; the dispatch carries the exact
    /// title/body the pure helpers computed, and the palette closes
    /// so focus returns. The create rides the same NoteDraft
    /// transport the editor's save uses.
    #[test]
    fn quick_capture_composes_from_chat_search_and_palette_contexts() {
        // Chat context: the draft becomes the body, titled from its
        // first line.
        let mut state = shell();
        step(
            &mut state,
            Message::ChatInput("summarize the invoices".into()),
        );
        let task = update(&mut state, Message::QuickCapturePressed);
        assert!(
            state.quick_capture.is_in_flight(),
            "the chord dispatched a create"
        );
        let _ = task; // the backend create — discarded in the state test

        // Search context: a fresh shell, the query becomes the body.
        let mut state = shell();
        step(&mut state, Message::SearchInput("invoice totals".into()));
        let _ = update(&mut state, Message::QuickCapturePressed);
        assert!(state.quick_capture.is_in_flight());

        // Palette context: the open palette's query becomes the body
        // and the palette closes — focus returns to the shell.
        let mut state = shell();
        step(&mut state, Message::TogglePalette);
        step(
            &mut state,
            Message::PaletteQuery("note the reranker plan".into()),
        );
        assert!(state.palette.is_open());
        let _ = update(&mut state, Message::QuickCapturePressed);
        assert!(state.quick_capture.is_in_flight());
        assert!(
            !state.palette.is_open(),
            "the palette closed so focus returns"
        );
    }

    /// D1.6 acceptance (state-dump): the landing — the banner holds
    /// the STORED note (title and id), the library refresh carries
    /// the new note, and the banner's Edit affordance opens the D1.2
    /// editor on it. A failed create renders the typed reason and
    /// keeps the draft; the dismiss clears either.
    #[test]
    fn quick_capture_lands_into_the_banner_and_edit_reopens_the_editor() {
        let mut state = shell();
        step(&mut state, Message::ChatInput("milk and eggs".into()));
        let _ = update(&mut state, Message::QuickCapturePressed);

        // The create failed typed: the reason renders, nothing
        // landed.
        step(
            &mut state,
            Message::QuickCaptureDone(Err(BackendError::Unavailable {
                reason: "notes store not attached to the shell backend".into(),
            })),
        );
        assert!(state.quick_capture.is_visible());
        assert!(matches!(
            state.quick_capture.banner(),
            Some(crate::view::note_templates::CaptureBanner::Failed { .. })
        ));

        // Dismiss clears the failure; a retry dispatches again.
        step(&mut state, Message::QuickCaptureDismissed);
        assert!(!state.quick_capture.is_visible());
        let _ = update(&mut state, Message::QuickCapturePressed);
        assert!(state.quick_capture.is_in_flight());

        // The create lands: the banner names the stored note, the
        // refresh task carries the list read.
        let landed = crate::view::notes::NoteSummary {
            id: "note-9".into(),
            title: "milk and eggs".into(),
            body: "milk and eggs".into(),
            tags: vec!["captured".into()],
            anchor_kind: crate::view::notes::NoteAnchorKind::Search,
            anchor_label: "milk and eggs".into(),
            anchor_start_ms: None,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        };
        step(&mut state, Message::QuickCaptureDone(Ok(landed.clone())));
        assert!(state.quick_capture.is_visible());
        assert_eq!(state.quick_capture.landed_id(), Some("note-9"));

        // The library refresh lands the new note; Edit opens the
        // D1.2 editor on it — the notes overlay with the editor pane.
        let mut refreshed = notes_fixture();
        refreshed.insert(0, landed.clone());
        step(&mut state, Message::NotesLoaded(Ok(refreshed)));
        step(&mut state, Message::QuickCaptureEditStarted);
        assert!(state.notes_open, "the library opened for the edit");
        assert!(state.note_editor.is_open(), "the editor pane opened");
        assert_eq!(state.note_editor.target_id(), Some("note-9"));

        // Dismiss clears the landed banner.
        step(&mut state, Message::QuickCaptureDismissed);
        assert!(!state.quick_capture.is_visible());
        assert_eq!(state.quick_capture.landed_id(), None);
    }

    /// D1.6 acceptance (state-dump): a template press seeds the
    /// open new-note draft with the versioned content — title, body
    /// (byte-identical to the pure function's markdown), tags — and
    /// the buffer projection follows. On an existing note's edit
    /// the press is a no-op: a template never clobbers typed
    /// content.
    #[test]
    fn template_press_seeds_a_new_note_and_never_clobbers_an_edit() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NoteEditorOpened);

        step(
            &mut state,
            Message::NoteTemplateChosen(NoteTemplateKind::Meeting),
        );
        let date = crate::view::notes::date_label(now_ms());
        assert_eq!(
            state.note_editor.title(),
            format!("Meeting — {date}"),
            "the seeded title carries the day stamp"
        );
        assert_eq!(
            state.note_editor.body(),
            crate::view::note_templates::meeting_note_markdown(&date, &[]),
            "the seeded body is byte-identical to the pure markdown"
        );
        assert_eq!(state.note_editor.tags_draft(), "meeting");
        assert_eq!(
            note_body_from_buffer(&state.note_body_content),
            // The buffer projection normalizes iced's trailing-newline
            // convention away; the draft keeps the template's bytes.
            state.note_editor.body().trim_end_matches(['\n', '\r']),
            "the buffer projection followed the seed"
        );

        // The no-clobber rule: an edit target ignores the press.
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut state, Message::NoteSelected("n1".into()));
        step(&mut state, Message::NoteEditStarted);
        step(
            &mut state,
            Message::NoteTemplateChosen(NoteTemplateKind::Reading),
        );
        assert_eq!(
            state.note_editor.title(),
            "Invoice follow-up",
            "the typed title survived the press"
        );
        assert!(!state.note_editor.is_dirty(), "nothing was clobbered");
    }

    /// D1.6 acceptance (visual QA): render the real shell view with
    /// the capture banner landed (base shell and notes overlay) and
    /// the editor's template row — the tiny-skia backend rasterizes
    /// the same `view` the window runs — one PNG per state when
    /// `SORYN_CAPTURE_D16` points at a directory. Without the env
    /// var the render path still runs (one in-memory frame) so CI
    /// keeps exercising it; only the write is capture-run-only.
    #[test]
    fn quick_capture_and_templates_render_offscreen() {
        let capture_dir = std::env::var("SORYN_CAPTURE_D16").ok();

        // The base shell with a landed capture banner.
        let mut state = shell();
        step(&mut state, Message::ChatInput("milk and eggs".into()));
        let _ = update(&mut state, Message::QuickCapturePressed);
        step(
            &mut state,
            Message::QuickCaptureDone(Ok(crate::view::notes::NoteSummary {
                id: "note-9".into(),
                title: "milk and eggs".into(),
                body: "milk and eggs".into(),
                tags: vec!["captured".into()],
                anchor_kind: crate::view::notes::NoteAnchorKind::Search,
                anchor_label: "milk and eggs".into(),
                anchor_start_ms: None,
                created_at_ms: 1_000,
                updated_at_ms: 1_000,
            })),
        );
        let png = first_run_capture_frame(&state);
        if let Some(dir) = &capture_dir {
            std::fs::create_dir_all(dir).expect("create capture dir");
            std::fs::write(format!("{dir}/tc-1-capture-landed.png"), &png)
                .expect("write capture PNG");
        }

        // The notes overlay with the banner and the editor's
        // template row.
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut state, Message::NoteEditorOpened);
        step(
            &mut state,
            Message::NoteTemplateChosen(NoteTemplateKind::Meeting),
        );
        let png = first_run_capture_frame(&state);
        if let Some(dir) = &capture_dir {
            std::fs::write(format!("{dir}/tc-2-editor-templates.png"), &png)
                .expect("write capture PNG");
        }
        assert!(state.quick_capture.is_visible());
        assert!(state.note_editor.is_new());
    }

    // D1.4 fixtures -------------------------------------------------------

    fn search_hits_fixture() -> Vec<crate::backend::SearchHit> {
        vec![crate::backend::SearchHit {
            path: "~/scans/invoice.pdf".into(),
            score: 3.2,
            snippet: "invoice total due".into(),
            matched_terms: vec!["invoice".into()],
            sources: vec!["bm25".into()],
            content_type: "document".into(),
        }]
    }

    fn backlinks_fixture() -> SearchBacklinks {
        SearchBacklinks {
            query_notes: vec![crate::view::notes::BacklinkRow {
                id: "n2".into(),
                title: "Standup".into(),
            }],
            path_notes: vec![(
                "~/scans/invoice.pdf".to_string(),
                vec![crate::view::notes::BacklinkRow {
                    id: "n1".into(),
                    title: "Invoice follow-up".into(),
                }],
            )],
        }
    }

    /// D1.4 acceptance (state-dump): the backlink answers land with
    /// the search results, and a failed fetch degrades to the empty
    /// state without touching the results themselves.
    #[test]
    fn note_backlinks_land_with_results_and_degrade_typed() {
        let mut state = shell();
        step(
            &mut state,
            Message::SearchDone(Ok(SearchResponse {
                query: "invoice".into(),
                hits: search_hits_fixture(),
                date_unknown_skipped: 0,
                grouping: None,
            })),
        );
        assert!(!state.search.hits().is_empty());
        step(
            &mut state,
            Message::NoteBacklinksLoaded(Ok(backlinks_fixture())),
        );
        assert_eq!(state.note_backlinks.query_notes.len(), 1);
        assert_eq!(state.note_backlinks.path_notes[0].0, "~/scans/invoice.pdf");

        // The typed degraded state: a failed fetch (store detached,
        // read error) is the empty state — the results stay.
        step(
            &mut state,
            Message::NoteBacklinksLoaded(Err(BackendError::Unavailable {
                reason: "notes store not attached to the shell backend".into(),
            })),
        );
        assert!(state.note_backlinks.query_notes.is_empty());
        assert!(state.note_backlinks.path_notes.is_empty());
        assert!(!state.search.hits().is_empty(), "results are untouched");
    }

    /// D1.4: a backlink press opens the library on the pressed note —
    /// even when the list was never loaded (the request is held and
    /// applied when the load lands), and directly when it was.
    #[test]
    fn a_backlink_press_opens_the_library_on_that_note() {
        // The never-loaded path: the request survives until load.
        let mut state = shell();
        step(&mut state, Message::NoteBacklinkOpened("n2".into()));
        assert!(state.notes_open, "the overlay opened");
        assert!(state.notes_library.selected_id().is_none());
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        assert_eq!(
            state.notes_library.selected_id(),
            Some("n2"),
            "the held request wins over keep-or-first"
        );

        // The already-loaded path: selection applies immediately.
        let mut loaded = shell();
        step(&mut loaded, Message::NotesOverlayToggled);
        step(&mut loaded, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut loaded, Message::NoteSelected("n1".into()));
        step(&mut loaded, Message::NoteBacklinkOpened("n2".into()));
        assert_eq!(loaded.notes_library.selected_id(), Some("n2"));
    }

    /// D1.4: "Find in search" runs the selected note's anchor target
    /// through the search pane — the note→target direction; a stale
    /// press with no selection is a no-op, never an error.
    #[test]
    fn find_in_search_runs_the_anchor_target() {
        let mut state = shell();
        step(&mut state, Message::NotesOverlayToggled);
        step(&mut state, Message::NotesLoaded(Ok(notes_fixture())));
        step(&mut state, Message::NoteSelected("n1".into()));
        step(&mut state, Message::NoteAnchorFindPressed);
        assert!(!state.notes_open, "the overlay closed");
        assert_eq!(state.search.query(), "~/scans/invoice.pdf");
        assert!(
            matches!(state.search.status(), SearchStatus::Loading),
            "the search is in flight"
        );

        // No selection: the no-op branch.
        let mut empty = shell();
        step(&mut empty, Message::NoteAnchorFindPressed);
        assert_eq!(empty.search.query(), "");
    }

    /// D1.4: the search cards and the notes preview render their
    /// backlink rows — offscreen, with PNG captures when
    /// `SORYN_NOTES_CAPTURE` points at a directory (the D1.3
    /// convention; CI keeps exercising the render path without the
    /// env var).
    #[test]
    fn note_backlinks_render_offscreen() {
        let capture_dir = std::env::var("SORYN_NOTES_CAPTURE").ok();

        // The search pane: the query-anchored line plus the hit
        // card's backlink row.
        let mut state = shell();
        step(
            &mut state,
            Message::SearchDone(Ok(SearchResponse {
                query: "invoice".into(),
                hits: search_hits_fixture(),
                date_unknown_skipped: 0,
                grouping: None,
            })),
        );
        step(
            &mut state,
            Message::NoteBacklinksLoaded(Ok(backlinks_fixture())),
        );
        let png = first_run_capture_frame(&state);
        if let Some(dir) = &capture_dir {
            std::fs::create_dir_all(dir).expect("create capture dir");
            std::fs::write(format!("{dir}/tc-5-search-card-backlinks.png"), &png)
                .expect("write capture PNG");
        }

        // The notes preview: two notes sharing one file anchor — the
        // selected note's preview shows the sibling row.
        let mut same_target = notes_fixture();
        same_target[1].anchor_kind = crate::view::notes::NoteAnchorKind::File;
        same_target[1].anchor_label = "~/scans/invoice.pdf".into();
        let mut preview = shell();
        step(&mut preview, Message::NotesOverlayToggled);
        step(&mut preview, Message::NotesLoaded(Ok(same_target.clone())));
        step(&mut preview, Message::NoteSelected("n1".into()));
        let siblings = crate::view::notes::backlink_rows(
            preview.notes_library.notes(),
            crate::view::notes::NoteAnchorKind::File,
            "~/scans/invoice.pdf",
            Some("n1"),
        );
        assert_eq!(
            siblings.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["n2"],
            "the preview's sibling row is derived from the library"
        );
        let preview_png = first_run_capture_frame(&preview);
        if let Some(dir) = &capture_dir {
            std::fs::write(format!("{dir}/tc-6-preview-siblings.png"), &preview_png)
                .expect("write capture PNG");
        }
    }
}
