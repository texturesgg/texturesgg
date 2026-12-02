//! Thin `gc-iso` adapter over the standalone MIT [`melee_pack`] crate
//! (MEP-1 asset packs, RFC 8878 Zstd patches, and cosmetic-safety verification).

use std::path::Path;

pub use melee_pack::{
    AssetPackManifest, EntryMode, EntryVerification, FingerprintBundle, KNOWN_NEEDS, LoadedPack,
    MANIFEST_FILE, MAX_PATCH_WINDOW_BYTES, MAX_PATCH_WINDOW_LOG, PackEntry, PackVerification,
    SCHEMA, SafetyVerdict, apply_zstd_patch, create_zstd_patch, is_pack_path, load_bundle,
    load_pack, load_pack_dir, load_pack_zip, materialize_pack_with, sha256_hex,
    validate_zstd_patch_header, verify_dat_against_bundle, verify_dat_against_vanilla,
    verify_pack_against_bundle, verify_pack_with, write_pack_zip,
};

/// Error verifying or materializing a MEP-1 asset pack against a GameCube ISO.
#[derive(Debug, thiserror::Error)]
pub enum Mep1Error {
    #[error(transparent)]
    Pack(#[from] melee_pack::Error),
    #[error("ISO error: {0}")]
    Iso(#[from] gc_iso::Error),
    #[error("ISO is {game_id} rev {revision}, but MEP-1 requires NTSC 1.02 Melee (GALE01 rev 2)")]
    WrongDisc { game_id: String, revision: u8 },
}

/// Verifies a single `.dat`/`.usd` file against a clean NTSC 1.02 Melee ISO.
pub fn verify_dat_against_iso(
    iso_path: &Path,
    disc_path: &str,
    modded: &[u8],
) -> Result<SafetyVerdict, Mep1Error> {
    let vanilla = read_vanilla_from_iso(iso_path, disc_path)?;
    Ok(verify_dat_against_vanilla(&vanilla, modded))
}

/// Verifies every entry in a [`LoadedPack`] (both `replace` and `patch` modes)
/// against a clean NTSC 1.02 Melee ISO.
pub fn verify_pack_against_iso(
    iso_path: &Path,
    pack: &LoadedPack,
) -> Result<PackVerification, Mep1Error> {
    let mut disc = open_ntsc_102_disc(iso_path)?;
    Ok(verify_pack_with(pack, |slot| {
        read_disc_slot(&mut disc, slot)
    })?)
}

/// Reconstructs candidate file bytes for every entry in a [`LoadedPack`],
/// applying RFC 8878 Zstd patches against a clean NTSC 1.02 Melee ISO when
/// `mode == EntryMode::Patch`.
pub fn materialize_pack_against_iso(
    iso_path: &Path,
    pack: &LoadedPack,
) -> Result<Vec<(String, Vec<u8>)>, Mep1Error> {
    let mut disc = open_ntsc_102_disc(iso_path)?;
    Ok(materialize_pack_with(pack, |slot| {
        read_disc_slot(&mut disc, slot)
    })?)
}

/// Opens a clean NTSC 1.02 Melee ISO (`GALE01` rev 2) and reads one disc file.
pub fn read_vanilla_from_iso(iso_path: &Path, disc_path: &str) -> Result<Vec<u8>, Mep1Error> {
    let mut disc = open_ntsc_102_disc(iso_path)?;
    let slot = disc_path.trim_start_matches('/');
    Ok(disc.read(slot)?)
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

fn read_disc_slot(disc: &mut gc_iso::Disc, slot: &str) -> Result<Option<Vec<u8>>, gc_iso::Error> {
    match disc.read(slot) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(gc_iso::Error::FileNotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}
