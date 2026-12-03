//! Model acquisition — explicit, checksum-verified model downloads (D5.6).
//!
//! "User-supplied models" is the biggest usability blocker the 0.2 surveys
//! surfaced, so this module makes acquiring one a first-class, safe path:
//! a manifest names each model file with its expected SHA-256, the bytes
//! are fetched into a temp file, verified, and only then moved into place.
//! A checksum mismatch fails typed (`AiError::ChecksumMismatch`) and never
//! leaves a half-installed model behind.
//!
//! Nothing downloads by default. The network fetcher lives behind the
//! non-default `download` feature; the default build ships verification
//! and install only, so scripted fetches (curl, PowerShell) feed the same
//! verify-and-install path. The privacy invariant holds: the only network
//! touch is the explicit fetch of the manifest-named URL.

use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use sha2::{Digest, Sha256};

use crate::error::{AiError, AiResult};

/// Default manifest filename, resolved relative to the model root.
pub const MODEL_MANIFEST_FILE: &str = "soryn-models.json";

/// One downloadable file of a model: where it comes from, the SHA-256 it
/// must match (64 lowercase hex chars), and where it lands relative to the
/// model directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFile {
    pub url: String,
    pub sha256: String,
    /// Destination path relative to the model directory (e.g.
    /// `encoder_model.onnx`, `tokenizer.json`).
    pub dest: PathBuf,
}

/// A named model: the set of files that must all verify for the model to
/// be usable (e.g. Whisper = encoder + decoder + tokenizer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSpec {
    pub name: String,
    pub files: Vec<ModelFile>,
}

/// The acquisition manifest: the explicit, user-initiated download list.
/// No entry here is fetched unless something asks for it by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelManifest {
    pub models: Vec<ModelSpec>,
}

impl ModelManifest {
    /// Look up a model by name.
    pub fn model(&self, name: &str) -> Option<&ModelSpec> {
        self.models.iter().find(|m| m.name == name)
    }

