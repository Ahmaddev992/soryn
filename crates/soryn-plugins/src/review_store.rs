//! The review pipeline's human side (stage-7 D7.3): submissions, the
//! append-only review ledger, the first-publisher human gate, and
//! signing on approval.
//!
//! Trust shape (spec art_5hcnLSc2, locked decisions): this is
//! owner-run local tooling, not a hosted service — the store is a
//! directory tree (default `./marketplace-review/`, moved with the
//! `SORYN_PLUGIN_REVIEW_DIR` env var), the ledger is a JSONL file
//! appended in place, and nothing here touches the network. Publisher
//! identity is an Ed25519 keypair the owner holds; there is no
//! account, no phone-home (the D6.3 license pattern).
//!
//! The flow:
//!
//! 1. **submit** — run the automated checks (`review::run_automated_checks`)
//!    and record the package content-addressed by its digest. A dirty
//!    report is *recorded*, not refused: the store keeps what arrived.
//! 2. **approve** — re-run the automated checks (they must be clean;
//!    advisories do not block), then sign with the publisher key.
//!    If the signing key was never approved before, the call refuses
//!    unless the caller passes `allow_first_party` — the human review
//!    gate for first-time publishers, satisfied by a person deciding
//!    to pass it after reading the report.
//! 3. **reject** — record the human decision; the submission stays on
//!    disk for the audit trail.
//!
//! Every approval emits a signed package plus its D7.2 sidecar,
//! verifiable with `signature::verify_package` against a trust store
//! holding the publisher key — the acceptance test at the bottom runs
//! exactly that round trip.
//!
//! Concurrency: this is single-owner tooling; operations are
//! last-writer-wins, the ledger is append-only, and submissions are
//! content-addressed so identical bytes cannot fork the store.

use std::path::{Path, PathBuf};

use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};

use crate::error::PluginError;
use crate::review::{run_automated_checks, ReviewReport};
use crate::signature::{sign_package, PackageSignature};
use crate::split::{attribute_split, PurchaseRecord, SplitAttribution, SplitSummary};

/// The store directory containing every submission's package bytes.
const SUBMISSIONS_DIR: &str = "submissions";
/// The store directory receiving signed packages on approval.
const APPROVED_DIR: &str = "approved";
/// The append-only ledger, one JSON record per line.
const LEDGER_FILE: &str = "ledger.jsonl";

/// A content-addressed submission id: the package's SHA-256, hex.
pub type SubmissionId = String;

/// One line of the append-only review ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerRecord {
    /// Unix timestamp (seconds) of when the action was recorded.
    pub recorded_at_unix: u64,
    #[serde(flatten)]
    pub action: LedgerAction,
}

/// The action a ledger line records. `#[serde(flatten)]`-tagged by the
/// `action` field so the JSONL stays diff-friendly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action")]
pub enum LedgerAction {
    /// A package entered the store (possibly with a dirty report).
    Submitted {
        submission_id: SubmissionId,
        plugin_name: String,
        plugin_version: String,
        /// The automated verdict at submission time: `clean`,
        /// `advisory`, or `failed`.
        verdict: String,
    },
    /// A human approved and signed the package.
    Approved {
        submission_id: SubmissionId,
        publisher_id: String,
        /// Hex of the signing key's public key — the publisher identity.
        public_key: String,
        /// True when this approval also admitted a publisher the store
        /// had never approved before (the human gate was exercised).
        first_party_publisher: bool,
        /// Path of the signed package, relative to the store root.
        signed_package: String,
    },
    /// A human rejected the package.
    Rejected {
        submission_id: SubmissionId,
        reason: String,
    },
    /// A purchase (D7.5) was recorded against the marketplace: the
    /// external checkout confirmed payment, and the 70/30 attribution
    /// below was derived from the gross by [`crate::split::attribute_split`].
    /// The record carries order ids and amounts only — no payment data,
    /// no buyer identity (the D6.5 boundary, now in the ledger's own
    /// shape).
    Purchased {
        purchase_id: String,
        plugin_name: String,
        package_sha256: String,
        license_id: String,
        gross_minor: u64,
        currency: String,
        creator_minor: u64,
        platform_minor: u64,
        checkout_reference: String,
    },
}

