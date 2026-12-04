//! Bulk pack sets (stage-8 D8.3): a curated set of signed plugins an
//! admin deploys across machines in one operation.
//!
//! # The set is the catalog artifact pair
//!
//! A bulk set is the same artifact pair the D7.4 marketplace catalog
//! serves — `catalog.json` (the signed listing) plus each member's
//! `.sorynplug` package and its publisher-signature sidecar — side-loaded
//! from a directory (`file://`-resolved) instead of fetched over HTTPS.
//! No new format, no second validator: the two-signature trust model
//! (listing signature vouches the *listing* is first-party; each
//! package's publisher signature vouches its own bytes) applies verbatim.
//!
//! # No unsigned bulk path
//!
//! Admin convenience is a distribution shape, not a trust boundary. Every
//! member's publisher signature is verified before anything is written,
//! the same gates a single catalog install runs, and the set listing
//! itself must verify against the trust store — a bulk operation never
//! widens who may sign code that runs in-process.
//!
//! # Verify-all, then commit
//!
//! The bulk ordering is the acceptance rule: every member is fetched and
//! fully verified **in memory first** — digest, structure, publisher
//! signature, identity agreement — and only when the *whole* set verifies
//! does the install write begin. A set containing one tampered member is
//! rejected typed (naming the member and the gate it failed) with the
//! plugin directory byte-identical to before the call: no partial
//! installs from a failed verification. (An I/O failure during the
//! commit phase is a different failure class — disk, not trust — and
//! leaves the per-member atomicity of [`install_from_catalog`], not a
//! half-verified state.)

use std::path::Path;

use crate::catalog::{
    fetch_entry_package, fetch_verified_catalog, install_from_catalog, read_installed,
    CatalogFetcher, InstallOutcome,
};
use crate::error::PluginError;
use crate::signature::PublisherTrustStore;

/// Reject an empty bulk set: an admin provisioning zero packs is a
/// provisioning mistake, not a quiet success — the marketplace catalog
/// may honestly list nothing, a bulk deployment may not silently no-op.
const MIN_BULK_MEMBERS: usize = 1;

/// A bulk install's per-member result, in manifest (name) order.
#[derive(Debug, Clone, PartialEq)]
pub struct BulkInstallReport {
    /// One outcome per member, manifest order.
    pub installed: Vec<InstallOutcome>,
}

impl BulkInstallReport {
    /// How many members were fresh installs (not updates).
    pub fn fresh_installs(&self) -> usize {
        self.installed.iter().filter(|o| !o.updated).count()
    }

    /// How many members replaced an existing version.
    pub fn updates(&self) -> usize {
        self.installed.iter().filter(|o| o.updated).count()
    }
}

/// Bulk-install every member of a side-loaded pack set.
///
/// `base_url` resolves the set directory (a local path or `file://`
/// URL — the [`crate::catalog::FileCatalogFetcher`] shape; an `https://`
/// set works identically through the same doors). Every member is
/// verified in memory before the first write, per the module header.
///
/// The injected clock is one read for the whole set: a bulk deployment
/// is one administrative action, not one-per-member user actions.
pub fn install_bulk_set(
    base_url: &str,
    fetcher: &dyn CatalogFetcher,
    trusted: &PublisherTrustStore,
    plugin_dir: &Path,
    now_unix: u64,
) -> Result<BulkInstallReport, PluginError> {
    // Gate A: the listing itself — signature over the exact manifest
    // bytes, then structural validation. A set the app cannot vouch for
    // is not a pack set.
    let manifest = fetch_verified_catalog(base_url, fetcher, trusted)?;

    // Gate B: set sanity. A duplicate name would make "install every
    // member" ambiguous — which bytes own the identity? — and the
    // ambiguity is resolved typed, before any fetch.
    let mut seen = std::collections::BTreeSet::new();
    for entry in &manifest.plugins {
        if !seen.insert(entry.name.as_str()) {
            return Err(PluginError::Bulk(format!(
                "bulk set lists plugin '{}' more than once",
                entry.name
            )));
        }
    }
    if manifest.plugins.len() < MIN_BULK_MEMBERS {
        return Err(PluginError::Bulk(
            "bulk set lists no packs — deploy a set with at least one member".into(),
        ));
    }

    // Phase 1 — verify every member, in memory only. No file under
    // `plugin_dir` is touched here: a failed member must leave the
    // directory byte-identical, so no member is installed until all
    // members have verified. Each per-member failure carries the
    // member's name around the typed gate error so the report says
    // *which* pack failed *which* gate.
    let mut verified = Vec::with_capacity(manifest.plugins.len());
    for entry in &manifest.plugins {
        let (package, sig) = fetch_entry_package(base_url, entry, fetcher).map_err(|err| {
            PluginError::BulkMemberRejected {
                name: entry.name.clone(),
                error: Box::new(err),
            }
        })?;
        // The gates are one shared implementation: verify_entry_gates
        // is the pure gate sequence install_from_catalog runs before
        // its write — bulk verifies through it so the two paths cannot
        // drift into divergent gate orders, and writes nothing.
        crate::catalog::verify_entry_gates(entry, &package, Some(&sig), trusted).map_err(
            |err| PluginError::BulkMemberRejected {
                name: entry.name.clone(),
                error: Box::new(err),
            },
        )?;
        verified.push((entry, package, sig));
    }

    // Phase 2 — commit. Every member already passed every gate; the
    // installs run through the same [`install_from_catalog`] path a
    // single catalog install takes (atomic per member, registry
    // rewritten whole), so a bulk-installed pack is byte-for-byte the
    // artifact a user-installed one is.
    let mut installed = Vec::with_capacity(verified.len());
    for (entry, package, sig) in &verified {
        installed.push(install_from_catalog(
            entry,
            package,
            Some(sig),
            trusted,
            plugin_dir,
            now_unix,
        )?);
    }

    // Sanity, not trust: the registry must agree with what was just
    // committed. A mismatch here is an internal invariant break, surfaced
    // typed rather than silently ignored.
    let registry = read_installed(plugin_dir)?;
    if registry.len() < installed.len() {
        return Err(PluginError::Bulk(format!(
            "installed registry records {} plugins after committing {} bulk members",
            registry.len(),
            installed.len()
        )));
    }

    Ok(BulkInstallReport { installed })
}
