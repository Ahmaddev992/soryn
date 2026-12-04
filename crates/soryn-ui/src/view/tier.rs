//! Tier panel state (D6.4/D6.5): derives what the shell's tier surface
//! shows from the entitlement state core already resolved at assembly.
//!
//! Pure view-model, widget-free — the iced projection lives in
//! `crate::shell`. Nothing here enforces or lifts the tier gate: the
//! registry's `invoke` check (D6.2) stays the single enforcement point,
//! and this module only reads. `SORYN_TIER` reaches the display through
//! the settings store's resolved tier (D6.1), never around the license —
//! an env var that lifted the gate would be a license bypass.
//!
//! Copy rules (the brief's honesty constraints): the included-lists
//! derive from the live capability catalog's `required_tier` metadata —
//! never hardcoded — so the panel can only ever promise what the
//! registry actually registers. Every degraded state says data access
//! is unchanged. No price appears anywhere; the upgrade action opens
//! the configured external checkout (D6.5) in the user's default
//! browser, and the import action activates a purchased license file —
//! the app never sees payment data, only the signed license file.

use soryn_core::{CapabilityMetadata, Entitlements, FreeReason, Tier};

/// How the upgrade/import actions last responded (D6.5). Each state
/// maps to a visible line in the panel; nothing here mutates the tier.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpgradeState {
    /// Nothing pressed yet (or the panel was reopened).
    #[default]
    Idle,
    /// The upgrade press opened the configured external checkout in the
    /// user's default browser. The panel tells the user to return here
    /// and import the license file the purchase fulfills.
    CheckoutOpened,
    /// The upgrade press could not start checkout; the reason is typed
    /// and rendered honestly (not configured / invalid URL / no browser).
    CheckoutFailed(String),
    /// A license import verified and installed; the tier flipped to Pro.
    LicenseInstalled {
        license_id: String,
        expires_at: Option<u64>,
    },
    /// A license import was rejected; the typed reason is rendered.
    /// The install stays on free tier with data access unchanged.
    ImportRejected(String),
    /// A file-picker import was attempted but the picked file could not
    /// be read (permissions, removal mid-pick). Distinct from a license
    /// rejection: the file never got far enough to be judged.
    ImportUnreadable(String),
}

/// What the panel renders, derived once from the entitlement snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TierDisplay {
    /// A validly signed Pro license was evaluated at assembly.
    Pro {
        /// Truncated for display by [`TierPanel::license_label`].
        license_id: String,
        /// Unix seconds; `None` is perpetual.
        expires_at: Option<u64>,
    },
    /// A validly signed Business license (D8.1), activated on a seat
    /// within its pool. Renders its own badge and seat identity: this is
    /// not a Pro license and the panel says so.
    Business {
        license_id: String,
        expires_at: Option<u64>,
        /// Total seats the license covers.
        seats: u32,
        /// The 1-based seat this machine activated.
        seat: u32,
    },
    /// Free tier, with the reason — including every degraded/lost-license
    /// reversion, which is just free-with-reason.
    Free { reason: FreeReason },
}

/// The per-tier capability lists, derived from catalog metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TierContents {
    /// Capabilities that run on every tier.
    pub free: Vec<String>,
    /// Capabilities a Pro entitlement unlocks.
    pub pro: Vec<String>,
}

/// The tier panel's full state: display, derived contents, upgrade
/// action state, and whether the settings tier disagrees with
/// enforcement (the CI-override label).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierPanel {
    pub display: TierDisplay,
    /// The settings store's resolved tier (D6.1) — what `SORYN_TIER`
    /// overrides. Display context, never enforcement.
    pub settings_tier: Tier,
    pub contents: TierContents,
    pub upgrade: UpgradeState,
    /// The paste-a-license input's draft (D6.5). Widget input state,
    /// kept beside the panel it belongs to; the submit path validates
    /// it as license bytes, never as text to trust.
    pub paste_draft: String,
}