/// The outcome of an approval: where the signed artifacts landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    pub submission_id: SubmissionId,
    /// The D7.2 sidecar to publish alongside the package.
    pub signature: PackageSignature,
    /// Absolute path of the signed package on disk.
    pub signed_package_path: PathBuf,
    /// Absolute path of the signature sidecar on disk.
    pub signature_path: PathBuf,
}

/// The local review store: submissions, ledger, and approved output.
pub struct SubmissionStore {
    root: PathBuf,
}

impl SubmissionStore {
    /// A store rooted at `root` (created on first use).
    pub fn open(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    /// The store root this instance was opened on.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Record a submission: run the automated checks, store the exact
    /// package bytes under their digest, write the report JSON beside
    /// them, and append a `Submitted` ledger line. Re-submitting the
    /// same bytes lands on the same id and re-runs the checks (the
    /// report is overwritten; the ledger keeps both events).
    pub fn submit(
        &self,
        package_bytes: &[u8],
    ) -> Result<(SubmissionId, ReviewReport), PluginError> {
        let report = run_automated_checks(package_bytes)?;
        let submission_id = report.submission_id.clone();

        let dir = self.submission_dir(&submission_id);
        std::fs::create_dir_all(&dir)
            .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", dir.display())))?;
        std::fs::write(dir.join("package.sorynplug"), package_bytes)
            .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", dir.display())))?;
        let report_json = serde_json::to_vec_pretty(&report)
            .map_err(|err| PluginError::ReviewFlow(format!("report serialize: {err}")))?;
        std::fs::write(dir.join("report.json"), report_json)
            .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", dir.display())))?;

        let metadata = crate::package::parse_package(package_bytes)?;
        self.append_ledger(LedgerAction::Submitted {
            submission_id: submission_id.clone(),
            plugin_name: metadata.metadata.name,
            plugin_version: metadata.metadata.plugin_version,
            verdict: verdict_word(&report),
        })?;
        Ok((submission_id, report))
    }

    /// The stored automated report for a submission.
    pub fn report_for(&self, submission_id: &str) -> Result<ReviewReport, PluginError> {
        let path = self.submission_dir(submission_id).join("report.json");
        let bytes = std::fs::read(&path)
            .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", path.display())))?;
        serde_json::from_slice(&bytes)
            .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", path.display())))
    }

    /// The stored package bytes for a submission.
    pub fn package_bytes(&self, submission_id: &str) -> Result<Vec<u8>, PluginError> {
        let path = self.submission_dir(submission_id).join("package.sorynplug");
        std::fs::read(&path)
            .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", path.display())))
    }

    /// Approve a submission: re-run the automated checks (they must be
    /// clean — advisories are fine, failures are not), exercise the
    /// first-publisher human gate, sign with `key`, write the signed
    /// package plus D7.2 sidecar under `approved/`, and append the
    /// `Approved` ledger line.
    ///
    /// `allow_first_party` is the human gate: it must come from a
    /// person's explicit decision (the CLI `--first-party` flag) after
    /// reading the automated report. Approving an already-approved
    /// submission fails typed; rejections must be recorded with
    /// [`Self::reject`].
    pub fn approve(
        &self,
        submission_id: &str,
        key: &SigningKey,
        publisher_id: &str,
        allow_first_party: bool,
    ) -> Result<Approval, PluginError> {
        let bytes = self.package_bytes(submission_id)?;
        if self.already_approved(submission_id)? {
            return Err(PluginError::ReviewFlow(format!(
                "submission {submission_id} is already approved; a package is signed exactly once"
            )));
        }
        let report = run_automated_checks(&bytes)?;
        if !report.is_clean() {
            return Err(PluginError::ReviewFlow(format!(
                "submission {submission_id} has failing automated checks ({:?}); it cannot be approved",
                report
                    .failures()
                    .iter()
                    .map(|failure| failure.kind())
                    .collect::<Vec<_>>()
            )));
        }

        let public_key = hex::encode(key.verifying_key().to_bytes());
        let first_party_publisher = !self.approved_public_keys()?.contains(&public_key);
        if first_party_publisher && !allow_first_party {
            return Err(PluginError::ReviewFlow(format!(
                "publisher key {public_key} was never approved before: a human must review \
                 the report and pass the first-party confirmation to admit this publisher"
            )));
        }

        // The identity the trust store pins against is the key; the id
        // is the human-readable handle (signature.rs's rule).
        let mut signature = sign_package(&bytes, key);
        signature.publisher_id = publisher_id.to_string();

        let out_dir = self.root.join(APPROVED_DIR).join(submission_id);
        std::fs::create_dir_all(&out_dir)
            .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", out_dir.display())))?;
        let signed_package_path = out_dir.join("package.sorynplug");
        std::fs::write(&signed_package_path, &bytes).map_err(|err| {
            PluginError::ReviewFlow(format!("{}: {err}", signed_package_path.display()))
        })?;
        let signature_path = out_dir.join("package.sorynplug.sig");
        let sidecar = serde_json::to_vec_pretty(&signature)
            .map_err(|err| PluginError::ReviewFlow(format!("sidecar serialize: {err}")))?;
        std::fs::write(&signature_path, sidecar).map_err(|err| {
            PluginError::ReviewFlow(format!("{}: {err}", signature_path.display()))
        })?;

        self.append_ledger(LedgerAction::Approved {
            submission_id: submission_id.to_string(),
            publisher_id: publisher_id.to_string(),
            public_key: public_key.clone(),
            first_party_publisher,
            signed_package: relative(&signed_package_path, &self.root),
        })?;

        Ok(Approval {
            submission_id: submission_id.to_string(),
            signature,
            signed_package_path,
            signature_path,
        })
    }

    /// Record a human rejection. The submission and its report stay on
    /// disk; only the ledger notes the decision.
    pub fn reject(&self, submission_id: &str, reason: &str) -> Result<(), PluginError> {
        // Fails typed if the submission is not in the store.
        self.package_bytes(submission_id)?;
        self.append_ledger(LedgerAction::Rejected {
            submission_id: submission_id.to_string(),
            reason: reason.to_string(),
        })
    }

    /// Record a confirmed purchase (D7.5) and its 70/30 attribution.
    ///
    /// The split is derived here from `record.gross_minor` — the single
    /// source of truth; a caller's precomputed shares are never
    /// trusted. The record validates first, a duplicate
    /// `purchase_id` fails typed (the double-approval rule applied to
    /// money), and the ledger line carries the attribution so replay
    /// re-sums what was recorded rather than re-deriving it.
    pub fn record_purchase(&self, record: PurchaseRecord) -> Result<SplitAttribution, PluginError> {
        record.validate()?;
        if self.purchase_ids()?.contains(&record.purchase_id) {
            return Err(PluginError::RevenueSplit(format!(
                "purchase {} is already recorded; a purchase id is recorded exactly once",
                record.purchase_id
            )));
        }
        let attribution = attribute_split(record.gross_minor)?;
        self.append_ledger(LedgerAction::Purchased {
            purchase_id: record.purchase_id,
            plugin_name: record.plugin_name,
            package_sha256: record.package_sha256,
            license_id: record.license_id,
            gross_minor: record.gross_minor,
            currency: record.currency,
            creator_minor: attribution.creator_minor,
            platform_minor: attribution.platform_minor,
            checkout_reference: record.checkout_reference,
        })?;
        Ok(attribution)
    }

    /// Replay the ledger's `Purchased` lines into a per-currency split
    /// summary. The accounting read: totals, never mixed across
    /// currencies.
    pub fn split_summary(&self) -> Result<SplitSummary, PluginError> {
        let mut summary = SplitSummary::new();
        for record in self.ledger()? {
            if let LedgerAction::Purchased {
                ref currency,
                creator_minor,
                platform_minor,
                ..
            } = record.action
            {
                summary.record(
                    currency,
                    &SplitAttribution {
                        creator_minor,
                        platform_minor,
                    },
                );
            }
        }
        Ok(summary)
    }

    /// Every purchase id ever recorded — the once-only guard's set.
    fn purchase_ids(&self) -> Result<Vec<String>, PluginError> {
        Ok(self
            .ledger()?
            .into_iter()
            .filter_map(|record| match record.action {
                LedgerAction::Purchased { purchase_id, .. } => Some(purchase_id),
                _ => None,
            })
            .collect())
    }

    /// Every ledger record, oldest first.
    pub fn ledger(&self) -> Result<Vec<LedgerRecord>, PluginError> {
        let path = self.root.join(LEDGER_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            // A store with no ledger yet is empty, not broken.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(PluginError::ReviewFlow(format!(
                    "{}: {err}",
                    path.display()
                )))
            }
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line)
                    .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", path.display())))
            })
            .collect()
    }

    /// The public keys ever approved in this store — the first-publisher
    /// gate's "already known" set.
    fn approved_public_keys(&self) -> Result<Vec<String>, PluginError> {
        Ok(self
            .ledger()?
            .into_iter()
            .filter_map(|record| match record.action {
                LedgerAction::Approved { public_key, .. } => Some(public_key),
                _ => None,
            })
            .collect())
    }

    /// True when this submission already has an approval in the
    /// ledger — a second approval would mint a second signature for
    /// the same content, which the pipeline refuses.
    fn already_approved(&self, submission_id: &str) -> Result<bool, PluginError> {
        Ok(self
            .ledger()?
            .into_iter()
            .any(|record| match record.action {
                LedgerAction::Approved {
                    submission_id: approved,
                    ..
                } => approved == submission_id,
                _ => false,
            }))
    }

    fn submission_dir(&self, submission_id: &str) -> PathBuf {
        self.root.join(SUBMISSIONS_DIR).join(submission_id)
    }

    fn append_ledger(&self, action: LedgerAction) -> Result<(), PluginError> {
        std::fs::create_dir_all(&self.root)
            .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", self.root.display())))?;
        let record = LedgerRecord {
            recorded_at_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|err| PluginError::ReviewFlow(format!("clock: {err}")))?
                .as_secs(),
            action,
        };
        let line = serde_json::to_string(&record)
            .map_err(|err| PluginError::ReviewFlow(format!("ledger serialize: {err}")))?;
        use std::io::Write;
        let path = self.root.join(LEDGER_FILE);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", path.display())))?;
        writeln!(file, "{line}")
            .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", path.display())))
    }
}

