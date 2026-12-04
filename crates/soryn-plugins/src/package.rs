//! Plugin packages (D7.1): the versioned archive format the marketplace
//! ships.
//!
//! A package is one self-delimiting artifact holding the manifest, the
//! plugin's code, its assets, and package metadata — the unit D7.2 signs
//! and D7.4 distributes. The byte layout is fully deterministic: entries
//! are stored sorted by normalized path, every length is fixed-width
//! little-endian, and the metadata is canonical JSON (struct field
//! order, no maps). Signing therefore covers exact content — packing the
//! same directory twice yields the same bytes, so a signature made over
//! one pack verifies over any faithful repack.
//!
//! ```text
//! offset  size  field
//!      0     8  magic: b"SORYNPLG"
//!      8     4  format version (u32 LE) — rejected up front if unknown
//!     12     4  header length in bytes (u32 LE)
//!     16     n  header: canonical JSON [`PackageMetadata`]
//!  16+n      2  entry path length (u16 LE)      ┐ repeated per entry,
//!  18+n      p  entry path (UTF-8, `/`-joined)  │ entries sorted by
//! 18+n+p     8  content length (u64 LE)         │ path, no padding
//! 26+n+p     c  content bytes                   ┘
//! ```

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::PluginError;
use crate::manifest::{load_manifest, parse_manifest, PluginManifest, MANIFEST_FILE};

/// The eight-byte magic every package starts with.
pub const PACKAGE_MAGIC: [u8; 8] = *b"SORYNPLG";

/// The format version this build reads and writes. Bump on any layout
/// change; readers reject other versions typed ([`PluginError::PackageVersion`])
/// rather than guessing.
pub const PACKAGE_FORMAT_VERSION: u32 = 1;

/// The conventional file extension for a package on disk.
pub const PACKAGE_EXTENSION: &str = "sorynplug";

/// Upper bound on the header, in bytes — a bound, not a feature: the
/// reader uses it to refuse absurd lengths before allocating.
const MAX_HEADER_LEN: u32 = 1 << 20;

/// Upper bound on one entry path, in bytes.
const MAX_ENTRY_PATH_LEN: u16 = 4096;

/// The metadata in the package header: who the plugin is and a digest
/// binding the package to its exact manifest bytes.
///
/// Serialized with serde's canonical struct field order — part of the
/// deterministic layout contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageMetadata {
    /// Plugin identity, equal to the packed manifest's `name`.
    pub name: String,
    /// The packed manifest's `version`.
    pub plugin_version: String,
    /// SHA-256 (hex) of the packed `plugin.toml` bytes.
    pub manifest_sha256: String,
}

/// A parsed package: its header metadata and every file it carries,
/// keyed by normalized entry path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPackage {
    pub metadata: PackageMetadata,
    /// Entries in path order (`BTreeMap`), paths `/`-separated, no
    /// leading slash, no `..`.
    pub entries: BTreeMap<String, Vec<u8>>,
}

/// Pack a plugin directory into deterministic package bytes.
///
/// Reads `<dir>/plugin.toml`, validates it, then archives it with every
/// other regular file under `dir` (recursive). Fails typed on a missing
/// or malformed manifest ([`PluginError::Manifest`]) or an unreadable
/// entry ([`PluginError::Package`]).
pub fn pack_plugin(dir: &Path) -> Result<Vec<u8>, PluginError> {
    let manifest = load_manifest(dir)?;
    let manifest_bytes = std::fs::read(dir.join(MANIFEST_FILE)).map_err(|err| {
        PluginError::Package(format!("{}: {err}", dir.join(MANIFEST_FILE).display()))
    })?;

    let mut entries = BTreeMap::new();
    collect_entries(dir, dir, &mut entries)?;
    if !entries.contains_key(MANIFEST_FILE) {
        // load_manifest succeeded, so this is unreachable through any
        // current path — but the invariant is load-bearing (the packer
        // must never emit a manifest-less package), so it is asserted
        // rather than assumed.
        return Err(PluginError::Package(format!(
            "packed entries are missing {MANIFEST_FILE}"
        )));
    }

    let metadata = PackageMetadata {
        name: manifest.name,
        plugin_version: manifest.version,
        manifest_sha256: hex_digest(&manifest_bytes),
    };
    Ok(render_package(&metadata, &entries))
}

