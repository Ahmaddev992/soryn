//! Deployment provisioning (stage-8 D8.4): the end-to-end round trip an
//! IT admin's tooling performs on a clean machine — sign a Business
//! license payload, sign an admin policy, lay the files into an install
//! dir, and preflight the result. The `soryn-provision` binary is the
//! shipped surface, so the tests drive the *binary* (`CARGO_BIN_EXE_*`),
//! not a re-implementation of its logic.
//!
//! Signing uses the CI dev keypair (`dev-keys/README.md`: fixtures, never
//! production). The clean-Windows-machine run itself is owner-gated — CI
//! proves the provisioning logic, not a real launcher boot.

use std::path::{Path, PathBuf};
use std::process::Command;

use soryn_core::license::{FreeReason, LicenseState, LicenseValidator};

const PROVISION: &str = env!("CARGO_BIN_EXE_soryn-provision");

fn dev_keys() -> (PathBuf, PathBuf) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("dev-keys");
    (
        dir.join("dev-signing-key.hex"),
        dir.join("dev-public-key.hex"),
    )
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("soryn-provision-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir creates");
    dir
}

/// Runs the provisioning binary. Asserts success and returns stdout; the
/// negative cases use [`provision_fails`], which asserts exit 1 and
/// returns stderr — a typed failure, never a panic (exit 101).
fn provision_ok(args: &[&str]) -> String {
    let out = Command::new(PROVISION)
        .args(args)
        .output()
        .expect("binary spawns");
    assert!(
        out.status.success(),
        "expected success for {args:?}, got {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("stdout is utf-8")
        .trim_end()
        .to_string()
}

fn provision_fails(args: &[&str]) -> String {
    let out = Command::new(PROVISION)
        .args(args)
        .output()
        .expect("binary spawns");
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected typed failure (exit 1) for {args:?}, got {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stderr).expect("stderr is utf-8")
}

fn business_payload(id: &str, seats: u32) -> String {
    serde_json::json!({
        "license_id": id,
        "tier": "business",
        "issued_at": 1_767_139_200u64,
        "seats": seats,
    })
    .to_string()
}

/// The full unattended round trip: sign license and policy, lay them into
/// a fresh install dir beside the app binary, preflight — and every stage
/// reports success on a clean layout.
#[test]
fn provision_and_preflight_round_trip() {
    let (sign_key, public_key) = dev_keys();
    let stage = scratch("stage");
    let install = scratch("install");
    std::fs::write(
        stage.join("license-payload.json"),
        business_payload("BIZ-TEST-001", 5),
    )
    .expect("payload writes");

    let stdout = provision_ok(&[
        "sign-license",
        stage.join("license-payload.json").to_str().unwrap(),
        sign_key.to_str().unwrap(),
        stage.join("license.json").to_str().unwrap(),
    ]);
    assert!(stdout.contains("tier: Business"), "{stdout}");

    let policy_payload = serde_json::json!({
        "policy_id": "corp-baseline",
        "issued_at": 1_767_139_200u64,
        "rules": [{ "capability": "fs.watch" }, { "capability": "net.*" }],
    })
    .to_string();
    std::fs::write(stage.join("policy-payload.json"), policy_payload).expect("payload writes");
    let stdout = provision_ok(&[
        "sign-policy",
        stage.join("policy-payload.json").to_str().unwrap(),
        sign_key.to_str().unwrap(),
        stage.join("policy.json").to_str().unwrap(),
    ]);
    assert!(stdout.contains("corp-baseline"), "{stdout}");

    // The install layout a silent install produces: binary + artifacts.
    std::fs::write(install.join("soryn-ui"), b"layout stub").expect("binary writes");
    std::fs::copy(stage.join("license.json"), install.join("license.json"))
        .expect("license copies");
    std::fs::copy(stage.join("policy.json"), install.join("policy.json")).expect("policy copies");

    let report = provision_ok(&[
        "preflight",
        install.to_str().unwrap(),
        public_key.to_str().unwrap(),
        public_key.to_str().unwrap(),
        "3",
    ]);
    assert!(
        report.contains("BUSINESS (BIZ-TEST-001), seat 3 of 5"),
        "{report}"
    );
    assert!(report.contains("corp-baseline"), "{report}");
    assert!(report.ends_with("preflight: PASS"), "{report}");
}

/// Seat bounds are enforced at the same evaluate step the install uses:
/// an over-seat activation degrades typed to FREE — never a crash, never
/// a lockout of user data.
#[test]
fn over_seat_activation_degrades_typed() {
    let (sign_key, public_key) = dev_keys();
    let stage = scratch("seat");
    std::fs::write(
        stage.join("license-payload.json"),
        business_payload("BIZ-TEST-002", 5),
    )
    .expect("payload writes");
    provision_ok(&[
        "sign-license",
        stage.join("license-payload.json").to_str().unwrap(),
        sign_key.to_str().unwrap(),
        stage.join("license.json").to_str().unwrap(),
    ]);

    let err = provision_fails(&[
        "evaluate",
        stage.join("license.json").to_str().unwrap(),
        public_key.to_str().unwrap(),
        "6",
    ]);
    assert!(err.contains("FREE"), "{err}");
    assert!(err.contains("SeatOutOfRange"), "{err}");
}

/// A provisioned license whose signature does not verify — a tampered
/// payload, a wrong key — is caught before first boot, typed.
#[test]
fn tampered_license_fails_preflight_typed() {
    let (sign_key, public_key) = dev_keys();
    let stage = scratch("tamper");
    std::fs::write(
        stage.join("license-payload.json"),
        business_payload("BIZ-TEST-003", 2),
    )
    .expect("payload writes");
    provision_ok(&[
        "sign-license",
        stage.join("license-payload.json").to_str().unwrap(),
        sign_key.to_str().unwrap(),
        stage.join("license.json").to_str().unwrap(),
    ]);

    // Tamper the payload after signing: the detached signature no longer
    // matches, which the validator must catch.
    let mut file: soryn_core::license::LicenseFile = serde_json::from_str(
        &std::fs::read_to_string(stage.join("license.json")).expect("license reads"),
    )
    .expect("license parses");
    file.payload.license_id = "BIZ-FORGED".to_string();
    std::fs::write(
        stage.join("license.json"),
        serde_json::to_vec_pretty(&file).expect("tampered license serializes"),
    )
    .expect("tampered license writes");

    let err = provision_fails(&[
        "evaluate",
        stage.join("license.json").to_str().unwrap(),
        public_key.to_str().unwrap(),
    ]);
    assert!(err.contains("FREE"), "{err}");
}

/// A policy signed by a key the machine does not trust is never enforced
/// — the D8.2 rule at the provisioning gate. The preflight failure names
/// the reason; the machine reverts to no policy, not a deny-all.
#[test]
fn untrusted_policy_fails_preflight_typed() {
    let public_key = dev_keys().1;
    let other_pair = scratch("other-keys");
    // A fixed dev seed: the test proves a *different* key is untrusted,
    // not that the key is random — no rand dependency needed.
    let mut seed = [0u8; 32];
    seed[..15].copy_from_slice(b"soryn-other-key");
    let other_key = ed25519_dalek::SigningKey::from_bytes(&seed);
    std::fs::write(
        other_pair.join("admin-key.hex"),
        hex::encode(other_key.to_bytes()),
    )
    .expect("other key writes");

    let stage = scratch("policy-tamper");
    let policy_payload = serde_json::json!({
        "policy_id": "rogue-baseline",
        "issued_at": 1_767_139_200u64,
        "rules": [],
    })
    .to_string();
    std::fs::write(stage.join("policy-payload.json"), policy_payload).expect("payload writes");
    provision_ok(&[
        "sign-policy",
        stage.join("policy-payload.json").to_str().unwrap(),
        other_pair.join("admin-key.hex").to_str().unwrap(),
        stage.join("policy.json").to_str().unwrap(),
    ]);

    let err = provision_fails(&[
        "verify-policy",
        stage.join("policy.json").to_str().unwrap(),
        public_key.to_str().unwrap(),
    ]);
    assert!(err.contains("INACTIVE"), "{err}");
}

/// A deliberately policy-less install is a legitimate state: preflight
/// reports the note and still passes on the license alone.
#[test]
fn unmanaged_install_preflights_clean() {
    let (sign_key, public_key) = dev_keys();
    let stage = scratch("unmanaged");
    let install = scratch("unmanaged-install");
    std::fs::write(
        stage.join("license-payload.json"),
        business_payload("BIZ-TEST-004", 1),
    )
    .expect("payload writes");
    provision_ok(&[
        "sign-license",
        stage.join("license-payload.json").to_str().unwrap(),
        sign_key.to_str().unwrap(),
        stage.join("license.json").to_str().unwrap(),
    ]);
    std::fs::write(install.join("soryn-ui"), b"layout stub").expect("binary writes");
    std::fs::copy(stage.join("license.json"), install.join("license.json"))
        .expect("license copies");

    let report = provision_ok(&[
        "preflight",
        install.to_str().unwrap(),
        public_key.to_str().unwrap(),
        public_key.to_str().unwrap(),
        "1",
    ]);
    assert!(report.contains("no policy.json"), "{report}");
    assert!(report.ends_with("preflight: PASS"), "{report}");
}

/// The lib-level seam the binary rides on: evaluate a signed Business
/// license in-bounds and watch a wrong-key verification fail typed.
#[test]
fn signed_business_license_evaluates_business() {
    let seed: [u8; 32] = hex::decode(
        std::fs::read_to_string(dev_keys().0)
            .expect("seed reads")
            .trim(),
    )
    .expect("seed hex")
    .try_into()
    .expect("32-byte seed");
    let sign_key = ed25519_dalek::SigningKey::from_bytes(&seed);
    let payload: soryn_core::license::LicensePayload =
        serde_json::from_str(&business_payload("BIZ-TEST-005", 10)).expect("payload parses");
    let file = soryn_core::license::sign_payload(&sign_key, &payload).expect("signs");
    let raw = serde_json::to_vec(&file).expect("serializes");

    let validator = LicenseValidator::from_public_key_hex(
        &std::fs::read_to_string(dev_keys().1).expect("pubkey reads"),
    )
    .expect("validator builds");
    let state = validator.evaluate_bytes_with_seat(&raw, Some(7), 1_800_000_000);
    match state {
        LicenseState::Business { seat, seats, .. } => {
            assert_eq!((seat, seats), (7, 10));
        }
        other => panic!("expected Business, got {other:?}"),
    }
    // No seat activation: an unactivated pool is not a license to use one.
    assert_eq!(
        validator.evaluate_bytes(&raw, 1_800_000_000),
        LicenseState::Free {
            reason: FreeReason::SeatNotActivated
        }
    );
}
