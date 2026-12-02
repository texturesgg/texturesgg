//! `tgg skin`: manage skins in `skins.json`, package MEP-1 asset packs
//! (`pack.json`), and run clean-room MEP-1 cosmetic-safety verification.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use tgg_mod::mep1::{
    self, AssetPackManifest, EntryMode, PackEntry, PackVerification, SafetyVerdict,
};

#[derive(Subcommand)]
pub enum SkinCommand {
    /// Install a skin (.dat/.usd) or a MEP-1 asset pack (directory or .zip with
    /// pack.json) into skins.json. tgg keeps a copy.
    Install {
        file: PathBuf,
        /// The game file it replaces [default: from its name, so PlMrNr.dat for
        /// PlMrNr-red.dat]. Ignored for MEP-1 packs.
        #[arg(long = "for", value_name = "GAME_FILE")]
        game_file: Option<String>,
        /// The name it shows [default: its file name or pack name]
        #[arg(long)]
        name: Option<String>,
        /// Clean NTSC 1.02 Melee ISO for applying `patch`-mode MEP-1 packs
        /// [default: configured `tgg config iso`]
        #[arg(long, value_name = "ISO")]
        iso: Option<PathBuf>,
    },
    /// List the skins tgg-melee loads.
    List,
    /// Put the game's own file back.
    Remove {
        /// The game file, like PlMrNr.dat
        game_file: String,
    },
    /// Check whether a .dat/.usd file or MEP-1 asset pack is cosmetic-safe
    /// (Tier A costumes + Tier B stages/effects/HUD).
    Check {
        /// A .dat/.usd file, or a MEP-1 pack directory / .zip containing pack.json
        file: PathBuf,
        /// The game file a single .dat replaces [default: from its name]
        #[arg(long = "for", value_name = "GAME_FILE")]
        game_file: Option<String>,
        /// Clean-room .mep1 fingerprint bundle (verifies without a Melee ISO)
        #[arg(long, value_name = "BUNDLE")]
        bundle: Option<PathBuf>,
        /// Clean NTSC 1.02 Melee ISO [default: configured `tgg config iso`]
        #[arg(long, value_name = "ISO")]
        iso: Option<PathBuf>,
    },
    /// Build a MEP-1 asset pack (.zip with pack.json) from .dat/.usd files.
    Pack {
        /// Input files (`PlFxNr.dat` or `PlFxNr.dat=path/to/custom.dat`)
        #[arg(required = true)]
        files: Vec<String>,
        /// Pack identifier, e.g. `author.crimson-fox`
        #[arg(long)]
        id: String,
        /// Display name, e.g. `Crimson Fox`
        #[arg(long)]
        name: String,
        /// Author name (may be repeated)
        #[arg(long = "author", required = true)]
        authors: Vec<String>,
        /// SemVer version
        #[arg(long, default_value = "1.0.0")]
        version: semver::Version,
        /// Optional capability keys (`gameplay-override`, `extended-slots`, `hd-textures`)
        #[arg(long = "need")]
        need: Vec<String>,
        /// Optional preview image (`role=path`, e.g. `csp=csp.webp`)
        #[arg(long = "preview")]
        previews: Vec<String>,
        /// Package entries as clean-room RFC 8878 Zstd patches (`mode: "patch"`)
        /// against the clean NTSC 1.02 Melee ISO instead of full replacement files
        #[arg(long)]
        patch: bool,
        /// Clean NTSC 1.02 Melee ISO (required when `--patch` is set unless
        /// configured via `tgg config iso`)
        #[arg(long, value_name = "ISO")]
        iso: Option<PathBuf>,
        /// Output .zip path
        #[arg(short, long, value_name = "OUT_ZIP")]
        out: PathBuf,
    },
}

pub fn run(command: SkinCommand) -> Result<()> {
    let skins_file = tgg_mod::skins_file();
    match command {
        SkinCommand::Install {
            file,
            game_file,
            name,
            iso,
        } => {
            if mep1::is_pack_path(&file) {
                install_pack(&skins_file, &file, name.as_deref(), iso.as_deref())
            } else {
                install_single(&skins_file, &file, game_file, name)
            }
        }
        SkinCommand::List => {
            let skins = tgg_mod::skins(&skins_file)?;
            if skins.slots.is_empty() {
                println!("No skins (tgg skin install FILE)");
            }
            for (game_file, slot) in &skins.slots {
                println!("{game_file}  {}", slot.name);
            }
            Ok(())
        }
        SkinCommand::Remove { game_file } => {
            if tgg_mod::clear_skin(&skins_file, &game_file)? {
                println!("{game_file} is the game's own again from the next start");
            } else {
                println!("{game_file} has no skin");
            }
            Ok(())
        }
        SkinCommand::Check {
            file,
            game_file,
            bundle,
            iso,
        } => run_check(&file, game_file, bundle.as_deref(), iso.as_deref()),
        SkinCommand::Pack {
            files,
            id,
            name,
            authors,
            version,
            need,
            previews,
            patch,
            iso,
            out,
        } => run_pack(
            files,
            id,
            name,
            authors,
            version,
            need,
            previews,
            patch,
            iso.as_deref(),
            &out,
        ),
    }
}

