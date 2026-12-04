//! The in-app plugin catalog (stage-7 D7.4): browse, search, install,
//! update — over a static signed manifest.
//!
//! The catalog is one artifact pair, mirroring the D7.2 package/sidecar
//! shape: a canonical-JSON [`CatalogManifest`] plus an Ed25519 signature
//! sidecar over its exact bytes (`catalog.sig`). The manifest lists what
//! is available; the signature vouches that the *listing* is first-party.
//! Each listed package carries its own D7.2 publisher signature, verified
//! at install time over its own bytes. Two independent signatures, two
//! different trusts: a compromised distribution host can serve neither a
//! tampered listing nor a swapped package without failing one of the two.
//!
//! The install pipeline's order is the acceptance criterion (0.2 spec:
//! "Catalog install path verifies signature before writing to the plugin
//! directory"), so the order is enforced in one function,
//! [`install_from_catalog`]: digest → structural parse → publisher
//! signature → identity agreement → atomic write → registry update. A
//! failure on any gate ends the install with the plugin directory
//! byte-identical to before the call.
//!
//! # Network boundary
//!
//! Fetching is a one-method trait, [`CatalogFetcher`]. The default build
//! compiles no HTTP client at all — the D5.6 `download`-feature rule;
//! `catalog-download` gates the HTTPS fetcher. The catalog read is the
//! product's one documented network touch: request targets come from the
//! signed manifest and configuration only, never from observing the user,
//! and nothing here reads or transmits user data.
//!
//! # Paths
//!
//! The plugin directory follows the config-path discovery shape:
//! `SORYN_PLUGIN_DIR` when set, else an exe-adjacent `plugins/`, else the
//! working directory's `plugins/`. It is created on first install, not at
//! boot — a fresh install has no plugin directory and that is the
//! zero-config state, not an error.

use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::PluginError;
use crate::package::{parse_package, PACKAGE_EXTENSION};
use crate::signature::{parse_signature, verify_package, PackageSignature, PublisherTrustStore};

/// The catalog manifest's format version. Bump on any layout change;
/// readers reject other versions typed rather than guessing — the
/// package format's versioning discipline applied to the catalog.
pub const CATALOG_FORMAT_VERSION: u32 = 1;

/// The catalog manifest's conventional filename.
pub const CATALOG_FILE: &str = "catalog.json";

/// The catalog signature sidecar's conventional filename.
pub const CATALOG_SIGNATURE_FILE: &str = "catalog.sig";

/// The installed-plugin registry's filename, inside the plugin directory.
pub const INSTALLED_FILE: &str = "installed.json";

/// Env override for the whole plugin directory — CI and tests point at
/// an explicit path that way (the `SORYN_CONFIG` precedent).
pub const PLUGIN_DIR_ENV: &str = "SORYN_PLUGIN_DIR";

/// Env override for the catalog URL — the CI counterpart of the
/// settings key, the `SORYN_CHECKOUT_URL` pattern.
pub const CATALOG_URL_ENV: &str = "SORYN_CATALOG_URL";

/// One listing in the catalog manifest: what the plugin is, where its
/// package lives, and the digests that make every fetch verifiable.
///
/// Serialized with serde's canonical struct field order — the same
/// convention as the package header, so a signed manifest's bytes are
/// reproducible from the same logical content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    /// The plugin's manifest name — the install identity. Equal to the
    /// packed manifest's `name`; re-checked at install time.
    pub name: String,
    /// Human display name for the panel.
    pub display_name: String,
    /// One-line description for the panel.
    pub description: String,
    /// The packed manifest's version, for update comparison.
    pub version: String,
    /// SHA-256 (lowercase hex) of the exact `.sorynplug` bytes — the
    /// same content-addressing the review pipeline's submission ids use.
    pub package_sha256: String,
    /// Where the package bytes come from: an https URL on the default
    /// fetcher, a path or `file://` URL when a source resolves relatively.
    pub package_url: String,
    /// Where the package's D7.2 signature sidecar comes from, so an
    /// install verifies without a second fetch contract.
    pub signature_url: String,
}

/// The catalog manifest: the static, signed listing the marketplace
/// serves. No entry here is fetched unless the user asks for it by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogManifest {
    /// Format version, rejected typed when unknown.
    pub format_version: u32,
    /// Entries in name order.
    pub plugins: Vec<CatalogEntry>,
}

impl CatalogManifest {
    /// Look up an entry by plugin name.
    pub fn entry(&self, name: &str) -> Option<&CatalogEntry> {
        self.plugins.iter().find(|entry| entry.name == name)
    }

    /// Structural validation: every entry carries a name, a
    /// well-formed SHA-256 digest, and non-empty URLs. Caught at parse
    /// time so a typo'd digest fails before any byte is fetched — the
    /// D5.6 manifest-validation rule.
    pub fn validate(&self) -> Result<(), PluginError> {
        if self.format_version != CATALOG_FORMAT_VERSION {
            return Err(PluginError::CatalogVersion {
                found: self.format_version,
                supported: CATALOG_FORMAT_VERSION,
            });
        }
        for entry in &self.plugins {
            if entry.name.trim().is_empty() {
                return Err(PluginError::Catalog("catalog entry with empty name".into()));
            }
            if entry.display_name.trim().is_empty() {
                return Err(PluginError::Catalog(format!(
                    "catalog entry '{}' has an empty display_name",
                    entry.name
                )));
            }
            validate_sha256(&entry.package_sha256)?;
            if entry.package_url.trim().is_empty() {
                return Err(PluginError::Catalog(format!(
                    "catalog entry '{}' has an empty package_url",
                    entry.name
                )));
            }
            if entry.signature_url.trim().is_empty() {
                return Err(PluginError::Catalog(format!(
                    "catalog entry '{}' has an empty signature_url",
                    entry.name
                )));
            }
        }
        Ok(())
    }
}

