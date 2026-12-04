//! Plugin catalog panel state (D7.4): derives what the shell's catalog
//! surface shows from a verified [`PluginCatalogSnapshot`] — the backend
//! already refused to show an unverified listing, so this module only
//! reads what survived that gate.
//!
//! Pure view-model, widget-free — the iced projection lives in
//! `crate::shell`. Copy rules (the brief's honesty constraints): a
//! zero-config install says so plainly ("no catalog configured"), a
//! fetch or verification failure names the typed reason, an installed
//! plugin's row says the version actually on disk, and nothing promises
//! a plugin works — the panel lists what the signed manifest vouches
//! for and what the install gates verified.

use crate::backend::{PluginCatalogSnapshot, PluginInstallOutcome};
use soryn_plugins::CatalogEntry;

/// How the panel's last browse/refresh responded. Each state maps to a
/// visible line; nothing here fetches or installs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BrowseState {
    /// No catalog URL is configured — the zero-config state, honestly
    /// stated, not an error.
    #[default]
    ZeroConfig,
    /// A fetch/verify round is in flight.
    Loading,
    /// The signed manifest verified and its entries are live.
    Loaded {
        /// The catalog base URL the listing came from.
        url: String,
        /// The first-party publisher the manifest verified against —
        /// shown so the user knows whose catalog this is.
        publisher: String,
    },
    /// The browse failed; the typed reason renders in the panel.
    Failed(String),
}

/// How the last install press responded (D7.4). Per-plugin, keyed by
/// name, so two rows can show different outcomes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InstallState {
    /// Nothing pressed yet.
    #[default]
    Idle,
    /// An install for this plugin is in flight.
    InFlight,
    /// The install verified and landed. `updated` distinguishes a fresh
    /// install from an upgrade — the panel says which happened.
    Done { version: String, updated: bool },
    /// The install was refused at one of the gates; the typed reason
    /// renders in the row and the previous install (if any) is
    /// untouched.
    Failed(String),
}

/// The catalog panel's full state: the browse state, the snapshot it
/// produced, the filter draft, and per-plugin install outcomes.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CatalogPanel {
    pub browse: BrowseState,
    /// The verified snapshot; `None` until a browse succeeds. The
    /// panel never renders entries without one.
    pub snapshot: Option<PluginCatalogSnapshot>,
    /// The filter draft typed into the panel's search box. Matched
    /// case-insensitively against name, display name, and description.
    pub filter: String,
    /// Install outcome per plugin name. Absent = [`InstallState::Idle`].
    pub installs: std::collections::BTreeMap<String, InstallState>,
}

impl CatalogPanel {
    /// Derive the panel from a backend snapshot: zero-config and
    /// loaded states both flow through here — pure, so the unit tests
    /// target this one function.
    pub fn from_snapshot(snapshot: PluginCatalogSnapshot) -> Self {
        let browse = match snapshot.url.clone() {
            Some(url) => BrowseState::Loaded {
                url,
                publisher: "soryn-first-party".to_string(),
            },
            None => BrowseState::ZeroConfig,
        };
        Self {
            browse,
            snapshot: (snapshot.url.is_some()).then_some(snapshot),
            filter: String::new(),
            installs: std::collections::BTreeMap::new(),
        }
    }

    /// The panel's browse failed; render the typed reason.
    pub fn browse_failed(reason: String) -> Self {
        Self {
            browse: BrowseState::Failed(reason),
            ..Self::default()
        }
    }

    /// A browse round started (panel reopened or refresh pressed).
    pub fn browsing() -> Self {
        Self {
            browse: BrowseState::Loading,
            ..Self::default()
        }
    }

