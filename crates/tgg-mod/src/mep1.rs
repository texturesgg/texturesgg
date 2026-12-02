//! MEP-1 Asset Packs (`pack.json`) and clean-room cosmetic-safety verification.
//!
//! Reads, validates, creates, and verifies MEP-1 asset packs (directories or
//! `.zip` archives with a root `pack.json`) targeting NTSC 1.02 Melee (`GALE01`
//! rev 2), using [`tgg_hsd::safety`] against either a clean Melee ISO (via
//! [`gc_iso::Disc`]) or an offline `.mep1` [`FingerprintBundle`].

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
pub use tgg_hsd::safety::{FingerprintBundle, SafetyVerdict};
use tgg_hsd::safety::{check_archive, check_costume};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// Required `schema` string in a MEP-1 `pack.json`.
pub const SCHEMA: &str = "mep.asset-pack/1";
/// Manifest filename at the root of a MEP-1 pack directory or `.zip`.
pub const MANIFEST_FILE: &str = "pack.json";

/// Capability keys understood by this implementation. Unknown keys fail closed.
pub const KNOWN_NEEDS: &[&str] = &["gameplay-override", "extended-slots", "hd-textures"];

const MAX_MANIFEST_BYTES: u64 = 1024 * 1024; // 1 MiB
const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB per file
const MAX_PACK_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB total uncompressed

/// Error reading, validating, writing, or verifying a MEP-1 asset pack.
#[derive(Debug, thiserror::Error)]
pub enum Mep1Error {
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid MEP-1 pack zip {path}: {source}")]
    Zip {
        path: PathBuf,
        #[source]
        source: zip::result::ZipError,
    },
    #[error("invalid MEP-1 pack.json: {0}")]
    Manifest(String),
    #[error(
        "unsupported MEP-1 capability key `{0}` (this tool fails closed on unknown `need` keys)"
    )]
    UnknownNeed(String),
    #[error("unsafe path `{0}` in MEP-1 pack")]
    UnsafePath(String),
    #[error("missing file `{0}` referenced by pack.json")]
    MissingFile(String),
    #[error("file `{0}` exceeds MEP-1 size budget")]
    SizeLimit(String),
    #[error("SHA-256 mismatch for `{file}`: expected {expected}, got {actual}")]
    ChecksumMismatch {
        file: String,
        expected: String,
        actual: String,
    },
    #[error("ISO error: {0}")]
    Iso(#[from] gc_iso::Error),
    #[error("ISO is {game_id} rev {revision}, but MEP-1 requires NTSC 1.02 Melee (GALE01 rev 2)")]
    WrongDisc { game_id: String, revision: u8 },
    #[error("invalid .mep1 fingerprint bundle: {0}")]
    Bundle(String),
}

/// How an entry applies to its target `disc_path`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryMode {
    Replace,
    Patch,
}

/// One asset override entry in `pack.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackEntry {
    /// Target disc path with leading slash, e.g. `"/PlFxNr.dat"`.
    pub disc_path: String,
    /// Explicit application mode (`"replace"` or `"patch"`).
    pub mode: EntryMode,
    /// Relative POSIX path inside the pack, e.g. `"files/PlFxNr.dat"`.
    pub file: String,
    /// Optional lowercase hex SHA-256 of `file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Required lowercase hex SHA-256 of the vanilla base file when `mode == Patch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha256: Option<String>,
}

impl PackEntry {
    /// Returns the disc slot path without its leading `/` (e.g. `"PlFxNr.dat"`).
    #[must_use]
    pub fn disc_slot(&self) -> &str {
        self.disc_path.trim_start_matches('/')
    }
}

/// MEP-1 `pack.json` manifest (NTSC 1.02 Melee, `schema == "mep.asset-pack/1"`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetPackManifest {
    pub schema: String,
    pub id: String,
    pub version: semver::Version,
    pub name: String,
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub need: Vec<String>,
    pub entries: Vec<PackEntry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub previews: BTreeMap<String, String>,
}