/// Parse catalog manifest bytes without verifying anything: JSON shape,
/// format version, and per-entry structure are checked here.
pub fn parse_catalog(bytes: &[u8]) -> Result<CatalogManifest, PluginError> {
    let manifest: CatalogManifest = serde_json::from_slice(bytes).map_err(|err| {
        PluginError::Catalog(format!("catalog manifest is not valid JSON: {err}"))
    })?;
    manifest.validate()?;
    Ok(manifest)
}

/// Sign exact catalog manifest bytes, producing the sidecar
/// [`verify_catalog`] consumes. Same Ed25519 stack and sidecar shape as
/// package signing — the shipped app never signs.
pub fn sign_catalog(bytes: &[u8], key: &ed25519_dalek::SigningKey) -> PackageSignature {
    crate::signature::sign_package(bytes, key)
}

/// Verify a catalog manifest against its sidecar and a trust store.
///
/// The same order as package verification, load-bearing for the same
/// reason: cryptographic verification over the exact bytes first, trust
/// lookup second — so a cryptographic failure and an unknown catalog
/// signer stay distinct typed errors.
pub fn verify_catalog(
    manifest_bytes: &[u8],
    sig: &PackageSignature,
    trusted: &PublisherTrustStore,
) -> Result<String, PluginError> {
    verify_package(manifest_bytes, sig, trusted)
}

/// Parse the catalog sidecar's bytes.
pub fn parse_catalog_signature(bytes: &[u8]) -> Result<PackageSignature, PluginError> {
    parse_signature(bytes)
}

/// A plugin recorded as installed in the plugin directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPlugin {
    /// Plugin identity — the install identity, from the manifest.
    pub name: String,
    /// Installed version, from the manifest.
    pub version: String,
    /// SHA-256 (hex) of the installed package's exact bytes.
    pub package_sha256: String,
    /// The trusted publisher id whose signature the install verified.
    pub publisher: String,
    /// Install time, Unix seconds. Wall-clock reads at install are a
    /// user action, not a test; the caller injects the clock.
    pub installed_at_unix: u64,
}

/// The result of a successful catalog install.
#[derive(Debug, Clone, PartialEq)]
pub struct InstallOutcome {
    /// The validated, installed manifest.
    pub manifest: crate::manifest::PluginManifest,
    /// The registry record written alongside the install.
    pub record: InstalledPlugin,
    /// Whether this install replaced an existing version of the plugin.
    pub updated: bool,
}

/// The verification gates a catalog install runs before any write —
/// digest → structural parse → publisher signature → identity
/// agreement — extracted so the bulk path (D8.3) and the single install
/// path cannot drift into divergent gate orders. Pure: bytes in,
/// publisher id out, no disk access. Returns the trusted publisher id
/// the install record should carry.
pub fn verify_entry_gates(
    entry: &CatalogEntry,
    package_bytes: &[u8],
    sig_bytes: Option<&[u8]>,
    trusted: &PublisherTrustStore,
) -> Result<String, PluginError> {
    // Gate 0: the entry name is the install path — a hostile listing
    // must not be able to turn it into a traversal.
    validate_install_name(&entry.name)?;

    // Gate 1: digest — a CDN swap check that runs before anything else.
    let digest = sha256_hex(package_bytes);
    if !digest_eq(&digest, &entry.package_sha256) {
        return Err(PluginError::CatalogDigestMismatch {
            expected: entry.package_sha256.clone(),
            found: digest,
        });
    }

    // Gate 2: structure — the D7.1 format, version included.
    let package = parse_package(package_bytes)?;

    // Gate 3: publisher signature — before any write, per the 0.2 spec's
    // D7.4 acceptance criterion.
    let sig = match sig_bytes {
        Some(bytes) => parse_signature(bytes)?,
        None => return Err(PluginError::CatalogUnsigned),
    };
    let publisher = verify_package(package_bytes, &sig, trusted)?;

    // Gate 4: identity agreement — entry and package must name the same
    // plugin at the same version.
    if package.metadata.name != entry.name || package.metadata.plugin_version != entry.version {
        return Err(PluginError::CatalogIdentityMismatch {
            expected_name: entry.name.clone(),
            expected_version: entry.version.clone(),
            found_name: package.metadata.name.clone(),
            found_version: package.metadata.plugin_version.clone(),
        });
    }
    Ok(publisher)
}

