//! `tgg update`: download the newest `tgg` CLI release from textures.gg,
//! verify it against `SHA256SUMS`, and replace the running binary in place.

use crate::ui;
use anyhow::{Context, Result, anyhow, bail, ensure};
use flate2::read::GzDecoder;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_BASE: &str = "https://assets.textures.gg/cli";
const USER_AGENT: &str = concat!("tgg/", env!("CARGO_PKG_VERSION"));
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const JSON_LIMIT: u64 = 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Deserialize)]
struct Latest {
    version: String,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(USER_AGENT)
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into()
}

fn release_base() -> String {
    std::env::var("TGG_CLI_RELEASES")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_BASE.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

/// The CLI release platform archive name for this host.
fn platform() -> Result<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Ok("x86_64-unknown-linux-musl")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Ok("aarch64-unknown-linux-musl")
    } else if cfg!(target_os = "macos") {
        Ok("universal-apple-darwin")
    } else if cfg!(all(windows, target_arch = "x86_64")) {
        Ok("x86_64-pc-windows-msvc")
    } else {
        bail!(
            "there's no prebuilt tgg binary for {}",
            crate::releases::system()
        )
    }
}

fn archive_name(version: &str, platform: &str) -> String {
    let ext = if platform.contains("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("tgg-{version}-{platform}.{ext}")
}

fn binary_member(version: &str, platform: &str) -> String {
    let exe = if platform.contains("windows") {
        "tgg.exe"
    } else {
        "tgg"
    };
    format!("tgg-{version}-{platform}/{exe}")
}

fn get_bytes(agent: &ureq::Agent, url: &str, limit: u64) -> Result<Vec<u8>> {
    let mut response = agent
        .get(url)
        .call()
        .with_context(|| format!("downloading {url}"))?;
    response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .with_context(|| format!("reading {url}"))
}

fn fetch_latest(agent: &ureq::Agent, base: &str) -> Result<String> {
    let url = format!("{base}/latest.json");
    let bytes = get_bytes(agent, &url, JSON_LIMIT)?;
    let latest: Latest = serde_json::from_slice(&bytes).context("parsing latest.json")?;
    ensure!(
        !latest.version.trim().is_empty(),
        "latest.json didn't include a version"
    );
    Ok(latest.version)
}

fn parse_sha256sums(sums: &str, file: &str) -> Result<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if name == file {
            return Ok(hash.to_ascii_lowercase());
        }
    }
    bail!("SHA256SUMS doesn't list {file}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn extract_tar_gz(archive: &[u8], member: &str) -> Result<Vec<u8>> {
    let mut tar = tar::Archive::new(GzDecoder::new(Cursor::new(archive)));
    for entry in tar.entries().context("reading tar archive")? {
        let mut entry = entry.context("reading tar entry")?;
        let path = entry.path().context("reading tar entry path")?;
        let normalized = path
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_owned();
        if normalized == member {
            let mut bytes = Vec::new();
            entry
                .read_to_end(&mut bytes)
                .with_context(|| format!("extracting {member}"))?;
            return Ok(bytes);
        }
    }
    bail!("archive doesn't contain {member}")
}

fn extract_zip(archive: &[u8], member: &str) -> Result<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(Cursor::new(archive)).context("reading zip archive")?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).context("reading zip entry")?;
        let normalized = entry.name().replace('\\', "/");
        if normalized == member {
            let mut bytes = Vec::new();
            entry
                .read_to_end(&mut bytes)
                .with_context(|| format!("extracting {member}"))?;
            return Ok(bytes);
        }
    }
    bail!("archive doesn't contain {member}")
}

fn extract_binary(archive: &[u8], archive_file: &str, member: &str) -> Result<Vec<u8>> {
    if archive_file.ends_with(".zip") {
        extract_zip(archive, member)
    } else {
        extract_tar_gz(archive, member)
    }
}

fn sibling_path(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Remove a leftover `<exe>.old` left behind by a Windows self-update.
pub fn cleanup_old_binary() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old = sibling_path(&exe, ".old");
    let _ = std::fs::remove_file(old);
}