impl TierPanel {
    /// Derive the panel from an entitlement snapshot and the settings
    /// store's resolved tier (D6.1 — what `SORYN_TIER` overrides). Pure —
    /// the unit tests target this one function.
    pub fn from_entitlements(entitlements: &Entitlements, settings_tier: Tier) -> Self {
        let display = match entitlements.state_ref() {
            soryn_core::EntitlementState::Pro {
                license_id,
                expires_at,
            } => TierDisplay::Pro {
                license_id: license_id.clone(),
                expires_at: *expires_at,
            },
            soryn_core::EntitlementState::Business {
                license_id,
                expires_at,
                seats,
                seat,
            } => TierDisplay::Business {
                license_id: license_id.clone(),
                expires_at: *expires_at,
                seats: *seats,
                seat: *seat,
            },
            soryn_core::EntitlementState::Free { reason } => TierDisplay::Free {
                reason: reason.clone(),
            },
        };
        Self {
            display,
            settings_tier,
            contents: TierContents::default(),
            upgrade: UpgradeState::Idle,
            paste_draft: String::new(),
        }
    }

    /// Attach the catalog-derived contents (kept separate so the
    /// derivation is testable without a registry).
    pub fn with_contents(mut self, catalog: &[CapabilityMetadata]) -> Self {
        self.contents = tier_contents(catalog);
        self
    }

    /// Whether the displayed tier should carry the CI-override label:
    /// settings say Pro while enforcement is free (a `SORYN_TIER=pro`
    /// demo on a machine with no license). The reverse mismatch (settings
    /// free, enforcement Pro) is not an override — the license won.
    pub fn is_ci_override(&self) -> bool {
        self.settings_tier == Tier::Pro && matches!(self.display, TierDisplay::Free { .. })
    }

    /// The badge line: the tier word plus the override label when the
    /// settings tier disagrees with enforcement.
    pub fn badge_label(&self) -> String {
        let tier_word = match &self.display {
            TierDisplay::Pro { .. } => "Pro".to_string(),
            TierDisplay::Business { .. } => "Business".to_string(),
            TierDisplay::Free { .. } => "Free tier".to_string(),
        };
        if self.is_ci_override() {
            format!("{tier_word} (CI override)")
        } else {
            tier_word
        }
    }

    /// The reason line under the headline. Every degraded state says
    /// data access is unchanged — the no-lockout rule made visible.
    pub fn reason_line(&self) -> Option<String> {
        match &self.display {
            TierDisplay::Pro { .. } | TierDisplay::Business { .. } => None,
            TierDisplay::Free { reason } => Some(match reason {
                FreeReason::NoLicenseFile => {
                    "No license installed — SORYN runs on the free tier.".to_string()
                }
                FreeReason::Expired { expired_at } => format!(
                    "Your license expired on {} — SORYN reverted to the free tier. \
                     Your files and settings are untouched.",
                    format_date(*expired_at)
                ),
                FreeReason::BadSignature => {
                    "The license file could not be verified — SORYN runs on the \
                     free tier. Your files and settings are untouched."
                        .to_string()
                }
                FreeReason::Malformed(_) => {
                    "The license file could not be read — SORYN runs on the \
                     free tier. Your files and settings are untouched."
                        .to_string()
                }
                FreeReason::Unreadable(_) => {
                    "The license file could not be read — SORYN runs on the \
                     free tier. Your files and settings are untouched."
                        .to_string()
                }
                FreeReason::SeatNotActivated => {
                    "A Business license is installed, but no seat is activated — \
                     provision a seat to enable it. Your files and settings \
                     are untouched."
                        .to_string()
                }
                FreeReason::SeatOutOfRange { seat, seats } => format!(
                    "Seat {seat} is outside this license's {seats} seats — \
                     SORYN runs on the free tier. Your files and settings \
                     are untouched."
                ),
            }),
        }
    }

    /// The license line for a paid headline: truncated id, expiry, and —
    /// for Business — the seat identity.
    pub fn license_label(&self) -> Option<String> {
        match &self.display {
            TierDisplay::Pro {
                license_id,
                expires_at,
            }
            | TierDisplay::Business {
                license_id,
                expires_at,
                ..
            } => {
                let short: String = license_id.chars().take(8).collect();
                let expiry = match expires_at {
                    Some(unix) => format!("renews {unix}"),
                    None => "perpetual".to_string(),
                };
                Some(match &self.display {
                    TierDisplay::Business { seats, seat, .. } => {
                        format!("License {short}… · seat {seat} of {seats} · {expiry}")
                    }
                    _ => format!("License {short}… · {expiry}"),
                })
            }
            TierDisplay::Free { .. } => None,
        }
    }