/// Install a catalog entry. Every argument is bytes or paths already
/// resolved by the caller — this function never fetches.
///
/// The gate order is the acceptance criterion, enforced in one sequence:
/// the four verification gates of [`verify_entry_gates`], then the
/// write-phase gates:
///
/// 5. **Atomic write** — unpack to a temp directory, rename into place;
///    a failure never leaves a half-install (the D5.6 temp-then-move
///    rule applied to plugins).
/// 6. **Registry update** — `installed.json` records the install.
#[allow(clippy::too_many_arguments)]
pub fn install_from_catalog(
    entry: &CatalogEntry,
    package_bytes: &[u8],
    sig_bytes: Option<&[u8]>,
    trusted: &PublisherTrustStore,
    plugin_dir: &Path,
    now_unix: u64,
) -> Result<InstallOutcome, PluginError> {
    let digest = sha256_hex(package_bytes);
    let publisher = verify_entry_gates(entry, package_bytes, sig_bytes, trusted)?;

    // Gate 5: atomic install. Unpack to a temp directory, swap into
    // place, then store the package bytes and sidecar beside the
    // unpacked tree — update comparison and re-verification read them.
    std::fs::create_dir_all(plugin_dir)
        .map_err(catalog_io("create plugin directory", plugin_dir))?;
    let target = plugin_dir.join(&entry.name);
    let temp = plugin_dir.join(format!(".{}.installing", entry.name));
    let _ = std::fs::remove_dir_all(&temp);
    let installed = crate::package::unpack_plugin(package_bytes, &temp).inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&temp);
    })?;
    let package_copy = temp.join(format!("{}.{PACKAGE_EXTENSION}", entry.name));
    std::fs::write(&package_copy, package_bytes)
        .map_err(catalog_io("store package", &package_copy))?;
    let sig_copy = temp.join(crate::signature::signature_sidecar_name(&format!(
        "{0}.{PACKAGE_EXTENSION}",
        entry.name
    )));
    std::fs::write(&sig_copy, sig_bytes.unwrap_or_default())
        .map_err(catalog_io("store sidecar", &sig_copy))?;

    // The swap: rename the old install aside, move the new one in,
    // remove the old. Any failure between renames restores the previous
    // version rather than leaving a half-install.
    let old = plugin_dir.join(format!(".{}.previous", entry.name));
    let _ = std::fs::remove_dir_all(&old);
    let updated = target.exists();
    if updated {
        std::fs::rename(&target, &old)
            .map_err(catalog_io("move previous install aside", &target))?;
    }
    if let Err(err) = std::fs::rename(&temp, &target) {
        // Restore: the previous version is still the installed one.
        if updated {
            let _ = std::fs::rename(&old, &target);
        }
        let _ = std::fs::remove_dir_all(&temp);
        return Err(catalog_io("move install into place", &target)(err));
    }
    let _ = std::fs::remove_dir_all(&old);

    // Gate 6: the installed registry — name-ordered, one record per
    // plugin, rewritten whole on every change.
    let record = InstalledPlugin {
        name: entry.name.clone(),
        version: installed.version.clone(),
        package_sha256: digest,
        publisher,
        installed_at_unix: now_unix,
    };
    let mut installed_list = read_installed(plugin_dir)?;
    installed_list.retain(|plugin| plugin.name != record.name);
    installed_list.push(record.clone());
    installed_list.sort_by(|a, b| a.name.cmp(&b.name));
    write_installed(plugin_dir, &installed_list)?;

    Ok(InstallOutcome {
        manifest: installed,
        record,
        updated,
    })
}

/// Remove an installed plugin: its directory and its registry record.
/// Never touches anything the plugin created under its grants — the
/// manifest's grants govern that, not the catalog.
pub fn uninstall_plugin(name: &str, plugin_dir: &Path) -> Result<(), PluginError> {
    let target = plugin_dir.join(name);
    if !target.exists() {
        return Err(PluginError::Catalog(format!(
            "plugin '{name}' is not installed"
        )));
    }
    std::fs::remove_dir_all(&target).map_err(catalog_io("remove plugin", &target))?;
    let mut installed_list = read_installed(plugin_dir)?;
    installed_list.retain(|plugin| plugin.name != name);
    write_installed(plugin_dir, &installed_list)?;
    Ok(())
}

/// The installed-plugin registry as of now: name-ordered. An absent
/// registry file is the zero-config state — an empty list, not an error.
pub fn read_installed(plugin_dir: &Path) -> Result<Vec<InstalledPlugin>, PluginError> {
    let path = plugin_dir.join(INSTALLED_FILE);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let bytes = std::fs::read(&path).map_err(catalog_io("read installed registry", &path))?;
    let installed: Vec<InstalledPlugin> = serde_json::from_slice(&bytes).map_err(|err| {
        PluginError::Catalog(format!(
            "{} is not a valid installed registry: {err}",
            path.display()
        ))
    })?;
    Ok(installed)
}

fn write_installed(plugin_dir: &Path, installed: &[InstalledPlugin]) -> Result<(), PluginError> {
    let path = plugin_dir.join(INSTALLED_FILE);
    let mut bytes = serde_json::to_vec_pretty(installed).map_err(|err| {
        PluginError::Catalog(format!("installed registry failed to serialize: {err}"))
    })?;
    bytes.push(b'\n');
    std::fs::write(&path, bytes).map_err(catalog_io("write installed registry", &path))
}

/// The plugin directory: `SORYN_PLUGIN_DIR` when set, else an
/// exe-adjacent `plugins/`, else the working directory's `plugins/` —
/// the config-path discovery shape, one convention for all deploy paths.
pub fn default_plugin_dir() -> PathBuf {
    if let Some(explicit) = std::env::var_os(PLUGIN_DIR_ENV) {
        return PathBuf::from(explicit);
    }
    if let Ok(exe) = std::env::current_exe() {
        let exe_adjacent = exe.parent().unwrap_or(Path::new(".")).join("plugins");
        if exe_adjacent.exists() {
            return exe_adjacent;
        }
    }
    PathBuf::from("plugins")
}

/// Where bytes come from: the catalog read is the product's one
/// documented network touch, and this trait is its only door. The
/// default build compiles no network client at all; request targets
/// come from the signed manifest and configuration only.
pub trait CatalogFetcher {
    /// Fetch the bytes at `url`, typed on every failure.
    fn fetch(&self, url: &str) -> Result<Vec<u8>, PluginError>;
}

/// Fetch from local paths and `file://` URLs. No network, ever — the
/// default install, CI fixtures, and static-manifest deployments.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileCatalogFetcher;

impl CatalogFetcher for FileCatalogFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, PluginError> {
        let path = strip_file_scheme(url);
        std::fs::read(&path).map_err(catalog_io("fetch", &path))
    }
}

/// Fetch over HTTPS, compiled only behind the `catalog-download`
/// feature. Same door as [`FileCatalogFetcher`], one wall over: rustls
/// (no openssl), redirects followed, no streaming — a catalog artifact
/// is a bounded file, read into memory and verified before use.
#[cfg(feature = "catalog-download")]
#[derive(Debug, Clone, Copy, Default)]
pub struct HttpsCatalogFetcher;

