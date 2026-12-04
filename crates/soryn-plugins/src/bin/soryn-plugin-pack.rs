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
        _ => Err(soryn_plugins::PluginError::Package(
            "usage: soryn-plugin-pack <pack|unpack> <args>".into(),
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