fn replace_binary(exe: &Path, bytes: &[u8]) -> Result<()> {
    let staged = sibling_path(exe, ".new");
    std::fs::write(&staged, bytes).with_context(|| {
        format!(
            "writing {} (if this folder isn't writable, update with textures.gg/install.sh)",
            staged.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) =
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
        {
            let _ = std::fs::remove_file(&staged);
            return Err(error)
                .with_context(|| format!("setting permissions on {}", staged.display()));
        }
        if let Err(error) = std::fs::rename(&staged, exe) {
            let _ = std::fs::remove_file(&staged);
            return Err(error).with_context(|| format!("replacing {}", exe.display()));
        }
    }

    #[cfg(windows)]
    {
        // Windows cannot overwrite a running executable directly, but it can
        // rename it out of the way and move the new binary into its place.
        let backup = sibling_path(exe, ".old");
        let _ = std::fs::remove_file(&backup);
        if let Err(error) = std::fs::rename(exe, &backup) {
            let _ = std::fs::remove_file(&staged);
            return Err(error).with_context(|| format!("moving {} aside", exe.display()));
        }
        if let Err(error) = std::fs::rename(&staged, exe) {
            let _ = std::fs::rename(&backup, exe);
            let _ = std::fs::remove_file(&staged);
            return Err(error).with_context(|| format!("replacing {}", exe.display()));
        }
    }

    Ok(())
}

fn is_newer(current: &str, candidate: &str) -> bool {
    match (Version::parse(current), Version::parse(candidate)) {
        (Ok(cur), Ok(next)) => next > cur,
        _ => candidate != current,
    }
}

/// Check for and install a newer `tgg` release.
pub fn run(check_only: bool, version: Option<&str>) -> Result<()> {
    let base = release_base();
    let platform = platform()?;
    let agent = agent();

    let target = match version {
        Some(v) => v.trim().trim_start_matches('v').to_owned(),
        None => fetch_latest(&agent, &base)?,
    };
    ensure!(!target.is_empty(), "version cannot be empty");

    if version.is_none() && !is_newer(CURRENT_VERSION, &target) {
        println!("tgg {} is already up to date.", ui::ver(CURRENT_VERSION));
        return Ok(());
    }

    if check_only {
        if is_newer(CURRENT_VERSION, &target) {
            println!(
                "tgg {} is available (you have {}). Run {} to update.",
                ui::ver(&target),
                ui::ver(CURRENT_VERSION),
                ui::cmd("tgg update")
            );
        } else {
            println!("tgg {} is already up to date.", ui::ver(CURRENT_VERSION));
        }
        return Ok(());
    }

    let archive_file = archive_name(&target, platform);
    let sums_url = format!("{base}/{target}/SHA256SUMS");
    let sums_bytes = get_bytes(&agent, &sums_url, JSON_LIMIT)?;
    let sums_text = String::from_utf8(sums_bytes).context("SHA256SUMS wasn't valid UTF-8")?;
    let expected_hash = parse_sha256sums(&sums_text, &archive_file)?;

    eprintln!("Downloading tgg {} for {platform}...", ui::ver(&target));
    let archive_url = format!("{base}/{target}/{archive_file}");
    let archive_bytes = get_bytes(&agent, &archive_url, MAX_ARCHIVE_BYTES)?;
    let actual_hash = sha256_hex(&archive_bytes);
    if actual_hash != expected_hash {
        return Err(anyhow!(
            "{archive_file} doesn't match its checksum (expected {expected_hash}, got {actual_hash}); nothing was updated"
        ));
    }

    let member = binary_member(&target, platform);
    let binary = extract_binary(&archive_bytes, &archive_file, &member)?;

    let current_exe = std::env::current_exe().context("finding the current tgg executable")?;
    let target_exe = std::fs::canonicalize(&current_exe).unwrap_or(current_exe);
    replace_binary(&target_exe, &binary)?;

    println!(
        "Updated tgg {} -> {} ({})",
        ui::ver(CURRENT_VERSION),
        ui::ver(&target),
        ui::path(target_exe.display())
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[test]
    fn parses_sha256sums_for_matching_file() {
        let sums = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  tgg-1.0.2-x86_64-unknown-linux-musl.tar.gz
BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB  tgg-1.0.2-x86_64-pc-windows-msvc.zip
";
        assert_eq!(
            parse_sha256sums(sums, "tgg-1.0.2-x86_64-unknown-linux-musl.tar.gz").unwrap(),
            "a".repeat(64)
        );
        assert_eq!(
            parse_sha256sums(sums, "tgg-1.0.2-x86_64-pc-windows-msvc.zip").unwrap(),
            "b".repeat(64)
        );
        assert!(parse_sha256sums(sums, "tgg-1.0.2-missing.tar.gz").is_err());
    }

    #[test]
    fn compares_versions_with_semver() {
        assert!(is_newer("1.0.1", "1.0.2"));
        assert!(is_newer("1.0.1", "1.1.0"));
        assert!(!is_newer("1.0.2", "1.0.2"));
        assert!(!is_newer("1.0.2", "1.0.1"));
    }

    #[test]
    fn extracts_binary_from_tar_gz() {
        let mut tar_bytes = Vec::new();
        {
            let gz = GzEncoder::new(&mut tar_bytes, Compression::default());
            let mut builder = tar::Builder::new(gz);
            let payload = b"new-tgg-binary";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    "tgg-1.0.2-x86_64-unknown-linux-musl/tgg",
                    &payload[..],
                )
                .unwrap();
            builder.finish().unwrap();
        }
        let extracted = extract_binary(
            &tar_bytes,
            "tgg-1.0.2-x86_64-unknown-linux-musl.tar.gz",
            "tgg-1.0.2-x86_64-unknown-linux-musl/tgg",
        )
        .unwrap();
        assert_eq!(extracted, b"new-tgg-binary");
    }

    #[test]
    fn extracts_binary_from_zip() {
        let mut zip_bytes = Vec::new();
        {
            let mut writer = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            let options = zip::write::SimpleFileOptions::default();
            writer
                .start_file("tgg-1.0.2-x86_64-pc-windows-msvc/tgg.exe", options)
                .unwrap();
            writer.write_all(b"new-win-binary").unwrap();
            writer.finish().unwrap();
        }
        let extracted = extract_binary(
            &zip_bytes,
            "tgg-1.0.2-x86_64-pc-windows-msvc.zip",
            "tgg-1.0.2-x86_64-pc-windows-msvc/tgg.exe",
        )
        .unwrap();
        assert_eq!(extracted, b"new-win-binary");
    }

    #[test]
    fn replaces_binary_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("tgg");
        std::fs::write(&exe, b"old").unwrap();
        replace_binary(&exe, b"new-binary").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary");
        assert!(!sibling_path(&exe, ".new").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111);
        }
    }
}