    /// The upgrade button's press response: the shell resolves and opens
    /// the configured external checkout; the outcome lands here. Pure so
    /// the shell's `Message::UpgradeRequested` arm is one call.
    pub fn checkout_opened(&mut self, outcome: soryn_core::CheckoutOutcome) {
        self.upgrade = match outcome {
            soryn_core::CheckoutOutcome::Opened => UpgradeState::CheckoutOpened,
            soryn_core::CheckoutOutcome::Failed(e) => UpgradeState::CheckoutFailed(e.to_string()),
        };
    }

    /// A license import's outcome lands here — installed flips the
    /// panel's own display (the next tier-state read confirms it), a
    /// rejection renders typed. Pure state transition.
    pub fn import_finished(&mut self, outcome: &soryn_core::ImportOutcome) {
        self.upgrade = match outcome {
            soryn_core::ImportOutcome::Installed {
                license_id,
                expires_at,
            } => UpgradeState::LicenseInstalled {
                license_id: license_id.clone(),
                expires_at: *expires_at,
            },
            soryn_core::ImportOutcome::Rejected(e) => UpgradeState::ImportRejected(e.to_string()),
        };
    }

    /// A picked file could not be read at all (before license judgment).
    pub fn import_unreadable(&mut self, reason: String) {
        self.upgrade = UpgradeState::ImportUnreadable(reason);
    }

    /// The paste input changed.
    pub fn paste_changed(&mut self, draft: String) {
        self.paste_draft = draft;
    }

    /// The paste submit: the draft's bytes for the validator, or `None`
    /// when the draft is empty/whitespace (nothing to judge).
    pub fn pasted_bytes(&self) -> Option<Vec<u8>> {
        let trimmed = self.paste_draft.trim();
        (!trimmed.is_empty()).then(|| trimmed.as_bytes().to_vec())
    }

    /// The line under the actions for the current [`UpgradeState`].
    /// One string, one place — the panel renders it verbatim.
    pub fn upgrade_status_line(&self) -> Option<String> {
        match &self.upgrade {
            UpgradeState::Idle => None,
            UpgradeState::CheckoutOpened => Some(
                "Checkout opened in your browser. Complete the purchase there, \
                 then choose “Import license…” here to activate SORYN Pro."
                    .to_string(),
            ),
            UpgradeState::CheckoutFailed(reason) => {
                Some(format!("Checkout could not be opened: {reason}"))
            }
            UpgradeState::LicenseInstalled { license_id, .. } => {
                let short: String = license_id.chars().take(8).collect();
                Some(format!(
                    "License {short}… activated — SORYN Pro is enabled. \
                     Thank you for supporting local-first AI."
                ))
            }
            UpgradeState::ImportRejected(reason) => Some(format!(
                "The license was not activated: {reason}. Your files and \
                 settings are untouched."
            )),
            UpgradeState::ImportUnreadable(reason) => {
                Some(format!("The license file could not be read: {reason}"))
            }
        }
    }
}

/// Derive the per-tier capability lists from the live catalog. A
/// capability with no tier requirement (or a free requirement) runs on
/// every tier; only `Some(Tier::Pro)` lands in the Pro column. Derived,
/// never hardcoded: the list updates itself when a capability's tier
/// changes.
pub fn tier_contents(catalog: &[CapabilityMetadata]) -> TierContents {
    let mut contents = TierContents::default();
    for card in catalog {
        let target = match card.required_tier {
            Some(Tier::Pro) => &mut contents.pro,
            _ => &mut contents.free,
        };
        target.push(card.name.clone());
    }
    contents.free.sort();
    contents.pro.sort();
    contents
}

