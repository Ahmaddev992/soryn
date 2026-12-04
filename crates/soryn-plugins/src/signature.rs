//! Publisher signature verification for plugin packages (stage-7 D7.2).
//!
//! A signed package is two files: the exact `.sorynplug` bytes (D7.1's
//! deterministic format — never modified post-signing) and a sidecar
//! `<name>.sorynplug.sig` carrying an Ed25519 signature over those bytes
//! plus the signer's public key and a stable publisher id. The shape
//! mirrors the D6.3 license file: hex-encoded signature, canonical JSON,
//! offline verification, typed failure on every path.
//!
//! The trust rule this module enforces (spec art_61FL8zYa, D7.2; the
//! rule `lib.rs` documented but nothing checked): a *verified* package
//! is the only thing that may take the in-process execution path.
//! Unsigned or untrusted packages keep working — in the helper process,
//! quotas always. [`classify_package`] is the routing decision; the
//! host calls it before `unpack_plugin` and before any code runs.
//!
//! Verification order is load-bearing: parse the sidecar, decode the
//! key, verify the signature cryptographically over the exact bytes,
//! and only then consult the trust store. A cryptographic failure and
//! an unknown publisher are different typed errors — the UI says
//! "tampered" for one and "unknown publisher" for the other.
//!
//! Signing keys are Ed25519 (`ed25519-dalek`, the D6.3 dependency). The
//! repository carries a dev keypair under `dev-keys/` for CI only; the
//! production publisher keys are owner territory and never enter the
//! repo (see `dev-keys/README.md`).

use ed25519_dalek::{Signature, Signer, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::error::PluginError;

/// The conventional extension for a package's signature sidecar:
/// `<name>.sorynplug.sig`.
pub const SIGNATURE_EXTENSION: &str = "sig";

/// The detached signature sidecar for a plugin package.
///
/// Serialized as canonical JSON (serde struct field order, no maps —
/// the same convention as the D6.3 `LicenseFile`). The signature is
/// over the *exact* package bytes; the deterministic package layout
/// (sorted entries, fixed-width framing) is what makes that verifiable
/// across faithful repacks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageSignature {
    /// Hex-encoded Ed25519 signature over the `.sorynplug` bytes.
    pub signature: String,
    /// Hex of the signer's 32-byte Ed25519 public key — the publisher
    /// identity the trust store pins against.
    pub public_key: String,
    /// Stable publisher identifier (e.g. `"soryn-first-party"`),
    /// displayed in the UI. The *key* is the identity that verifies;
    /// this is the human-readable handle.
    pub publisher_id: String,
}

/// A trusted publisher: the public key whose signatures are accepted
/// and the stable id it is known by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPublisher {
    pub publisher_id: String,
    pub verifying_key: VerifyingKey,
}

impl TrustedPublisher {
    /// A trusted publisher from a hex-encoded 32-byte public key.
    pub fn from_public_key_hex(publisher_id: &str, hex_key: &str) -> Result<Self, PluginError> {
        Ok(Self {
            publisher_id: publisher_id.to_string(),
            verifying_key: verifying_key_from_hex(hex_key)?,
        })
    }
}

/// The set of publishers whose signed packages may take the in-process
/// path. Loaded from a local, admin-provisioned file — the same offline
/// discipline as the license public key: no network, no account, no
/// phone-home.
#[derive(Debug, Clone, Default)]
pub struct PublisherTrustStore {
    publishers: Vec<TrustedPublisher>,
}

impl PublisherTrustStore {
    /// An empty store — nothing is trusted.
    pub fn empty() -> Self {
        Self::default()
    }

    /// A store trusting exactly the given publishers.
    pub fn new(publishers: Vec<TrustedPublisher>) -> Self {
        Self { publishers }
    }

    /// The trusted publisher for a hex public key, if any.
    pub fn find_by_key_hex(&self, hex_key: &str) -> Option<&TrustedPublisher> {
        // Trust is keyed on the *key bytes*, so case and whitespace in
        // the sidecar's hex cannot split one publisher into two.
        let wanted = match decode_hex(hex_key) {
            Ok(bytes) => bytes,
            Err(_) => return None,
        };
        self.publishers
            .iter()
            .find(|publisher| publisher.verifying_key.as_bytes() == wanted.as_slice())
    }

    pub fn publishers(&self) -> &[TrustedPublisher] {
        &self.publishers
    }
}