#[cfg(feature = "catalog-download")]
impl CatalogFetcher for HttpsCatalogFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, PluginError> {
        // A non-https target is a configuration error, not a runtime
        // surprise: the one network touch stays encrypted.
        if !url.starts_with("https://") {
            return Err(PluginError::Catalog(format!(
                "catalog fetch requires an https:// URL, got {url}"
            )));
        }
        let response = reqwest::blocking::get(url)
            .map_err(|err| PluginError::Catalog(format!("catalog fetch {url} failed: {err}")))?;
        if !response.status().is_success() {
            return Err(PluginError::Catalog(format!(
                "catalog fetch {url}: HTTP {}",
                response.status()
            )));
        }
        response
            .bytes()
            .map(|bytes| bytes.to_vec())
            .map_err(|err| PluginError::Catalog(format!("catalog read {url} failed: {err}")))
    }
}

/// The catalog URL for this install: `SORYN_CATALOG_URL` when set, else
/// the settings store's `catalog_url` value. `None` is the zero-config
/// state — the panel says so honestly; it is not an error path.
pub fn catalog_url(settings_value: Option<&str>) -> Option<String> {
    catalog_url_resolved(settings_value, |name| std::env::var(name).ok())
}

/// Resolve one artifact against the catalog's base URL. An absolute
/// artifact URL is used as-is (a CDN entry, or a self-hosted catalog
/// whose packages live elsewhere); a relative one joins the base —
/// `./name.sorynplug` style, the shape `sign_catalog` fixtures emit.
fn join_catalog_url(base: &str, artifact: &str) -> String {
    let artifact = artifact.trim();
    if artifact.starts_with("http://")
        || artifact.starts_with("https://")
        || artifact.starts_with("file://")
    {
        return artifact.to_string();
    }
    let base = base.trim_end_matches('/');
    let rel = artifact.trim_start_matches("./").trim_start_matches('/');
    format!("{base}/{rel}")
}

/// The fetcher a URL gets: `file://` targets and local paths read from
/// disk; `https://` gets the network door — which exists only when the
/// `catalog-download` feature is compiled. An https target in a build
/// without the feature is a typed error, not a silent empty result:
/// the honest failure says the build cannot fetch, and how to get one
/// that can.
pub fn fetcher_for_url(url: &str) -> Result<Box<dyn CatalogFetcher>, PluginError> {
    if url.starts_with("https://") {
        #[cfg(feature = "catalog-download")]
        return Ok(Box::new(HttpsCatalogFetcher));
        #[cfg(not(feature = "catalog-download"))]
        return Err(PluginError::Catalog(
            "https catalog requires the catalog-download build feature; configure a \
             file:// catalog URL or install a build with catalog-download enabled"
                .into(),
        ));
    }
    Ok(Box::new(FileCatalogFetcher))
}

/// Fetch, parse, and verify the catalog manifest from its base URL:
/// manifest bytes, sidecar bytes, signature verification against the
/// trust store (cryptographic check first, trust lookup second — the
/// package-verification order), then structural validation. A catalog
/// the app cannot vouch for never becomes a listing.
pub fn fetch_verified_catalog(
    base_url: &str,
    fetcher: &dyn CatalogFetcher,
    trusted: &PublisherTrustStore,
) -> Result<CatalogManifest, PluginError> {
    let manifest_bytes = fetcher.fetch(&join_catalog_url(base_url, CATALOG_FILE))?;
    let sig_bytes = fetcher.fetch(&join_catalog_url(base_url, CATALOG_SIGNATURE_FILE))?;
    let sig = parse_catalog_signature(&sig_bytes)?;
    verify_catalog(&manifest_bytes, &sig, trusted)?;
    parse_catalog(&manifest_bytes)
}

/// Fetch one entry's package bytes and its signature sidecar, resolved
/// against the catalog base. Read-only — verification is not done here;
/// the install gate owns it, because a fetched package is not an
/// installed one and the two checks must not merge.
pub fn fetch_entry_package(
    base_url: &str,
    entry: &CatalogEntry,
    fetcher: &dyn CatalogFetcher,
) -> Result<(Vec<u8>, Vec<u8>), PluginError> {
    let package = fetcher.fetch(&join_catalog_url(base_url, &entry.package_url))?;
    let sig = fetcher.fetch(&join_catalog_url(base_url, &entry.signature_url))?;
    Ok((package, sig))
}