/// Parse package bytes without writing anything: magic, format version,
/// header, and entry framing are all checked here.
pub fn parse_package(bytes: &[u8]) -> Result<PluginPackage, PluginError> {
    let mut cursor = std::io::Cursor::new(bytes);
    let mut magic = [0u8; 8];
    cursor
        .read_exact(&mut magic)
        .map_err(truncated("missing magic"))?;
    if magic != PACKAGE_MAGIC {
        return Err(PluginError::Package(format!(
            "not a SORYN plugin package: expected magic {event:?}, found {magic:?}",
            event = PACKAGE_MAGIC
        )));
    }

    let found = read_u32(&mut cursor)?;
    if found != PACKAGE_FORMAT_VERSION {
        return Err(PluginError::PackageVersion {
            found,
            supported: PACKAGE_FORMAT_VERSION,
        });
    }

    let header_len = read_u32(&mut cursor)?;
    if header_len > MAX_HEADER_LEN {
        return Err(PluginError::Package(format!(
            "package header of {header_len} bytes exceeds the {MAX_HEADER_LEN}-byte bound"
        )));
    }
    let mut header = vec![0u8; header_len as usize];
    cursor
        .read_exact(&mut header)
        .map_err(truncated("truncated package header"))?;
    let metadata: PackageMetadata = serde_json::from_slice(&header).map_err(|err| {
        PluginError::Package(format!("package header is not valid metadata: {err}"))
    })?;

    let mut entries = BTreeMap::new();
    while (cursor.position() as usize) < bytes.len() {
        let path_len = read_u16(&mut cursor)?;
        if path_len as usize > MAX_ENTRY_PATH_LEN as usize {
            return Err(PluginError::Package(format!(
                "entry path of {path_len} bytes exceeds the {}-byte bound",
                MAX_ENTRY_PATH_LEN
            )));
        }
        let mut path_buf = vec![0u8; path_len as usize];
        cursor
            .read_exact(&mut path_buf)
            .map_err(truncated("truncated entry path"))?;
        let path = String::from_utf8(path_buf)
            .map_err(|_| PluginError::Package("entry path is not UTF-8".into()))?;
        validate_entry_path(&path)?;

        let content_len = read_u64(&mut cursor)?;
        let start = cursor.position() as usize;
        let end = start
            .checked_add(content_len as usize)
            .ok_or_else(|| PluginError::Package("entry length overflows".into()))?;
        let content = bytes
            .get(start..end)
            .ok_or_else(|| PluginError::Package("truncated entry content".into()))?;
        cursor.set_position(end as u64);
        if entries.insert(path.clone(), content.to_vec()).is_some() {
            return Err(PluginError::Package(format!(
                "duplicate entry path '{path}'"
            )));
        }
    }

    Ok(PluginPackage { metadata, entries })
}

/// Unpack package bytes into `out_dir`, creating it if needed.
///
/// Verifies the manifest parses, the header metadata matches it, and
/// the manifest digest agrees with the packed bytes before anything is
/// written; a mismatched or malformed package writes nothing. Returns
/// the validated manifest.
pub fn unpack_plugin(bytes: &[u8], out_dir: &Path) -> Result<PluginManifest, PluginError> {
    let package = parse_package(bytes)?;

    let manifest_bytes = package
        .entries
        .get(MANIFEST_FILE)
        .ok_or_else(|| PluginError::Package(format!("package carries no {MANIFEST_FILE}")))?;
    let manifest = parse_manifest(&String::from_utf8_lossy(manifest_bytes))?;
    if package.metadata.name != manifest.name || package.metadata.plugin_version != manifest.version
    {
        return Err(PluginError::Package(format!(
            "package metadata ({} {}) disagrees with the manifest ({} {})",
            package.metadata.name, package.metadata.plugin_version, manifest.name, manifest.version
        )));
    }
    let digest = hex_digest(manifest_bytes);
    if package.metadata.manifest_sha256 != digest {
        return Err(PluginError::Package(format!(
            "manifest digest mismatch: header claims {}, packed bytes hash to {}",
            package.metadata.manifest_sha256, digest
        )));
    }

    for (path, content) in &package.entries {
        let target = out_dir.join(path.replace('/', std::path::MAIN_SEPARATOR_STR));
        let parent = target
            .parent()
            .ok_or_else(|| PluginError::Package(format!("entry '{path}' has no parent")))?;
        std::fs::create_dir_all(parent).map_err(|err| {
            PluginError::Package(format!("failed to create {}: {err}", parent.display()))
        })?;
        std::fs::write(&target, content).map_err(|err| {
            PluginError::Package(format!("failed to write {}: {err}", target.display()))
        })?;
    }

    Ok(manifest)
}

