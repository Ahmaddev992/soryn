//! Offline license validation for SORYN Pro (stage-6 D6.3).
//!
//! A license is a small JSON file: a payload (license id, tier, issue time,
//! optional expiry) plus an Ed25519 signature over the payload's canonical
//! JSON serialization. Validation is entirely offline — file read + signature
//! check + expiry comparison. There is no account, no network egress, no
//! telemetry anywhere in this module, and nothing here ever blocks access to
//! user data: every failure mode resolves to a typed [`LicenseState::Free`]
//! with the reason attached, per the graceful-reversion rule in the spec.
//!
//! Signing keys are Ed25519. The repository carries a dev keypair under
//! `dev-keys/` for CI only; the production signing key is owner territory
//! and never enters the repo (see `dev-keys/README.md`).
//!
//! The clock is injected (`now_unix`) so expiry logic is deterministic and
//! testable; callers pass the current unix time in seconds.

use ed25519_dalek::{Signature, Signer, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// The tier a license grants. Free needs no license — it is what remains
/// when validation fails, expires, or the file is absent. `Business` is
/// stage-8's per-seat tier: the same offline validation path, plus a seat
/// count and a seat activation (D8.1). A Business license grants
/// everything Pro does, for `seats` machines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LicenseTier {
    Pro,
    Business,
}

/// The signed payload. Serialized exactly as-is for signing: serde derives
/// give a canonical byte string (fixed field order, no maps), so the bytes
/// a signer signs are the bytes a verifier reconstructs.
///
/// Field-append compatibility: `seats` was added in stage 8 after Pro
/// licenses existed. It is declared **last** and skipped when `None`, so a
/// Pro payload serializes to byte-identical JSON in both formats — a
/// stage-6 signature still verifies against a stage-8 verifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicensePayload {
    /// Opaque identifier for support and revocation lists. Not an account:
    /// it carries no user identity.
    pub license_id: String,
    pub tier: LicenseTier,
    /// Unix time (seconds) the license was issued.
    pub issued_at: u64,
    /// Unix time (seconds) after which the license is expired.
    /// `None` means non-expiring (perpetual).
    pub expires_at: Option<u64>,
    /// Business only: how many machines the license covers (D8.1).
    /// `None` on a Pro license. Verified invariants: a Business payload
    /// declares at least one seat; a Pro payload declares none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seats: Option<u32>,
}

/// The on-disk document: payload plus detached signature (hex-encoded).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicenseFile {
    pub payload: LicensePayload,
    /// Hex-encoded Ed25519 signature over `serde_json::to_vec(&payload)`.
    pub signature: String,
}

/// Why the machine is on the free tier. Typed, never a crash, never a lockout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreeReason {
    /// No license file at the expected path — the ordinary free-tier state.
    NoLicenseFile,
    /// The file exists but could not be read.
    Unreadable(String),
    /// The file is not valid JSON or not the expected shape.
    Malformed(String),
    /// The signature does not verify against the payload.
    BadSignature,
    /// A validly signed license whose expiry has passed.
    Expired { expired_at: u64 },
    /// A Business license (D8.1) is installed and verifies, but was
    /// evaluated without a seat activation. It grants nothing until a
    /// seat is claimed — an unactivated pool of seats is not a license
    /// to use one.
    SeatNotActivated,
    /// The seat activation claimed (1-based) is outside the license's
    /// seat pool — over-seat activation, rejected typed.
    SeatOutOfRange { seat: u32, seats: u32 },
}

/// The outcome of evaluating a license file. Constructed, never panicked
/// into: any input — absent, corrupt, forged, stale — lands here typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LicenseState {
    /// A currently-valid Pro license.
    Pro {
        license_id: String,
        /// `None` means non-expiring.
        expires_at: Option<u64>,
    },
    /// A currently-valid Business license (D8.1), activated on a seat
    /// within its pool. Grants everything Pro does, on this machine.
    Business {
        license_id: String,
        /// `None` means non-expiring.
        expires_at: Option<u64>,
        /// Total seats the license covers (≥ 1, signature-verified).
        seats: u32,
        /// The 1-based seat this machine activated.
        seat: u32,
    },
    /// Free tier, with the reason. User data access is identical in all
    /// three states — the tier gates Pro features at the registry, never
    /// data.
    Free { reason: FreeReason },
}