impl AssetPackManifest {
    /// Validates every structural, path-safety, and capability invariant (fail-closed).
    pub fn validate(&self) -> Result<(), Mep1Error> {
        if self.schema != SCHEMA {
            return Err(Mep1Error::Manifest(format!(
                "expected schema `{SCHEMA}`, got `{}`",
                self.schema
            )));
        }
        if !is_valid_pack_id(&self.id) {
            return Err(Mep1Error::Manifest(format!(
                "invalid pack id `{}` (expected lowercase ASCII [a-z0-9._-], starting with alphanumeric)",
                self.id
            )));
        }
        if self.name.trim().is_empty() {
            return Err(Mep1Error::Manifest("pack `name` must not be empty".into()));
        }
        if self.authors.is_empty() || self.authors.iter().any(|a| a.trim().is_empty()) {
            return Err(Mep1Error::Manifest(
                "pack `authors` must contain at least one non-empty author".into(),
            ));
        }
        for cap in &self.need {
            if !KNOWN_NEEDS.contains(&cap.as_str()) {
                return Err(Mep1Error::UnknownNeed(cap.clone()));
            }
        }
        if self.entries.is_empty() {
            return Err(Mep1Error::Manifest(
                "pack `entries` must contain at least one entry".into(),
            ));
        }

        let mut seen_disc_paths = HashSet::new();
        for entry in &self.entries {
            validate_disc_path(&entry.disc_path)?;
            let key = entry.disc_path.to_ascii_lowercase();
            if !seen_disc_paths.insert(key) {
                return Err(Mep1Error::Manifest(format!(
                    "duplicate disc_path `{}` in entries",
                    entry.disc_path
                )));
            }
            validate_rel_path(&entry.file)?;
            if let Some(hash) = &entry.sha256 {
                validate_sha256_hex(hash, "sha256")?;
            }
            match entry.mode {
                EntryMode::Replace => {
                    if let Some(base) = &entry.base_sha256 {
                        validate_sha256_hex(base, "base_sha256")?;
                    }
                }
                EntryMode::Patch => {
                    let Some(base) = &entry.base_sha256 else {
                        return Err(Mep1Error::Manifest(format!(
                            "entry `{}` has mode `patch` without `base_sha256`",
                            entry.disc_path
                        )));
                    };
                    validate_sha256_hex(base, "base_sha256")?;
                }
            }
        }

        for (role, rel) in &self.previews {
            if role.trim().is_empty() {
                return Err(Mep1Error::Manifest("preview role must not be empty".into()));
            }
            validate_rel_path(rel)?;
        }

        Ok(())
    }

    /// Returns `true` if `"gameplay-override"` is listed in `need`.
    #[must_use]
    pub fn needs_gameplay_override(&self) -> bool {
        self.need.iter().any(|k| k == "gameplay-override")
    }
}

/// A loaded and structurally validated MEP-1 asset pack (in-memory entry payloads).
#[derive(Clone, Debug)]
pub struct LoadedPack {
    pub manifest: AssetPackManifest,
    /// Map from `entry.file` relative path to verified raw bytes.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Map from preview role to raw image bytes.
    pub previews: BTreeMap<String, Vec<u8>>,
}

/// Per-entry MEP-1 cosmetic-safety verification result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryVerification {
    pub disc_path: String,
    pub file: String,
    pub mode: EntryMode,
    pub verdict: SafetyVerdict,
}

/// Pack-wide MEP-1 verification summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackVerification {
    pub entries: Vec<EntryVerification>,
    pub needs_gameplay_override: bool,
}

impl PackVerification {
    /// Returns `true` only when every entry is proven `Cosmetic` and the pack
    /// does not require `gameplay-override`.
    #[must_use]
    pub fn is_cosmetic(&self) -> bool {
        !self.needs_gameplay_override
            && !self.entries.is_empty()
            && self.entries.iter().all(|e| e.verdict.is_cosmetic())
    }
}

/// Returns `true` when `path` looks like a MEP-1 asset pack (a directory
/// containing `pack.json`, or a `.zip` file).
#[must_use]
pub fn is_pack_path(path: &Path) -> bool {
    if path.is_dir() {
        path.join(MANIFEST_FILE).is_file()
    } else {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    }
}

