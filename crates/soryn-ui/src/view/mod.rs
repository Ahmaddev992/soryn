//! View-models: the shell's state logic as plain, widget-free modules.
//!
//! Every state machine here is unit-testable without a display — the iced
//! widgets in `crate::shell` are a thin projection over these types.

pub mod automation_editor;
pub mod catalog;
pub mod chat;
pub mod first_run;
pub mod note_anchor;
pub mod note_editor;
pub mod note_templates;
pub mod notes;
pub mod ocr;
pub mod palette;
pub mod plan_preview;
pub mod plan_strip;
pub mod quick_actions;
pub mod search;
pub mod settings;
pub mod theme;
pub mod tier;
pub mod transcribe;
pub mod usage;
pub mod vision;
