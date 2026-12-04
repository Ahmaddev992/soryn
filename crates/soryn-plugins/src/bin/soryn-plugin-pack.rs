//! `soryn-plugin-pack` — in-tree pack/unpack tooling for D7.1 plugin
//! packages.
//!
//! ```text
//! soryn-plugin-pack pack   <plugin-dir> <out.sorynplug>
//! soryn-plugin-pack unpack <in.sorynplug> <out-dir>
//! ```
//!
//! `pack` always runs through [`soryn_plugins::pack_verified`], so a
//! successful pack is one whose bytes parse back and agree with their
//! manifest. Exit code 1 with the typed error rendered on stderr on any
//! failure — never a panic path.

use std::process::ExitCode;

use soryn_plugins::{pack_verified, unpack_plugin};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match run(&args) {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error ({kind}): {err}", kind = err.kind());
            ExitCode::from(1)
        }
    }
}

fn run(args: &[String]) -> Result<String, soryn_plugins::PluginError> {
    match args.get(1).map(String::as_str) {
        Some("pack") => {
            let [dir, out] = two_args(args)?;
            let bytes = pack_verified(std::path::Path::new(dir))?;
            std::fs::write(out, &bytes).map_err(|err| {
                soryn_plugins::PluginError::Package(format!("failed to write {out}: {err}"))
            })?;
            Ok(format!(
                "packed {dir} -> {out} ({} bytes, format version {})",
                bytes.len(),
                soryn_plugins::PACKAGE_FORMAT_VERSION
            ))
        }
        Some("unpack") => {
            let [input, out] = two_args(args)?;
            let bytes = std::fs::read(input).map_err(|err| {
                soryn_plugins::PluginError::Package(format!("failed to read {input}: {err}"))
            })?;
            let manifest = unpack_plugin(&bytes, std::path::Path::new(out))?;
            Ok(format!(
                "unpacked {input} -> {out}: plugin '{}' v{}, {} granted scope(s)",
                manifest.name,
                manifest.version,
                manifest.capabilities.requested_scopes().len(),
            ))
        }
        // --- D7.3 review pipeline (owner-run, local-only) ---
        Some("submit") => {
            let [input, store_dir] = two_args(args)?;
            let bytes = std::fs::read(input).map_err(|err| {
                soryn_plugins::PluginError::Package(format!("failed to read {input}: {err}"))
            })?;
            let store = soryn_plugins::SubmissionStore::open(std::path::Path::new(store_dir));
            let (id, report) = store.submit(&bytes)?;
            Ok(render_report(&id, &report))
        }
        Some("report") => {
            let [id, store_dir] = two_args(args)?;
            let store = soryn_plugins::SubmissionStore::open(std::path::Path::new(store_dir));
            let report = store.report_for(id)?;
            Ok(render_report(id, &report))
        }
        Some("approve") => {
            // approve <submission-id> <store-dir> <key-file> <publisher-id> [--first-party]
            let [id, store_dir, key_file, publisher_id] = four_args(args)?;
            let allow_first_party = std::env::args().any(|arg| arg == "--first-party");
            let store = soryn_plugins::SubmissionStore::open(std::path::Path::new(store_dir));
            let key = soryn_plugins::load_signing_key(std::path::Path::new(key_file))?;
            let approval = store.approve(id, &key, publisher_id, allow_first_party)?;
            Ok(format!(
                "approved {id}: signed package {} sidecar {} (publisher '{publisher_id}')",
                approval.signed_package_path.display(),
                approval.signature_path.display(),
            ))
        }
        Some("reject") => {
            // reject <submission-id> <store-dir> <reason...>
            let (id, store_dir) = (args[2].as_str(), args[3].as_str());
            let reason = args.get(4..).unwrap_or(&[]).join(" ");
            if reason.trim().is_empty() {
                return Err(soryn_plugins::PluginError::ReviewFlow(
                    "reject requires a reason: reject <id> <store-dir> <reason...>".into(),
                ));
            }
            let store = soryn_plugins::SubmissionStore::open(std::path::Path::new(store_dir));
            store.reject(id, &reason)?;
            Ok(format!("rejected {id}: {reason}"))
        }
        Some("ledger") => {
            let [store_dir] = one_arg(args)?;
            let store = soryn_plugins::SubmissionStore::open(std::path::Path::new(store_dir));
            let mut out = String::new();
            for record in store.ledger()? {
                out.push_str(&render_ledger_record(&record));
            }
            if out.is_empty() {
                out.push_str("(empty ledger)\n");
            }
            Ok(out)
        }
        // --- D7.5 revenue split (owner-run, local-only) ---
        Some("purchase") => {
            // purchase <store-dir> <purchase.json>
            let [store_dir, purchase_file] = two_args(args)?;
            let raw = std::fs::read(purchase_file).map_err(|err| {
                soryn_plugins::PluginError::RevenueSplit(format!(
                    "failed to read {purchase_file}: {err}"
                ))
            })?;
            let record: soryn_plugins::PurchaseRecord = serde_json::from_slice(&raw)
                .map_err(|err| {
                    soryn_plugins::PluginError::RevenueSplit(format!(
                        "{purchase_file} is not a purchase record: {err}"
                    ))
                })?;
            let store = soryn_plugins::SubmissionStore::open(std::path::Path::new(store_dir));
            let split = store.record_purchase(record)?;
            Ok(format!(
                "recorded: creator {} platform {} (minor units)",
                split.creator_minor, split.platform_minor
            ))
        }
        Some("split") => {
            let [store_dir] = one_arg(args)?;
            let store = soryn_plugins::SubmissionStore::open(std::path::Path::new(store_dir));
            let summary = store.split_summary()?;
            if summary.by_currency.is_empty() {
                return Ok("(no purchases recorded)\n".into());
            }
            let mut out = String::new();
            for (currency, totals) in &summary.by_currency {
                out.push_str(&format!(
                    "{currency}: {} purchases — gross {}, creator {}, platform {} (minor units)\n",
                    totals.purchases, totals.gross_minor, totals.creator_minor,
                    totals.platform_minor
                ));
            }
            Ok(out)
        }
        // --- D7.4 catalog listing signature (owner-run, local-only) ---
        //
        // sign-catalog <catalog.json> <key-file> — sign the listing's
        // exact bytes and print the sidecar as canonical JSON. The
        // second of the catalog's two signatures: packages carry their
        // own D7.2 publisher signatures; this vouches for the listing.
        Some("sign-catalog") => {
            let [catalog_file, key_file] = two_args(args)?;
            let bytes = std::fs::read(catalog_file).map_err(|err| {
                soryn_plugins::PluginError::Catalog(format!(
                    "failed to read {catalog_file}: {err}"
                ))
            })?;
            let key = soryn_plugins::load_signing_key(std::path::Path::new(key_file))?;
            let signature = soryn_plugins::sign_catalog(&bytes, &key);
            serde_json::to_string(&signature).map_err(|err| {
                soryn_plugins::PluginError::Catalog(format!("sidecar serialize: {err}"))
            })
        }
        // --- D8.3 bulk pack sets (admin-run, local-only) ---
        //
        // bulk-install <set-dir> <plugin-dir> <key-file> [publisher-id]
        //
        // Deploy every member of a side-loaded signed pack set in one
        // operation. The set is the D7.4 artifact pair (catalog.json +
        // catalog.sig + members); every member's publisher signature is
        // verified before anything is written — the admin path is a
        // distribution convenience, never a trust bypass.
        Some("bulk-install") => {
            let [set_dir, plugin_dir, key_file] = match args.get(2..5) {
                Some([a, b, c]) if args.len() == 5 || args.len() == 6 => [a, b, c],
                _ => {
                    return Err(soryn_plugins::PluginError::Package(
                        "bulk-install expects <set-dir> <plugin-dir> <key-file> [publisher-id]"
                            .into(),
                    ))
                }
            };
            let publisher_id = args.get(5).map(String::as_str).unwrap_or("soryn-first-party");
            let key = soryn_plugins::load_signing_key(std::path::Path::new(key_file))?;
            let hex_key = hex::encode(key.verifying_key().to_bytes());
            let trusted = soryn_plugins::PublisherTrustStore::new(vec![
                soryn_plugins::TrustedPublisher::from_public_key_hex(publisher_id, &hex_key)?
            ]);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or_default();
            let report = soryn_plugins::install_bulk_set(
                set_dir,
                &soryn_plugins::FileCatalogFetcher,
                &trusted,
                std::path::Path::new(plugin_dir),
                now,
            )?;
            let mut out = format!(
                "bulk-installed {} pack(s) from {set_dir} -> {plugin_dir}\n",
                report.installed.len()
            );
            for outcome in &report.installed {
                let action = if outcome.updated { "updated " } else { "installed" };
                out.push_str(&format!(
                    "  {action} {} v{}\n",
                    outcome.manifest.name, outcome.manifest.version
                ));
            }
            Ok(out)
        }
        _ => Err(soryn_plugins::PluginError::Package(
            "usage: soryn-plugin-pack <pack|unpack|submit|report|approve|reject|ledger|purchase|split|sign-catalog|bulk-install> <args>"
                .into(),
        )),
    }
}