/// Unix seconds → `YYYY-MM-DD` for the expiry line. Civil-date math
/// inline (days → y/m/d) so the panel needs no new dependency.
fn format_date(unix_secs: u64) -> String {
    let days = unix_secs / 86_400;
    // Howard Hinnant's civil_from_days algorithm.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use soryn_core::CapabilityMetadata;

    fn entitlements_pro() -> Entitlements {
        Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
            license_id: "0f8a6e2c-4b7d-4a1e-9c3f-2d5b8a7e6c4d".to_string(),
            expires_at: Some(1_900_000_000),
        })
    }

    fn entitlements_free(reason: FreeReason) -> Entitlements {
        Entitlements::from_license_state(&soryn_core::LicenseState::Free { reason })
    }

    fn catalog() -> Vec<CapabilityMetadata> {
        let pro = |name: &str| {
            CapabilityMetadata::new(name, "0.1.0", "pro-locked").requiring_tier(Tier::Pro)
        };
        let free = |name: &str| CapabilityMetadata::new(name, "0.1.0", "free");
        vec![
            pro("chat.respond"),
            pro("transcribe.audio"),
            pro("embed.text"),
            pro("vision.embed_image"),
            pro("vision.extract_text"),
            free("search.query"),
            free("native.dot_f32"),
            free("fs.watch"),
        ]
    }

    #[test]
    fn pro_entitlement_renders_pro_with_license_label() {
        let panel = TierPanel::from_entitlements(&entitlements_pro(), Tier::Free);
        assert_eq!(panel.badge_label(), "Pro");
        assert!(panel.reason_line().is_none());
        let label = panel.license_label().unwrap();
        assert!(label.starts_with("License 0f8a6e2c…"));
        assert!(label.contains("renews 1900000000"));
    }

    #[test]
    fn perpetual_license_labels_perpetual() {
        let e = Entitlements::from_license_state(&soryn_core::LicenseState::Pro {
            license_id: "lic-12345678".to_string(),
            expires_at: None,
        });
        let panel = TierPanel::from_entitlements(&e, Tier::Free);
        assert_eq!(
            panel.license_label().unwrap(),
            "License lic-1234… · perpetual"
        );
    }

    /// Every free reason renders free, with copy that names the cause
    /// and — for every degraded state — says data is untouched.
    #[test]
    fn every_free_reason_renders_free_with_honest_copy() {
        let cases = vec![
            (FreeReason::NoLicenseFile, "No license installed"),
            (FreeReason::BadSignature, "could not be verified"),
            (
                FreeReason::Malformed("bad json".to_string()),
                "could not be read",
            ),
            (
                FreeReason::Unreadable("locked".to_string()),
                "could not be read",
            ),
        ];
        for (reason, fragment) in cases {
            let panel =
                TierPanel::from_entitlements(&entitlements_free(reason.clone()), Tier::Free);
            assert_eq!(panel.badge_label(), "Free tier", "{reason:?}");
            let line = panel.reason_line().unwrap();
            assert!(line.contains(fragment), "{reason:?} → {line}");
            assert!(panel.license_label().is_none(), "{reason:?}");
        }
    }

    /// The degraded reversion (expired license) names the date and says
    /// files and settings are untouched — the no-lockout rule visible.
    #[test]
    fn expired_license_names_the_date_and_data_safety() {
        let panel = TierPanel::from_entitlements(
            &entitlements_free(FreeReason::Expired {
                expired_at: 1_764_000_000, // 2025-11-24 (16:00 UTC)
            }),
            Tier::Free,
        );
        let line = panel.reason_line().unwrap();
        assert!(line.contains("expired on 2025-11-24"), "{line}");
        assert!(line.contains("Your files and settings are untouched"));
    }

    #[test]
    fn contents_derive_from_catalog_metadata() {
        let panel =
            TierPanel::from_entitlements(&entitlements_pro(), Tier::Free).with_contents(&catalog());
        assert_eq!(
            panel.contents.pro,
            vec![
                "chat.respond",
                "embed.text",
                "transcribe.audio",
                "vision.embed_image",
                "vision.extract_text"
            ]
        );
        assert_eq!(
            panel.contents.free,
            vec!["fs.watch", "native.dot_f32", "search.query"]
        );
    }

    /// A capability with no tier requirement never lands in the Pro
    /// column — the list can only promise what the registry registers.
    #[test]
    fn unlocked_capability_never_renders_pro() {
        let catalog = vec![CapabilityMetadata::new("search.query", "0.1.0", "free")];
        let contents = tier_contents(&catalog);
        assert!(contents.free.contains(&"search.query".to_string()));
        assert!(contents.pro.is_empty());
    }

    /// `SORYN_TIER=pro` on a machine with no license: settings say Pro,
    /// enforcement is free — the override label shows, and the panel
    /// still renders the free state.
    #[test]
    fn ci_override_is_labeled_not_hidden() {
        let panel =
            TierPanel::from_entitlements(&entitlements_free(FreeReason::NoLicenseFile), Tier::Pro);
        assert!(panel.is_ci_override());
        assert_eq!(panel.badge_label(), "Free tier (CI override)");
        assert!(panel.reason_line().is_some());
    }

    /// The reverse mismatch is not an override: the license won.
    #[test]
    fn settings_free_with_pro_license_is_not_an_override() {
        let panel = TierPanel::from_entitlements(&entitlements_pro(), Tier::Free);
        assert!(!panel.is_ci_override());
        assert_eq!(panel.badge_label(), "Pro");
    }

    /// The upgrade press's response states, each with its rendered line.
    #[test]
    fn checkout_outcome_states_render_honest_lines() {
        let mut panel =
            TierPanel::from_entitlements(&entitlements_free(FreeReason::NoLicenseFile), Tier::Free);
        assert_eq!(panel.upgrade_status_line(), None, "idle renders nothing");

        panel.checkout_opened(soryn_core::CheckoutOutcome::Opened);
        assert_eq!(panel.upgrade, UpgradeState::CheckoutOpened);
        let line = panel.upgrade_status_line().unwrap();
        assert!(line.contains("browser"), "{line}");
        assert!(line.contains("Import license"), "{line}");

        panel.checkout_opened(soryn_core::CheckoutOutcome::Failed(
            soryn_core::CheckoutError::NotConfigured,
        ));
        let line = panel.upgrade_status_line().unwrap();
        assert!(line.contains("could not be opened"), "{line}");
        assert!(line.contains("no checkout URL"), "{line}");
    }

    #[test]
    fn import_installed_flips_the_status_line_with_license_identity() {
        let mut panel =
            TierPanel::from_entitlements(&entitlements_free(FreeReason::NoLicenseFile), Tier::Free);
        panel.import_finished(&soryn_core::ImportOutcome::Installed {
            license_id: "0f8a6e2c-4b7d-4a1e-9c3f-2d5b8a7e6c4d".to_string(),
            expires_at: None,
        });
        let line = panel.upgrade_status_line().unwrap();
        assert!(line.contains("License 0f8a6e2c…"), "{line}");
        assert!(line.contains("Pro is enabled"), "{line}");
    }

    /// Every rejection renders typed, and every line carries the
    /// no-lockout promise: files and settings untouched.
    #[test]
    fn import_rejections_render_typed_with_data_safety() {
        let rejections = vec![
            soryn_core::ImportError::BadSignature,
            soryn_core::ImportError::Malformed("not json".to_string()),
            soryn_core::ImportError::Expired {
                expired_at: 1_760_000_000,
            },
            soryn_core::ImportError::NoPublicKey,
            soryn_core::ImportError::Write("disk full".to_string()),
            soryn_core::ImportError::BadPublicKey("zz".to_string()),
        ];
        for rejection in rejections {
            let mut panel = TierPanel::from_entitlements(
                &entitlements_free(FreeReason::NoLicenseFile),
                Tier::Free,
            );
            panel.import_finished(&soryn_core::ImportOutcome::Rejected(rejection.clone()));
            let line = panel.upgrade_status_line().unwrap();
            assert!(line.contains("not activated"), "{rejection:?} → {line}");
            assert!(
                line.contains("Your files and settings are untouched"),
                "{rejection:?} → {line}"
            );
            // The panel's tier display is unchanged by a rejection.
            assert!(matches!(panel.display, TierDisplay::Free { .. }));
        }
    }

    #[test]
    fn unreadable_pick_is_distinct_from_license_rejection() {
        let mut panel =
            TierPanel::from_entitlements(&entitlements_free(FreeReason::NoLicenseFile), Tier::Free);
        panel.import_unreadable("permission denied".to_string());
        let line = panel.upgrade_status_line().unwrap();
        assert!(line.contains("could not be read"), "{line}");
        assert!(!line.contains("not activated"), "{line}");
    }

    /// The upgrade press changes nothing but the action state — the
    /// tier display, contents, and settings tier are untouched.
    #[test]
    fn checkout_press_changes_nothing_else() {
        let mut panel =
            TierPanel::from_entitlements(&entitlements_free(FreeReason::NoLicenseFile), Tier::Free)
                .with_contents(&catalog());
        let before = panel.clone();
        panel.checkout_opened(soryn_core::CheckoutOutcome::Opened);
        assert_eq!(panel.display, before.display);
        assert_eq!(panel.contents, before.contents);
        assert_eq!(panel.settings_tier, before.settings_tier);
    }

    #[test]
    fn date_formatting_is_civil() {
        assert_eq!(format_date(0), "1970-01-01");
        assert_eq!(format_date(1_764_000_000), "2025-11-24");
        assert_eq!(format_date(1_900_000_000), "2030-03-17");
    }

    // --- Business display (D8.1) ---

    fn entitlements_business(seat: u32, seats: u32) -> Entitlements {
        Entitlements::from_license_state(&soryn_core::LicenseState::Business {
            license_id: "b7d4e8f1-2a3c-4d5e-8f90-1a2b3c4d5e6f".to_string(),
            expires_at: Some(1_900_000_000),
            seats,
            seat,
        })
    }

    #[test]
    fn business_entitlement_renders_business_badge_with_seat_identity() {
        let panel = TierPanel::from_entitlements(&entitlements_business(2, 5), Tier::Free);
        assert_eq!(panel.badge_label(), "Business");
        assert!(
            panel.reason_line().is_none(),
            "an activated license is not degraded"
        );
        let label = panel.license_label().unwrap();
        assert!(label.starts_with("License b7d4e8f1…"), "{label}");
        assert!(label.contains("seat 2 of 5"), "{label}");
        assert!(label.contains("renews 1900000000"), "{label}");
    }

    #[test]
    fn business_renders_perpetual_without_expiry() {
        let e = Entitlements::from_license_state(&soryn_core::LicenseState::Business {
            license_id: "b7d4e8f1-2a3c-4d5e-8f90-1a2b3c4d5e6f".to_string(),
            expires_at: None,
            seats: 3,
            seat: 1,
        });
        let label = TierPanel::from_entitlements(&e, Tier::Free)
            .license_label()
            .unwrap();
        assert!(label.contains("seat 1 of 3"), "{label}");
        assert!(label.contains("perpetual"), "{label}");
    }

    /// The two new seat-related free reasons render honest copy that
    /// names the cause and carries the no-lockout promise.
    #[test]
    fn seat_rejections_render_typed_with_data_safety() {
        for reason in [
            FreeReason::SeatNotActivated,
            FreeReason::SeatOutOfRange { seat: 4, seats: 3 },
        ] {
            let panel =
                TierPanel::from_entitlements(&entitlements_free(reason.clone()), Tier::Free);
            assert_eq!(panel.badge_label(), "Free tier", "{reason:?}");
            let line = panel.reason_line().unwrap();
            assert!(
                line.contains("Your files and settings are untouched"),
                "{reason:?} → {line}"
            );
            assert!(panel.license_label().is_none(), "{reason:?}");
        }
        let over = TierPanel::from_entitlements(
            &entitlements_free(FreeReason::SeatOutOfRange { seat: 4, seats: 3 }),
            Tier::Free,
        );
        assert!(
            over.reason_line().unwrap().contains("Seat 4"),
            "names the rejected seat"
        );
    }

    /// A Business license is not a `SORYN_TIER=pro` override: it earned
    /// the paid tier the same way a Pro license does.
    #[test]
    fn business_is_not_labeled_a_ci_override() {
        let panel = TierPanel::from_entitlements(&entitlements_business(1, 3), Tier::Pro);
        assert!(!panel.is_ci_override());
        assert_eq!(panel.badge_label(), "Business");
    }
}
