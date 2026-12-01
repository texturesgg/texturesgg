//! Publishing a mod on textures.gg: registering it, then pushing tagged
//! versions to its repository there, which the registry builds.

use crate::account::Site;
use crate::build::{self, Options, mod_source, read_manifest};
use crate::ui;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::json;
use std::path::Path;
use tgg_mod::Manifest;

/// Run git in `dir`, returning its trimmed output, or failing with its error.
pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .context("running git")?;
    ensure!(
        output.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Create the mod on textures.gg from its manifest, under the signed-in
/// user's account.
fn create(site: &Site, manifest: &Manifest) -> Result<()> {
    #[derive(Deserialize)]
    struct Created {
        slug: String,
    }
    let mut body = json!({ "slug": manifest.id, "name": manifest.name });
    if let Some(description) = &manifest.description {
        body["description"] = json!(description);
    }
    let created: Created = site.post("/api/code-mods", &body)?;
    println!("Created {} on textures.gg", created.slug);
    Ok(())
}

/// Check `dir` has source to publish: `scripts/` for a script mod, or
/// C sources / `files/` / `assets/` otherwise.
fn check_source(manifest: &Manifest, dir: &Path) -> Result<()> {
    if manifest.script {
        ensure!(
            !tgg_mod::files::read_dir(dir, "scripts")?.is_empty(),
            "{} is a script mod with no files under scripts/",
            dir.display()
        );
        Ok(())
    } else {
        mod_source(dir)?;
        Ok(())
    }
}

/// `tgg mod register`: create the mod on textures.gg without publishing a
/// version.
pub fn register(site: &Site, dir: &Path) -> Result<()> {
    let manifest = read_manifest(dir)?;
    check_source(&manifest, dir)?;
    create(site, &manifest)
}

/// Check the mod in `dir` can be published, before anything reaches
/// textures.gg: its source is committed, and it builds here as `tgg mod
/// build` builds it with `build` (`None`: `--skip-build`). A push that
/// doesn't build would only fail on textures.gg, and count toward the
/// author's daily builds there. Returns its manifest.
pub fn check(dir: &Path, build: Option<&Options>) -> Result<Manifest> {
    let manifest = read_manifest(dir)?;
    check_source(&manifest, dir)?;
    ensure!(
        git(dir, &["rev-parse", "--git-dir"]).is_ok(),
        "{} isn't a git repo. textures.gg builds from your commits, so run git init and commit first",
        dir.display()
    );
    ensure!(
        git(dir, &["status", "--porcelain"])?.is_empty(),
        "commit your changes first. textures.gg builds from your commits"
    );
    if let Some(options) = build {
        build::build(dir, options).context(
            "the mod doesn't build here, so it wasn't published (--skip-build publishes anyway)",
        )?;
        println!("Built {} {}", manifest.id, manifest.version);
    }
    Ok(manifest)
}

/// Fallback web URL for a mod's page when the API's push-token response
/// doesn't include one yet.
fn mod_page_url(api: &str, id: &str) -> String {
    let base = api.trim_end_matches('/');
    let site = if let Some(rest) = base.strip_prefix("https://api.") {
        format!("https://{rest}")
    } else if let Some(rest) = base.strip_prefix("https://api-") {
        format!("https://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://api.") {
        format!("http://{rest}")
    } else if base.starts_with("http://localhost:") || base.starts_with("http://127.0.0.1:") {
        "http://localhost:5174".to_owned()
    } else {
        "https://textures.gg".to_owned()
    };
    format!("{site}/games/melee/mods/{id}")
}

/// Tag `v<version>` at HEAD (or reuse that tag if it is already there) and
/// push HEAD and the tag, creating the mod on textures.gg first if it isn't
/// there yet. The registry builds every tag pushed to it. `manifest` is
/// what `check` read.
pub fn publish(site: &Site, dir: &Path, manifest: &Manifest) -> Result<()> {
    #[derive(Deserialize)]
    struct PushAccess {
        remote: String,
        token: String,
        #[serde(default)]
        url: Option<String>,
    }
    let head = git(dir, &["rev-parse", "HEAD"])?;
    if !site.exists(&format!("/api/code-mods/{}", manifest.id))? {
        create(site, manifest)?;
    }
    let tag = format!("v{}", manifest.version);
    match git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/tags/{tag}^{{commit}}"),
        ],
    ) {
        Ok(commit) if commit == head => {}
        Ok(_) => bail!(
            "{tag} already tags another commit. Bump the version in manifest.json to release again"
        ),
        Err(_) => {
            git(dir, &["tag", "-a", &tag, "-m", &tag])?;
            println!("Tagged {tag}");
        }
    }
    let access: PushAccess = site.post(
        &format!("/api/code-mods/{}/push-token", manifest.id),
        &json!({}),
    )?;
    let (remote, token) = (access.remote, access.token);
    let page_url = access
        .url
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| mod_page_url(site.api(), manifest.id.as_str()));
    // The token goes through git's environment, not its command line.
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "push",
            &remote,
            "HEAD:refs/heads/main",
            &format!("refs/tags/{tag}"),
        ])
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.extraHeader")
        .env(
            "GIT_CONFIG_VALUE_0",
            format!("Authorization: Bearer {token}"),
        )
        .status()
        .context("running git")?;
    ensure!(status.success(), "git push failed");
    println!(
        "\n{} {} {} — checks and review are starting now.",
        ui::green("Published"),
        manifest.id,
        ui::ver(&manifest.version)
    );
    println!("View your mod: {}", ui::path(&page_url));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A committed mod in a fresh git repository: `files` maps paths to contents.
    fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        for (path, contents) in files {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, contents).expect("write");
        }
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-qm",
                "mod",
            ],
        ] {
            git(dir.path(), args).expect("git");
        }
        dir
    }

    const MANIFEST: &str =
        r#"{"api":"tgg-melee/1","id":"me.check","name":"Check","version":"1.0.0"}"#;

    #[test]
    fn a_mod_that_doesnt_build_isnt_published() {
        let dir = repo(&[("manifest.json", MANIFEST), ("src/mod.c", "this isn't C\n")]);
        let missing = dir.path().join("no-sdk");
        let options = Options {
            sdk: Some(&missing),
            cc: Path::new("gcc"),
            debug: false,
        };
        let error = check(dir.path(), Some(&options)).expect_err("refused");
        assert!(format!("{error:#}").contains("--skip-build"), "{error:#}");
        // --skip-build leaves the build to textures.gg.
        let manifest = check(dir.path(), None).expect("skipped");
        assert_eq!(manifest.version.to_string(), "1.0.0");
    }

    #[test]
    fn a_mod_without_sources_builds_without_an_sdk() {
        let dir = repo(&[("manifest.json", MANIFEST), ("assets/readme.txt", "hi")]);
        let missing = dir.path().join("no-sdk");
        let options = Options {
            sdk: Some(&missing),
            cc: Path::new("gcc"),
            debug: false,
        };
        check(dir.path(), Some(&options)).expect("packs");
    }

    const SCRIPT_MANIFEST: &str =
        r#"{"api":"tgg-melee/1","id":"me.script","name":"Script","version":"1.0.0","script":true}"#;

    #[test]
    fn a_script_mod_passes_publish_check() {
        let dir = repo(&[
            ("manifest.json", SCRIPT_MANIFEST),
            ("scripts/view.luau", "local tgg = require(\"@tgg\")\n"),
        ]);
        let manifest = check(dir.path(), None).expect("script mod passes check");
        assert!(manifest.script);
        assert_eq!(manifest.version.to_string(), "1.0.0");
    }

    #[test]
    fn a_script_mod_without_scripts_is_refused() {
        let dir = repo(&[("manifest.json", SCRIPT_MANIFEST)]);
        let error = check(dir.path(), None).expect_err("refused");
        assert!(format!("{error:#}").contains("scripts/"), "{error:#}");
    }

    #[test]
    fn derives_mod_page_url_from_api_origin() {
        assert_eq!(
            mod_page_url("https://api.textures.gg", "me.my-mod"),
            "https://textures.gg/games/melee/mods/me.my-mod"
        );
        assert_eq!(
            mod_page_url("https://api-preview.textures.gg/", "me.my-mod"),
            "https://preview.textures.gg/games/melee/mods/me.my-mod"
        );
        assert_eq!(
            mod_page_url("http://localhost:8787", "me.my-mod"),
            "http://localhost:5174/games/melee/mods/me.my-mod"
        );
    }
}