fn install_single(
    skins_file: &Path,
    file: &Path,
    game_file: Option<String>,
    name: Option<String>,
) -> Result<()> {
    let game_file = game_file_or_guess(game_file, file)?;
    let bytes = std::fs::read(file).with_context(|| file.display().to_string())?;
    let copy = store_skin_copy(&bytes)?;
    let name = name.unwrap_or_else(|| stem(file));
    tgg_mod::set_skin(skins_file, &game_file, &copy, &name)?;
    println!("{name} replaces {game_file} from the next start");
    remind_loader();
    Ok(())
}

fn install_pack(
    skins_file: &Path,
    path: &Path,
    override_name: Option<&str>,
    iso_path: Option<&Path>,
) -> Result<()> {
    let pack = mep1::load_pack(path)?;
    let display_name = override_name.unwrap_or(&pack.manifest.name);
    for entry in &pack.manifest.entries {
        let slot = entry.disc_slot();
        if !tgg_mod::skins::is_slot(slot) {
            bail!(
                "pack entry `{}` is not a root disc file slot",
                entry.disc_path
            );
        }
    }

    let has_patch = pack
        .manifest
        .entries
        .iter()
        .any(|e| e.mode == EntryMode::Patch);
    let materialized: Vec<(String, Vec<u8>)> = if has_patch {
        let iso = resolve_iso(iso_path)?;
        mep1::materialize_pack_against_iso(&iso, &pack)?
    } else {
        pack.manifest
            .entries
            .iter()
            .map(|e| (e.disc_path.clone(), pack.files[&e.file].clone()))
            .collect()
    };

    for (disc_path, bytes) in materialized {
        let slot = disc_path.trim_start_matches('/');
        let copy = store_skin_copy(&bytes)?;
        tgg_mod::set_skin(skins_file, slot, &copy, display_name)?;
        println!("{display_name} replaces {slot} from the next start");
    }
    remind_loader();
    Ok(())
}

fn store_skin_copy(bytes: &[u8]) -> Result<PathBuf> {
    let library = tgg_mod::default_data_dir().join("tgg").join("skins");
    let copy = library.join(format!("{}.dat", tgg_mod::package::sha256_hex(bytes)));
    std::fs::create_dir_all(&library)
        .and_then(|()| std::fs::write(&copy, bytes))
        .with_context(|| copy.display().to_string())?;
    Ok(copy)
}

fn remind_loader() {
    if !loader_installed() {
        println!(
            "tgg.skins loads them. Install it with tgg mod install {}",
            tgg_mod::skins::LOADER
        );
    }
}

fn run_check(
    path: &Path,
    game_file: Option<String>,
    bundle_path: Option<&Path>,
    iso_path: Option<&Path>,
) -> Result<()> {
    if mep1::is_pack_path(path) {
        let pack = mep1::load_pack(path)?;
        let report = if let Some(bp) = bundle_path {
            let bundle = mep1::load_bundle(bp)?;
            mep1::verify_pack_against_bundle(&bundle, &pack)
        } else {
            let iso = resolve_iso(iso_path)?;
            mep1::verify_pack_against_iso(&iso, &pack)?
        };
        print_pack_report(&pack.manifest, &report);
        return Ok(());
    }

    let bytes = std::fs::read(path).with_context(|| path.display().to_string())?;
    let (label, verdict) = if let Some(bp) = bundle_path {
        let bundle = mep1::load_bundle(bp)?;
        if let Some(slot) = game_file {
            (
                slot.clone(),
                mep1::verify_dat_against_bundle(&bundle, &slot, &bytes),
            )
        } else if let Ok(slot) = game_file_of(path)
            && bundle.get(&slot).is_some()
        {
            (
                slot.clone(),
                mep1::verify_dat_against_bundle(&bundle, &slot, &bytes),
            )
        } else {
            match bundle.verify_by_roots(&bytes) {
                Some((matched_stem, v)) => (format!("{matched_stem} (auto-matched)"), v),
                None => (path.display().to_string(), SafetyVerdict::NotApplicable),
            }
        }
    } else {
        let slot = game_file_or_guess(game_file, path)?;
        let iso = resolve_iso(iso_path)?;
        (
            slot.clone(),
            mep1::verify_dat_against_iso(&iso, &slot, &bytes)?,
        )
    };
    print_single_verdict(&label, &verdict);
    Ok(())
}

fn print_single_verdict(label: &str, verdict: &SafetyVerdict) {
    match verdict {
        SafetyVerdict::Cosmetic => {
            println!("{label}: Cosmetic-safe (MEP-1) — safe for online play");
        }
        SafetyVerdict::Gameplay { reason, path } => match path {
            Some(node) => {
                println!("{label}: Gameplay-affecting (MEP-1: {reason} at {node}) — offline only")
            }
            None => println!("{label}: Gameplay-affecting (MEP-1: {reason}) — offline only"),
        },
        SafetyVerdict::NotApplicable => {
            println!("{label}: Not applicable to MEP-1 verification");
        }
    }
}