/// Loads and validates a MEP-1 asset pack from a directory or `.zip` archive.
pub fn load_pack(path: &Path) -> Result<LoadedPack, Mep1Error> {
    if path.is_dir() {
        load_pack_dir(path)
    } else {
        load_pack_zip(path)
    }
}

fn load_pack_dir(dir: &Path) -> Result<LoadedPack, Mep1Error> {
    let manifest_path = dir.join(MANIFEST_FILE);
    let manifest_bytes = read_file_bounded(&manifest_path, MAX_MANIFEST_BYTES, MANIFEST_FILE)?;
    let manifest: AssetPackManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|e| Mep1Error::Manifest(e.to_string()))?;
    manifest.validate()?;

    let mut total_bytes = manifest_bytes.len() as u64;
    let mut files = BTreeMap::new();
    for entry in &manifest.entries {
        let full = dir.join(&entry.file);
        if !full.is_file() {
            return Err(Mep1Error::MissingFile(entry.file.clone()));
        }
        let bytes = read_file_bounded(&full, MAX_ENTRY_BYTES, &entry.file)?;
        total_bytes = total_bytes
            .checked_add(bytes.len() as u64)
            .filter(|&n| n <= MAX_PACK_BYTES)
            .ok_or_else(|| Mep1Error::SizeLimit(entry.file.clone()))?;
        verify_optional_sha256(&entry.file, &bytes, entry.sha256.as_deref())?;
        files.insert(entry.file.clone(), bytes);
    }

    let mut previews = BTreeMap::new();
    for (role, rel) in &manifest.previews {
        let full = dir.join(rel);
        if !full.is_file() {
            return Err(Mep1Error::MissingFile(rel.clone()));
        }
        let bytes = read_file_bounded(&full, MAX_ENTRY_BYTES, rel)?;
        total_bytes = total_bytes
            .checked_add(bytes.len() as u64)
            .filter(|&n| n <= MAX_PACK_BYTES)
            .ok_or_else(|| Mep1Error::SizeLimit(rel.clone()))?;
        previews.insert(role.clone(), bytes);
    }

    Ok(LoadedPack {
        manifest,
        files,
        previews,
    })
}

fn load_pack_zip(zip_path: &Path) -> Result<LoadedPack, Mep1Error> {
    let file = File::open(zip_path).map_err(|source| Mep1Error::Io {
        path: zip_path.to_owned(),
        source,
    })?;
    let mut archive = ZipArchive::new(file).map_err(|source| Mep1Error::Zip {
        path: zip_path.to_owned(),
        source,
    })?;

    let manifest_bytes =
        read_zip_entry_bounded(&mut archive, zip_path, MANIFEST_FILE, MAX_MANIFEST_BYTES)?;
    let manifest: AssetPackManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|e| Mep1Error::Manifest(e.to_string()))?;
    manifest.validate()?;

    let mut total_bytes = manifest_bytes.len() as u64;
    let mut files = BTreeMap::new();
    for entry in &manifest.entries {
        let bytes = read_zip_entry_bounded(&mut archive, zip_path, &entry.file, MAX_ENTRY_BYTES)?;
        total_bytes = total_bytes
            .checked_add(bytes.len() as u64)
            .filter(|&n| n <= MAX_PACK_BYTES)
            .ok_or_else(|| Mep1Error::SizeLimit(entry.file.clone()))?;
        verify_optional_sha256(&entry.file, &bytes, entry.sha256.as_deref())?;
        files.insert(entry.file.clone(), bytes);
    }

    let mut previews = BTreeMap::new();
    for (role, rel) in &manifest.previews {
        let bytes = read_zip_entry_bounded(&mut archive, zip_path, rel, MAX_ENTRY_BYTES)?;
        total_bytes = total_bytes
            .checked_add(bytes.len() as u64)
            .filter(|&n| n <= MAX_PACK_BYTES)
            .ok_or_else(|| Mep1Error::SizeLimit(rel.clone()))?;
        previews.insert(role.clone(), bytes);
    }

    Ok(LoadedPack {
        manifest,
        files,
        previews,
    })
}

