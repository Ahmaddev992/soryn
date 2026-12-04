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
/// when validation fails, expires, or the file is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LicenseTier {
    Pro,
}

/// The signed payload. Serialized exactly as-is for signing: serde derives
/// give a canonical byte string (fixed field order, no maps), so the bytes
/// a signer signs are the bytes a verifier reconstructs.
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
}

/// The outcome of evaluating a license file. Constructed, never panicked
/// into: any input — absent, corrupt, forged, stale — lands here typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LicenseState {
    /// A currently-valid license.
    Pro {
        license_id: String,
        /// `None` means non-expiring.
        expires_at: Option<u64>,
    },
    /// Free tier, with the reason. User data access is identical in both
    /// states — the tier gates Pro features at the registry, never data.
    Free { reason: FreeReason },
}

impl LicenseState {
    /// Whether user-facing features may treat this machine as Pro.
    pub fn is_pro(&self) -> bool {
        matches!(self, LicenseState::Pro { .. })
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
    /// a path (the D6.5 import flow's re-evaluation).
    pub fn evaluate_bytes(&self, raw: &[u8], now_unix: u64) -> LicenseState {
        match self.validate_bytes(raw, now_unix) {
            Ok(payload) => LicenseState::Pro {
                license_id: payload.license_id,
                expires_at: payload.expires_at,
            },
            Err(_) => LicenseState::Free {
                reason: FreeReason::Malformed("invalid license document".to_string()),
            },
        }
    }

    /// Full evaluation with graceful reversion: every failure mode — absent,
    /// unreadable, malformed, forged, expired — resolves to
    /// [`LicenseState::Free`] with the reason. This is the tier surface the
    /// shell and the entitlement check consume; it never fails and never
    /// blocks access to user data.
    pub fn evaluate<P: AsRef<Path>>(&self, path: P, now_unix: u64) -> LicenseState {
        match self.validate(path, now_unix) {
            Ok(payload) => LicenseState::Pro {
                license_id: payload.license_id,
                expires_at: payload.expires_at,
            },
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
        Ok(file.payload.clone())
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