impl LicenseState {
    /// Whether user-facing features may treat this machine as Pro. A
    /// Business license qualifies: it is a superset of Pro (D8.1).
    pub fn is_pro(&self) -> bool {
        matches!(
            self,
            LicenseState::Pro { .. } | LicenseState::Business { .. }
        )
    }

    /// Whether this is an activated Business license specifically.
    pub fn is_business(&self) -> bool {
        matches!(self, LicenseState::Business { .. })
    }
}

/// Strict-path errors for [`LicenseValidator::validate`]. Evaluation
/// (`evaluate`) maps every one of these into a `Free` state instead.
#[derive(Debug, thiserror::Error)]
pub enum LicenseError {
    #[error("license file could not be read: {0}")]
    Io(#[from] std::io::Error),
    #[error("license file is malformed: {0}")]
    Malformed(String),
    #[error("license signature does not verify")]
    BadSignature,
    #[error("license expired at unix time {expired_at}")]
    Expired { expired_at: u64 },
}

/// Verifies license files against one public key.
///
/// Construct with the deployment's public key (`from_public_key_hex`); the
/// matching private key never lives in this process or this repo.
#[derive(Debug, Clone)]
pub struct LicenseValidator {
    key: VerifyingKey,
}

impl LicenseValidator {
    /// A validator for the given Ed25519 public key.
    pub fn new(key: VerifyingKey) -> Self {
        Self { key }
    }

    /// Builds a validator from a hex-encoded 32-byte Ed25519 public key.
    pub fn from_public_key_hex(hex_key: &str) -> Result<Self, LicenseError> {
        let bytes = decode_hex(hex_key)?;
        let key = VerifyingKey::from_bytes(&bytes.try_into().map_err(|_| {
            LicenseError::Malformed("public key must be exactly 32 bytes".to_string())
        })?)
        .map_err(|_| LicenseError::Malformed("invalid Ed25519 public key".to_string()))?;
        Ok(Self { key })
    }

    /// Strict validation: read, parse, verify, check expiry. Returns the
    /// payload on success or a typed error — for call sites that must
    /// distinguish "why not Pro".
    pub fn validate<P: AsRef<Path>>(
        &self,
        path: P,
        now_unix: u64,
    ) -> Result<LicensePayload, LicenseError> {
        let raw = std::fs::read(path)?;
        self.validate_bytes(&raw, now_unix)
    }

    /// Strict validation over in-memory bytes — the import path (D6.5)
    /// validates a picked file's or pasted text's contents *before*
    /// anything is written to disk. Same parse/verify/expiry contract as
    /// [`Self::validate`].
    pub fn validate_bytes(
        &self,
        raw: &[u8],
        now_unix: u64,
    ) -> Result<LicensePayload, LicenseError> {
        let file: LicenseFile =
            serde_json::from_slice(raw).map_err(|e| LicenseError::Malformed(e.to_string()))?;
        self.verify_payload(&file, now_unix)
    }

    /// Full evaluation over in-memory bytes — the byte counterpart of
    /// [`Self::evaluate`], for callers holding the document rather than
    /// a path (the D6.5 import flow's re-evaluation). No seat activation:
    /// a Business license evaluates to [`FreeReason::SeatNotActivated`].
    pub fn evaluate_bytes(&self, raw: &[u8], now_unix: u64) -> LicenseState {
        self.evaluate_bytes_with_seat(raw, None, now_unix)
    }

    /// Evaluation with a seat activation (D8.1): the byte counterpart of
    /// [`Self::evaluate_with_seat`]. On a Pro payload the seat is simply
    /// ignored — Pro has no seat pool, so a uniform deploy path may pass
    /// a seat everywhere without erroring Pro installs.
    pub fn evaluate_bytes_with_seat(
        &self,
        raw: &[u8],
        seat: Option<u32>,
        now_unix: u64,
    ) -> LicenseState {
        match self.validate_bytes(raw, now_unix) {
            Ok(payload) => state_for_payload(&payload, seat),
            Err(_) => LicenseState::Free {
                reason: FreeReason::Malformed("invalid license document".to_string()),
            },
        }
    }

