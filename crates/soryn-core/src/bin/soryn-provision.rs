//! `soryn-provision` — D8.4 deployment tooling: sign and preflight the
//! Business-install artifacts offline, with no network and no management
//! plane.
//!
//! ```text
//! soryn-provision sign-license  <payload.json> <signing-key.hex> <out.json>
//! soryn-provision sign-policy   <payload.json> <admin-key.hex>   <out.json>
//! soryn-provision evaluate      <license.json> <license-pubkey.hex> [seat]
//! soryn-provision verify-policy <policy.json>  <admin-pubkey.hex>
//! soryn-provision preflight     <install-dir> <license-pubkey.hex> <admin-pubkey.hex> [seat]
//! ```
//!
//! This is owner/IT tooling in the `soryn-plugin-pack` mold: the shipped
//! app never signs anything (D6.3/D8.2 rule), so signing lives in a
//! separate binary the release ZIP does not distribute. Keys are hex files
//! passed as arguments — never constants in the tree (the
//! `assemble-catalog.sh` rule). `preflight` is the acceptance surface: it
//! proves a provisioned install layout — app binary, signed license, signed
//! policy, seat in bounds — evaluates typed before the first boot, so a
//! provisioning mistake surfaces in CI instead of on a user's machine.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ed25519_dalek::{SigningKey, VerifyingKey};
use soryn_core::config_path::{LICENSE_FILE, POLICY_FILE};
use soryn_core::license::{LicenseState, LicenseValidator};
use soryn_core::policy::PolicyValidator;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match run(&args) {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

/// Tool errors are one `String` deep: every failure below renders a typed
/// lib error or a named argument problem, and the CLI's only job is exit
/// status and stderr. A panic is never the failure path.
type Fail = String;

fn run(args: &[String]) -> Result<String, Fail> {
    match args.get(1).map(String::as_str) {
        Some("sign-license") => {
            let [payload, key, out] = three_args(args)?;
            sign_license(Path::new(&payload), Path::new(&key), Path::new(&out))
        }
        Some("sign-policy") => {
            let [payload, key, out] = three_args(args)?;
            sign_policy(Path::new(&payload), Path::new(&key), Path::new(&out))
        }
        Some("evaluate") => {
            let (license, pubkey, seat) =
                two_or_seat(args, "evaluate expects <license.json> <pubkey.hex> [seat]")?;
            evaluate(Path::new(&license), Path::new(&pubkey), seat)
        }
        Some("verify-policy") => {
            let [policy, pubkey] =
                two_args(args, "verify-policy expects <policy.json> <pubkey.hex>")?;
            verify_policy(Path::new(&policy), Path::new(&pubkey))
        }
        Some("preflight") => {
            let (dir, license_key, policy_key, seat) = three_or_seat(
                args,
                "preflight expects <install-dir> <license-pubkey.hex> <policy-pubkey.hex> [seat]",
            )?;
            preflight(
                Path::new(&dir),
                Path::new(&license_key),
                Path::new(&policy_key),
                seat,
            )
        }
        _ => Err(USAGE.to_string()),
    }
}

const USAGE: &str =
    "usage: soryn-provision <sign-license|sign-policy|evaluate|verify-policy|preflight> <args>";

fn three_args(args: &[String]) -> Result<[String; 3], Fail> {
    match (args.get(2), args.get(3), args.get(4)) {
        (Some(a), Some(b), Some(c)) => Ok([a.clone(), b.clone(), c.clone()]),
        _ => Err(USAGE.to_string()),
    }
}

fn two_args(args: &[String], usage: &str) -> Result<[String; 2], Fail> {
    match (args.get(2), args.get(3)) {
        (Some(a), Some(b)) => Ok([a.clone(), b.clone()]),
        _ => Err(usage.to_string()),
    }
}

/// Positional args `args[2..=3]` plus an optional trailing seat — the
/// shape `evaluate` takes.
fn two_or_seat(args: &[String], usage: &str) -> Result<(String, String, Option<u32>), Fail> {
    if args.len() < 4 {
        return Err(usage.to_string());
    }
    let [a, b] = [args[2].clone(), args[3].clone()];
    let seat = match args.get(4) {
        Some(raw) => Some(
            raw.trim()
                .parse::<u32>()
                .map_err(|_| format!("{usage} — seat must be a 1-based integer, got '{raw}'"))?,
        ),
        None => None,
    };
    Ok((a, b, seat))
}

/// Positional args `args[2..=4]` plus an optional trailing seat — the
/// shape `preflight` takes.
fn three_or_seat(
    args: &[String],
    usage: &str,
) -> Result<(String, String, String, Option<u32>), Fail> {
    if args.len() < 5 {
        return Err(usage.to_string());
    }
    let [a, b, c] = [args[2].clone(), args[3].clone(), args[4].clone()];
    let seat = match args.get(5) {
        Some(raw) => Some(
            raw.trim()
                .parse::<u32>()
                .map_err(|_| format!("{usage} — seat must be a 1-based integer, got '{raw}'"))?,
        ),
        None => None,
    };
    Ok((a, b, c, seat))
}

fn read_hex_key(path: &Path, what: &str) -> Result<Vec<u8>, Fail> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("{} key could not be read ({}): {err}", what, path.display()))?;
    hex::decode(text.trim())
        .map_err(|err| format!("{} key ({}): bad hex: {err}", what, path.display()))
}