/// The outcome of the load-time trust decision — the routing the host
/// acts on before anything executes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageTrust {
    /// Verified against the trust store: may run in-process (the D2
    /// runtime, quotas unchanged).
    Signed {
        /// The publisher id from the trust store — the store's canonical
        /// spelling, not the sidecar's, so a spoofed id cannot ride a
        /// valid signature from a different publisher.
        publisher: String,
    },
    /// No sidecar or a signature from an untrusted key: helper process
    /// (D3), quotas enforced host+helper. The plugin still runs —
    /// verification never locks a user out of their own plugin.
    HelperOnly { reason: TrustDeficiency },
}

/// Why a package did not earn the in-process path. Typed so the UI can
/// distinguish "unsigned" from "unknown publisher" from "broken".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustDeficiency {
    /// No sidecar was provided — the ordinary unsigned-package state.
    Unsigned,
    /// A sidecar exists but its signature does not verify.
    BadSignature,
    /// The signature verifies but the key is not in the trust store.
    UntrustedPublisher,
}

/// Sign exact package bytes, producing the sidecar
/// [`verify_package`] consumes. Compiled for the review pipeline
/// (D7.3), dev tooling, and CI fixtures — the shipped app never signs.
pub fn sign_package(bytes: &[u8], key: &ed25519_dalek::SigningKey) -> PackageSignature {
    let sig = key.sign(bytes);
    PackageSignature {
        signature: hex::encode(sig.to_bytes()),
        public_key: hex::encode(key.verifying_key().to_bytes()),
        publisher_id: String::new(),
    }
}

/// Verify a package against its sidecar and a trust store.
///
/// Strict path for call sites that must distinguish *why* verification
/// failed: cryptographic failure and unknown publisher are distinct
/// typed errors. Returns the publisher id from the trust store on
/// success.
pub fn verify_package(
    package_bytes: &[u8],
    sig: &PackageSignature,
    trusted: &PublisherTrustStore,
) -> Result<String, PluginError> {
    let key = verifying_key_from_hex(&sig.public_key)?;
    let sig_bytes =
        decode_hex(&sig.signature).map_err(|err| signature_malformed(format!("bad hex: {err}")))?;
    let signature = Signature::from_slice(&sig_bytes)
        .map_err(|_| signature_malformed("signature is not 64 bytes"))?;
    key.verify(package_bytes, &signature)
        .map_err(|_| PluginError::SignatureBad)?;

    // Only after the cryptography holds: is this publisher trusted?
    // The returned id is the store's, so the UI never displays a
    // sidecar-claimed id the store does not vouch for.
    trusted
        .find_by_key_hex(&sig.public_key)
        .map(|publisher| publisher.publisher_id.clone())
        .ok_or(PluginError::PublisherUntrusted)
}

/// The load-time trust decision. The host calls this BEFORE
/// `unpack_plugin` and before any `PluginRuntime` or `HelperHost` is
/// constructed — a package that fails here produces a typed error and
/// zero executions; one that classifies as helper-only runs, but only
/// in the helper process.
///
/// `sig` is `None` when no sidecar was found (the unsigned case), and
/// `Some` when one was. A *malformed* sidecar is an error, not a
/// downgrade: a file that claims to be a signature but cannot be parsed
/// is a corruption signal, not an unsigned package.
pub fn classify_package(
    package_bytes: &[u8],
    sig: Option<&PackageSignature>,
    trusted: &PublisherTrustStore,
) -> Result<PackageTrust, PluginError> {
    let Some(sig) = sig else {
        return Ok(PackageTrust::HelperOnly {
            reason: TrustDeficiency::Unsigned,
        });
    };
    match verify_package(package_bytes, sig, trusted) {
        Ok(publisher) => Ok(PackageTrust::Signed { publisher }),
        Err(PluginError::SignatureBad) => Ok(PackageTrust::HelperOnly {
            reason: TrustDeficiency::BadSignature,
        }),
        Err(PluginError::PublisherUntrusted) => Ok(PackageTrust::HelperOnly {
            reason: TrustDeficiency::UntrustedPublisher,
        }),
        // Malformed sidecars and structural package errors stay errors:
        // they mean corruption, not "merely unsigned".
        Err(err) => Err(err),
    }
}

/// Parse a sidecar file's bytes.
pub fn parse_signature(bytes: &[u8]) -> Result<PackageSignature, PluginError> {
    serde_json::from_slice(bytes).map_err(|err| {
        PluginError::SignatureMalformed(format!("signature sidecar is not valid JSON: {err}"))
    })
}

/// The sidecar filename for a package named `<name>.sorynplug`.
pub fn signature_sidecar_name(package_filename: &str) -> String {
    format!("{package_filename}.{SIGNATURE_EXTENSION}")
}