    /// The entries the panel shows now: the snapshot's list, filtered
    /// by the draft — case-insensitive substring over name, display
    /// name, and description. An empty filter shows everything, in
    /// manifest order (the manifest sorts by name; the panel does not
    /// re-sort).
    pub fn visible_entries(&self) -> Vec<&CatalogEntry> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        let needle = self.filter.trim().to_lowercase();
        snapshot
            .entries
            .iter()
            .filter(|entry| {
                needle.is_empty()
                    || entry.name.to_lowercase().contains(&needle)
                    || entry.display_name.to_lowercase().contains(&needle)
                    || entry.description.to_lowercase().contains(&needle)
            })
            .collect()
    }

    /// The installed version of a plugin, if the catalog put one on
    /// this machine — the row's "installed" line, read from the
    /// registry the install path wrote.
    pub fn installed_version(&self, name: &str) -> Option<&str> {
        self.snapshot
            .as_ref()?
            .installed
            .iter()
            .find(|installed| installed.name == name)
            .map(|installed| installed.version.as_str())
    }

    /// Whether a newer catalog version exists for an installed plugin
    /// — drives the "Update" vs "Install" label. Core compares, the
    /// panel only reports.
    pub fn update_available(&self, name: &str) -> bool {
        let Some(snapshot) = &self.snapshot else {
            return false;
        };
        let Some(installed) = snapshot.installed.iter().find(|i| i.name == name) else {
            return false;
        };
        snapshot
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .is_some_and(|entry| {
                soryn_plugins::compare_versions(&entry.version, &installed.version)
                    == std::cmp::Ordering::Greater
            })
    }

    /// The install state a row renders; absent means idle.
    pub fn install_state(&self, name: &str) -> InstallState {
        self.installs
            .get(name)
            .cloned()
            .unwrap_or(InstallState::Idle)
    }

    /// Record that an install press for `name` started.
    pub fn install_started(&mut self, name: &str) {
        self.installs
            .insert(name.to_string(), InstallState::InFlight);
    }

    /// Record an install press's outcome, good or failed.
    pub fn install_finished(&mut self, name: &str, outcome: &PluginInstallOutcome) {
        let state = match outcome {
            PluginInstallOutcome::Installed { version, .. } => InstallState::Done {
                version: version.clone(),
                updated: false,
            },
            PluginInstallOutcome::Updated { version, .. } => InstallState::Done {
                version: version.clone(),
                updated: true,
            },
        };
        self.installs.insert(name.to_string(), state);
        // The registry changed on disk — refresh the installed list
        // from the outcome rather than re-fetching: the record the
        // install wrote is authoritative and the panel should show it
        // immediately. (A full re-fetch is the Refresh button's job.)
        if let Some(snapshot) = &mut self.snapshot {
            if let Some(entry) = snapshot.entries.iter().find(|entry| entry.name == name) {
                let record = soryn_plugins::InstalledPlugin {
                    name: entry.name.clone(),
                    version: version_of(outcome),
                    package_sha256: entry.package_sha256.clone(),
                    publisher: "soryn-first-party".to_string(),
                    installed_at_unix: 0,
                };
                snapshot
                    .installed
                    .retain(|installed| installed.name != name);
                snapshot.installed.push(record);
            }
        }
    }

    /// Record a refused install; the reason renders in the row.
    pub fn install_failed(&mut self, name: &str, reason: String) {
        self.installs
            .insert(name.to_string(), InstallState::Failed(reason));
    }

    /// The filter draft changed.
    pub fn filter_changed(&mut self, draft: String) {
        self.filter = draft;
    }

    /// Whether reopening the panel should start a fresh browse: a
    /// failed read must retry on the next open, not stick forever —
    /// the typed failure is a state, not a verdict.
    pub fn should_rebrowse(&self) -> bool {
        matches!(self.browse, BrowseState::Failed(_))
    }

    /// The status line under the headline, if the browse state has
    /// something to say. `None` = nothing extra to render.
    pub fn status_line(&self) -> Option<String> {
        match &self.browse {
            BrowseState::ZeroConfig => Some(
                "No plugin catalog configured. Set `catalog_url` in soryn.toml \
                 (or SORYN_CATALOG_URL) to a static signed catalog."
                    .to_string(),
            ),
            BrowseState::Loading => Some("Fetching catalog…".to_string()),
            BrowseState::Loaded { url, .. } => Some(format!("Catalog: {url}")),
            BrowseState::Failed(reason) => Some(format!("Catalog failed: {reason}")),
        }
    }
}