    /// Every checksum field must be a well-formed SHA-256 hex digest and
    /// every destination a plain relative path — caught at parse time so
    /// a typo'd digest fails before any byte is fetched.
    pub fn validate(&self) -> AiResult<()> {
        for model in &self.models {
            if model.name.trim().is_empty() {
                return Err(AiError::InvalidInput("model entry with empty name".into()));
            }
            if model.files.is_empty() {
                return Err(AiError::InvalidInput(format!(
                    "model `{}` declares no files",
                    model.name
                )));
            }
            for file in &model.files {
                validate_sha256(&file.sha256)?;
                if file.dest.as_os_str().is_empty() {
                    return Err(AiError::InvalidInput(format!(
                        "model `{}`: file entry with empty destination",
                        model.name
                    )));
                }
                if file.dest.is_absolute()
                    || file.dest.components().any(|c| c == Component::ParentDir)
                {
                    return Err(AiError::InvalidInput(format!(
                        "model `{}`: destination `{}` must be a relative path without `..`",
                        model.name,
                        file.dest.display()
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Parse a manifest from JSON text, validating every checksum field.
impl FromStr for ModelManifest {
    type Err = AiError;

    fn from_str(json: &str) -> Result<Self, Self::Err> {
        let manifest: Self = serde_json::from_str(json)
            .map_err(|e| AiError::InvalidInput(format!("invalid model manifest: {e}")))?;
        manifest.validate()?;
        Ok(manifest)
    }
}

/// Parse the manifest file at `path`.
pub fn manifest_from_path(path: &Path) -> AiResult<ModelManifest> {
    let json = fs::read_to_string(path)
        .map_err(|e| AiError::Io(format!("reading {}: {e}", path.display())))?;
    json.parse()
}

/// Source of model bytes. Implemented by the feature-gated HTTP fetcher;
/// tests inject an in-memory fake so the whole install path is exercised
/// offline.
pub trait Fetch {
    /// Fetch `url` into `dest` (streaming — chat models run to gigabytes,
    /// so bytes never have to fit in RAM).
    fn fetch(&self, url: &str, dest: &Path) -> AiResult<()>;
}

/// Verify that `bytes` hash to the expected SHA-256 hex digest.
pub fn verify_bytes(expected_sha256: &str, bytes: &[u8]) -> AiResult<()> {
    validate_sha256(expected_sha256)?;
    let actual = sha256_hex(bytes);
    if actual != expected_sha256.to_ascii_lowercase() {
        return Err(AiError::ChecksumMismatch {
            name: "bytes".to_owned(),
            expected: expected_sha256.to_ascii_lowercase(),
            actual,
        });
    }
    Ok(())
}

/// Verify the file at `path` against the expected SHA-256.
pub fn verify_file(expected_sha256: &str, path: &Path) -> AiResult<()> {
    validate_sha256(expected_sha256)?;
    let mut file = fs::File::open(path)
        .map_err(|e| AiError::Io(format!("opening {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| AiError::Io(format!("reading {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex(&hasher.finalize());
    if actual != expected_sha256.to_ascii_lowercase() {
        return Err(AiError::ChecksumMismatch {
            name: path.display().to_string(),
            expected: expected_sha256.to_ascii_lowercase(),
            actual,
        });
    }
    Ok(())
}

/// Verify a fetched temp file, then move it into place atomically. The
/// destination is written only after the checksum passes, so a corrupted
/// download can never present as an installed model.
pub fn install_verified(expected_sha256: &str, fetched: &Path, dest: &Path) -> AiResult<()> {
    verify_file(expected_sha256, fetched)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| AiError::Io(format!("creating {}: {e}", parent.display())))?;
    }
    match fs::rename(fetched, dest) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // Rename fails across filesystems (EXDEV); copy + delete
            // covers that case. Both failures surface — never swallowed.
            match fs::copy(fetched, dest) {
                Ok(_) => {
                    let _ = fs::remove_file(fetched);
                    Ok(())
                }
                Err(copy_err) => Err(AiError::Io(format!(
                    "installing {} -> {}: rename ({rename_err}); copy ({copy_err})",
                    fetched.display(),
                    dest.display()
                ))),
            }
        }
    }
}

/// Fetch, verify, and install one model file into `model_dir`. Returns the
/// installed path. The temp file lives in `model_dir` so the final rename
/// stays on one filesystem.
pub fn install_model_file(
    file: &ModelFile,
    model_dir: &Path,
    fetcher: &dyn Fetch,
) -> AiResult<PathBuf> {
    validate_sha256(&file.sha256)?;
    let dest = model_dir.join(&file.dest);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| AiError::Io(format!("creating {}: {e}", parent.display())))?;
    }
    let tmp = model_dir.join(format!(
        "{}.soryn-partial",
        file.dest
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "model".to_owned())
    ));
    let _ = fs::remove_file(&tmp);
    if let Err(e) = fetcher.fetch(&file.url, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = install_verified(&file.sha256, &tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(dest)
}

/// Fetch, verify, and install every file of a model spec. Files install in
/// order; the first failure stops the install with its typed error.
pub fn install_model(spec: &ModelSpec, model_dir: &Path, fetcher: &dyn Fetch) -> AiResult<()> {
    for file in &spec.files {
        install_model_file(file, model_dir, fetcher)?;
    }
    Ok(())
}

/// SHA-256 of `bytes` as 64 lowercase hex characters.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn validate_sha256(digest: &str) -> AiResult<()> {
    let is_hex64 = digest.len() == 64
        && digest.bytes().all(|b| {
            b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || (b'A'..=b'F').contains(&b)
        });
    if is_hex64 {
        Ok(())
    } else {
        Err(AiError::InvalidInput(format!(
            "expected a 64-character SHA-256 hex digest, got `{digest}`"
        )))
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(char::from_digit((b >> 4) as u32, 16).expect("high nibble"));
        out.push(char::from_digit((b & 0xf) as u32, 16).expect("low nibble"));
    }
    out
}

/// Human-facing summary of an install plan, for scripted flows and logs.
impl fmt::Display for ModelSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({} file(s))", self.name, self.files.len())
    }
}

/// Streaming HTTP fetcher behind the non-default `download` feature. The
/// default build never links an HTTP client — nothing downloads unless a
/// caller opts in and asks for a manifest entry by name.
#[cfg(feature = "download")]
pub struct HttpFetcher;

#[cfg(feature = "download")]
use std::io::Write;

#[cfg(feature = "download")]
impl Fetch for HttpFetcher {
    fn fetch(&self, url: &str, dest: &Path) -> AiResult<()> {
        let mut response =
            reqwest::blocking::get(url).map_err(|e| AiError::Io(format!("fetching {url}: {e}")))?;
        if !response.status().is_success() {
            return Err(AiError::Io(format!(
                "fetching {url}: HTTP {}",
                response.status()
            )));
        }
        let mut out = fs::File::create(dest)
            .map_err(|e| AiError::Io(format!("creating {}: {e}", dest.display())))?;
        std::io::copy(&mut response, &mut out)
            .map_err(|e| AiError::Io(format!("streaming {url}: {e}")))?;
        out.flush()
            .map_err(|e| AiError::Io(format!("flushing {}: {e}", dest.display())))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Retrieved this session (`printf ... | sha256sum`), not from memory.
    const HELLO_SHA: &str = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";
    const PAYLOAD_SHA: &str = "03b042a7803eef1ee452509fbf9edb3baac6a0028efa713032d2a3333615a924";

    struct FakeFetcher {
        bytes: Vec<u8>,
        fail_on_url: Option<&'static str>,
    }

    impl Fetch for FakeFetcher {
        fn fetch(&self, url: &str, dest: &Path) -> AiResult<()> {
            if self.fail_on_url == Some(url) {
                return Err(AiError::Io(format!("simulated fetch failure: {url}")));
            }
            fs::write(dest, &self.bytes).map_err(|e| AiError::Io(format!("write: {e}")))
        }
    }

    fn scratch_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("soryn-acquire-test-{}-{label}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn model_file(dest: &str, sha: &str) -> ModelFile {
        ModelFile {
            url: format!("https://models.example/{dest}"),
            sha256: sha.to_owned(),
            dest: PathBuf::from(dest),
        }
    }

    #[test]
    fn sha256_matches_system_tool_vectors() {
        assert_eq!(sha256_hex(b"hello world"), HELLO_SHA);
        assert_eq!(sha256_hex(b"SORYN model payload"), PAYLOAD_SHA);
    }

    #[test]
    fn verify_bytes_accepts_match_and_rejects_corruption_typed() {
        assert!(verify_bytes(HELLO_SHA, b"hello world").is_ok());
        // Uppercase digest is accepted (normalized before compare).
        assert!(verify_bytes(&HELLO_SHA.to_ascii_uppercase(), b"hello world").is_ok());

        let err = verify_bytes(PAYLOAD_SHA, b"hello world").unwrap_err();
        assert_eq!(
            err,
            AiError::ChecksumMismatch {
                name: "bytes".to_owned(),
                expected: PAYLOAD_SHA.to_owned(),
                actual: HELLO_SHA.to_owned(),
            }
        );
    }

    #[test]
    fn malformed_digests_fail_before_any_fetch() {
        for bad in ["", "abc", &HELLO_SHA[..63], "zz", &"0".repeat(65)] {
            assert!(verify_bytes(bad, b"x").is_err(), "accepted `{bad}`");
        }
    }

    #[test]
    fn manifest_parses_and_validates() {
        let json = format!(
            r#"{{"models":[{{"name":"whisper-tiny","files":[
                {{"url":"https://m/enc.onnx","sha256":"{HELLO_SHA}","dest":"encoder.onnx"}},
                {{"url":"https://m/tok.json","sha256":"{PAYLOAD_SHA}","dest":"sub/tokenizer.json"}}
            ]}}]}}"#
        );
        let manifest: ModelManifest = json.parse().expect("valid manifest");
        let spec = manifest.model("whisper-tiny").expect("model found");
        assert_eq!(spec.files.len(), 2);
        assert!(manifest.model("missing").is_none());

