//! Bulk pack sets (stage-8 D8.3): the side-loaded bulk-install path over
//! the same signed-catalog artifact pair D7.4 serves. The committed
//! catalog draft (marketplace/catalog-draft/) is the pack set CI
//! exercises — the real artifacts, not a rebuilt approximation.
//!
//! Pinned here: bulk installs every verified member; a set with one bad
//! member (tampered bytes, a failed publisher signature, an unsigned
//! listing) is rejected typed — naming the member and the gate — with
//! the plugin directory untouched (verify-all, then commit); and a
//! bulk-installed pack runs on its real host under its manifest, the
//! same quotas and grant re-checks a user-installed pack lives under.
//!
//! Signing uses the CI dev keypair (dev-keys/README.md: fixtures, never
//! production).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use soryn_plugins::{
    install_bulk_set, load_signing_key, read_installed, sign_package, FileCatalogFetcher,
    PluginBridge, PluginBridgeError, PluginRuntime, PublisherTrustStore, TrustedPublisher,
    MANIFEST_FILE,
};

fn draft_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../marketplace/catalog-draft")
}

fn dev_key() -> ed25519_dalek::SigningKey {
    let key_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("dev-keys/dev-signing-key.hex");
    load_signing_key(&key_path).expect("dev signing key loads")
}

fn dev_trust_store() -> PublisherTrustStore {
    let hex_key = hex::encode(dev_key().verifying_key().to_bytes());
    PublisherTrustStore::new(vec![TrustedPublisher::from_public_key_hex(
        "soryn-first-party",
        &hex_key,
    )
    .expect("dev public key is well-formed")])
}

/// A scratch copy of the committed draft: bulk sets are mutated in a
/// temp dir, never in the tree.
fn copied_draft(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("soryn-bulk-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch set dir creates");
    for entry in std::fs::read_dir(draft_dir()).expect("draft reads") {
        let entry = entry.expect("draft entry reads");
        std::fs::copy(entry.path(), dir.join(entry.file_name())).expect("draft file copies");
    }
    dir
}

fn fresh_plugin_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("soryn-bulk-plugins-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The committed draft bulk-installs in one call: every member verifies,
/// the report counts nine fresh installs, and the installed registry
/// agrees.
#[test]
fn bulk_set_installs_every_member() {
    let base = draft_dir();
    let base_url = base.to_str().expect("draft path is utf-8");
    let trusted = dev_trust_store();
    let plugin_dir = fresh_plugin_dir("install");

    let report = install_bulk_set(base_url, &FileCatalogFetcher, &trusted, &plugin_dir, 0)
        .expect("the committed draft bulk-installs clean");
    assert_eq!(report.installed.len(), 9, "nine seeded packs");
    assert_eq!(
        report.fresh_installs(),
        9,
        "first run is all fresh installs"
    );
    assert_eq!(report.updates(), 0);

    let names: Vec<&str> = report
        .installed
        .iter()
        .map(|o| o.manifest.name.as_str())
        .collect();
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
        "members install in manifest order"
    );

    let installed = read_installed(&plugin_dir).expect("registry reads");
    assert_eq!(installed.len(), 9, "registry agrees with the bulk report");
    assert!(
        installed.iter().all(|p| p.publisher == "soryn-first-party"),
        "every member recorded the publisher whose signature it verified"
    );
    for name in names {
        assert!(
            plugin_dir.join(name).exists(),
            "member {name} is unpacked in the plugin directory"
        );
    }

    std::fs::remove_dir_all(&plugin_dir).ok();
}

/// Re-running the same set is idempotent-shaped: every member re-verifies
/// and re-installs as an update, never a duplicate.
#[test]
fn bulk_set_rerun_updates_in_place() {
    let base = draft_dir();
    let base_url = base.to_str().unwrap();
    let trusted = dev_trust_store();
    let plugin_dir = fresh_plugin_dir("rerun");

    install_bulk_set(base_url, &FileCatalogFetcher, &trusted, &plugin_dir, 0)
        .expect("first bulk install succeeds");
    let report = install_bulk_set(base_url, &FileCatalogFetcher, &trusted, &plugin_dir, 0)
        .expect("second bulk install succeeds");
    assert_eq!(report.updates(), 9, "re-deployment updates, not duplicates");

    let installed = read_installed(&plugin_dir).expect("registry reads");
    assert_eq!(installed.len(), 9, "still nine plugins, not eighteen");

    std::fs::remove_dir_all(&plugin_dir).ok();
}