/// Writes a validated MEP-1 `.zip` asset pack with `pack.json`, populating
/// missing `sha256` hashes on entries before serialization.
pub fn write_pack_zip(
    manifest: &AssetPackManifest,
    files: &BTreeMap<String, Vec<u8>>,
    previews: &BTreeMap<String, Vec<u8>>,
    out_path: &Path,
) -> Result<AssetPackManifest, Mep1Error> {
    let mut normalized = manifest.clone();
    for entry in &mut normalized.entries {
        let bytes = files
            .get(&entry.file)
            .ok_or_else(|| Mep1Error::MissingFile(entry.file.clone()))?;
        let computed = crate::package::sha256_hex(bytes);
        if let Some(expected) = &entry.sha256
            && expected != &computed
        {
            return Err(Mep1Error::ChecksumMismatch {
                file: entry.file.clone(),
                expected: expected.clone(),
                actual: computed,
            });
        }
        entry.sha256 = Some(computed);
    }
    for rel in normalized.previews.values() {
        if !previews.contains_key(rel) {
            return Err(Mep1Error::MissingFile(rel.clone()));
        }
    }
    normalized.validate()?;

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| Mep1Error::Io {
            path: parent.to_owned(),
            source,
        })?;
    }

    let staging = out_path.with_extension("zip.new");
    let file = File::create(&staging).map_err(|source| Mep1Error::Io {
        path: staging.clone(),
        source,
    })?;
    let mut writer = ZipWriter::new(file);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let mut json = serde_json::to_string_pretty(&normalized)
        .map_err(|e| Mep1Error::Manifest(e.to_string()))?;
    json.push('\n');
    writer
        .start_file(MANIFEST_FILE, opts)
        .map_err(|source| Mep1Error::Zip {
            path: staging.clone(),
            source,
        })?;
    writer
        .write_all(json.as_bytes())
        .map_err(|source| Mep1Error::Io {
            path: staging.clone(),
            source,
        })?;

    for (rel, bytes) in files {
        writer
            .start_file(rel, opts)
            .map_err(|source| Mep1Error::Zip {
                path: staging.clone(),
                source,
            })?;
        writer.write_all(bytes).map_err(|source| Mep1Error::Io {
            path: staging.clone(),
            source,
        })?;
    }
    for (rel, bytes) in previews {
        writer
            .start_file(rel, opts)
            .map_err(|source| Mep1Error::Zip {
                path: staging.clone(),
                source,
            })?;
        writer.write_all(bytes).map_err(|source| Mep1Error::Io {
            path: staging.clone(),
            source,
        })?;
    }
    writer.finish().map_err(|source| Mep1Error::Zip {
        path: staging.clone(),
        source,
    })?;

    std::fs::rename(&staging, out_path).map_err(|source| Mep1Error::Io {
        path: out_path.to_owned(),
        source,
    })?;
    Ok(normalized)
}

/// Runs MEP-1 Tier A (costume) and falls back to Tier B (general archive)
/// against raw vanilla bytes.
#[must_use]
pub fn verify_dat_against_vanilla(vanilla: &[u8], modded: &[u8]) -> SafetyVerdict {
    match check_costume(vanilla, modded) {
        SafetyVerdict::NotApplicable => check_archive(vanilla, modded),
        verdict => verdict,
    }
}

/// Verifies a single `.dat`/`.usd` file against a clean NTSC 1.02 Melee ISO.
pub fn verify_dat_against_iso(
    iso_path: &Path,
    disc_path: &str,
    modded: &[u8],
) -> Result<SafetyVerdict, Mep1Error> {
    let mut disc = open_ntsc_102_disc(iso_path)?;
    let slot = disc_path.trim_start_matches('/');
    let vanilla = disc.read(slot)?;
    Ok(verify_dat_against_vanilla(&vanilla, modded))
}