fn verifying_key_from_hex(hex_key: &str) -> Result<VerifyingKey, PluginError> {
    let bytes = decode_hex(hex_key)?;
    let arr: [u8; 32] = bytes
        .try_into()
        .map_err(|_| signature_malformed("public key must be exactly 32 bytes"))?;
    VerifyingKey::from_bytes(&arr).map_err(|_| signature_malformed("invalid Ed25519 public key"))
}

fn signature_malformed(why: impl Into<String>) -> PluginError {
    PluginError::SignatureMalformed(why.into())
}

fn decode_hex(s: &str) -> Result<Vec<u8>, PluginError> {
    hex::decode(s.trim()).map_err(|err| PluginError::SignatureMalformed(format!("bad hex: {err}")))
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use ed25519_dalek::SigningKey;

    /// The in-repo dev keypair (CI only — see dev-keys/README.md). The
    /// seed is loaded from disk so the shipped binary never embeds key
    /// material.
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

    /// The dev publisher as a one-entry trust store.
    pub(crate) fn dev_trust_store() -> PublisherTrustStore {
        PublisherTrustStore::new(vec![TrustedPublisher {
            publisher_id: "soryn-dev".to_string(),
            verifying_key: dev_signing_key().verifying_key(),
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::package::{pack_plugin, PACKAGE_EXTENSION};
    use ed25519_dalek::SigningKey;

    /// A minimal plugin dir — enough for `pack_plugin` to succeed.
    fn sample_package(name: &str) -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!("soryn-sig-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dirs");
        std::fs::write(
            dir.join(crate::manifest::MANIFEST_FILE),
            format!(
                "name = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"signature test plugin\"\n"
            ),
        )
        .expect("write manifest");
        std::fs::write(dir.join("plugin.rhai"), "fn run(ctx) { 1 }").expect("write script");
        pack_plugin(&dir).expect("packs")
    }

    #[test]
    fn signed_package_verifies_and_names_the_publisher() {
        let bytes = sample_package("sig-valid");
        let mut sig = sign_package(&bytes, &dev_signing_key());
        sig.publisher_id = "soryn-dev".to_string();

        let publisher = verify_package(&bytes, &sig, &dev_trust_store()).expect("verifies");
        assert_eq!(publisher, "soryn-dev");

        let trust = classify_package(&bytes, Some(&sig), &dev_trust_store()).expect("classifies");
        assert_eq!(
            trust,
            PackageTrust::Signed {
                publisher: "soryn-dev".to_string()
            }
        );
    }

    #[test]
    fn tampered_package_fails_signature_before_anything_runs() {
        let bytes = sample_package("sig-tamper");
        let mut sig = sign_package(&bytes, &dev_signing_key());
        sig.publisher_id = "soryn-dev".to_string();

        // Flip one byte deep in the content — the package may not even
        // parse anymore; either way the signature cannot verify.
        let mut tampered = bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;

        let err = verify_package(&tampered, &sig, &dev_trust_store())
            .expect_err("tampered bytes must not verify");
        assert_eq!(err.kind(), "signature_bad");

        // And the classifier routes it to helper-only, never in-process.
        let trust = classify_package(&tampered, Some(&sig), &dev_trust_store())
            .expect("classification is not an error");
        assert_eq!(
            trust,
            PackageTrust::HelperOnly {
                reason: TrustDeficiency::BadSignature
            }
        );
    }

    #[test]
    fn wrong_key_signature_is_rejected() {
        let bytes = sample_package("sig-wrong-key");
        // Case 1: a self-consistent impostor — the sidecar carries the
        // impostor's own key, so the cryptography holds but the trust
        // store does not know the publisher.
        let impostor = SigningKey::from_bytes(&[7u8; 32]);
        let mut sig = sign_package(&bytes, &impostor);
        sig.publisher_id = "soryn-dev".to_string();
        let err = verify_package(&bytes, &sig, &dev_trust_store())
            .expect_err("unknown publisher must not pass strict verify");
        assert_eq!(err.kind(), "publisher_untrusted");

        // Case 2: a genuine forgery — the signature is from the dev key
        // but the sidecar claims a different (valid) key, so the bytes
        // do not verify under the claimed key.
        let mut forged = sign_package(&bytes, &dev_signing_key());
        forged.public_key = hex::encode(
            SigningKey::from_bytes(&[7u8; 32])
                .verifying_key()
                .to_bytes(),
        );
        forged.publisher_id = "soryn-dev".to_string();
        let err = verify_package(&bytes, &forged, &dev_trust_store())
            .expect_err("key-substitution forgery must not verify");
        assert_eq!(err.kind(), "signature_bad");
    }

    #[test]
    fn untrusted_publisher_is_distinct_from_bad_signature() {
        let bytes = sample_package("sig-untrusted");
        // Validly signed, but by a key the store does not know.
        let outsider = SigningKey::from_bytes(&[9u8; 32]);
        let mut sig = sign_package(&bytes, &outsider);
        sig.publisher_id = "pretend-first-party".to_string();

        let err = verify_package(&bytes, &sig, &dev_trust_store())
            .expect_err("unknown publisher must not pass strict verify");
        assert_eq!(err.kind(), "publisher_untrusted");

        // The classifier downgrades to helper-only — the plugin runs,
        // but never in-process. The sidecar's claimed id is irrelevant.
        let trust = classify_package(&bytes, Some(&sig), &dev_trust_store())
            .expect("classification is not an error");
        assert_eq!(
            trust,
            PackageTrust::HelperOnly {
                reason: TrustDeficiency::UntrustedPublisher
            }
        );
    }

    #[test]
    fn unsigned_package_classifies_helper_only() {
        let bytes = sample_package("sig-unsigned");
        let trust = classify_package(&bytes, None, &dev_trust_store()).expect("classifies");
        assert_eq!(
            trust,
            PackageTrust::HelperOnly {
                reason: TrustDeficiency::Unsigned
            }
        );
    }

    #[test]
    fn malformed_sidecar_is_an_error_not_a_downgrade() {
        let bytes = sample_package("sig-malformed");
        // Not JSON at all: the sidecar itself is corrupt.
        let err = parse_signature(b"{ not json").expect_err("malformed sidecar");
        assert_eq!(err.kind(), "signature_malformed");

        // Parses as JSON but carries bad hex: the failure surfaces at
        // verification, typed the same way.
        let parsed =
            parse_signature(br#"{"signature": "zz", "public_key": "aa", "publisher_id": "x"}"#)
                .expect("valid JSON parses");
        let err = verify_package(&bytes, &parsed, &dev_trust_store())
            .expect_err("bad hex must not verify");
        assert_eq!(err.kind(), "signature_malformed");

        // A sidecar whose key is the wrong length: parse ok, verify typed.
        let sig = PackageSignature {
            signature: hex::encode([0u8; 64]),
            public_key: hex::encode([0u8; 31]),
            publisher_id: "soryn-dev".into(),
        };
        let err = verify_package(&bytes, &sig, &dev_trust_store()).expect_err("wrong-length key");
        assert_eq!(err.kind(), "signature_malformed");
    }

    #[test]
    fn sidecar_json_round_trips() {
        let bytes = sample_package("sig-roundtrip");
        let mut sig = sign_package(&bytes, &dev_signing_key());
        sig.publisher_id = "soryn-dev".to_string();
        let encoded = serde_json::to_vec(&sig).expect("serializes");
        assert_eq!(parse_signature(&encoded).expect("parses"), sig);
    }

    #[test]
    fn signature_covers_exact_bytes_not_a_repack() {
        // The signature is over the exact bytes: a faithful repack of
        // the same tree verifies; a single altered byte does not.
        let bytes = sample_package("sig-exact");
        let mut sig = sign_package(&bytes, &dev_signing_key());
        sig.publisher_id = "soryn-dev".to_string();

        let mut one_byte_off = bytes.clone();
        one_byte_off[0] ^= 0x01; // corrupt the magic
        assert!(verify_package(&one_byte_off, &sig, &dev_trust_store()).is_err());
        assert!(verify_package(&bytes, &sig, &dev_trust_store()).is_ok());
    }

    #[test]
    fn trust_store_lookups_are_keyed_on_key_bytes() {
        let store = dev_trust_store();
        let pubkey_hex = hex::encode(dev_signing_key().verifying_key().to_bytes());
        assert!(store.find_by_key_hex(&pubkey_hex).is_some());
        // Case and whitespace in the sidecar's hex cannot split one
        // publisher into two identities.
        assert!(store.find_by_key_hex(&pubkey_hex.to_uppercase()).is_some());
        assert!(store.find_by_key_hex("deadbeef").is_none());
        assert!(store.find_by_key_hex("not hex at all").is_none());
        assert!(PublisherTrustStore::empty()
            .find_by_key_hex(&pubkey_hex)
            .is_none());
    }

    #[test]
    fn sidecar_name_follows_the_package_name() {
        let package = format!("demo.{PACKAGE_EXTENSION}");
        assert_eq!(
            signature_sidecar_name(&package),
            format!("demo.{PACKAGE_EXTENSION}.{SIGNATURE_EXTENSION}")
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
}