/// Pure core of [`catalog_url`] with the env read injected — the
/// `Settings::resolve` pattern: process-env reads stay out of tests.
pub fn catalog_url_resolved(
    settings_value: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(env_value) = env(CATALOG_URL_ENV) {
        let trimmed = env_value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    settings_value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Compare two dotted version strings segment by segment, numerically
/// where both segments parse as integers, lexically otherwise. Missing
/// segments count as zero (`1.2` < `1.2.0` is false — they are equal —
/// and `1.2` < `1.2.1`). Never `cmp` on strings: `1.10.0` would sort
/// before `1.2.0`.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let mut left = a.trim().split('.');
    let mut right = b.trim().split('.');
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (segment, None) => {
                return ordering_of_zero(segment);
            }
            (None, segment) => {
                return ordering_of_zero(segment).reverse();
            }
            (Some(left), Some(right)) => {
                let order = match (left.trim().parse::<u64>(), right.trim().parse::<u64>()) {
                    (Ok(l), Ok(r)) => l.cmp(&r),
                    // Non-numeric segments compare lexically, stable and
                    // predictable (`1.0.beta` < `1.0.rc`).
                    _ => left.trim().cmp(right.trim()),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

fn ordering_of_zero(segment: Option<&str>) -> Ordering {
    // A version with extra trailing segments: `1.2.0` vs `1.2` — the
    // missing segment is zero, so only a nonzero remainder orders.
    match segment.map(str::trim).map(str::parse::<u64>) {
        Some(Ok(0)) | None => Ordering::Equal,
        _ => Ordering::Greater,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Digest comparison normalized to lowercase hex, so a manifest that
/// spells its digest in uppercase still matches — the *content* is the
/// identity, not the spelling.
fn digest_eq(found: &str, expected: &str) -> bool {
    found.eq_ignore_ascii_case(expected.trim())
}

fn validate_sha256(hex_digest: &str) -> Result<(), PluginError> {
    let trimmed = hex_digest.trim();
    let is_hex = !trimmed.is_empty()
        && trimmed.len() == 64
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f' | b'A'..=b'F'));
    if is_hex {
        Ok(())
    } else {
        Err(PluginError::Catalog(format!(
            "catalog digest '{trimmed}' is not a 64-char hex SHA-256"
        )))
    }
}

fn strip_file_scheme(url: &str) -> PathBuf {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("file://") {
        // Windows file URLs keep a drive component (`file:///C:/...`);
        // a leading slash before the drive letter is not part of it.
        let stripped = rest.trim_start_matches('/');
        if stripped.len() >= 2 && stripped.as_bytes()[1] == b':' {
            return PathBuf::from(stripped);
        }
        return PathBuf::from(format!("/{stripped}"));
    }
    PathBuf::from(trimmed)
}

fn catalog_io<'a>(what: &'a str, path: &'a Path) -> impl Fn(std::io::Error) -> PluginError + 'a {
    move |err| PluginError::Catalog(format!("failed to {what} {}: {err}", path.display()))
}

/// Reject any destination path that escapes the plugin directory or
/// hides a component — the install target is always `<plugin_dir>/<name>`
/// with `<name>` a manifest-validated plugin name, but the check is
/// cheap and load-bearing: it keeps a hostile catalog entry name from
/// turning the install target into a traversal.
pub(crate) fn validate_install_name(name: &str) -> Result<(), PluginError> {
    let path = Path::new(name);
    let safe = path.components().count() == 1
        && !name.contains(['/', '\\'])
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        && name != "."
        && name != "..";
    if safe {
        Ok(())
    } else {
        Err(PluginError::Catalog(format!(
            "catalog entry name '{name}' is not a plain plugin name"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::PluginManifest;
    use crate::signature::{classify_package, PackageTrust};

    fn dev_signing_key() -> ed25519_dalek::SigningKey {
        crate::review_store::load_signing_key(Path::new("dev-keys/dev-signing-key.hex"))
            .expect("dev key loads in-repo")
    }

    fn dev_trust_store() -> PublisherTrustStore {
        let key = dev_signing_key();
        crate::review_store::trust_store_for(
            &crate::review_store::public_key_hex(&key),
            "soryn-first-party",
        )
        .expect("trust store builds")
    }

    /// A minimal but valid plugin directory, packed with the real D7.1
    /// packer — the fixtures are real packages, not hand-rolled bytes.
    fn plugin_dir_fixture(root: &Path, name: &str, version: &str) -> PathBuf {
        let dir = root.join(format!("src-{name}"));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("plugin.toml"),
            format!(
                "name = \"{name}\"\nversion = \"{version}\"\n\
                 description = \"catalog test plugin\"\n"
            ),
        )
        .expect("manifest");
        std::fs::write(dir.join("plugin.rhai"), "print(\"hi\");").expect("script");
        dir
    }

    fn pack(dir: &Path) -> Vec<u8> {
        crate::package::pack_verified(dir).expect("packs")
    }

    fn catalog_entry_for(name: &str, version: &str, bytes: &[u8]) -> CatalogEntry {
        CatalogEntry {
            name: name.to_string(),
            display_name: format!("Display {name}"),
            description: "a test plugin".to_string(),
            version: version.to_string(),
            package_sha256: sha256_hex(bytes),
            package_url: format!("./{name}.sorynplug"),
            signature_url: format!("./{name}.sorynplug.sig"),
        }
    }

    fn install_ok(root: &Path, _name: &str, bytes: &[u8], entry: &CatalogEntry) -> InstallOutcome {
        let sig = crate::signature::sign_package(bytes, &dev_signing_key());
        let sig_bytes = serde_json::to_vec(&sig).expect("sidecar serializes");
        install_from_catalog(
            entry,
            bytes,
            Some(&sig_bytes),
            &dev_trust_store(),
            &root.join("plugins"),
            1_700_000_000,
        )
        .expect("installs")
    }

    // --- manifest format ---

    #[test]
    fn catalog_manifest_round_trips_and_validates() {
        let manifest = CatalogManifest {
            format_version: CATALOG_FORMAT_VERSION,
            plugins: vec![CatalogEntry {
                name: "demo".into(),
                display_name: "Demo".into(),
                description: "d".into(),
                version: "1.0.0".into(),
                package_sha256: "a".repeat(64),
                package_url: "./demo.sorynplug".into(),
                signature_url: "./demo.sorynplug.sig".into(),
            }],
        };
        let bytes = serde_json::to_vec(&manifest).expect("serializes");
        let parsed = parse_catalog(&bytes).expect("parses");
        assert_eq!(parsed, manifest);
        assert_eq!(
            parsed.entry("demo").map(|e| e.version.as_str()),
            Some("1.0.0")
        );
    }

    #[test]
    fn unknown_catalog_format_version_is_typed() {
        let bytes = br#"{"format_version":999,"plugins":[]}"#;
        let err = parse_catalog(bytes).expect_err("rejected");
        assert_eq!(err.kind(), "catalog_version");
        assert!(matches!(err, PluginError::CatalogVersion { .. }));
    }

    #[test]
    fn catalog_validation_rejects_bad_digests_and_empty_fields() {
        let mut manifest = CatalogManifest {
            format_version: CATALOG_FORMAT_VERSION,
            plugins: vec![CatalogEntry {
                name: "demo".into(),
                display_name: "Demo".into(),
                description: "d".into(),
                version: "1.0.0".into(),
                package_sha256: "nothex".into(),
                package_url: "./demo.sorynplug".into(),
                signature_url: "./demo.sorynplug.sig".into(),
            }],
        };
        assert!(parse_catalog(&serde_json::to_vec(&manifest).unwrap())
            .err()
            .map(|e| e.kind() == "catalog")
            .unwrap_or(false));

        manifest.plugins[0].package_sha256 = "a".repeat(64);
        manifest.plugins[0].package_url = "  ".into();
        assert!(parse_catalog(&serde_json::to_vec(&manifest).unwrap()).is_err());
    }

    // --- signed manifest ---

    #[test]
    fn signed_catalog_verifies_and_tamper_fails_typed() {
        let manifest = CatalogManifest {
            format_version: CATALOG_FORMAT_VERSION,
            plugins: vec![],
        };
        let bytes = serde_json::to_vec(&manifest).expect("serializes");
        let sig = sign_catalog(&bytes, &dev_signing_key());
        assert_eq!(
            verify_catalog(&bytes, &sig, &dev_trust_store()).expect("verifies"),
            "soryn-first-party"
        );

        let mut tampered = bytes.clone();
        tampered[0] ^= 0x01;
        assert!(matches!(
            verify_catalog(&tampered, &sig, &dev_trust_store()),
            Err(PluginError::SignatureBad)
        ));
    }

    // --- install pipeline ---

    #[test]
    fn install_round_trips_end_to_end() {
        let root = temp_root("install-round-trip");
        let src = plugin_dir_fixture(&root, "demo", "1.0.0");
        let bytes = pack(&src);
        let entry = catalog_entry_for("demo", "1.0.0", &bytes);

        let outcome = install_ok(&root, "demo", &bytes, &entry);
        assert!(!outcome.updated);
        assert_eq!(outcome.manifest.name, "demo");
        assert_eq!(outcome.record.publisher, "soryn-first-party");

        // The installed tree is a real unpacked plugin, plus the package
        // and sidecar for re-verification, plus the registry record.
        let plugin_dir = root.join("plugins").join("demo");
        let manifest = crate::manifest::load_manifest(&plugin_dir).expect("manifest unpacked");
        assert_eq!(manifest.name, "demo");
        assert!(plugin_dir.join("demo.sorynplug").exists());
        assert!(plugin_dir.join("demo.sorynplug.sig").exists());

        let installed = read_installed(&root.join("plugins")).expect("registry reads");
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].name, "demo");
        assert_eq!(installed[0].version, "1.0.0");
    }

    #[test]
    fn digest_mismatch_writes_nothing() {
        let root = temp_root("digest-mismatch");
        let src = plugin_dir_fixture(&root, "demo", "1.0.0");
        let bytes = pack(&src);
        let mut entry = catalog_entry_for("demo", "1.0.0", &bytes);
        entry.package_sha256 = "b".repeat(64);

        let sig = crate::signature::sign_package(&bytes, &dev_signing_key());
        let sig_bytes = serde_json::to_vec(&sig).unwrap();
        let err = install_from_catalog(
            &entry,
            &bytes,
            Some(&sig_bytes),
            &dev_trust_store(),
            &root.join("plugins"),
            0,
        )
        .expect_err("digest gate");
        assert!(matches!(err, PluginError::CatalogDigestMismatch { .. }));

        // Byte-identical to before the call — the acceptance criterion's
        // negative half.
        assert!(!root.join("plugins").join("demo").exists());
        assert!(!root.join("plugins").join(INSTALLED_FILE).exists());
    }

    #[test]
    fn unsigned_catalog_package_is_refused() {
        let root = temp_root("unsigned-refused");
        let src = plugin_dir_fixture(&root, "demo", "1.0.0");
        let bytes = pack(&src);
        let entry = catalog_entry_for("demo", "1.0.0", &bytes);

        let err = install_from_catalog(
            &entry,
            &bytes,
            None,
            &dev_trust_store(),
            &root.join("plugins"),
            0,
        )
        .expect_err("unsigned refused");
        assert_eq!(err.kind(), "catalog_unsigned");
        assert!(!root.join("plugins").join("demo").exists());
    }

    #[test]
    fn untrusted_publisher_is_refused_before_any_write() {
        let root = temp_root("untrusted-refused");
        let src = plugin_dir_fixture(&root, "demo", "1.0.0");
        let bytes = pack(&src);
        let entry = catalog_entry_for("demo", "1.0.0", &bytes);

        // A valid signature from a key the store does not trust.
        let other = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let sig = crate::signature::sign_package(&bytes, &other);
        let sig_bytes = serde_json::to_vec(&sig).unwrap();
        let err = install_from_catalog(
            &entry,
            &bytes,
            Some(&sig_bytes),
            &dev_trust_store(),
            &root.join("plugins"),
            0,
        )
        .expect_err("untrusted refused");
        assert_eq!(err.kind(), "publisher_untrusted");
        assert!(!root.join("plugins").join("demo").exists());
    }

    #[test]
    fn identity_mismatch_is_refused_even_with_valid_signatures() {
        let root = temp_root("identity-mismatch");
        let src = plugin_dir_fixture(&root, "demo", "1.0.0");
        let bytes = pack(&src);
        let mut entry = catalog_entry_for("demo", "1.0.0", &bytes);
        // The listing claims a different version than the package ships.
        entry.version = "9.9.9".into();

        let sig = crate::signature::sign_package(&bytes, &dev_signing_key());
        let sig_bytes = serde_json::to_vec(&sig).unwrap();
        let err = install_from_catalog(
            &entry,
            &bytes,
            Some(&sig_bytes),
            &dev_trust_store(),
            &root.join("plugins"),
            0,
        )
        .expect_err("identity gate");
        assert!(matches!(err, PluginError::CatalogIdentityMismatch { .. }));
        assert!(!root.join("plugins").join("demo").exists());
    }

    #[test]
    fn update_replaces_atomically_and_records_it() {
        let root = temp_root("update-atomic");
        let v1_dir = plugin_dir_fixture(&root, "demo", "1.0.0");
        let v1 = pack(&v1_dir);
        let entry_v1 = catalog_entry_for("demo", "1.0.0", &v1);
        install_ok(&root, "demo", &v1, &entry_v1);

        let v2_dir = plugin_dir_fixture(&root, "demo", "1.1.0");
        let v2 = pack(&v2_dir);
        let entry_v2 = catalog_entry_for("demo", "1.1.0", &v2);
        let outcome = install_ok(&root, "demo", &v2, &entry_v2);
        assert!(outcome.updated);

        let installed = read_installed(&root.join("plugins")).expect("registry reads");
        assert_eq!(installed.len(), 1, "one record per plugin, not two");
        assert_eq!(installed[0].version, "1.1.0");

        // No temp or previous directories survived the swap.
        let plugins = root.join("plugins");
        assert!(!plugins.join(".demo.installing").exists());
        assert!(!plugins.join(".demo.previous").exists());
    }

    #[test]
    fn failed_update_leaves_the_previous_version_installed() {
        let root = temp_root("failed-update");
        let v1_dir = plugin_dir_fixture(&root, "demo", "1.0.0");
        let v1 = pack(&v1_dir);
        install_ok(&root, "demo", &v1, &catalog_entry_for("demo", "1.0.0", &v1));

        // An update whose signature does not verify must leave 1.0.0.
        let v2_dir = plugin_dir_fixture(&root, "demo", "1.1.0");
        let v2 = pack(&v2_dir);
        let entry_v2 = catalog_entry_for("demo", "1.1.0", &v2);
        let forged = forge_version(&v2, "1.0.0");
        let sig = crate::signature::sign_package(&v2, &dev_signing_key());
        let sig_bytes = serde_json::to_vec(&sig).unwrap();
        assert!(install_from_catalog(
            &entry_v2,
            &forged,
            Some(&sig_bytes),
            &dev_trust_store(),
            &root.join("plugins"),
            0,
        )
        .is_err());

        let installed = read_installed(&root.join("plugins")).expect("registry reads");
        assert_eq!(installed[0].version, "1.0.0", "previous version survives");
        assert!(!root.join("plugins").join(".demo.installing").exists());
    }

    /// Flip the packed manifest's version bytes without re-signing — a
    /// tamper the digest gate passes (bytes are what the catalog pinned)
    /// but the manifest digest rule inside `unpack_plugin` must catch.
    fn forge_version(bytes: &[u8], version: &str) -> Vec<u8> {
        // Rebuild the package with the manifest rewritten to `version`
        // but the ORIGINAL sidecar — the identity gate must reject it.
        let package = crate::package::parse_package(bytes).expect("parses");
        let manifest_bytes = package.entries.get("plugin.toml").expect("manifest");
        let mut manifest: PluginManifest =
            toml::from_str(&String::from_utf8_lossy(manifest_bytes)).expect("parses");
        manifest.version = version.to_string();
        let rewritten = toml::to_string(&manifest).expect("serializes");
        let mut entries = package.entries.clone();
        entries.insert("plugin.toml".into(), rewritten.into_bytes());
        let metadata = package.metadata.clone();
        crate::package::render_package(&metadata, &entries)
    }

    #[test]
    fn fetch_verified_catalog_serves_and_verifies_end_to_end() {
        let root = temp_root("fetch-catalog");
        // Serve the signed manifest from real files via the file
        // fetcher — the exact shape a static-manifest deployment has.
        let manifest = CatalogManifest {
            format_version: CATALOG_FORMAT_VERSION,
            plugins: vec![catalog_entry_for("demo", "1.0.0", &[1, 2, 3])],
        };
        let bytes = serde_json::to_vec(&manifest).expect("serializes");
        let sig = serde_json::to_vec(&sign_catalog(&bytes, &dev_signing_key())).expect("sig");
        std::fs::write(root.join(CATALOG_FILE), &bytes).expect("manifest");
        std::fs::write(root.join(CATALOG_SIGNATURE_FILE), &sig).expect("sig");

        let fetched =
            fetch_verified_catalog(&file_url(&root), &FileCatalogFetcher, &dev_trust_store())
                .expect("verifies");
        assert_eq!(fetched.plugins.len(), 1);
        assert_eq!(fetched.plugins[0].name, "demo");
    }

    #[test]
    fn fetch_verified_catalog_rejects_a_wrong_signer_typed() {
        let root = temp_root("fetch-catalog-wrong-key");
        let manifest = CatalogManifest {
            format_version: CATALOG_FORMAT_VERSION,
            plugins: Vec::new(),
        };
        let bytes = serde_json::to_vec(&manifest).expect("serializes");
        // Signed by a key the trust store does not carry.
        let other = ed25519_dalek::SigningKey::from_bytes(&[7u8; 32]);
        let sig = serde_json::to_vec(&sign_catalog(&bytes, &other)).expect("sig");
        std::fs::write(root.join(CATALOG_FILE), &bytes).expect("manifest");
        std::fs::write(root.join(CATALOG_SIGNATURE_FILE), &sig).expect("sig");

        let err = fetch_verified_catalog(&file_url(&root), &FileCatalogFetcher, &dev_trust_store())
            .expect_err("wrong signer");
        assert!(matches!(
            err,
            PluginError::SignatureBad | PluginError::PublisherUntrusted
        ));
    }

    #[test]
    fn fetch_entry_package_resolves_relative_artifact_urls() {
        let root = temp_root("fetch-entry");
        std::fs::write(root.join("demo.sorynplug"), b"package").expect("package");
        std::fs::write(root.join("demo.sorynplug.sig"), b"sig").expect("sig");
        let entry = catalog_entry_for("demo", "1.0.0", &[1]);

        let (package, sig) =
            fetch_entry_package(&file_url(&root), &entry, &FileCatalogFetcher).expect("fetches");
        assert_eq!(package, b"package".to_vec());
        assert_eq!(sig, b"sig".to_vec());
    }

    #[test]
    fn join_catalog_url_handles_absolute_relative_and_slashes() {
        // Private helper, but the URL contract is load-bearing enough
        // to pin: absolute wins, relative joins, trailing slashes
        // collapse, and a `./` prefix does not double.
        let join = |base, artifact| join_catalog_url(base, artifact);
        assert_eq!(
            join("file:///srv/catalog", "./demo.sorynplug"),
            "file:///srv/catalog/demo.sorynplug"
        );
        assert_eq!(
            join("https://catalog.example/", "demo.sorynplug"),
            "https://catalog.example/demo.sorynplug"
        );
        assert_eq!(
            join("file:///srv/catalog", "https://cdn.example/demo.sorynplug"),
            "https://cdn.example/demo.sorynplug"
        );
    }

    /// The file URL for a temp root, with the scheme the fetcher strips.
    fn file_url(root: &Path) -> String {
        format!("file://{}", root.display())
    }

    #[test]
    fn uninstall_removes_plugin_and_record() {
        let root = temp_root("uninstall");
        let src = plugin_dir_fixture(&root, "demo", "1.0.0");
        let bytes = pack(&src);
        install_ok(
            &root,
            "demo",
            &bytes,
            &catalog_entry_for("demo", "1.0.0", &bytes),
        );

        uninstall_plugin("demo", &root.join("plugins")).expect("uninstalls");
        assert!(!root.join("plugins").join("demo").exists());
        assert!(read_installed(&root.join("plugins"))
            .expect("registry reads")
            .is_empty());

        assert!(uninstall_plugin("demo", &root.join("plugins"))
            .err()
            .map(|e| e.kind() == "catalog")
            .unwrap_or(false));
    }

    #[test]
    fn read_installed_absent_file_is_the_zero_config_state() {
        let root = temp_root("zero-config");
        assert!(read_installed(&root.join("plugins"))
            .expect("absent registry is empty")
            .is_empty());
    }

    // --- versions ---

    #[test]
    fn versions_compare_numerically_not_lexically() {
        assert_eq!(compare_versions("1.2.0", "1.2.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.10.0", "1.2.0"), Ordering::Greater);
        assert_eq!(compare_versions("1.2.0", "1.10.0"), Ordering::Less);
        assert_eq!(compare_versions("1.2", "1.2.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.2", "1.2.1"), Ordering::Less);
        assert_eq!(compare_versions("2.0.0", "1.9.9"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.beta", "1.0.rc"), Ordering::Less);
        assert_eq!(compare_versions(" 1.2.0 ", "1.2.0"), Ordering::Equal);
    }

    // --- paths and names ---

    #[test]
    fn file_fetcher_reads_paths_and_file_urls() {
        let root = temp_root("file-fetcher");
        let path = root.join("blob.bin");
        std::fs::write(&path, b"payload").expect("write");

        let fetcher = FileCatalogFetcher;
        assert_eq!(
            fetcher
                .fetch(path.to_str().expect("utf-8"))
                .expect("path reads"),
            b"payload".to_vec()
        );
        let url = format!("file://{}", path.display());
        assert_eq!(
            fetcher.fetch(&url).expect("file url reads"),
            b"payload".to_vec()
        );
        assert!(fetcher.fetch("/definitely/not/here").is_err());
    }

    #[test]
    fn install_names_are_containment_checked() {
        assert!(validate_install_name("demo").is_ok());
        assert!(validate_install_name("demo-invoice").is_ok());
        assert!(validate_install_name("../escape").is_err());
        assert!(validate_install_name("a/b").is_err());
        assert!(validate_install_name("a\\b").is_err());
        assert!(validate_install_name("..").is_err());
    }

    #[test]
    fn catalog_url_env_beats_settings_and_blank_is_none() {
        // The env override wins over any settings value.
        assert_eq!(
            catalog_url_resolved(Some("file:///settings"), |_| Some("https://env".into())),
            Some("https://env".to_string())
        );
        // A blank env value falls through to settings, trimmed.
        assert_eq!(
            catalog_url_resolved(Some("file:///settings"), |_| Some("   ".into())),
            Some("file:///settings".to_string())
        );
        // A non-blank env value is returned trimmed; the name is only
        // an argument to the injected read.
        let env = |name: &str| {
            if name == "SORYN_CATALOG_URL" {
                Some("  file:///settings  ".to_string())
            } else {
                None
            }
        };
        assert_eq!(
            catalog_url_resolved(None, env),
            Some("file:///settings".to_string())
        );
        // Nothing configured anywhere is the zero-config state, not an
        // error — `None`, and the panel says so honestly.
        assert_eq!(catalog_url_resolved(Some("   "), |_| None), None);
        assert_eq!(catalog_url_resolved(None, |_| None), None);
    }

    fn temp_root(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("soryn-catalog-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp root");
        root
    }

    // The D7.2 classification contract still holds for catalog-signed
    // packages: a verified install takes the in-process path.
    #[test]
    fn installed_packages_classify_signed() {
        let root = temp_root("classify");
        let src = plugin_dir_fixture(&root, "demo", "1.0.0");
        let bytes = pack(&src);
        let sig = crate::signature::sign_package(&bytes, &dev_signing_key());
        assert!(matches!(
            classify_package(&bytes, Some(&sig), &dev_trust_store()),
            Ok(PackageTrust::Signed { .. })
        ));
    }
}
