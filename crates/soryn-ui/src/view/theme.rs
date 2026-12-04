//! The scene theme view-model (stage 8, D8.1/D8.2): the four first-party
//! presets as user-facing choices, the persisted-selection round trip,
//! and the status line's honest report of the active theme.
//!
//! The registry is the only apply path — a choice here becomes a
//! `scene.preset.apply` invocation through the shell backend's permission
//! bridge, never a direct model write. Motion is not a theme field: the
//! `reduced-motion` choice pairs the look with `MotionPolicy::Reduced`
//! (the shell mirrors the user's choice onto the policy); the freeze
//! itself stays structural in the model's `advance`.

/// The built-in theme names, in display order. The default first — the
/// fresh-install look; the stage-8 set after it.
pub const THEME_NAMES: [&str; 4] = ["aurora-default", "calm", "high-contrast", "reduced-motion"];

/// The theme the shell starts on when nothing is persisted.
pub const DEFAULT_THEME: &str = "aurora-default";

/// The scene's motion policy after a theme choice: the `reduced-motion`
/// theme freezes the field; every other theme restores animation.
/// Pure, so the pairing rule is testable without a scene.
pub fn motion_for_theme(theme: &str) -> crate::scene::model::MotionPolicy {
    if theme == "reduced-motion" {
        crate::scene::model::MotionPolicy::Reduced
    } else {
        crate::scene::model::MotionPolicy::Animated
    }
}

/// The theme's status-bar label. The "(local preset)" marker is the
/// honesty claim: the look came from a data preset applied locally; no
/// inference ran to produce it. `restored` distinguishes a boot
/// re-application of a persisted choice from a live switch.
pub fn status_line(theme: &str, restored: bool) -> String {
    let suffix = if restored {
        "local preset · restored"
    } else {
        "local preset"
    };
    format!("theme: {theme} ({suffix})")
}

/// The theme's status-bar label after a failed apply: the failure stays
/// visible, the default name is what the scene actually shows.
pub fn failed_status_line(theme: &str, error: &str) -> String {
    format!("theme: {theme} (local preset · apply failed: {error})")
}

/// The user-facing button label for a theme name.
pub fn button_label(theme: &str) -> &str {
    match theme {
        "aurora-default" => "default",
        "calm" => "calm",
        "high-contrast" => "high contrast",
        "reduced-motion" => "reduced motion",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::model::MotionPolicy;

    #[test]
    fn reduced_motion_theme_maps_to_reduced_policy() {
        assert_eq!(motion_for_theme("reduced-motion"), MotionPolicy::Reduced);
        for theme in ["aurora-default", "calm", "high-contrast"] {
            assert_eq!(
                motion_for_theme(theme),
                MotionPolicy::Animated,
                "{theme} must restore animation"
            );
        }
    }

    #[test]
    fn status_line_names_the_preset_and_locality() {
        assert_eq!(
            status_line("calm", false),
            "theme: calm (local preset)",
            "live switch"
        );
        assert_eq!(
            status_line("calm", true),
            "theme: calm (local preset · restored)",
            "boot restore"
        );
        assert_eq!(
            status_line(DEFAULT_THEME, false),
            "theme: aurora-default (local preset)",
        );
    }

    #[test]
    fn failed_apply_keeps_the_typed_error_visible() {
        let line = failed_status_line("calm", "scene.preset.range: zoom out of range");
        assert!(line.contains("calm"));
        assert!(line.contains("apply failed"));
        assert!(line.contains("scene.preset.range"));
    }

    #[test]
    fn button_labels_are_the_user_facing_names() {
        assert_eq!(button_label("aurora-default"), "default");
        assert_eq!(button_label("high-contrast"), "high contrast");
        assert_eq!(button_label("reduced-motion"), "reduced motion");
    }
}
