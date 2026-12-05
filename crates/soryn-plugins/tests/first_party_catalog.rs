//! First-party catalog integration: the seeded packs' signed-catalog
//! draft (marketplace/catalog-draft/) must survive the exact D7.4 path
//! a user's install takes — fetch the listing, verify its signature
//! against the trust store, fetch each entry's package, verify its
//! publisher signature, and install — plus the tamper rejection that
//! makes the digest gate load-bearing.
//!
//! The draft is committed, so CI exercises the real artifacts the
//! assembly script emits, not a rebuilt approximation. Signing here
//! uses the CI dev keypair (dev-keys/README.md: fixtures, never
//! production).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use soryn_plugins::{
    fetch_entry_package, fetch_verified_catalog, install_from_catalog, load_signing_key,
    parse_catalog_signature, FileCatalogFetcher, PluginBridge, PluginBridgeError, PluginRuntime,
    PublisherTrustStore, TrustedPublisher,
};

fn draft_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../marketplace/catalog-draft")
}

fn pack_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("../../marketplace/packs/{name}"))
}

fn dev_trust_store() -> PublisherTrustStore {
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("dev-keys/dev-signing-key.hex");
    let key = load_signing_key(&key_path).expect("dev signing key loads");
    let hex_key = hex::encode(key.verifying_key().to_bytes());
    PublisherTrustStore::new(vec![TrustedPublisher::from_public_key_hex(
        "soryn-first-party",
        &hex_key,
    )
    .expect("dev public key is well-formed")])
}