/// The version an install outcome carries.
fn version_of(outcome: &PluginInstallOutcome) -> String {
    match outcome {
        PluginInstallOutcome::Installed { version, .. }
        | PluginInstallOutcome::Updated { version, .. } => version.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::PluginCatalogSnapshot;

    fn entry(name: &str, version: &str, description: &str) -> CatalogEntry {
        CatalogEntry {
            name: name.to_string(),
            display_name: format!("Display {name}"),
            description: description.to_string(),
            version: version.to_string(),
            package_sha256: "0".repeat(64),
            package_url: format!("./{name}.sorynplug"),
            signature_url: format!("./{name}.sorynplug.sig"),
        }
    }

    fn installed(name: &str, version: &str) -> soryn_plugins::InstalledPlugin {
        soryn_plugins::InstalledPlugin {
            name: name.to_string(),
            version: version.to_string(),
            package_sha256: "0".repeat(64),
            publisher: "soryn-first-party".to_string(),
            installed_at_unix: 0,
        }
    }

    fn snapshot(
        entries: Vec<CatalogEntry>,
        installed: Vec<soryn_plugins::InstalledPlugin>,
    ) -> PluginCatalogSnapshot {
        PluginCatalogSnapshot {
            entries,
            installed,
            url: Some("file:///srv/catalog".to_string()),
        }
    }

    #[test]
    fn zero_config_snapshot_is_the_honest_empty_state() {
        let panel = CatalogPanel::from_snapshot(PluginCatalogSnapshot {
            entries: Vec::new(),
            installed: Vec::new(),
            url: None,
        });
        assert_eq!(panel.browse, BrowseState::ZeroConfig);
        assert!(
            panel.snapshot.is_none(),
            "nothing renders without a listing"
        );
        assert!(panel.visible_entries().is_empty());
        assert!(panel
            .status_line()
            .expect("zero-config has a line")
            .contains("No plugin catalog configured"));
    }

    #[test]
    fn filter_is_case_insensitive_over_name_display_and_description() {
        let mut panel = CatalogPanel::from_snapshot(snapshot(
            vec![
                entry("dark-mode", "1.0.0", "toggles the scene"),
                entry("bulk-rename", "2.1.0", "renames files in bulk"),
            ],
            Vec::new(),
        ));

        panel.filter_changed("DARK".into());
        assert_eq!(panel.visible_entries().len(), 1);
        assert_eq!(panel.visible_entries()[0].name, "dark-mode");

        panel.filter_changed("IN BULK".into());
        assert_eq!(panel.visible_entries()[0].name, "bulk-rename");

        panel.filter_changed("  Bulk-Rename  ".into());
        assert_eq!(panel.visible_entries()[0].name, "bulk-rename");

        panel.filter_changed("zzz-no-match".into());
        assert!(panel.visible_entries().is_empty());

        panel.filter_changed("   ".into());
        assert_eq!(panel.visible_entries().len(), 2, "blank filter shows all");
    }

    #[test]
    fn installed_version_and_update_flag_read_from_the_registry() {
        let panel = CatalogPanel::from_snapshot(snapshot(
            vec![
                entry("demo", "1.1.0", "demo"),
                entry("stale", "0.9.0", "stale"),
            ],
            vec![installed("demo", "1.0.0"), installed("stale", "2.0.0")],
        ));
        assert_eq!(panel.installed_version("demo"), Some("1.0.0"));
        assert_eq!(panel.installed_version("absent"), None);
        assert!(panel.update_available("demo"), "1.0.0 < 1.1.0");
        assert!(
            !panel.update_available("stale"),
            "2.0.0 > 0.9.0 — no update"
        );
        assert!(
            !panel.update_available("absent"),
            "nothing installed, nothing to update"
        );
    }

    #[test]
    fn install_outcome_flows_into_state_and_registry_view() {
        let mut panel =
            CatalogPanel::from_snapshot(snapshot(vec![entry("demo", "1.1.0", "demo")], Vec::new()));
        assert_eq!(panel.install_state("demo"), InstallState::Idle);

        panel.install_started("demo");
        assert_eq!(panel.install_state("demo"), InstallState::InFlight);

        panel.install_finished(
            "demo",
            &PluginInstallOutcome::Installed {
                name: "demo".into(),
                version: "1.1.0".into(),
            },
        );
        assert_eq!(
            panel.install_state("demo"),
            InstallState::Done {
                version: "1.1.0".into(),
                updated: false
            }
        );
        assert_eq!(panel.installed_version("demo"), Some("1.1.0"));

        // An update press records the updated variant distinctly.
        panel.install_started("demo");
        panel.install_finished(
            "demo",
            &PluginInstallOutcome::Updated {
                name: "demo".into(),
                version: "1.2.0".into(),
            },
        );
        assert_eq!(
            panel.install_state("demo"),
            InstallState::Done {
                version: "1.2.0".into(),
                updated: true
            }
        );
    }

    #[test]
    fn failed_browse_and_failed_install_render_their_reasons() {
        let panel = CatalogPanel::browse_failed("catalog fetch file:///x: not found".into());
        assert_eq!(
            panel.browse,
            BrowseState::Failed("catalog fetch file:///x: not found".into())
        );
        assert!(panel
            .status_line()
            .expect("failure has a line")
            .contains("not found"));

        let mut panel =
            CatalogPanel::from_snapshot(snapshot(vec![entry("demo", "1.0.0", "demo")], Vec::new()));
        panel.install_failed("demo", "digest mismatch".into());
        assert_eq!(
            panel.install_state("demo"),
            InstallState::Failed("digest mismatch".into())
        );
    }
}