    /// Full evaluation with graceful reversion: every failure mode — absent,
    /// unreadable, malformed, forged, expired, seat not activated or out of
    /// range — resolves to [`LicenseState::Free`] with the reason. This is
    /// the tier surface the shell and the entitlement check consume; it
    /// never fails and never blocks access to user data.
    ///
    /// No seat activation: a Business license evaluates to
    /// [`FreeReason::SeatNotActivated`] here — use [`Self::evaluate_with_seat`]
    /// where a seat was provisioned.
    pub fn evaluate<P: AsRef<Path>>(&self, path: P, now_unix: u64) -> LicenseState {
        self.evaluate_with_seat(path, None, now_unix)
    }

    /// [`Self::evaluate`] with a seat activation (D8.1): a valid Business
    /// license claimed on a seat within its pool resolves
    /// [`LicenseState::Business`]; a seat outside `1..=seats` degrades typed
    /// to [`FreeReason::SeatOutOfRange`] — over-seat activation rejected,
    /// never a crash, never a lockout. On a Pro payload the seat is ignored
    /// (see [`Self::evaluate_bytes_with_seat`]).
    pub fn evaluate_with_seat<P: AsRef<Path>>(
        &self,
        path: P,
        seat: Option<u32>,
        now_unix: u64,
    ) -> LicenseState {
        match self.validate(path, now_unix) {
            Ok(payload) => state_for_payload(&payload, seat),
            Err(LicenseError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                LicenseState::Free {
                    reason: FreeReason::NoLicenseFile,
                }
            }
            Err(LicenseError::Io(e)) => LicenseState::Free {
                reason: FreeReason::Unreadable(e.to_string()),
            },
            Err(LicenseError::Malformed(m)) => LicenseState::Free {
                reason: FreeReason::Malformed(m),
            },
            Err(LicenseError::BadSignature) => LicenseState::Free {
                reason: FreeReason::BadSignature,
            },
            Err(LicenseError::Expired { expired_at }) => LicenseState::Free {
                reason: FreeReason::Expired { expired_at },
            },
        }
    }

    /// Verify one parsed file's signature and expiry against the payload.
    fn verify_payload(
        &self,
        file: &LicenseFile,
        now_unix: u64,
    ) -> Result<LicensePayload, LicenseError> {
        let payload_bytes = serde_json::to_vec(&file.payload)
            .map_err(|e| LicenseError::Malformed(e.to_string()))?;
        let sig_bytes = decode_hex(&file.signature)?;
        let sig = Signature::from_slice(&sig_bytes).map_err(|_| LicenseError::BadSignature)?;
        self.key
            .verify(&payload_bytes, &sig)
            .map_err(|_| LicenseError::BadSignature)?;
        if let Some(expires_at) = file.payload.expires_at {
            if now_unix >= expires_at {
                return Err(LicenseError::Expired {
                    expired_at: expires_at,
                });
            }
        }
        check_payload_invariants(&file.payload)?;
        Ok(file.payload.clone())
    }
}

/// The tier/seat invariants every verified payload must satisfy (D8.1).
/// Checked only *after* the signature verifies, so a tampered payload is
/// always BadSignature — the invariants never leak which field to forge.
/// A key-signed but contradictory payload (Business without seats, Pro
/// with seats) is a signer mistake and is typed Malformed.
fn check_payload_invariants(payload: &LicensePayload) -> Result<(), LicenseError> {
    match payload.tier {
        LicenseTier::Pro if payload.seats.is_some() => Err(LicenseError::Malformed(
            "pro license must not declare seats".to_string(),
        )),
        LicenseTier::Business if payload.seats.unwrap_or(0) == 0 => Err(LicenseError::Malformed(
            "business license must declare at least one seat".to_string(),
        )),
        _ => Ok(()),
    }
}

/// Pure seat resolution (D8.1): a verified payload plus an optional seat
/// activation, to a license state. The single place the seat rules live:
/// Pro ignores the seat (no pool to exceed); Business without a seat is
/// not yet activated; a seat outside `1..=seats` is over-activation.
/// Total and total-free — every (payload, seat) pair lands somewhere
/// typed, nothing panics, nothing locks data out.
fn state_for_payload(payload: &LicensePayload, seat: Option<u32>) -> LicenseState {
    match (payload.tier, seat) {
        (LicenseTier::Pro, _) => LicenseState::Pro {
            license_id: payload.license_id.clone(),
            expires_at: payload.expires_at,
        },
        (LicenseTier::Business, None) => LicenseState::Free {
            reason: FreeReason::SeatNotActivated,
        },
        (LicenseTier::Business, Some(seat)) => {
            let seats = payload.seats.unwrap_or(0);
            if seat == 0 || seat > seats {
                LicenseState::Free {
                    reason: FreeReason::SeatOutOfRange { seat, seats },
                }
            } else {
                LicenseState::Business {
                    license_id: payload.license_id.clone(),
                    expires_at: payload.expires_at,
                    seats,
                    seat,
                }
            }
        }
    }
}

/// Signs a payload with the given Ed25519 signing key, producing the exact
/// document shape [`LicenseValidator`] verifies. Compiled for tests, dev
/// tooling, and CI fixtures only — the shipped app never signs licenses.
pub fn sign_payload(
    signing_key: &ed25519_dalek::SigningKey,
    payload: &LicensePayload,
) -> Result<LicenseFile, LicenseError> {
    let payload_bytes =
        serde_json::to_vec(payload).map_err(|e| LicenseError::Malformed(e.to_string()))?;
    let sig = signing_key.sign(&payload_bytes);
    Ok(LicenseFile {
        payload: payload.clone(),
        signature: hex::encode(sig.to_bytes()),
    })
}

fn decode_hex(s: &str) -> Result<Vec<u8>, LicenseError> {
    hex::decode(s.trim()).map_err(|e| LicenseError::Malformed(format!("bad hex: {e}")))
}

/// CI fixtures for other crates' entitlement tests (D6.2 assembly):
/// the dev keypair and a signed Pro license. Test-only — the shipped
/// binary carries no key material or fixture code.
#[cfg(test)]
pub(crate) mod fixtures {