/// The submission-time verdict word the ledger records.
fn verdict_word(report: &ReviewReport) -> String {
    if !report.failures().is_empty() {
        "failed".to_string()
    } else if !report.advisories().is_empty() {
        "advisory".to_string()
    } else {
        "clean".to_string()
    }
}

/// `path` relative to `base`, for ledger portability.
fn relative(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string()
}

/// Load an Ed25519 signing key from a file holding the 32-byte seed as
/// hex (the `dev-keys/*.hex` convention). Production keys live
/// owner-side and never enter the repo.
pub fn load_signing_key(path: &Path) -> Result<SigningKey, PluginError> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| PluginError::ReviewFlow(format!("{}: {err}", path.display())))?;
    let seed: [u8; 32] = hex::decode(text.trim())
        .map_err(|err| PluginError::ReviewFlow(format!("{}: bad hex: {err}", path.display())))?
        .try_into()
        .map_err(|_| {
            PluginError::ReviewFlow(format!(
                "{}: signing seed must be exactly 32 bytes of hex",
                path.display()
            ))
        })?;
    Ok(SigningKey::from_bytes(&seed))
}

/// A trust store trusting exactly one publisher key — the shape the
/// D7.2 verifier consumes to confirm an approved package.
pub fn trust_store_for(
    public_key_hex: &str,
    publisher_id: &str,
) -> Result<crate::signature::PublisherTrustStore, PluginError> {
    Ok(crate::signature::PublisherTrustStore::new(vec![
        crate::signature::TrustedPublisher::from_public_key_hex(publisher_id, public_key_hex)?,
    ]))
}