fn print_pack_report(manifest: &AssetPackManifest, report: &PackVerification) {
    println!(
        "Pack {} v{} ({})",
        manifest.name, manifest.version, manifest.id
    );
    for entry in &report.entries {
        print!("  ");
        print_single_verdict(&entry.disc_path, &entry.verdict);
    }
    if report.is_cosmetic() {
        println!("Overall: Cosmetic-safe (MEP-1)");
    } else if report.needs_gameplay_override {
        println!("Overall: Gameplay-affecting (declares `gameplay-override` in `need`)");
    } else {
        println!("Overall: Gameplay-affecting (one or more entries failed MEP-1)");
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pack(
    files: Vec<String>,
    id: String,
    name: String,
    authors: Vec<String>,
    version: semver::Version,
    need: Vec<String>,
    previews_raw: Vec<String>,
    patch_mode: bool,
    iso_path: Option<&Path>,
    out: &Path,
) -> Result<()> {
    let resolved_iso = if patch_mode {
        Some(resolve_iso(iso_path)?)
    } else {
        None
    };

    let mut entries = Vec::with_capacity(files.len());
    let mut file_map = BTreeMap::new();
    for spec in files {
        let (slot, src_path) = match spec.split_once('=') {
            Some((slot, p)) => (slot.trim_start_matches('/').to_owned(), PathBuf::from(p)),
            None => {
                let p = PathBuf::from(&spec);
                let slot = game_file_of(&p)?;
                (slot, p)
            }
        };
        let bytes = std::fs::read(&src_path).with_context(|| src_path.display().to_string())?;
        let disc_path = format!("/{slot}");
        if let Some(iso) = &resolved_iso {
            let vanilla = mep1::read_vanilla_from_iso(iso, &disc_path)?;
            let base_sha256 = tgg_mod::package::sha256_hex(&vanilla);
            let patch_bytes = mep1::create_zstd_patch(&vanilla, &bytes)?;
            let rel = format!("files/{slot}.zst");
            entries.push(PackEntry {
                disc_path,
                mode: EntryMode::Patch,
                file: rel.clone(),
                sha256: None,
                base_sha256: Some(base_sha256),
            });
            file_map.insert(rel, patch_bytes);
        } else {
            let rel = format!("files/{slot}");
            entries.push(PackEntry {
                disc_path,
                mode: EntryMode::Replace,
                file: rel.clone(),
                sha256: None,
                base_sha256: None,
            });
            file_map.insert(rel, bytes);
        }
    }

    let mut preview_manifest = BTreeMap::new();
    let mut preview_bytes = BTreeMap::new();
    for spec in previews_raw {
        let Some((role, p)) = spec.split_once('=') else {
            bail!("preview must be `role=path` (got `{spec}`)");
        };
        let src = PathBuf::from(p);
        let fname = src
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid preview filename")?;
        let rel = format!("previews/{fname}");
        let bytes = std::fs::read(&src).with_context(|| src.display().to_string())?;
        preview_manifest.insert(role.to_owned(), rel.clone());
        preview_bytes.insert(rel, bytes);
    }

    let manifest = AssetPackManifest {
        schema: mep1::SCHEMA.into(),
        id,
        version,
        name,
        authors,
        need,
        entries,
        previews: preview_manifest,
    };
    let written = mep1::write_pack_zip(&manifest, &file_map, &preview_bytes, out)?;
    println!(
        "Wrote MEP-1 pack {} ({} entries) to {}",
        written.id,
        written.entries.len(),
        out.display()
    );
    Ok(())
}

fn resolve_iso(override_iso: Option<&Path>) -> Result<PathBuf> {
    match override_iso {
        Some(p) => Ok(p.to_owned()),
        None => crate::config::iso(),
    }
}

fn loader_installed() -> bool {
    tgg_mod::local(&tgg_mod::default_mods_dir(), None)
        .is_ok_and(|local| local.mods.iter().any(|m| m.id() == tgg_mod::skins::LOADER))
}

fn stem(file: &Path) -> String {
    file.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn game_file_or_guess(game_file: Option<String>, file: &Path) -> Result<String> {
    match game_file {
        Some(game_file) => Ok(game_file),
        None => game_file_of(file),
    }
}

/// The game file a skin file is for, from its name: `PlMrNr.dat` for
/// `PlMrNr-red.dat` or `PlMrNr_red.dat`.
fn game_file_of(file: &Path) -> Result<String> {
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, extension) = name.rsplit_once('.').unwrap_or((&name, "dat"));
    let stem = stem.split(['-', '_', ' ']).next().unwrap_or(stem);
    let game_file = format!("{stem}.{extension}");
    anyhow::ensure!(
        tgg_mod::skins::is_slot(&game_file),
        "say which game file {name} replaces with --for"
    );
    Ok(game_file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skins_game_file_comes_from_its_name() {
        assert_eq!(
            game_file_of(Path::new("a/PlMrNr-red.dat")).unwrap(),
            "PlMrNr.dat"
        );
        assert_eq!(game_file_of(Path::new("GrNBa.dat")).unwrap(), "GrNBa.dat");
    }
}