    use super::*;
    use ed25519_dalek::SigningKey;

    pub(crate) fn dev_signing_key() -> SigningKey {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let seed_hex = std::fs::read_to_string(format!("{manifest}/dev-keys/dev-signing-key.hex"))
            .expect("dev signing key must exist in-repo for CI");
        let seed: [u8; 32] = decode_hex(&seed_hex)
            .expect("dev seed is hex")
            .try_into()
            .expect("dev seed is 32 bytes");
        SigningKey::from_bytes(&seed)
    }

    /// The dev public key as the hex string a deployment would pass
    /// via `SORYN_LICENSE_PUBKEY`.
    pub(crate) fn dev_pubkey_hex() -> String {
        hex::encode(dev_signing_key().verifying_key().to_bytes())
    }

    /// A signed perpetual Pro license: the payload and the exact
    /// bytes of its `license.json`.
    pub(crate) fn signed_pro_license() -> (LicensePayload, Vec<u8>) {
        let payload = LicensePayload {
            license_id: "0f8a6e2c-4b7d-4a1e-9c3f-2d5b8a7e6c4d".to_string(),
            tier: LicenseTier::Pro,
            issued_at: 1_700_000_000,
            expires_at: None,
            seats: None,
        };
        let file =
            sign_payload(&dev_signing_key(), &payload).expect("signing a payload cannot fail");
        let bytes = serde_json::to_vec_pretty(&file).unwrap();
        (payload, bytes)
    }