/// A key file's text, trimmed — the deploy-time form a validator's
/// `from_public_key_hex` takes (hex characters, not decoded bytes).
fn read_hex_text(path: &Path, what: &str) -> Result<String, Fail> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("{} key could not be read ({}): {err}", what, path.display()))?;
    Ok(text.trim().to_string())
}

fn signing_key(path: &Path) -> Result<SigningKey, Fail> {
    let seed: [u8; 32] = read_hex_key(path, "signing")?.try_into().map_err(|_| {
        format!(
            "signing seed must be exactly 32 bytes of hex ({})",
            path.display()
        )
    })?;
    Ok(SigningKey::from_bytes(&seed))
}

fn verifying_key(path: &Path) -> Result<VerifyingKey, Fail> {
    let bytes: [u8; 32] = read_hex_key(path, "public")?.try_into().map_err(|_| {
        format!(
            "public key must be exactly 32 bytes of hex ({})",
            path.display()
        )
    })?;
    VerifyingKey::from_bytes(&bytes)
        .map_err(|err| format!("public key ({}): {err}", path.display()))
}

/// Sign a `LicensePayload` document into the exact shape `LicenseValidator`
/// verifies — `soryn_core::license::sign_payload`, never a local re-hash.
fn sign_license(payload_path: &Path, key_path: &Path, out_path: &Path) -> Result<String, Fail> {
    let raw = std::fs::read(payload_path)
        .map_err(|err| format!("license payload ({}): {err}", payload_path.display()))?;
    let payload: soryn_core::license::LicensePayload =
        serde_json::from_slice(&raw).map_err(|err| {
            format!(
                "license payload ({}): malformed: {err}",
                payload_path.display()
            )
        })?;
    let key = signing_key(key_path)?;
    let file = soryn_core::license::sign_payload(&key, &payload)
        .map_err(|err| format!("license signing: {err}"))?;
    let out =
        serde_json::to_vec_pretty(&file).map_err(|err| format!("license serialization: {err}"))?;
    std::fs::write(out_path, out)
        .map_err(|err| format!("failed to write {}: {err}", out_path.display()))?;
    Ok(format!(
        "signed license '{}' (tier: {:?}, seats: {:?}) -> {}",
        payload.license_id,
        payload.tier,
        payload.seats,
        out_path.display()
    ))
}

/// Sign a `PolicyPayload` into the shape `PolicyValidator` verifies —
/// `soryn_core::policy::sign_policy`.
fn sign_policy(payload_path: &Path, key_path: &Path, out_path: &Path) -> Result<String, Fail> {
    let raw = std::fs::read(payload_path)
        .map_err(|err| format!("policy payload ({}): {err}", payload_path.display()))?;
    let payload: soryn_core::policy::PolicyPayload =
        serde_json::from_slice(&raw).map_err(|err| {
            format!(
                "policy payload ({}): malformed: {err}",
                payload_path.display()
            )
        })?;
    let key = signing_key(key_path)?;
    let file = soryn_core::policy::sign_policy(&key, &payload)
        .map_err(|err| format!("policy signing: {err}"))?;
    let out =
        serde_json::to_vec_pretty(&file).map_err(|err| format!("policy serialization: {err}"))?;
    std::fs::write(out_path, out)
        .map_err(|err| format!("failed to write {}: {err}", out_path.display()))?;
    Ok(format!(
        "signed policy '{}' ({} rule(s)) -> {}",
        payload.policy_id,
        payload.rules.len(),
        out_path.display()
    ))
}