/// The verifying key of a signing key, hex-encoded — the ledger's
/// publisher identity form.
pub fn public_key_hex(key: &SigningKey) -> String {
    hex::encode(key.verifying_key().to_bytes())
}

#[allow(unused_imports)]
use ed25519_dalek::Verifier as _; // keep the verifier in scope for doc-tests

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// A plugin directory with a valid manifest and one script,
    /// packed deterministically — the submission shape.
    pub(crate) fn sample_package(name: &str) -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!("soryn-reviewflow-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dirs");
        std::fs::write(
            dir.join(crate::manifest::MANIFEST_FILE),
            format!(
                "name = \"{name}\"\nversion = \"0.1.0\"\ndescription = \"review flow test plugin\"\n"
            ),
        )
        .expect("manifest");
        std::fs::write(dir.join("plugin.rhai"), "fn run(ctx) { 1 }").expect("script");
        crate::package::pack_plugin(&dir).expect("packs")
    }

    /// A fresh per-test store under a unique temp dir.
    pub(crate) fn fresh_store(label: &str) -> (SubmissionStore, PathBuf) {
        let root = std::env::temp_dir()
            .join(format!("soryn-reviewflow-store-{}", std::process::id()))
            .join(label);
        let _ = std::fs::remove_dir_all(&root);
        (SubmissionStore::open(&root), root)
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::signature::{verify_package, PackageTrust};

    #[test]
    fn submit_records_bytes_report_and_ledger_line() {
        let (store, _root) = fresh_store("submit-ok");
        let bytes = sample_package("flow-submit");
        let (id, report) = store.submit(&bytes).expect("submit");
        assert_eq!(id.len(), 64);
        assert!(report.is_clean());

        // The stored bytes are the submitted bytes, exactly.
        assert_eq!(store.package_bytes(&id).expect("bytes"), bytes);
        // The stored report matches, and the ledger notes it.
        assert_eq!(store.report_for(&id).expect("report"), report);
        let ledger = store.ledger().expect("ledger");
        assert_eq!(ledger.len(), 1);
        match &ledger[0].action {
            LedgerAction::Submitted { verdict, .. } => assert_eq!(verdict, "clean"),
            other => panic!("expected Submitted, got {other:?}"),
        }
    }

    #[test]
    fn resubmitting_identical_bytes_reuses_the_submission_id() {
        let (store, _root) = fresh_store("submit-idem");
        let bytes = sample_package("flow-idem");
        let (first, _) = store.submit(&bytes).expect("first");
        let (second, _) = store.submit(&bytes).expect("second");
        assert_eq!(first, second);
    }

    #[test]
    fn dirty_submission_is_recorded_but_cannot_be_approved() {
        let (store, _root) = fresh_store("submit-dirty");
        // Forge a package whose manifest fails validation — exactly
        // what a malicious submitter would send.
        let manifest_text = "name = \"Bad-Name\"\nversion = \"0.1.0\"\ndescription = \"dirty\"\n";
        let metadata = crate::package::PackageMetadata {
            name: "Bad-Name".into(),
            plugin_version: "0.1.0".into(),
            manifest_sha256: crate::package::hex_digest(manifest_text.as_bytes()),
        };
        let mut entries = std::collections::BTreeMap::new();
        entries.insert(
            crate::manifest::MANIFEST_FILE.to_string(),
            manifest_text.as_bytes().to_vec(),
        );
        let bytes = crate::package::render_package(&metadata, &entries);

        let (id, report) = store.submit(&bytes).expect("submit records dirty input");
        assert!(!report.is_clean());
        match &store.ledger().expect("ledger")[0].action {
            LedgerAction::Submitted { verdict, .. } => assert_eq!(verdict, "failed"),
            other => panic!("expected Submitted, got {other:?}"),
        }

        let err = store
            .approve(
                &id,
                &crate::signature::fixtures::dev_signing_key(),
                "soryn-dev",
                true,
            )
            .expect_err("dirty submission must not be approvable");
        assert!(err.to_string().contains("failing automated checks"));
    }

    #[test]
    fn first_publisher_approval_requires_the_human_gate() {
        let (store, _root) = fresh_store("first-pub");
        let bytes = sample_package("flow-first");
        let (id, _) = store.submit(&bytes).expect("submit");
        let key = crate::signature::fixtures::dev_signing_key();

        // Without the human confirmation: typed refusal.
        let err = store
            .approve(&id, &key, "soryn-dev", false)
            .expect_err("first-time publisher needs the human gate");
        assert!(err.to_string().contains("never approved before"));

        // With it: approval proceeds and records the gate.
        store
            .approve(&id, &key, "soryn-dev", true)
            .expect("approval with the gate passes");
        let ledger = store.ledger().expect("ledger");
        match &ledger.last().expect("record").action {
            LedgerAction::Approved {
                first_party_publisher,
                ..
            } => assert!(first_party_publisher),
            other => panic!("expected Approved, got {other:?}"),
        }

        // A second package from the same key needs no gate.
        let bytes2 = sample_package("flow-second");
        let (id2, _) = store.submit(&bytes2).expect("submit 2");
        store
            .approve(&id2, &key, "soryn-dev", false)
            .expect("known publisher needs no gate");
        match &store
            .ledger()
            .expect("ledger")
            .last()
            .expect("record")
            .action
        {
            LedgerAction::Approved {
                first_party_publisher,
                ..
            } => assert!(!first_party_publisher),
            other => panic!("expected Approved, got {other:?}"),
        }
    }

    #[test]
    fn approved_package_emerges_signed_and_d72_verifiable() {
        let (store, root) = fresh_store("approve-verify");
        let bytes = sample_package("flow-approve");
        let (id, _) = store.submit(&bytes).expect("submit");
        let key = crate::signature::fixtures::dev_signing_key();

        let approval = store
            .approve(&id, &key, "soryn-dev", true)
            .expect("approve");

        // The signed package on disk is byte-identical to the
        // submission (D7.2's rule: never modified post-signing).
        let signed_bytes = std::fs::read(&approval.signed_package_path).expect("signed package");
        assert_eq!(signed_bytes, bytes);

        // The sidecar parses and verifies against a trust store
        // holding the publisher key — D7.2's acceptance, restated.
        let sidecar_bytes = std::fs::read(&approval.signature_path).expect("sidecar");
        let sig: PackageSignature = serde_json::from_slice(&sidecar_bytes).expect("sidecar json");
        assert_eq!(sig.publisher_id, "soryn-dev");
        let trust =
            crate::signature::PublisherTrustStore::new(vec![crate::signature::TrustedPublisher {
                publisher_id: "soryn-dev".to_string(),
                verifying_key: key.verifying_key(),
            }]);
        let publisher = verify_package(&signed_bytes, &sig, &trust).expect("D7.2 verification");
        assert_eq!(publisher, "soryn-dev");
        let _ = root;
    }

    #[test]
    fn double_approval_fails_typed() {
        let (store, _root) = fresh_store("approve-once");
        let bytes = sample_package("flow-once");
        let (id, _) = store.submit(&bytes).expect("submit");
        let key = crate::signature::fixtures::dev_signing_key();
        store
            .approve(&id, &key, "soryn-dev", true)
            .expect("first approval");
        let err = store
            .approve(&id, &key, "soryn-dev", true)
            .expect_err("second approval of the same submission");
        assert_eq!(err.kind(), "review_flow");
        assert!(err.to_string().contains("already approved"));
    }

    #[test]
    fn rejection_is_recorded_and_the_submission_stays_readable() {
        let (store, _root) = fresh_store("reject");
        let bytes = sample_package("flow-reject");
        let (id, _) = store.submit(&bytes).expect("submit");
        store
            .reject(&id, "duplicative of an existing pack")
            .expect("reject");
        let ledger = store.ledger().expect("ledger");
        match &ledger.last().expect("record").action {
            LedgerAction::Rejected { reason, .. } => {
                assert_eq!(reason, "duplicative of an existing pack")
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
        // The audit trail keeps the package and report.
        assert_eq!(store.package_bytes(&id).expect("bytes"), bytes);
        assert!(store.report_for(&id).is_ok());
    }

    #[test]
    fn rejecting_an_unknown_submission_fails_typed() {
        let (store, _root) = fresh_store("reject-unknown");
        let err = store
            .reject("deadbeef", "nope")
            .expect_err("unknown submission");
        assert_eq!(err.kind(), "review_flow");
    }

    #[test]
    fn load_signing_key_reads_the_hex_seed_file() {
        let path =
            std::env::temp_dir().join(format!("soryn-reviewflow-key-{}.hex", std::process::id()));
        std::fs::write(
            &path,
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
        )
        .expect("key file");
        let key = load_signing_key(&path).expect("loads");
        assert_eq!(
            public_key_hex(&key),
            hex::encode(key.verifying_key().to_bytes())
        );
        std::fs::remove_file(&path).expect("cleanup");

        // Wrong length fails typed, not with a panic.
        std::fs::write(&path, "aabb").expect("short file");
        let err = load_signing_key(&path).expect_err("short seed");
        assert!(err.to_string().contains("exactly 32 bytes"));
        std::fs::remove_file(&path).expect("cleanup");
    }

    #[test]
    fn trust_store_for_pins_the_publisher_key() {
        let key = crate::signature::fixtures::dev_signing_key();
        let store = trust_store_for(&public_key_hex(&key), "soryn-dev").expect("store");
        assert_eq!(store.publishers().len(), 1);
        assert_eq!(store.publishers()[0].publisher_id, "soryn-dev");
        // The pinned key verifies its own signature.
        let bytes = sample_package("flow-trust");
        let sig = crate::signature::sign_package(&bytes, &key);
        assert!(verify_package(&bytes, &sig, &store).is_ok());
    }

    #[test]
    fn empty_store_has_an_empty_ledger() {
        let (store, _root) = fresh_store("empty");
        assert!(store.ledger().expect("ledger").is_empty());
        assert!(store.approved_public_keys().is_ok());
    }

    #[test]
    fn ledger_round_trips_through_jsonl() {
        let (store, _root) = fresh_store("jsonl");
        let bytes = sample_package("flow-jsonl");
        let (id, _) = store.submit(&bytes).expect("submit");
        store.reject(&id, "test rejection").expect("reject");
        let ledger = store.ledger().expect("ledger");
        assert_eq!(ledger.len(), 2);
        assert_eq!(ledger[0].recorded_at_unix, ledger[0].recorded_at_unix);
        // The JSONL on disk is one record per line.
        let text = std::fs::read_to_string(store.root().join(LEDGER_FILE)).expect("file");
        assert_eq!(text.lines().count(), 2);
        assert!(matches!(ledger[1].action, LedgerAction::Rejected { .. }));
        let _ = PackageTrust::HelperOnly {
            reason: crate::signature::TrustDeficiency::Unsigned,
        }; // keep the D7.2 types referenced
    }

    /// D7.5: a recorded purchase lands as a self-contained ledger line
    /// — attribution derived from the gross by the store — and the
    /// summary replay re-sums exactly what was recorded, per currency.
    #[test]
    fn purchase_records_attribution_and_replays_summary() {
        let (store, _root) = fresh_store("purchase-ok");
        let base = PurchaseRecord {
            purchase_id: "pdl-ord-1".into(),
            plugin_name: "bulk-rename".into(),
            package_sha256: "a".repeat(64),
            license_id: "lic-1".into(),
            gross_minor: 499,
            currency: "USD".into(),
            checkout_reference: "checkout-ref-1".into(),
            recorded_at_unix: 1_760_000_000,
        };

        let split = store.record_purchase(base.clone()).expect("record");
        assert_eq!(split.creator_minor, 349);
        assert_eq!(split.platform_minor, 150);

        let mut eur = base.clone();
        eur.purchase_id = "pdl-ord-2".into();
        eur.currency = "EUR".into();
        eur.gross_minor = 100;
        let split = store.record_purchase(eur).expect("record");
        assert_eq!(split.creator_minor, 70);

        let summary = store.split_summary().expect("summary");
        let usd = summary.by_currency["USD"];
        assert_eq!(usd.purchases, 1);
        assert_eq!(usd.gross_minor, 499);
        assert_eq!(usd.creator_minor, 349);
        assert_eq!(usd.platform_minor, 150);
        let eur = summary.by_currency["EUR"];
        assert_eq!(eur.creator_minor, 70);
        assert_eq!(eur.platform_minor, 30);

        // The ledger line carries the attribution itself, so replay
        // re-sums what was recorded rather than re-deriving it.
        let ledger = store.ledger().expect("ledger");
        assert!(matches!(
            &ledger[0].action,
            LedgerAction::Purchased {
                creator_minor: 349,
                platform_minor: 150,
                ..
            }
        ));
    }

    /// The double-approval rule applied to money: one purchase id,
    /// one ledger line, ever.
    #[test]
    fn duplicate_purchase_id_fails_typed() {
        let (store, _root) = fresh_store("purchase-dup");
        let record = PurchaseRecord {
            purchase_id: "pdl-ord-dup".into(),
            plugin_name: "bulk-rename".into(),
            package_sha256: "b".repeat(64),
            license_id: "lic-1".into(),
            gross_minor: 7900,
            currency: "USD".into(),
            checkout_reference: "checkout-ref-dup".into(),
            recorded_at_unix: 1_760_000_000,
        };
        store.record_purchase(record.clone()).expect("first");
        let err = store.record_purchase(record).unwrap_err();
        assert_eq!(err.kind(), "revenue_split");
        assert!(err.to_string().contains("exactly once"));
        assert_eq!(store.ledger().expect("ledger").len(), 1);
    }

    /// An invalid record never touches the ledger — validation runs
    /// before any write, the submit-path discipline.
    #[test]
    fn invalid_purchase_record_never_touches_the_ledger() {
        let (store, _root) = fresh_store("purchase-bad");
        let record = PurchaseRecord {
            purchase_id: "pdl-ord-bad".into(),
            plugin_name: "bulk-rename".into(),
            package_sha256: "not-a-digest".into(),
            license_id: "lic-1".into(),
            gross_minor: 499,
            currency: "USD".into(),
            checkout_reference: "checkout-ref".into(),
            recorded_at_unix: 1_760_000_000,
        };
        assert_eq!(
            store.record_purchase(record).unwrap_err().kind(),
            "revenue_split"
        );
        // Zero gross is refused the same way, before the ledger.
        let zero = PurchaseRecord {
            purchase_id: "pdl-ord-zero".into(),
            plugin_name: "bulk-rename".into(),
            package_sha256: "c".repeat(64),
            license_id: "lic-1".into(),
            gross_minor: 0,
            currency: "USD".into(),
            checkout_reference: "checkout-ref".into(),
            recorded_at_unix: 1_760_000_000,
        };
        assert_eq!(
            store.record_purchase(zero).unwrap_err().kind(),
            "revenue_split"
        );
        assert!(store.ledger().expect("ledger").is_empty());
        assert!(store
            .split_summary()
            .expect("summary")
            .by_currency
            .is_empty());
    }
}