/// The load-bearing bulk rule: one tampered member rejects the *whole*
/// set, typed, naming the member and the gate — and nothing whatsoever
/// is written, not even the members that verified clean. Verify-all,
/// then commit.
#[test]
fn tampered_member_rejects_the_whole_set_without_partial_writes() {
    let set = copied_draft("tamper");
    let plugin_dir = fresh_plugin_dir("tamper");

    // Tamper the FIRST member's package bytes; the digest gate is the
    // one that fires (before parsing, before any signature work).
    let package_path = set.join("briefing.sorynplug");
    let mut bytes = std::fs::read(&package_path).expect("member package reads");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    std::fs::write(&package_path, &bytes).expect("tampered bytes write");

    let err = install_bulk_set(
        set.to_str().unwrap(),
        &FileCatalogFetcher,
        &dev_trust_store(),
        &plugin_dir,
        0,
    )
    .expect_err("a tampered member rejects the set");
    assert_eq!(err.kind(), "bulk_member_rejected", "typed, member-wrapped");
    assert!(
        err.to_string().contains("briefing"),
        "the report names the member: {err}"
    );
    // The wrapped gate error stays inspectable through the source chain.
    let source = std::error::Error::source(&err).expect("the gate error is preserved");
    assert!(
        source.to_string().contains("digest mismatch"),
        "the gate that failed is named: {source}"
    );

    // The no-partial-write proof: members verified BEFORE the tampered
    // one never reach disk. The plugin directory was never created.
    assert!(
        !plugin_dir.exists(),
        "nothing is written when any member fails verification"
    );

    std::fs::remove_dir_all(&set).ok();
}

/// A member whose bytes fail its *publisher signature* — the digest
/// freshly pinned and the listing re-signed by the trusted first-party
/// key — is still refused: the set listing vouches for the listing, the
/// package signature vouches for the bytes, and bulk requires both.
#[test]
fn member_with_bad_publisher_signature_rejects_without_partial_writes() {
    let set = copied_draft("badsig");
    let plugin_dir = fresh_plugin_dir("badsig");

    // Tamper invoice-tally's package, then make the listing *agree*
    // with the tampered bytes: fresh digest, re-signed listing. Every
    // gate except the member's own publisher signature now passes.
    let package_path = set.join("invoice-tally.sorynplug");
    let mut bytes = std::fs::read(&package_path).expect("member package reads");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    std::fs::write(&package_path, &bytes).expect("tampered bytes write");
    let fresh_digest = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        hex::encode(hasher.finalize())
    };

    let manifest_path = set.join("catalog.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).expect("manifest reads"))
            .expect("manifest is JSON");
    for plugin in manifest["plugins"].as_array_mut().expect("plugins array") {
        if plugin["name"] == "invoice-tally" {
            plugin["package_sha256"] = serde_json::json!(fresh_digest);
        }
    }
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).expect("manifest re-serializes");
    std::fs::write(&manifest_path, &manifest_bytes).expect("manifest writes");
    let signature = sign_package(&manifest_bytes, &dev_key());
    std::fs::write(
        set.join("catalog.sig"),
        serde_json::to_vec(&signature).expect("sidecar serializes"),
    )
    .expect("sidecar writes");

    let err = install_bulk_set(
        set.to_str().unwrap(),
        &FileCatalogFetcher,
        &dev_trust_store(),
        &plugin_dir,
        0,
    )
    .expect_err("a member whose publisher signature fails rejects the set");
    assert_eq!(err.kind(), "bulk_member_rejected");
    assert!(
        err.to_string().contains("invoice-tally"),
        "the report names the member: {err}"
    );
    let source = std::error::Error::source(&err).expect("the gate error is preserved");
    assert!(
        source.to_string().contains("signature does not verify"),
        "the signature gate is what failed: {source}"
    );
    assert!(
        !plugin_dir.exists(),
        "a re-signed listing cannot smuggle tampered member bytes onto disk"
    );

    std::fs::remove_dir_all(&set).ok();
}

/// No unsigned bulk path: a set whose listing signature is missing is
/// not a bulk set at all — the admin convenience never downgrades the
/// two-signature trust model.
#[test]
fn unsigned_set_listing_is_rejected() {
    let set = copied_draft("unsigned");
    let plugin_dir = fresh_plugin_dir("unsigned");
    std::fs::remove_file(set.join("catalog.sig")).expect("sidecar removed");

    let err = install_bulk_set(
        set.to_str().unwrap(),
        &FileCatalogFetcher,
        &dev_trust_store(),
        &plugin_dir,
        0,
    )
    .expect_err("an unsigned listing cannot bulk-install");
    assert_ne!(
        err.kind(),
        "bulk_member_rejected",
        "the set, not a member, failed"
    );
    assert!(
        !plugin_dir.exists(),
        "nothing installs from a set the app cannot vouch for"
    );

    std::fs::remove_dir_all(&set).ok();
}