/// One line per ledger record, human-readable, same order as stored.
fn render_ledger_record(record: &soryn_plugins::LedgerRecord) -> String {
    match &record.action {
        soryn_plugins::LedgerAction::Submitted {
            submission_id,
            plugin_name,
            plugin_version,
            verdict,
        } => format!(
            "{ts} submitted {submission_id} {plugin_name} v{plugin_version} [{verdict}]\n",
            ts = record.recorded_at_unix,
        ),
        soryn_plugins::LedgerAction::Approved {
            submission_id,
            publisher_id,
            first_party_publisher,
            signed_package,
            ..
        } => format!(
            "{ts} approved  {submission_id} publisher '{publisher_id}'{} -> {signed_package}\n",
            if *first_party_publisher {
                " (first-party gate exercised)"
            } else {
                ""
            },
            ts = record.recorded_at_unix,
        ),
        soryn_plugins::LedgerAction::Rejected {
            submission_id,
            reason,
        } => format!(
            "{ts} rejected  {submission_id}: {reason}\n",
            ts = record.recorded_at_unix,
        ),
        soryn_plugins::LedgerAction::Purchased {
            purchase_id,
            plugin_name,
            currency,
            gross_minor,
            creator_minor,
            platform_minor,
            ..
        } => format!(
            "{ts} purchase  {purchase_id} {plugin_name} {currency} {gross_minor} \
             -> creator {creator_minor} platform {platform_minor}\n",
            ts = record.recorded_at_unix,
        ),
    }
}