    /// A signed perpetual Business license covering `seats` machines
    /// (D8.1). Test-only, like the Pro fixture — the shipped binary
    /// signs nothing.
    pub(crate) fn signed_business_license(seats: u32) -> (LicensePayload, Vec<u8>) {
        let payload = LicensePayload {
            license_id: "b7d4e8f1-2a3c-4d5e-8f90-1a2b3c4d5e6f".to_string(),
            tier: LicenseTier::Business,
            issued_at: 1_700_000_000,
            expires_at: None,
            seats: Some(seats),
        };
        let file =
            sign_payload(&dev_signing_key(), &payload).expect("signing a payload cannot fail");
        let bytes = serde_json::to_vec_pretty(&file).unwrap();
        (payload, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// The in-repo dev keypair (CI only — see dev-keys/README.md). The seed
    /// is loaded from disk so the shipped binary never embeds key material.
    fn dev_signing_key() -> SigningKey {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let seed_hex = std::fs::read_to_string(format!("{manifest}/dev-keys/dev-signing-key.hex"))
            .expect("dev signing key must exist in-repo for CI");
        let seed: [u8; 32] = decode_hex(&seed_hex)
            .expect("dev seed is hex")
            .try_into()
            .expect("dev seed is 32 bytes");
        SigningKey::from_bytes(&seed)
    }

    fn dev_validator() -> LicenseValidator {
        let verifying = dev_signing_key().verifying_key();
        LicenseValidator::new(verifying)
    }

    fn pro_payload(expires_at: Option<u64>) -> LicensePayload {
        LicensePayload {
            license_id: "0f8a6e2c-4b7d-4a1e-9c3f-2d5b8a7e6c4d".to_string(),
            tier: LicenseTier::Pro,
            issued_at: 1_700_000_000,
            expires_at,
            seats: None,
        }
    }

    fn business_payload(seats: u32, expires_at: Option<u64>) -> LicensePayload {
        LicensePayload {
            license_id: "b7d4e8f1-2a3c-4d5e-8f90-1a2b3c4d5e6f".to_string(),
            tier: LicenseTier::Business,
            issued_at: 1_700_000_000,
            expires_at,
            seats: Some(seats),
        }
    }

    fn write_license(path: &Path, payload: &LicensePayload, key: &SigningKey) {
        let file = sign_payload(key, payload).expect("signing a payload cannot fail");
        std::fs::write(path, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
    }

    #[test]
    fn public_key_hex_roundtrip() {
        let key = dev_signing_key();
        let hex_key = hex::encode(key.verifying_key().to_bytes());
        assert!(LicenseValidator::from_public_key_hex(&hex_key).is_ok());
        assert!(matches!(
            LicenseValidator::from_public_key_hex("zz"),
            Err(LicenseError::Malformed(_))
        ));
    }

    #[test]
    fn valid_license_evaluates_pro() {
        let dir = std::env::temp_dir().join("soryn-license-valid");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &pro_payload(Some(4_102_444_800)), &dev_signing_key());

        let state = dev_validator().evaluate(&path, 1_760_000_000);
        assert!(state.is_pro(), "expected Pro, got {state:?}");
        assert_eq!(
            state,
            LicenseState::Pro {
                license_id: "0f8a6e2c-4b7d-4a1e-9c3f-2d5b8a7e6c4d".to_string(),
                expires_at: Some(4_102_444_800),
            }
        );
    }

    #[test]
    fn perpetual_license_never_expires() {
        let dir = std::env::temp_dir().join("soryn-license-perpetual");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &pro_payload(None), &dev_signing_key());

        let state = dev_validator().evaluate(&path, u64::MAX / 2);
        assert!(
            state.is_pro(),
            "non-expiring license must stay Pro: {state:?}"
        );
    }

    #[test]
    fn expired_license_degrades_to_free_typed() {
        let dir = std::env::temp_dir().join("soryn-license-expired");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &pro_payload(Some(1_760_000_000)), &dev_signing_key());

        let state = dev_validator().evaluate(&path, 1_760_000_001);
        assert_eq!(
            state,
            LicenseState::Free {
                reason: FreeReason::Expired {
                    expired_at: 1_760_000_000
                }
            }
        );
        assert!(!state.is_pro());
    }

    #[test]
    fn tampered_payload_fails_signature() {
        let dir = std::env::temp_dir().join("soryn-license-tampered");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &pro_payload(Some(4_102_444_800)), &dev_signing_key());

        // Flip the expiry in the file without re-signing: the payload no
        // longer matches the signature.
        let raw = std::fs::read_to_string(&path).unwrap();
        let tampered = raw.replace("4102444800", "1942444800");
        std::fs::write(&path, tampered).unwrap();

        let state = dev_validator().evaluate(&path, 1_760_000_000);
        assert_eq!(
            state,
            LicenseState::Free {
                reason: FreeReason::BadSignature
            }
        );
    }

    #[test]
    fn forged_signature_from_wrong_key_fails() {
        // A second, unrelated keypair: the signature is well-formed but not
        // from the dev key the validator trusts.
        let impostor = SigningKey::from_bytes(&[7u8; 32]);
        let dir = std::env::temp_dir().join("soryn-license-forged");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &pro_payload(Some(4_102_444_800)), &impostor);