/// Verifies a single `.dat`/`.usd` file against an offline `.mep1` bundle.
#[must_use]
pub fn verify_dat_against_bundle(
    bundle: &FingerprintBundle,
    disc_path: &str,
    modded: &[u8],
) -> SafetyVerdict {
    bundle.verify_file(disc_path, modded)
}

/// Verifies every entry in a [`LoadedPack`] against a clean NTSC 1.02 Melee ISO.
pub fn verify_pack_against_iso(
    iso_path: &Path,
    pack: &LoadedPack,
) -> Result<PackVerification, Mep1Error> {
    let mut disc = open_ntsc_102_disc(iso_path)?;
    let mut results = Vec::with_capacity(pack.manifest.entries.len());
    for entry in &pack.manifest.entries {
        let verdict = match entry.mode {
            EntryMode::Patch => SafetyVerdict::Gameplay {
                reason: "patch mode not yet supported".into(),
                path: Some(entry.disc_path.clone()),
            },
            EntryMode::Replace => {
                let bytes = &pack.files[&entry.file];
                match disc.read(entry.disc_slot()) {
                    Ok(vanilla) => verify_dat_against_vanilla(&vanilla, bytes),
                    Err(gc_iso::Error::FileNotFound(_)) => SafetyVerdict::Gameplay {
                        reason: "file not found on clean NTSC 1.02 disc".into(),
                        path: Some(entry.disc_path.clone()),
                    },
                    Err(e) => return Err(e.into()),
                }
            }
        };
        results.push(EntryVerification {
            disc_path: entry.disc_path.clone(),
            file: entry.file.clone(),
            mode: entry.mode,
            verdict,
        });
    }
    Ok(PackVerification {
        entries: results,
        needs_gameplay_override: pack.manifest.needs_gameplay_override(),
    })
}

/// Verifies every entry in a [`LoadedPack`] against an offline `.mep1` bundle.
#[must_use]
pub fn verify_pack_against_bundle(
    bundle: &FingerprintBundle,
    pack: &LoadedPack,
) -> PackVerification {
    let mut results = Vec::with_capacity(pack.manifest.entries.len());
    for entry in &pack.manifest.entries {
        let verdict = match entry.mode {
            EntryMode::Patch => SafetyVerdict::Gameplay {
                reason: "patch mode not yet supported".into(),
                path: Some(entry.disc_path.clone()),
            },
            EntryMode::Replace => {
                let bytes = &pack.files[&entry.file];
                bundle.verify_file(&entry.disc_path, bytes)
            }
        };
        results.push(EntryVerification {
            disc_path: entry.disc_path.clone(),
            file: entry.file.clone(),
            mode: entry.mode,
            verdict,
        });
    }
    PackVerification {
        entries: results,
        needs_gameplay_override: pack.manifest.needs_gameplay_override(),
    }
}

/// Loads a `.mep1` binary fingerprint bundle from disk.
pub fn load_bundle(path: &Path) -> Result<FingerprintBundle, Mep1Error> {
    let bytes = std::fs::read(path).map_err(|source| Mep1Error::Io {
        path: path.to_owned(),
        source,
    })?;
    FingerprintBundle::from_bytes(&bytes).map_err(|e| Mep1Error::Bundle(e.to_string()))
}

fn open_ntsc_102_disc(iso_path: &Path) -> Result<gc_iso::Disc, Mep1Error> {
    let disc = gc_iso::Disc::open(iso_path)?;
    let hdr = disc.header();
    if hdr.game_id != "GALE01" || hdr.revision != 2 {
        return Err(Mep1Error::WrongDisc {
            game_id: hdr.game_id.clone(),
            revision: hdr.revision,
        });
    }
    Ok(disc)
}

fn read_file_bounded(path: &Path, limit: u64, label: &str) -> Result<Vec<u8>, Mep1Error> {
    let file = File::open(path).map_err(|source| Mep1Error::Io {
        path: path.to_owned(),
        source,
    })?;
    let mut buf = Vec::new();
    let read = file
        .take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|source| Mep1Error::Io {
            path: path.to_owned(),
            source,
        })?;
    if read as u64 > limit {
        return Err(Mep1Error::SizeLimit(label.to_owned()));
    }
    Ok(buf)
}