/// The automated report as the reviewer reads it before deciding.
fn render_report(id: &str, report: &soryn_plugins::review::ReviewReport) -> String {
    let mut out = format!("submission {id}\n");
    for check in &report.checks {
        match &check.outcome {
            soryn_plugins::review::CheckOutcome::Passed => {
                out.push_str(&format!("  pass     {}\n", check.name))
            }
            soryn_plugins::review::CheckOutcome::Failed(rejection) => {
                out.push_str(&format!("  FAIL     {}: {rejection}\n", check.name))
            }
            soryn_plugins::review::CheckOutcome::Advisory(rejection) => {
                out.push_str(&format!("  advisory {}: {rejection}\n", check.name))
            }
        }
    }
    if report.is_clean() {
        out.push_str("verdict: clean (advisories do not block approval)\n");
    } else {
        out.push_str("verdict: FAILED — approval refused\n");
    }
    out
}

/// Exactly four positional arguments after the subcommand, plus the
/// optional `--first-party` flag (checked separately by the caller).
fn four_args(args: &[String]) -> Result<[&str; 4], soryn_plugins::PluginError> {
    let flag = args.get(6).map(String::as_str);
    let ok = match args.get(2..6) {
        Some(vals) if vals.len() == 4 => {
            matches!(args.len(), 6 | 7) && flag.is_none_or(|f| f == "--first-party")
        }
        _ => false,
    };
    match ok {
        true => Ok([
            args[2].as_str(),
            args[3].as_str(),
            args[4].as_str(),
            args[5].as_str(),
        ]),
        false => Err(soryn_plugins::PluginError::Package(
            "expected exactly four arguments after the subcommand (optional --first-party last)"
                .into(),
        )),
    }
}

/// Exactly one positional argument after the subcommand.
fn one_arg(args: &[String]) -> Result<[&str; 1], soryn_plugins::PluginError> {
    match args.get(2) {
        Some(a) if args.len() == 3 => Ok([a.as_str()]),
        _ => Err(soryn_plugins::PluginError::Package(
            "expected exactly one argument after the subcommand".into(),
        )),
    }
}

/// Exactly two positional arguments after the subcommand.
fn two_args(args: &[String]) -> Result<[&str; 2], soryn_plugins::PluginError> {
    match args.get(2..4) {
        Some([a, b]) if args.len() == 4 => Ok([a.as_str(), b.as_str()]),
        _ => Err(soryn_plugins::PluginError::Package(
            "expected exactly two arguments after the subcommand".into(),
        )),
    }
}