        // Corrupted checksum: a non-hex digest is rejected at parse
        // time, before any byte is fetched.
        let bad = json.replace(&HELLO_SHA[..8], "zzzzzzzz");
        let err = bad.parse::<ModelManifest>().unwrap_err();
        assert!(err.to_string().contains("SHA-256"), "{err}");
    }

    #[test]
    fn manifest_rejects_traversal_destinations() {
        for dest in ["../escape.bin", "/abs/path.bin", "a/../../b.bin"] {
            let json = format!(
                r#"{{"models":[{{"name":"m","files":[
                    {{"url":"https://m/f","sha256":"{HELLO_SHA}","dest":"{dest}"}}
                ]}}]}}"#
            );
            assert!(json.parse::<ModelManifest>().is_err(), "accepted {dest}");
        }
    }

    #[test]
    fn install_succeeds_and_leaves_no_partial_file() {
        let dir = scratch_dir("happy");
        let fetcher = FakeFetcher {
            bytes: b"hello world".to_vec(),
            fail_on_url: None,
        };
        let file = model_file("encoder.onnx", HELLO_SHA);
        let installed = install_model_file(&file, &dir, &fetcher).expect("install");
        assert_eq!(installed, dir.join("encoder.onnx"));
        assert_eq!(fs::read(&installed).expect("read"), b"hello world");
        assert!(!dir.join("encoder.onnx.soryn-partial").exists());
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// The acceptance case: a corrupted download fails typed, installs
    /// nothing, and leaves no partial file behind.
    #[test]
    fn corrupted_download_fails_typed_and_installs_nothing() {
        let dir = scratch_dir("corrupt");
        let fetcher = FakeFetcher {
            bytes: b"corrupted payload".to_vec(),
            fail_on_url: None,
        };
        let file = model_file("encoder.onnx", HELLO_SHA);
        let err = install_model_file(&file, &dir, &fetcher).unwrap_err();
        assert_eq!(
            err,
            AiError::ChecksumMismatch {
                name: dir.join("encoder.onnx.soryn-partial").display().to_string(),
                expected: HELLO_SHA.to_owned(),
                actual: sha256_hex(b"corrupted payload"),
            }
        );
        assert!(!dir.join("encoder.onnx").exists());
        assert!(!dir.join("encoder.onnx.soryn-partial").exists());
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn fetch_failure_fails_typed_and_installs_nothing() {
        let dir = scratch_dir("fetch-fail");
        let fetcher = FakeFetcher {
            bytes: b"never written".to_vec(),
            fail_on_url: Some("https://models.example/encoder.onnx"),
        };
        let file = model_file("encoder.onnx", HELLO_SHA);
        let err = install_model_file(&file, &dir, &fetcher).unwrap_err();
        assert!(err.to_string().contains("simulated fetch failure"), "{err}");
        assert!(!dir.join("encoder.onnx").exists());
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// Multi-file model: the first file verifies and installs, the second
    /// is corrupted — install stops typed, and the good first file stays
    /// (it passed verification; the model as a whole is still unusable
    /// because the second file is absent, which backends report as
    /// `Unavailable`, the existing degradation contract).
    #[test]
    fn multi_file_install_stops_on_first_corruption() {
        let dir = scratch_dir("multi");
        let spec = ModelSpec {
            name: "whisper-tiny".to_owned(),
            files: vec![
                model_file("encoder.onnx", HELLO_SHA),
                model_file("decoder.onnx", PAYLOAD_SHA),
            ],
        };
        // Per-URL fetcher: good bytes for the encoder, corrupted for
        // everything else.
        struct PerUrl;
        impl Fetch for PerUrl {
            fn fetch(&self, url: &str, dest: &Path) -> AiResult<()> {
                let bytes = if url.ends_with("encoder.onnx") {
                    b"hello world".as_slice()
                } else {
                    b"corrupted".as_slice()
                };
                fs::write(dest, bytes).map_err(|e| AiError::Io(format!("write: {e}")))
            }
        }
        let err = install_model(&spec, &dir, &PerUrl).unwrap_err();
        assert!(matches!(err, AiError::ChecksumMismatch { .. }));
        assert_eq!(
            fs::read(dir.join("encoder.onnx")).expect("first file"),
            b"hello world"
        );
        assert!(!dir.join("decoder.onnx").exists());
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn verify_file_reports_missing_file_as_io_error() {
        let dir = scratch_dir("missing");
        let err = verify_file(HELLO_SHA, &dir.join("nope.onnx")).unwrap_err();
        assert!(matches!(err, AiError::Io(_)));
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}
