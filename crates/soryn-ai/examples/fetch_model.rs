//! Fetch, verify, and install a model named in a `soryn-models.json`
//! manifest (D5.6) — the command the model docs give users:
//!
//! ```sh
//! cargo run -p soryn-ai --features download --example fetch_model -- \
//!     --manifest docs/models/soryn-models.json \
//!     --model qwen2.5-3b-instruct \
//!     --out models/chat
//! ```
//!
//! Every file is streamed to disk, SHA-256-verified against the manifest
//! pin, and only then moved into place; a mismatch fails typed
//! (`ChecksumMismatch`), installs nothing, and leaves no partial file.
//! The default build never links an HTTP client — the fetch needs the
//! non-default `download` feature, keeping the shipping binary
//! download-free. Without the feature the example still compiles (the
//! workspace test suite builds examples) and points at the right flag.

#[cfg(feature = "download")]
fn run() -> i32 {
    use std::path::PathBuf;

    use soryn_ai::{install_model, manifest_from_path, HttpFetcher};

    fn parse_args() -> Result<(PathBuf, String, PathBuf), String> {
        let mut manifest = None;
        let mut model = None;
        let mut out = None;
        let mut rest = std::env::args().skip(1);
        while let Some(arg) = rest.next() {
            match arg.as_str() {
                "--manifest" => {
                    manifest = Some(PathBuf::from(rest.next().ok_or("--manifest needs a path")?));
                }
                "--model" => model = Some(rest.next().ok_or("--model needs a name")?),
                "--out" => out = Some(PathBuf::from(rest.next().ok_or("--out needs a directory")?)),
                other => return Err(format!("unknown argument `{other}`")),
            }
        }
        let manifest = manifest.ok_or("missing --manifest <soryn-models.json>")?;
        let model = model.ok_or("missing --model <name from the manifest>")?;
        let out = out.ok_or("missing --out <model directory>")?;
        Ok((manifest, model, out))
    }

    let (manifest_path, model_name, out_dir) = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("fetch_model: {message}");
            eprintln!(
                "usage: cargo run -p soryn-ai --features download --example fetch_model -- \
                 --manifest <soryn-models.json> --model <name> --out <dir>"
            );
            return 2;
        }
    };

    let manifest = match manifest_from_path(&manifest_path) {
        Ok(manifest) => manifest,
        Err(err) => {
            eprintln!(
                "fetch_model: manifest {} is invalid — {err}",
                manifest_path.display()
            );
            return 2;
        }
    };
    let spec = match manifest.model(&model_name) {
        Some(spec) => spec,
        None => {
            let names: Vec<&str> = manifest.models.iter().map(|m| m.name.as_str()).collect();
            eprintln!(
                "fetch_model: model `{model_name}` is not in the manifest (have: {})",
                names.join(", ")
            );
            return 2;
        }
    };

    println!("fetch_model: {spec} — streaming with SHA-256 verification…");
    match install_model(spec, &out_dir, &HttpFetcher) {
        Ok(()) => {
            println!(
                "fetch_model: installed `{}` into {} — checksums verified",
                spec.name,
                out_dir.display()
            );
            0
        }
        Err(err) => {
            eprintln!("fetch_model: install failed — {err}");
            1
        }
    }
}

#[cfg(not(feature = "download"))]
fn run() -> i32 {
    eprintln!(
        "fetch_model: the network fetcher needs the non-default `download` feature — \
         rerun with: cargo run -p soryn-ai --features download --example fetch_model"
    );
    2
}

fn main() {
    std::process::exit(run());
}