        let state = dev_validator().evaluate(&path, 1_760_000_000);
        assert_eq!(
            state,
            LicenseState::Free {
                reason: FreeReason::BadSignature
            }
        );
    }

    #[test]
    fn missing_file_is_ordinary_free_tier() {
        let state = dev_validator().evaluate("/nonexistent/soryn/license.json", 1_760_000_000);
        assert_eq!(
            state,
            LicenseState::Free {
                reason: FreeReason::NoLicenseFile
            }
        );
    }

    #[test]
    fn malformed_file_degrades_to_free_typed() {
        let dir = std::env::temp_dir().join("soryn-license-malformed");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        std::fs::write(&path, b"{ not json").unwrap();

        let state = dev_validator().evaluate(&path, 1_760_000_000);
        assert!(matches!(
            state,
            LicenseState::Free {
                reason: FreeReason::Malformed(_)
            }
        ));
    }

    #[test]
    fn strict_validate_mirrors_evaluate() {
        let dir = std::env::temp_dir().join("soryn-license-strict");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &pro_payload(Some(4_102_444_800)), &dev_signing_key());

        let v = dev_validator();
        let payload = v.validate(&path, 1_760_000_000).expect("valid");
        assert_eq!(payload.tier, LicenseTier::Pro);
        assert!(v.validate(&path, 5_000_000_000).is_err());
    }

    #[test]
    fn license_file_serialization_roundtrips() {
        let payload = pro_payload(Some(4_102_444_800));
        let file = sign_payload(&dev_signing_key(), &payload).unwrap();
        let json = serde_json::to_vec(&file).unwrap();
        let parsed: LicenseFile = serde_json::from_slice(&json).unwrap();
        assert_eq!(parsed, file);
    }

    #[test]
    fn expiry_boundary_is_inclusive() {
        // `now >= expires_at` is expired; one second before is valid.
        let dir = std::env::temp_dir().join("soryn-license-boundary");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &pro_payload(Some(1_760_000_000)), &dev_signing_key());

        let v = dev_validator();
        assert!(!v.evaluate(&path, 1_760_000_000).is_pro());
        assert!(v.evaluate(&path, 1_759_999_999).is_pro());
    }

    // --- Business seats (D8.1) ---

    /// The stage-6 proof, replayed: a Pro payload serializes without the
    /// `seats` field, so a stage-6 signature verifies against the stage-8
    /// verifier — extend, not fork.
    #[test]
    fn pro_payload_serializes_without_the_seats_field() {
        let file = sign_payload(&dev_signing_key(), &pro_payload(None)).unwrap();
        let json = serde_json::to_vec(&file).unwrap();
        assert!(
            !String::from_utf8_lossy(&json).contains("seats"),
            "Pro payload must not carry the seats field: {json:?}"
        );
    }

    #[test]
    fn business_license_activates_on_a_valid_seat() {
        let dir = std::env::temp_dir().join("soryn-license-business-seat");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &business_payload(5, None), &dev_signing_key());

        let state = dev_validator().evaluate_with_seat(&path, Some(3), 1_760_000_000);
        assert_eq!(
            state,
            LicenseState::Business {
                license_id: "b7d4e8f1-2a3c-4d5e-8f90-1a2b3c4d5e6f".to_string(),
                expires_at: None,
                seats: 5,
                seat: 3,
            }
        );
        assert!(state.is_pro(), "Business is a Pro superset");
        assert!(state.is_business());
    }

    #[test]
    fn business_license_without_seat_is_not_activated() {
        let dir = std::env::temp_dir().join("soryn-license-business-noseat");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &business_payload(5, None), &dev_signing_key());

        let state = dev_validator().evaluate(&path, 1_760_000_000);
        assert_eq!(
            state,
            LicenseState::Free {
                reason: FreeReason::SeatNotActivated
            }
        );
        assert!(!state.is_pro());
    }

    #[test]
    fn over_seat_activation_is_rejected_typed() {
        let dir = std::env::temp_dir().join("soryn-license-business-overseat");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &business_payload(3, None), &dev_signing_key());

        let v = dev_validator();
        // One past the pool (seat 4 of 3), seat zero, and a wild claim —
        // all typed, none a panic or a crash.
        assert_eq!(
            v.evaluate_with_seat(&path, Some(4), 1_760_000_000),
            LicenseState::Free {
                reason: FreeReason::SeatOutOfRange { seat: 4, seats: 3 }
            }
        );
        assert_eq!(
            v.evaluate_with_seat(&path, Some(0), 1_760_000_000),
            LicenseState::Free {
                reason: FreeReason::SeatOutOfRange { seat: 0, seats: 3 }
            }
        );
        assert_eq!(
            v.evaluate_with_seat(&path, Some(u32::MAX), 1_760_000_000),
            LicenseState::Free {
                reason: FreeReason::SeatOutOfRange {
                    seat: u32::MAX,
                    seats: 3
                }
            }
        );
        // The last valid seat still activates.
        assert!(v
            .evaluate_with_seat(&path, Some(3), 1_760_000_000)
            .is_business());
    }

    #[test]
    fn expired_business_license_degrades_typed() {
        let dir = std::env::temp_dir().join("soryn-license-business-expired");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(
            &path,
            &business_payload(10, Some(1_760_000_000)),
            &dev_signing_key(),
        );

        let state = dev_validator().evaluate_with_seat(&path, Some(1), 1_760_000_001);
        assert_eq!(
            state,
            LicenseState::Free {
                reason: FreeReason::Expired {
                    expired_at: 1_760_000_000
                }
            }
        );
    }

    #[test]
    fn pro_license_ignores_a_passed_seat() {
        // A uniform deploy path may provision a seat everywhere; Pro has
        // no pool, so the seat is ignored rather than an error.
        let dir = std::env::temp_dir().join("soryn-license-pro-seat");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &pro_payload(None), &dev_signing_key());

        let state = dev_validator().evaluate_with_seat(&path, Some(2), 1_760_000_000);
        assert!(matches!(state, LicenseState::Pro { .. }), "{state:?}");
        assert!(!state.is_business());
    }

    #[test]
    fn contradictory_payloads_are_typed_malformed() {
        let dir = std::env::temp_dir().join("soryn-license-invariants");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        let v = dev_validator();

        // Key-signed but seatless Business: a signer mistake, typed.
        let mut seatless = business_payload(1, None);
        seatless.seats = None;
        write_license(&path, &seatless, &dev_signing_key());
        assert!(matches!(
            v.evaluate(&path, 1_760_000_000),
            LicenseState::Free {
                reason: FreeReason::Malformed(_)
            }
        ));

        // Key-signed Pro with a seat pool: the same, the other way.
        let mut seated = pro_payload(None);
        seated.seats = Some(3);
        write_license(&path, &seated, &dev_signing_key());
        assert!(matches!(
            v.evaluate(&path, 1_760_000_000),
            LicenseState::Free {
                reason: FreeReason::Malformed(_)
            }
        ));
    }

    #[test]
    fn tampered_seat_count_fails_signature_not_invariants() {
        // Flipping the seat count in the file without re-signing: the
        // signature check fires first — the invariants never tell a
        // forger which field to fix.
        let dir = std::env::temp_dir().join("soryn-license-business-tampered");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(&path, &business_payload(3, None), &dev_signing_key());

        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, raw.replace("\"seats\": 3", "\"seats\": 99")).unwrap();

        assert_eq!(
            dev_validator().evaluate_with_seat(&path, Some(50), 1_760_000_000),
            LicenseState::Free {
                reason: FreeReason::BadSignature
            }
        );
    }

    #[test]
    fn dev_keys_ship_as_a_paired_set() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let seed: [u8; 32] = decode_hex(
            &std::fs::read_to_string(format!("{manifest}/dev-keys/dev-signing-key.hex")).unwrap(),
        )
        .unwrap()
        .try_into()
        .unwrap();
        let signing = SigningKey::from_bytes(&seed);
        let expected_pub = hex::encode(signing.verifying_key().to_bytes());
        let stored_pub =
            std::fs::read_to_string(format!("{manifest}/dev-keys/dev-public-key.hex")).unwrap();
        assert_eq!(
            stored_pub.trim(),
            expected_pub,
            "dev keypair files must match"
        );
    }

    #[test]
    fn now_is_injectable_not_wall_clock() {
        // Guards the determinism contract: validation must take `now` as a
        // parameter, never read the wall clock internally. A payload expiring
        // "in the past" relative to a fixed now is expired regardless of the
        // machine's actual time — and vice versa.
        let real_now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let dir = std::env::temp_dir().join("soryn-license-injected-clock");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("license.json");
        write_license(
            &path,
            &pro_payload(Some(real_now + 1_000_000)),
            &dev_signing_key(),
        );

        assert!(dev_validator().evaluate(&path, real_now).is_pro());
        assert!(!dev_validator()
            .evaluate(&path, real_now + 1_000_001)
            .is_pro());
    }
}