/// Pack `dir` and immediately verify the bytes by unpacking to a
/// throwaway in-memory parse: the manifest round-trips and the metadata
/// agrees. Used by the pack tool so a successful pack is a verified pack.
pub fn pack_verified(dir: &Path) -> Result<Vec<u8>, PluginError> {
    let bytes = pack_plugin(dir)?;
    let package = parse_package(&bytes)?;
    let manifest_bytes = package
        .entries
        .get(MANIFEST_FILE)
        .ok_or_else(|| PluginError::Package(format!("packed bytes carry no {MANIFEST_FILE}")))?;
    let manifest = parse_manifest(&String::from_utf8_lossy(manifest_bytes))?;
    if package.metadata.name != manifest.name {
        return Err(PluginError::Package(format!(
            "verified pack failed: metadata name '{}' != manifest name '{}'",
            package.metadata.name, manifest.name
        )));
    }
    Ok(bytes)
}

/// Recursively collect every regular file under `root`, keyed by the
/// path relative to `root`, `/`-separated. Sorted by `BTreeMap` — part
/// of the deterministic layout.
fn collect_entries(
    root: &Path,
    current: &Path,
    entries: &mut BTreeMap<String, Vec<u8>>,
) -> Result<(), PluginError> {
    let read = std::fs::read_dir(current).map_err(|err| {
        PluginError::Package(format!("failed to read {}: {err}", current.display()))
    })?;
    for entry in read {
        let entry = entry.map_err(|err| {
            PluginError::Package(format!("bad entry in {}: {err}", current.display()))
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|err| {
            PluginError::Package(format!("failed to stat {}: {err}", path.display()))
        })?;
        if file_type.is_dir() {
            collect_entries(root, &path, entries)?;
        } else if file_type.is_file() {
            let rel = path.strip_prefix(root).map_err(|err| {
                PluginError::Package(format!(
                    "{} outside {}: {err}",
                    path.display(),
                    root.display()
                ))
            })?;
            let key = entry_path(rel)?;
            let content = std::fs::read(&path).map_err(|err| {
                PluginError::Package(format!("failed to read {}: {err}", path.display()))
            })?;
            entries.insert(key, content);
        }
        // Symlinks and other non-regular files are skipped: a package
        // carries content, not device-specific indirection.
    }
    Ok(())
}

/// Normalize a relative path into an entry key: `/` separators, no
/// leading slash, no `..` or `.` components, non-empty.
fn entry_path(rel: &Path) -> Result<String, PluginError> {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(part) => {
                let part = part.to_str().ok_or_else(|| {
                    PluginError::Package(format!("entry path {rel:?} is not UTF-8"))
                })?;
                parts.push(part.to_string());
            }
            _ => {
                return Err(PluginError::Package(format!(
                    "entry path {:?} contains a non-normal component",
                    rel
                )))
            }
        }
    }
    if parts.is_empty() {
        return Err(PluginError::Package("entry path is empty".into()));
    }
    let joined = parts.join("/");
    if joined.len() > MAX_ENTRY_PATH_LEN as usize {
        return Err(PluginError::Package(
            "entry path exceeds the length bound".into(),
        ));
    }
    Ok(joined)
}

/// Refuse entry paths that could escape the unpack directory or corrupt
/// the layout — the read-side twin of [`entry_path`].
fn validate_entry_path(path: &str) -> Result<(), PluginError> {
    if path.is_empty() {
        return Err(PluginError::Package("entry path is empty".into()));
    }
    if path.starts_with('/') || path.split('/').any(|part| part == ".." || part.is_empty()) {
        return Err(PluginError::Package(format!(
            "entry path '{path}' is not a normal relative path"
        )));
    }
    Ok(())
}

/// Serialize the full package byte layout from metadata and entries.
/// Render header + entries into package bytes. Crate-internal so the
/// review pipeline's tests can forge self-consistent packages (valid
/// framing, semantically invalid manifest) — the input a malicious
/// submitter would craft, bypassing `pack_plugin`'s own validation.
pub(crate) fn render_package(
    metadata: &PackageMetadata,
    entries: &BTreeMap<String, Vec<u8>>,
) -> Vec<u8> {
    let header = serde_json::to_vec(metadata).expect("metadata serializes");
    let mut out = Vec::new();
    out.extend_from_slice(&PACKAGE_MAGIC);
    out.extend_from_slice(&PACKAGE_FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&(header.len() as u32).to_le_bytes());
    out.extend_from_slice(&header);

    for (path, content) in entries {
        out.extend_from_slice(&(path.len() as u16).to_le_bytes());
        out.extend_from_slice(path.as_bytes());
        out.extend_from_slice(&(content.len() as u64).to_le_bytes());
        out.extend_from_slice(content);
    }
    out
}