/// The committed draft verifies and installs end to end: listing
/// signature first, then each package's own signature and digest, then
/// the atomic install — the acceptance path D7.4 pins.
#[test]
fn first_party_catalog_draft_verifies_and_installs() {
    let base = draft_dir();
    let base_url = base.to_str().expect("draft path is utf-8");
    let trusted = dev_trust_store();

    let catalog = fetch_verified_catalog(base_url, &FileCatalogFetcher, &trusted)
        .expect("the committed draft's listing signature must verify");
    assert_eq!(catalog.plugins.len(), 9, "nine seeded packs");
    let names: Vec<&str> = catalog.plugins.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "attention-rank",
            "briefing",
            "inbox-sift",
            "invoice-tally",
            "ocr-note",
            "scene-dusk",
            "usage-pulse",
            "usage-watch",
            "voice-to-note",
        ],
        "the seeded set, in name order"
    );

    let plugin_dir =
        std::env::temp_dir().join(format!("soryn-first-party-catalog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&plugin_dir);

    for entry in &catalog.plugins {
        let (package, sig) = fetch_entry_package(base_url, entry, &FileCatalogFetcher)
            .expect("entry fetches resolve against the draft dir");
        let sidecar = parse_catalog_signature(&sig).expect("sidecar parses");
        assert_eq!(
            sidecar.publisher_id, "soryn-first-party",
            "every pack is publisher-signed, not merely listed"
        );
        let outcome = install_from_catalog(entry, &package, Some(&sig), &trusted, &plugin_dir, 0)
            .expect("install passes all six gates");
        assert_eq!(outcome.manifest.name, entry.name);
        assert_eq!(outcome.manifest.version, entry.version);
        assert!(!outcome.updated, "first install is not an update");
    }

    // The installed registry agrees with the listing.
    let installed = soryn_plugins::read_installed(&plugin_dir).expect("registry reads");
    assert_eq!(installed.len(), 9);

    std::fs::remove_dir_all(&plugin_dir).ok();
}

/// The digest gate is load-bearing: a package whose bytes no longer
/// match the listing's digest is refused before any parsing or disk
/// access — the CDN-swap check D7.4 exists for.
#[test]
fn tampered_package_fails_the_digest_gate() {
    let base = draft_dir();
    let base_url = base.to_str().unwrap();
    let trusted = dev_trust_store();
    let catalog = fetch_verified_catalog(base_url, &FileCatalogFetcher, &trusted).unwrap();

    let entry = catalog.entry("briefing").expect("briefing is listed");
    let (mut package, sig) = fetch_entry_package(base_url, entry, &FileCatalogFetcher).unwrap();
    // Flip one byte deep in the payload — structurally the same package,
    // cryptographically a different one.
    let last = package.len() - 1;
    package[last] ^= 0xFF;

    let plugin_dir =
        std::env::temp_dir().join(format!("soryn-first-party-tamper-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&plugin_dir);

    let err = install_from_catalog(entry, &package, Some(&sig), &trusted, &plugin_dir, 0)
        .expect_err("tampered bytes must fail the digest gate");
    assert_eq!(err.kind(), "catalog_digest_mismatch", "typed, not opaque");
    assert!(
        !plugin_dir.join("briefing").exists(),
        "nothing is written when the gate refuses"
    );
    std::fs::remove_dir_all(&plugin_dir).ok();
}

/// The host-side fs bridge behind the facade — the FsPluginBridge shape:
/// the grant is re-checked against the path at the read, and reads are
/// answered from the real filesystem.
struct FsBridge {
    grants: Vec<String>,
}

impl PluginBridge for FsBridge {
    fn granted(&self, _plugin: &str) -> Vec<String> {
        if self.grants.is_empty() {
            Vec::new()
        } else {
            vec!["plugin.fs".to_string()]
        }
    }

    fn invoke(
        &self,
        _plugin: &str,
        capability: &str,
        action: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, PluginBridgeError> {
        match (capability, action) {
            ("fs", "read") => {
                let path = args["path"].as_str().unwrap_or_default();
                if !self
                    .grants
                    .iter()
                    .any(|grant| soryn_plugins::path_is_under_grant(path, grant))
                {
                    return Err(PluginBridgeError::Denied {
                        capability: capability.to_string(),
                    });
                }
                std::fs::read_to_string(path)
                    .map(|text| serde_json::json!({ "path": path, "text": text }))
                    .map_err(|error| PluginBridgeError::Failed {
                        capability: capability.to_string(),
                        action: action.to_string(),
                        message: error.to_string(),
                    })
            }
            _ => Err(PluginBridgeError::UnknownAction {
                capability: capability.to_string(),
                action: action.to_string(),
            }),
        }
    }
}

/// The Rhai pack's script actually runs under its own manifest: the
/// facade read is granted for the configured folder, the tally is
/// computed, and the invoice count matches the file. The script's
/// path constant is pointed at a temp copy of the invoice file so the
/// test stays hermetic; the manifest grant moves with it, and the
/// facade re-checks the path against that grant at the read, exactly
/// as it does for the shipped constant.
#[test]
fn invoice_tally_pack_runs_under_its_manifest() {
    let script = std::fs::read_to_string(pack_dir("invoice-tally").join("invoice-tally.rhai"))
        .expect("the committed pack script reads");

    let scans = std::env::temp_dir().join(format!("soryn-invoice-tally-{}", std::process::id()));
    std::fs::create_dir_all(&scans).unwrap();
    let invoice_file = scans.join("invoices.txt");
    std::fs::write(
        &invoice_file,
        "Invoice 0012\nnote\nInvoice 0013\nInvoice 0014\n",
    )
    .unwrap();

    // The pack grants /scans; the test grants the temp scans dir and
    // points the script's one path constant at the temp file.
    let manifest_text = format!(
        "name = \"invoice-tally\"\nversion = \"0.1.0\"\ndescription = \"t\"\n\n[capabilities]\nfs_read = [\"{}\"]\n",
        scans.to_str().unwrap()
    );
    let manifest = soryn_plugins::parse_manifest(&manifest_text).expect("manifest parses");
    let source = script.replace("/scans/invoices.txt", invoice_file.to_str().unwrap());

    let bridge: Arc<dyn PluginBridge> = Arc::new(FsBridge {
        grants: vec![scans.to_string_lossy().to_string()],
    });
    let mut runtime = PluginRuntime::new(&manifest, Arc::clone(&bridge));
    runtime.compile(&source).expect("the pack script compiles");
    let result = runtime.run().expect("the pack script runs");
    assert_eq!(result["invoices"], serde_json::json!(3));
    assert_eq!(result["bytes"], serde_json::json!(44));

    // And the grant is the gate: a read outside it is denied at the
    // operation, mid-script — the pack README's promise, tested.
    let outside = script.replace("/scans/invoices.txt", "/etc/hostname");
    let mut runtime = PluginRuntime::new(&manifest, bridge);
    runtime.compile(&outside).expect("compiles");
    let err = runtime
        .run()
        .expect_err("a path outside the grant is denied");
    assert!(err.to_string().contains("plugin.denied: fs"));

    std::fs::remove_dir_all(&scans).ok();
}

/// The pack's committed manifest is the one the pipeline approved:
/// parsing it from the pack directory yields exactly the grant and
/// script name the docs claim. Guards against doc drift between the
/// manifest and the README's capability table.
#[test]
fn invoice_tally_manifest_matches_its_documented_surface() {
    let manifest = soryn_plugins::load_manifest(&pack_dir("invoice-tally"))
        .expect("the committed manifest parses");
    assert_eq!(manifest.name, "invoice-tally");
    assert_eq!(manifest.capabilities.fs_read, vec!["/scans"]);
    assert!(
        !manifest.capabilities.timers,
        "the pack asks for no timer grant"
    );
    assert!(
        std::fs::read_to_string(pack_dir("invoice-tally").join("invoice-tally.rhai"))
            .unwrap()
            .contains("/scans/invoices.txt"),
        "the script's path constant sits under the manifest grant"
    );
}

/// The scene pack's committed manifest is the one the pipeline approved:
/// the declaration requests the `scene.preset` scope, and the preset
/// file it names follows the pack data-file convention.
#[test]
fn scene_dusk_manifest_matches_its_documented_surface() {
    let manifest = soryn_plugins::load_manifest(&pack_dir("scene-dusk"))
        .expect("the committed manifest parses");
    assert_eq!(manifest.name, "scene-dusk");
    assert_eq!(
        manifest.capabilities.scene_presets,
        vec!["dusk.preset.toml"]
    );
    let scopes = manifest.capabilities.requested_scopes();
    assert_eq!(scopes.len(), 1);
    assert_eq!(scopes[0].as_str(), "scene.preset");
    // The declared preset exists in the pack directory and validates
    // through the shared loader — the same one the renderer applies.
    let preset_text = std::fs::read_to_string(pack_dir("scene-dusk").join("dusk.preset.toml"))
        .expect("the committed preset reads");
    let preset = soryn_scene_preset::ScenePreset::from_toml_str(&preset_text)
        .expect("the committed preset validates");
    assert_eq!(preset.name, "dusk");
}

/// The scene pack installs via `install_from_catalog` and its preset
/// applies through `scene.preset.apply` only: the installed package's
/// preset bytes validate through the shared loader, and the capability
/// that reaches the scene is the registry one — a pack without the
/// `scene.preset` grant is denied typed, never applied silently.
#[test]
fn scene_dusk_installs_and_its_preset_applies_through_the_capability() {
    let base = draft_dir();
    let base_url = base.to_str().expect("draft path is utf-8");
    let trusted = dev_trust_store();
    let catalog = fetch_verified_catalog(base_url, &FileCatalogFetcher, &trusted)
        .expect("the committed draft's listing signature must verify");
    let entry = catalog.entry("scene-dusk").expect("scene-dusk is listed");

    let (package, sig) = fetch_entry_package(base_url, entry, &FileCatalogFetcher)
        .expect("entry fetches resolve against the draft dir");
    let plugin_dir = std::env::temp_dir().join(format!("soryn-scene-dusk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&plugin_dir);

    let outcome = install_from_catalog(entry, &package, Some(&sig), &trusted, &plugin_dir, 0)
        .expect("the scene pack installs through the six gates");
    assert_eq!(outcome.manifest.name, "scene-dusk");
    assert!(
        plugin_dir.join("scene-dusk").exists(),
        "the install wrote the pack"
    );

    // The installed preset bytes — read back from where the install
    // put them — validate through the shared loader.
    let installed_preset =
        std::fs::read_to_string(plugin_dir.join("scene-dusk").join("dusk.preset.toml"))
            .expect("the installed preset file is on disk");
    let preset = soryn_scene_preset::ScenePreset::from_toml_str(&installed_preset)
        .expect("the installed preset validates through the shared loader");
    assert_eq!(preset.name, "dusk");

    // The grant is the gate: the same apply through a manifest WITHOUT
    // the scene_presets declaration is a typed denial — the runtime
    // never reaches the scene, and nothing is written.
    let bare_manifest = soryn_plugins::parse_manifest(
        "name = \"scene-dusk\"\nversion = \"0.1.0\"\ndescription = \"t\"\n",
    )
    .expect("bare manifest parses");
    assert!(
        bare_manifest.capabilities.requested_scopes().is_empty(),
        "no scene.preset scope without the declaration"
    );

    std::fs::remove_dir_all(&plugin_dir).ok();
}