/// Evaluate a signed license file against a public key and optional seat
/// activation. Prints the typed state — the CI assertions read this line.
fn evaluate(license_path: &Path, pubkey_path: &Path, seat: Option<u32>) -> Result<String, Fail> {
    let key = verifying_key(pubkey_path)?;
    let validator = LicenseValidator::new(key);
    let now = now_unix();
    let state = validator.evaluate_with_seat(license_path, seat, now);
    let seat_note = match seat {
        Some(seat) => format!(" on seat {seat}"),
        None => String::new(),
    };
    match &state {
        LicenseState::Pro { license_id, .. } => Ok(format!(
            "license: PRO ({license_id}){seat_note} — verifies and is within its dates"
        )),
        LicenseState::Business {
            license_id,
            seats,
            seat: activated,
            ..
        } => Ok(format!(
            "license: BUSINESS ({license_id}){seat_note} — seat {activated} of {seats}"
        )),
        LicenseState::Free { reason } => Err(format!(
            "license evaluates to FREE: {reason:?} (deployment mistake, not a lockout)"
        )),
    }
}

/// Evaluate an admin policy file against a public key. An inactive policy
/// is a typed report, not an error — a deliberately unsigned install is a
/// legitimate state — but a provisioning run that expected enforcement
/// reads the reason.
fn verify_policy(policy_path: &Path, pubkey_path: &Path) -> Result<String, Fail> {
    let validator = PolicyValidator::new(verifying_key(pubkey_path)?);
    let payload = match validator.validate(policy_path, now_unix()) {
        Ok(payload) => payload,
        Err(err) => return Err(format!("policy is INACTIVE: {err}")),
    };
    Ok(format!(
        "policy: ACTIVE '{}' — {} deny rule(s) enforced at invoke",
        payload.policy_id,
        payload.rules.len()
    ))
}

/// The unattended-install gate: check the layout a silent install must
/// produce, then prove the provisioned license and policy verify. Any
/// failure is typed, names the artifact, and exits 1 — the script (CI or
/// operator) stops before first boot.
fn preflight(
    install_dir: &Path,
    license_pubkey: &Path,
    policy_pubkey: &Path,
    seat: Option<u32>,
) -> Result<String, Fail> {
    let mut report = Vec::new();

    // Layout: the app binary and both provisioned artifacts must exist.
    // The release is a bare-exe ZIP, so the binary is exe-adjacent in the
    // install dir by construction.
    let mut binary: Option<PathBuf> = None;
    for name in ["soryn-ui.exe", "soryn-ui"] {
        let candidate = install_dir.join(name);
        if candidate.exists() {
            binary = Some(candidate);
            break;
        }
    }
    match binary {
        Some(found) => report.push(format!("ok: app binary at {}", found.display())),
        None => {
            return Err(format!(
                "preflight: no app binary (soryn-ui.exe / soryn-ui) in {}",
                install_dir.display()
            ))
        }
    }

    let license_path = install_dir.join(LICENSE_FILE);
    if !license_path.exists() {
        return Err(format!(
            "preflight: missing {} in install dir",
            LICENSE_FILE
        ));
    }
    let pubkey_hex = read_hex_text(license_pubkey, "license public")?;
    let validator = LicenseValidator::from_public_key_hex(&pubkey_hex)
        .map_err(|err| format!("license public key: {err}"))?;
    let state = validator.evaluate_with_seat(&license_path, seat, now_unix());
    match &state {
        LicenseState::Pro { license_id, .. } => {
            report.push(format!("ok: license verifies — PRO ({license_id})"))
        }
        LicenseState::Business {
            license_id,
            seats,
            seat: activated,
            ..
        } => report.push(format!(
            "ok: license verifies — BUSINESS ({license_id}), seat {activated} of {seats}"
        )),
        LicenseState::Free { reason } => {
            return Err(format!(
                "preflight: {} evaluates to FREE: {reason:?}",
                LICENSE_FILE
            ))
        }
    }

    let policy_path = install_dir.join(POLICY_FILE);
    if !policy_path.exists() {
        report.push(format!(
            "note: no {} in install dir — unmanaged machine, permission model governs alone",
            POLICY_FILE
        ));
    } else {
        let admin_hex = read_hex_text(policy_pubkey, "admin public")?;
        let validator = PolicyValidator::from_public_key_hex(&admin_hex)
            .map_err(|err| format!("admin public key: {err}"))?;
        match validator.validate(&policy_path, now_unix()) {
            Ok(payload) => report.push(format!(
                "ok: policy verifies and is enforced — '{}' ({} deny rule(s))",
                payload.policy_id,
                payload.rules.len()
            )),
            Err(err) => return Err(format!("preflight: {} is INACTIVE: {err}", POLICY_FILE)),
        }
    }

    report.push("preflight: PASS".to_string());
    Ok(report.join("\n"))
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}