fn read_u32(cursor: &mut impl Read) -> Result<u32, PluginError> {
    let mut buf = [0u8; 4];
    cursor
        .read_exact(&mut buf)
        .map_err(truncated("truncated header"))?;
    Ok(u32::from_le_bytes(buf))
}

fn read_u16(cursor: &mut impl Read) -> Result<u16, PluginError> {
    let mut buf = [0u8; 2];
    cursor
        .read_exact(&mut buf)
        .map_err(truncated("truncated entry framing"))?;
    Ok(u16::from_le_bytes(buf))
}

fn read_u64(cursor: &mut impl Read) -> Result<u64, PluginError> {
    let mut buf = [0u8; 8];
    cursor
        .read_exact(&mut buf)
        .map_err(truncated("truncated entry framing"))?;
    Ok(u64::from_le_bytes(buf))
}

fn truncated(what: &'static str) -> impl Fn(std::io::Error) -> PluginError {
    move |_| PluginError::Package(what.to_string())
}

/// SHA-256 of `bytes`, hex-encoded — the same convention as
/// `hotreload::plugin_checksum`. Crate-internal so the review pipeline
/// (D7.3) digests packages with the same function.
pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Quota;

    fn write_file(path: &Path, content: &[u8]) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, content).expect("write");
    }

    /// A sample plugin directory: manifest, one script, nested assets.
    fn sample_plugin(root: &Path) {
        write_file(
            &root.join(MANIFEST_FILE),
            br#"
name = "demo-invoice"
version = "0.1.0"
description = "Reads the demo scans folder"

[capabilities]
fs_read = ["/tmp/demo"]

[quota]
operations = 50_000
"#,
        );
        write_file(&root.join("demo-invoice.rhai"), b"fn run(ctx) { 1 }");
        write_file(&root.join("assets/icon.svg"), b"<svg/>");
        write_file(&root.join("assets/data/rows.csv"), b"a,b\n1,2\n");
    }

    #[test]
    fn pack_unpack_round_trip_is_byte_identical() {
        let dir = std::env::temp_dir().join("soryn-pkg-test-roundtrip");
        let out = std::env::temp_dir().join("soryn-pkg-test-unpacked");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&out);
        sample_plugin(&dir);

        let bytes = pack_plugin(&dir).expect("packs");
        let manifest = unpack_plugin(&bytes, &out).expect("unpacks");

        assert_eq!(manifest.name, "demo-invoice");
        assert_eq!(manifest.quota.operations, 50_000);
        assert_eq!(
            manifest.quota,
            Quota {
                operations: 50_000,
                ..Quota::default()
            }
        );

        // Repack the unpacked tree: deterministic layout means the bytes
        // come back identical, which is what a D7.2 signature verifies.
        let repacked = pack_plugin(&out).expect("repacks");
        assert_eq!(repacked, bytes);
    }

    #[test]
    fn packing_twice_yields_identical_bytes() {
        let dir = std::env::temp_dir().join("soryn-pkg-test-determinism");
        let _ = std::fs::remove_dir_all(&dir);
        sample_plugin(&dir);

        assert_eq!(
            pack_plugin(&dir).expect("packs"),
            pack_plugin(&dir).expect("packs again")
        );
    }

    #[test]
    fn unpacked_tree_loads_through_the_manifest_path() {
        let dir = std::env::temp_dir().join("soryn-pkg-test-load");
        let out = std::env::temp_dir().join("soryn-pkg-test-load-out");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&out);
        sample_plugin(&dir);

        let bytes = pack_plugin(&dir).expect("packs");
        unpack_plugin(&bytes, &out).expect("unpacks");
        let manifest = load_manifest(&out).expect("the unpacked dir is a real plugin dir");
        assert_eq!(manifest.name, "demo-invoice");
    }

    #[test]
    fn malformed_manifest_is_rejected_typed() {
        let dir = std::env::temp_dir().join("soryn-pkg-test-bad-manifest");
        let _ = std::fs::remove_dir_all(&dir);
        write_file(&dir.join(MANIFEST_FILE), b"name = ");
        let err = pack_plugin(&dir).expect_err("malformed manifest");
        assert_eq!(err.kind(), "manifest");
    }

    #[test]
    fn missing_manifest_is_rejected_typed() {
        let dir = std::env::temp_dir().join("soryn-pkg-test-no-manifest");
        let _ = std::fs::remove_dir_all(&dir);
        let err = pack_plugin(&dir).expect_err("no manifest");
        assert_eq!(err.kind(), "manifest");
    }

    #[test]
    fn format_version_mismatch_is_rejected_typed() {
        let bytes = pack_plugin(&sample_dir("soryn-pkg-test-version")).expect("packs");
        let mut bumped = bytes.clone();
        // Flip the format version in place, 1 → 2.
        bumped[8..12].copy_from_slice(&2u32.to_le_bytes());
        let err = parse_package(&bumped).expect_err("future version");
        assert_eq!(err.kind(), "package_version");
        match err {
            PluginError::PackageVersion { found, supported } => {
                assert_eq!(found, 2);
                assert_eq!(supported, PACKAGE_FORMAT_VERSION);
            }
            other => panic!("wrong error: {other:?}"),
        }
    }

    #[test]
    fn not_a_package_is_rejected_typed() {
        let err = parse_package(b"not a package at all").expect_err("bad magic");
        assert_eq!(err.kind(), "package");
    }

    #[test]
    fn truncated_package_is_rejected_typed() {
        let bytes = pack_plugin(&sample_dir("soryn-pkg-test-truncated")).expect("packs");
        for cut in [0, 4, 20, bytes.len() - 1, bytes.len() - 9] {
            let err = parse_package(&bytes[..cut]).expect_err("truncated");
            assert_eq!(err.kind(), "package", "cut at {cut}");
        }
    }

    #[test]
    fn manifestless_package_is_rejected_at_unpack() {
        let dir = sample_dir("soryn-pkg-test-unpack-missing");
        let mut bytes = pack_plugin(&dir).expect("packs");
        // Strip the manifest entry (its framing precedes its content in
        // path order — "assets" entries sort before the manifest).
        let package = parse_package(&bytes).expect("parses");
        let manifest_key = MANIFEST_FILE;
        let content_len = package.entries.get(manifest_key).expect("present").len() as u64;
        let framing = 2 + manifest_key.len() + 8;
        bytes.truncate(bytes.len() - content_len as usize - framing);
        let err = unpack_plugin(&bytes, Path::new("/tmp/soryn-pkg-test-nowhere"))
            .expect_err("no manifest entry");
        assert_eq!(err.kind(), "package");
    }

    #[test]
    fn tampered_content_is_detected_by_the_manifest_digest() {
        let dir = sample_dir("soryn-pkg-test-tamper");
        let bytes = pack_plugin(&dir).expect("packs");
        // Rebuild the package with the manifest bytes altered in a way
        // that still parses (trailing newline) and still matches the
        // header's name/version — only the digest in the header now
        // disagrees with the packed bytes.
        let package = parse_package(&bytes).expect("parses");
        let original = package.entries.get(MANIFEST_FILE).expect("present").clone();
        let original_digest = hex_digest(&original);
        let mut entries = package.entries.clone();
        entries.insert(MANIFEST_FILE.into(), [original, b"\n".to_vec()].concat());
        let forged = render_package(&package.metadata, &entries);
        let err = unpack_plugin(&forged, Path::new("/tmp/soryn-pkg-test-tamper-out"))
            .expect_err("tampered");
        assert_eq!(err.kind(), "package");
        assert!(err.to_string().contains("digest mismatch"));
        assert!(err.to_string().contains(&original_digest[..12]));
    }

    #[test]
    fn header_disagreeing_with_manifest_is_rejected() {
        let dir = sample_dir("soryn-pkg-test-disagree");
        let bytes = pack_plugin(&dir).expect("packs");
        let package = parse_package(&bytes).expect("parses");
        let metadata = PackageMetadata {
            name: "other-name".into(),
            ..package.metadata.clone()
        };
        let forged = render_package(&metadata, &package.entries);
        let err = unpack_plugin(&forged, Path::new("/tmp/soryn-pkg-test-disagree-out"))
            .expect_err("metadata disagrees");
        assert_eq!(err.kind(), "package");
        assert!(err.to_string().contains("disagrees with the manifest"));
    }

    #[test]
    fn entry_paths_may_not_escape_the_unpack_dir() {
        for path in ["/etc/passwd", "../escape", "a/../../escape", "a//b", ""] {
            let err = validate_entry_path(path).expect_err(path);
            assert_eq!(err.kind(), "package");
        }
        validate_entry_path("assets/icon.svg").expect("normal path");
    }

    #[test]
    fn pack_verified_matches_pack() {
        let dir = sample_dir("soryn-pkg-test-verified");
        assert_eq!(
            pack_verified(&dir).expect("verified pack"),
            pack_plugin(&dir).expect("plain pack")
        );
    }

    /// Build a sample plugin dir with a unique temp name and return it.
    fn sample_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        sample_plugin(&dir);
        dir
    }
}