/// Set sanity, resolved typed before any fetch: a duplicated member name
/// makes "install every member" ambiguous, and an empty set is a
/// provisioning mistake, not a silent no-op.
#[test]
fn duplicate_and_empty_sets_are_rejected_typed() {
    let trusted = dev_trust_store();

    // Duplicates.
    let set = copied_draft("dupe");
    let manifest_path = set.join("catalog.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).expect("manifest reads"))
            .expect("manifest is JSON");
    let first = manifest["plugins"][0].clone();
    manifest["plugins"]
        .as_array_mut()
        .expect("plugins array")
        .push(first);
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).expect("re-serializes");
    std::fs::write(&manifest_path, &manifest_bytes).expect("manifest writes");
    let signature = sign_package(&manifest_bytes, &dev_key());
    std::fs::write(
        set.join("catalog.sig"),
        serde_json::to_vec(&signature).expect("sidecar serializes"),
    )
    .expect("sidecar writes");
    let plugin_dir = fresh_plugin_dir("dupe");
    let err = install_bulk_set(
        set.to_str().unwrap(),
        &FileCatalogFetcher,
        &trusted,
        &plugin_dir,
        0,
    )
    .expect_err("a duplicated member is ambiguous");
    assert_eq!(err.kind(), "bulk", "set-level failure, set-level kind");
    assert!(!plugin_dir.exists(), "nothing written");
    std::fs::remove_dir_all(&set).ok();
    std::fs::remove_dir_all(&plugin_dir).ok();

    // Empty set.
    let set = copied_draft("empty");
    let manifest_bytes = serde_json::to_vec_pretty(&serde_json::json!({
        "format_version": 1,
        "plugins": []
    }))
    .expect("re-serializes");
    std::fs::write(set.join("catalog.json"), &manifest_bytes).expect("manifest writes");
    let signature = sign_package(&manifest_bytes, &dev_key());
    std::fs::write(
        set.join("catalog.sig"),
        serde_json::to_vec(&signature).expect("sidecar serializes"),
    )
    .expect("sidecar writes");
    let plugin_dir = fresh_plugin_dir("empty");
    let err = install_bulk_set(
        set.to_str().unwrap(),
        &FileCatalogFetcher,
        &trusted,
        &plugin_dir,
        0,
    )
    .expect_err("an empty set is a provisioning mistake");
    assert_eq!(err.kind(), "bulk");
    assert!(!plugin_dir.exists(), "nothing written");
    std::fs::remove_dir_all(&set).ok();
}

/// The host-side fs bridge behind the facade — the FsPluginBridge shape
/// from first_party_catalog.rs: the grant is re-checked against the path
/// at the read, and reads are answered from the real filesystem.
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

/// A bulk-installed pack runs on its real host: the manifest and script
/// come from the *installed* tree, the facade read is granted for the
/// configured folder, and the tally is computed — the deployed pack,
/// not a rebuilt approximation, under the same manifest/quotas rules.
#[test]
fn bulk_installed_pack_runs_on_its_host() {
    let base = draft_dir();
    let base_url = base.to_str().unwrap();
    let trusted = dev_trust_store();
    let plugin_dir = fresh_plugin_dir("hostrun");

    install_bulk_set(base_url, &FileCatalogFetcher, &trusted, &plugin_dir, 0)
        .expect("bulk install succeeds");

    let installed_dir = plugin_dir.join("invoice-tally");
    let manifest_text = std::fs::read_to_string(installed_dir.join(MANIFEST_FILE))
        .expect("the installed manifest reads");
    let script = std::fs::read_to_string(installed_dir.join("invoice-tally.rhai"))
        .expect("the installed script reads");

    // Hermetic run: point the script's one path constant at a temp copy
    // of the invoice file, grant that dir, and run exactly as
    // first_party_catalog.rs does for the source pack.
    let scans = std::env::temp_dir().join(format!("soryn-bulk-invoices-{}", std::process::id()));
    std::fs::create_dir_all(&scans).unwrap();
    let invoice_file = scans.join("invoices.txt");
    std::fs::write(&invoice_file, "Invoice 0001\nnote\nInvoice 0002\n").unwrap();

    let manifest_text = manifest_text
        .lines()
        .map(|line| {
            if line.starts_with("fs_read") {
                format!("fs_read = [\"{}\"]", scans.to_str().unwrap())
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let manifest =
        soryn_plugins::parse_manifest(&manifest_text).expect("installed manifest parses");
    let source = script.replace("/scans/invoices.txt", invoice_file.to_str().unwrap());

    let bridge: Arc<dyn PluginBridge> = Arc::new(FsBridge {
        grants: vec![scans.to_string_lossy().to_string()],
    });
    let mut runtime = PluginRuntime::new(&manifest, Arc::clone(&bridge));
    runtime
        .compile(&source)
        .expect("the deployed pack compiles");
    let result = runtime.run().expect("the deployed pack runs");
    assert_eq!(result["invoices"], serde_json::json!(2));
    assert_eq!(result["bytes"], serde_json::json!(31));

    // And the deployed pack's grant is still the gate: a read outside it
    // is denied at the operation, mid-script.
    let outside = script.replace("/scans/invoices.txt", "/etc/hostname");
    let mut runtime = PluginRuntime::new(&manifest, bridge);
    runtime.compile(&outside).expect("compiles");
    let err = runtime
        .run()
        .expect_err("a path outside the grant is denied");
    assert!(err.to_string().contains("plugin.denied: fs"));

    std::fs::remove_dir_all(&scans).ok();
    std::fs::remove_dir_all(&plugin_dir).ok();
}
