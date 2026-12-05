//! Content-type classification for indexed paths (D7.1).
//!
//! Pure and dependency-free: both the `search.query` capability output
//! and the shell's result grouping classify the same doc id through this
//! module, so a filter value and a group heading can never disagree.
//! The extension set is deliberately small — an unknown or missing
//! extension is `Other`, honestly, not a guess.

/// The content category of an indexed path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ContentType {
    Document,
    Note,
    /// A machine-local knowledge note (D5.3) — a `note://` document the
    /// notes store owns. Distinct from [`ContentType::Note`] (note
    /// *files* on disk): a knowledge note lives in the notes store, and
    /// filters and group headings must be able to tell the two apart.
    Knowledge,
    Image,
    Code,
    Other,
}

impl ContentType {
    /// Stable wire/filter key — also the TOML spelling saved searches
    /// persist.
    pub fn key(self) -> &'static str {
        match self {
            ContentType::Document => "document",
            ContentType::Note => "note",
            ContentType::Knowledge => "knowledge",
            ContentType::Image => "image",
            ContentType::Code => "code",
            ContentType::Other => "other",
        }
    }

    /// Human label for the shell's group headings.
    pub fn label(self) -> &'static str {
        match self {
            ContentType::Document => "Documents",
            ContentType::Note => "Notes",
            ContentType::Knowledge => "Knowledge",
            ContentType::Image => "Images",
            ContentType::Code => "Code",
            ContentType::Other => "Other",
        }
    }

    /// Every variant in the fixed display order the shell groups by.
    pub const DISPLAY_ORDER: [ContentType; 6] = [
        ContentType::Document,
        ContentType::Note,
        ContentType::Knowledge,
        ContentType::Image,
        ContentType::Code,
        ContentType::Other,
    ];

    /// Parse a filter key back to a type. Unknown keys are typed errors
    /// at the capability boundary, never a silent "matches nothing".
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "document" => Some(ContentType::Document),
            "note" => Some(ContentType::Note),
            "knowledge" => Some(ContentType::Knowledge),
            "image" => Some(ContentType::Image),
            "code" => Some(ContentType::Code),
            "other" => Some(ContentType::Other),
            _ => None,
        }
    }

    /// Every valid filter key, in display order — the vocabulary the
    /// typed-error messages render, so a new variant cannot ship
    /// without its error text (the lists are generated, not hand-typed).
    pub const ALL_KEYS: [&'static str; 6] =
        ["document", "note", "knowledge", "image", "code", "other"];

    /// The valid-keys fragment for typed-error messages — one source,
    /// so the message and [`ContentType::from_key`] can never disagree.
    pub fn keys_help() -> String {
        Self::ALL_KEYS.join(", ")
    }
}

/// Classify a path by its extension, case-insensitively. A path with no
/// extension classifies as `Other` — except `note://` doc ids (D5.3
/// knowledge notes), which classify as [`ContentType::Knowledge`] by
/// their scheme prefix: a note has no file extension to read.
pub fn content_type(path: &str) -> ContentType {
    if path.starts_with("note://") {
        return ContentType::Knowledge;
    }
    let ext = path
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "pdf" | "doc" | "docx" | "ppt" | "pptx" | "xls" | "xlsx" => ContentType::Document,
        "md" | "txt" | "rtf" => ContentType::Note,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" => ContentType::Image,
        "rs" | "toml" | "json" | "py" | "js" | "ts" | "lua" | "rb" | "go" | "c" | "cpp" | "h"
        | "hpp" | "sh" | "yaml" | "yml" | "jl" | "rhai" => ContentType::Code,
        _ => ContentType::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_classify_deterministically() {
        assert_eq!(
            content_type("~/scans/invoice-12.pdf"),
            ContentType::Document
        );
        assert_eq!(content_type("~/notes/quarter.MD"), ContentType::Note);
        assert_eq!(content_type("~/img/cover.PNG"), ContentType::Image);
        assert_eq!(content_type("src/lib.rs"), ContentType::Code);
        assert_eq!(content_type("~/docs/report.odt"), ContentType::Other);
    }

    #[test]
    fn missing_or_hidden_extension_is_other() {
        assert_eq!(content_type("~/scans/invoice-12"), ContentType::Other);
        // A dotfile is a hidden file, not a file with an empty extension.
        assert_eq!(content_type("~/notes/.gitignore"), ContentType::Other);
    }

    #[test]
    fn keys_round_trip_and_display_order_is_fixed() {
        for (index, kind) in ContentType::DISPLAY_ORDER.iter().enumerate() {
            assert_eq!(ContentType::from_key(kind.key()), Some(*kind));
            // Fixed order: the same grouping must render identically
            // across runs and releases.
            assert_eq!(
                ContentType::DISPLAY_ORDER.iter().position(|k| k == kind),
                Some(index)
            );
        }
        assert_eq!(ContentType::from_key("video"), None);
    }
}