fn read_zip_entry_bounded(
    archive: &mut ZipArchive<File>,
    zip_path: &Path,
    name: &str,
    limit: u64,
) -> Result<Vec<u8>, Mep1Error> {
    let entry = match archive.by_name(name) {
        Ok(e) => e,
        Err(zip::result::ZipError::FileNotFound) => {
            return Err(Mep1Error::MissingFile(name.to_owned()));
        }
        Err(source) => {
            return Err(Mep1Error::Zip {
                path: zip_path.to_owned(),
                source,
            });
        }
    };
    if entry.size() > limit {
        return Err(Mep1Error::SizeLimit(name.to_owned()));
    }
    let mut buf = Vec::new();
    let read = entry
        .take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|source| Mep1Error::Io {
            path: zip_path.to_owned(),
            source,
        })?;
    if read as u64 > limit {
        return Err(Mep1Error::SizeLimit(name.to_owned()));
    }
    Ok(buf)
}

fn verify_optional_sha256(
    file: &str,
    bytes: &[u8],
    expected: Option<&str>,
) -> Result<(), Mep1Error> {
    if let Some(expected) = expected {
        let actual = crate::package::sha256_hex(bytes);
        if actual != expected {
            return Err(Mep1Error::ChecksumMismatch {
                file: file.to_owned(),
                expected: expected.to_owned(),
                actual,
            });
        }
    }
    Ok(())
}

fn is_valid_pack_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0]
            .is_ascii_lowercase()
            .then_some(())
            .or_else(|| bytes[0].is_ascii_digit().then_some(()))
            .is_some()
        && !id.contains("..")
        && bytes.iter().all(|&b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

fn validate_disc_path(path: &str) -> Result<(), Mep1Error> {
    let Some(rest) = path.strip_prefix('/') else {
        return Err(Mep1Error::Manifest(format!(
            "disc_path `{path}` must start with `/`"
        )));
    };
    validate_rel_path(rest)
}

fn validate_rel_path(path: &str) -> Result<(), Mep1Error> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
        || path.contains(':')
    {
        return Err(Mep1Error::UnsafePath(path.to_owned()));
    }
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(Mep1Error::UnsafePath(path.to_owned()));
        }
    }
    Ok(())
}

