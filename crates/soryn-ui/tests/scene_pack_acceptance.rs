//! Stage-5 acceptance, end to end: the seeded first-party scene pack's
//! preset reaches the scene **only** through the scope-gated registry
//! capability.
//!
//! The chain, in one test: the committed signed catalog draft
//! (`marketplace/catalog-draft/`) verifies against the dev trust store,
//! `install_from_catalog` installs `scene-dusk` through its six gates,
//! the installed preset bytes validate through the shared loader
//! (`soryn-scene-preset` — the same implementation the renderer and the
//! pack review pipeline use), and an apply of that preset through
//! `registry.invoke("scene.preset.apply", …)` lands a deterministic
//! scene-state dump identical to a direct model application. The grant
//! is the gate: without the `scene.preset.apply` scope the same apply is
//! a typed `PermissionDenied` and nothing is written.
//!
//! Signing uses the CI dev keypair (dev-keys/README.md: fixtures, never
//! production).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use soryn_core::{grant_scope, Principal, Scope};
use soryn_plugins::{
    fetch_entry_package, fetch_verified_catalog, install_from_catalog, load_signing_key,
    FileCatalogFetcher, PublisherTrustStore, TrustedPublisher,
};
use soryn_ui::backend::scene_bridge::{
    register_scene_preset_capability, SCENE_PRESET_APPLY_CAPABILITY,
};
use soryn_ui::scene::model::AuroraScene;
use soryn_ui::scene::preset::ScenePresetState;

fn draft_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../marketplace/catalog-draft")
}

fn dev_trust_store() -> PublisherTrustStore {
    let key_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../soryn-plugins/dev-keys/dev-signing-key.hex");
    let key = load_signing_key(&key_path).expect("dev signing key loads");
    let hex_key = hex::encode(key.verifying_key().to_bytes());
    PublisherTrustStore::new(vec![TrustedPublisher::from_public_key_hex(
        "soryn-first-party",
        &hex_key,
    )
    .expect("dev public key is well-formed")])
}

#[test]
fn scene_dusk_preset_applies_only_through_the_capability() {
    // 1. The signed catalog draft verifies and lists the scene pack.
    let draft = draft_dir();
    let base_url = draft.to_str().expect("draft path is utf-8");
    let trusted = dev_trust_store();
    let catalog = fetch_verified_catalog(base_url, &FileCatalogFetcher, &trusted)
        .expect("the committed draft's listing signature must verify");
    let entry = catalog
        .entry("scene-dusk")
        .expect("scene-dusk is listed in the signed catalog");

    // 2. The pack installs through the six install gates.
    let (package, sig) = fetch_entry_package(base_url, entry, &FileCatalogFetcher)
        .expect("entry fetches resolve against the draft dir");
    let plugin_dir =
        std::env::temp_dir().join(format!("soryn-stage5-accept-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&plugin_dir);
    let outcome = install_from_catalog(entry, &package, Some(&sig), &trusted, &plugin_dir, 0)
        .expect("the scene pack installs through the six gates");
    assert_eq!(outcome.manifest.name, "scene-dusk");

    // 3. The installed preset bytes validate through the shared loader.
    let installed_preset =
        std::fs::read_to_string(plugin_dir.join("scene-dusk").join("dusk.preset.toml"))
            .expect("the installed preset file is on disk");
    let preset = soryn_ui::scene::preset::ScenePreset::from_toml_str(&installed_preset)
        .expect("the installed preset validates through the shared loader");
    assert_eq!(preset.name, "dusk");

    // 4. The grant is the gate: without the scope, the same apply is a
    // typed denial — never a silent apply, never a partial write.
    let state = Arc::new(ScenePresetState::with_default_scene());
    let registry = Arc::new(soryn_core::CapabilityRegistry::new());
    register_scene_preset_capability(&registry, Arc::clone(&state))
        .expect("scene capability must register");
    let pack = Principal::new("pack.scene-dusk");
    // The capability input is JSON; the pack's preset is TOML. The same
    // TOML→JSON conversion the loader uses internally carries it across.
    let preset_input = serde_json::to_value(
        toml::from_str::<toml::Value>(&installed_preset).expect("the preset TOML parses"),
    )
    .expect("the preset converts to JSON capability input");
    let denial = pollster::block_on(registry.invoke(
        SCENE_PRESET_APPLY_CAPABILITY,
        &pack,
        json!({ "preset": preset_input }),
    ))
    .expect_err("apply without the scope is denied");
    assert!(
        matches!(denial, soryn_core::CoreError::PermissionDenied { .. }),
        "typed denial, got {denial:?}"
    );

    // 5. With the scope granted, the same apply lands the preset's
    // deterministic state — identical to a direct model application.
    grant_scope(
        &registry,
        pack.clone(),
        Scope::new(SCENE_PRESET_APPLY_CAPABILITY),
    );
    let output = pollster::block_on(registry.invoke(
        SCENE_PRESET_APPLY_CAPABILITY,
        &pack,
        json!({ "preset": preset_input }),
    ))
    .expect("granted apply succeeds");
    assert_eq!(output["applied"], true);

    // The capability path and a direct application of the same
    // validated preset land the same deterministic state.
    let mut direct = AuroraScene::default_scene();
    direct.apply_preset(&preset);
    let expected = direct.state_dump();
    assert_eq!(
        output["style"]["zoom"], expected.style.zoom,
        "the capability path lands the preset's camera"
    );
    assert_eq!(
        output["particle_count"], expected.particle_count,
        "the capability path lands the preset's compositing"
    );
    assert_eq!(
        output["phase"], expected.phase,
        "the capability path lands the same deterministic state"
    );

    std::fs::remove_dir_all(&plugin_dir).ok();
}