fn validate_sha256_hex(hex: &str, field: &str) -> Result<(), Mep1Error> {
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(Mep1Error::Manifest(format!(
            "`{field}` must be 64 lowercase hex characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tgg_hsd::safety::{GameplayFingerprint, fingerprint_costume};
    use tgg_hsd::{BlockGraph, Reloc, RootEntry};

    fn make_synthetic_costume(mesh_byte: u8, child_y: f32) -> Vec<u8> {
        let mut g = BlockGraph::new();
        let mut root_j = vec![0u8; 0x40];
        let one_scale = [0x3F, 0x80, 0, 0, 0x3F, 0x80, 0, 0, 0x3F, 0x80, 0, 0];
        root_j[0x20..0x2C].copy_from_slice(&one_scale);
        let mut child_j = vec![0u8; 0x40];
        child_j[0x20..0x2C].copy_from_slice(&one_scale);
        child_j[0x30..0x34].copy_from_slice(&child_y.to_be_bytes());
        let b_root = g.add_block(root_j);
        let b_child = g.add_block(child_j);
        let b_dobj = g.add_block(vec![mesh_byte; 0x10]);
        g.block_mut(b_root).unwrap().relocs.push(Reloc {
            offset: 0x08,
            target: b_child,
            target_offset: 0,
        });
        g.block_mut(b_child).unwrap().relocs.push(Reloc {
            offset: 0x10,
            target: b_dobj,
            target_offset: 0,
        });
        g.roots.push(RootEntry {
            name: "Test_joint".into(),
            block: b_root,
            offset: 0,
        });
        g.to_bytes().unwrap()
    }

    #[test]
    fn pack_zip_roundtrip_and_offline_bundle_verification() {
        let vanilla = make_synthetic_costume(0x11, 2.0);
        let cosmetic = make_synthetic_costume(0x99, 2.0);
        let gameplay = make_synthetic_costume(0x11, 2.5);

        let mut bundle = FingerprintBundle::new();
        bundle.insert(
            "PlFxNr.dat",
            GameplayFingerprint::Costume(fingerprint_costume(&vanilla).unwrap()),
        );

        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("crimson-fox.zip");
        let manifest = AssetPackManifest {
            schema: SCHEMA.into(),
            id: "author.crimson-fox".into(),
            version: semver::Version::new(1, 0, 0),
            name: "Crimson Fox".into(),
            authors: vec!["ExampleAuthor".into()],
            need: Vec::new(),
            entries: vec![PackEntry {
                disc_path: "/PlFxNr.dat".into(),
                mode: EntryMode::Replace,
                file: "files/PlFxNr.dat".into(),
                sha256: None,
                base_sha256: None,
            }],
            previews: BTreeMap::from([("csp".into(), "previews/csp.webp".into())]),
        };

        let files = BTreeMap::from([("files/PlFxNr.dat".into(), cosmetic)]);
        let previews = BTreeMap::from([("previews/csp.webp".into(), b"RIFFdemo".to_vec())]);
        let written = write_pack_zip(&manifest, &files, &previews, &zip_path).unwrap();
        assert!(written.entries[0].sha256.is_some());

        let loaded = load_pack(&zip_path).unwrap();
        let report = verify_pack_against_bundle(&bundle, &loaded);
        assert!(report.is_cosmetic());
        assert_eq!(report.entries[0].verdict, SafetyVerdict::Cosmetic);

        // Tampered transform must fail closed as Gameplay.
        let bad_zip = dir.path().join("bad-fox.zip");
        let bad_files = BTreeMap::from([("files/PlFxNr.dat".into(), gameplay)]);
        write_pack_zip(&manifest, &bad_files, &previews, &bad_zip).unwrap();
        let bad_loaded = load_pack(&bad_zip).unwrap();
        let bad_report = verify_pack_against_bundle(&bundle, &bad_loaded);
        assert!(!bad_report.is_cosmetic());
        assert!(matches!(
            &bad_report.entries[0].verdict,
            SafetyVerdict::Gameplay { reason, .. } if reason == "joint transforms"
        ));
    }

    #[test]
    fn manifest_rejects_unknown_need_path_traversal_and_duplicates() {
        let base = AssetPackManifest {
            schema: SCHEMA.into(),
            id: "author.test".into(),
            version: semver::Version::new(1, 0, 0),
            name: "Test".into(),
            authors: vec!["Alice".into()],
            need: Vec::new(),
            entries: vec![PackEntry {
                disc_path: "/PlFxNr.dat".into(),
                mode: EntryMode::Replace,
                file: "files/PlFxNr.dat".into(),
                sha256: None,
                base_sha256: None,
            }],
            previews: BTreeMap::new(),
        };
        assert!(base.validate().is_ok());

        let mut bad_need = base.clone();
        bad_need.need.push("future-capability".into());
        assert!(matches!(
            bad_need.validate(),
            Err(Mep1Error::UnknownNeed(_))
        ));

        let mut bad_path = base.clone();
        bad_path.entries[0].file = "../escape.dat".into();
        assert!(matches!(bad_path.validate(), Err(Mep1Error::UnsafePath(_))));

        let mut dup = base.clone();
        dup.entries.push(PackEntry {
            disc_path: "/plfxnr.dat".into(),
            mode: EntryMode::Replace,
            file: "files/other.dat".into(),
            sha256: None,
            base_sha256: None,
        });
        assert!(matches!(dup.validate(), Err(Mep1Error::Manifest(_))));

        let mut patch_no_base = base;
        patch_no_base.entries[0].mode = EntryMode::Patch;
        assert!(matches!(
            patch_no_base.validate(),
            Err(Mep1Error::Manifest(_))
        ));
    }
}
