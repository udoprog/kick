#![allow(
    clippy::disallowed_methods,
    reason = "replaces the program which is running"
)]

use std::env::consts::{ARCH, EXE_SUFFIX, OS};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use fanfare::Scope;

use super::SharedOptions;
use crate::ctxt::Ctxt;
use crate::error::{Context, Error, Message, Result};
use crate::octokit::{Asset, Client};
use crate::tilde::Tilde;

pub(crate) async fn entry(scope: &Scope, cx: &mut Ctxt<'_>, _: &SharedOptions) -> Result<()> {
    let current = crate::VERSION;
    let client = &cx.octokit()?;
    let task = scope.step("self-update");

    match task
        .run_async(|scope| async move { update(&scope, client, current).await })
        .await?
    {
        Some(latest) => println!("kick updated from {current} to {latest}"),
        None => println!("kick {current} is up to date"),
    }

    Ok(())
}

/// Update to the latest release, returning its version unless it is no newer
/// than `current`.
async fn update(scope: &Scope, client: &Client, current: &str) -> Result<Option<String>> {
    let release = scope
        .step("looking up the latest release")
        .run_async(|_| async {
            let release = client.latest_release(crate::OWNER, crate::REPO).await?;
            release.ok_or_else(|| Error::new(Message::SelfUpdateNoRelease))
        })
        .await?;

    let latest = release.tag_name.trim_start_matches('v');

    if !is_newer(latest, current)? {
        return Ok(None);
    }

    let asset = select_asset(&release.assets, ARCH, OS)?;

    let exe = std::env::current_exe()
        .and_then(fs::canonicalize)
        .context(Message::SelfUpdateLocateExe)?;
    let dir = exe
        .parent()
        .ok_or_else(|| Error::new(Message::SelfUpdateExeNoDir))?;

    let work = dir.join(format!(".kick-update{}", std::process::id()));
    _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).with_context(|| Message::Path(work.clone()))?;

    let result = async {
        let archive = work.join(&asset.name);
        let download = &archive;

        scope
            .step(format_args!("downloading {}", asset.name))
            .run_async(|step| async move {
                let bytes = client
                    .download(&asset.browser_download_url, |done, total| {
                        step.progress_bytes(done, total);
                    })
                    .await
                    .with_context(|| Message::DownloadingUrl {
                        url: asset.browser_download_url.clone(),
                    })?;

                fs::write(download, &bytes).with_context(|| Message::Path(download.clone()))?;
                step.result(fanfare::bytes(bytes.len() as u64));
                Ok::<_, Error>(())
            })
            .await?;

        let new = work.join(format!("kick{EXE_SUFFIX}"));
        scope
            .step("unpacking")
            .run(|_| extract_binary(&archive, &new))?;
        scope
            .step(format_args!("replacing {}", exe.tilde()))
            .run(|_| replace(&new, &exe))
    }
    .await;

    _ = fs::remove_dir_all(&work);
    result?;
    Ok(Some(latest.to_owned()))
}

/// Whether `latest` is newer than `current`, comparing the leading numeric
/// segments split on `.` and `-`, so both `1.2.3` and dated `2026-05-04`
/// releases order as expected.
fn is_newer(latest: &str, current: &str) -> Result<bool> {
    Ok(parse_version(latest)? > parse_version(current)?)
}

fn parse_version(version: &str) -> Result<Vec<u64>> {
    let mut parts = version
        .trim_start_matches('v')
        .split(['.', '-'])
        .map_while(|p| p.parse::<u64>().ok())
        .collect::<Vec<_>>();

    if parts.is_empty() {
        return Err(Error::new(Message::SelfUpdateBadVersion {
            version: version.to_owned(),
        }));
    }

    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }

    Ok(parts)
}

/// The asset named `kick-<release>-<arch>-<os>.<ext>` for this platform.
fn select_asset<'a>(assets: &'a [Asset], arch: &str, os: &str) -> Result<&'a Asset> {
    let ext = if os == "windows" { "zip" } else { "tar.gz" };
    let suffix = format!("-{arch}-{os}.{ext}");

    let Some(asset) = assets
        .iter()
        .find(|a| a.name.starts_with("kick-") && a.name.ends_with(&suffix))
    else {
        return Err(Error::new(Message::SelfUpdateNoAsset {
            arch: arch.to_owned(),
            os: os.to_owned(),
        }));
    };

    Ok(asset)
}

fn extract_binary(archive: &Path, to: &Path) -> Result<()> {
    let name = format!("kick{EXE_SUFFIX}");
    let context = || Message::Path(archive.to_owned());
    let file = File::open(archive).with_context(context)?;

    let out = || File::create(to).with_context(|| Message::Path(to.to_owned()));

    if archive.extension().is_some_and(|e| e == "zip") {
        let mut zip = zip::ZipArchive::new(io::BufReader::new(file)).with_context(context)?;
        let mut entry = zip.by_name(&name).with_context(|| Message::ArchiveEntry {
            archive: archive.to_owned(),
            name: name.clone(),
        })?;
        io::copy(&mut entry, &mut out()?).with_context(context)?;
        return Ok(());
    }

    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(io::BufReader::new(file)));

    for entry in tar.entries().with_context(context)? {
        let mut entry = entry.with_context(context)?;
        let path = entry.path().with_context(context)?;

        if path.components().eq(Path::new(&name).components()) {
            io::copy(&mut entry, &mut out()?).with_context(context)?;
            return Ok(());
        }
    }

    Err(Error::new(Message::ArchiveMissingEntry {
        archive: archive.to_owned(),
        name,
    }))
}

/// Renames `new` over `exe`. On Windows the running exe is first moved aside
/// to `kick.old.exe`, and restored if the rename fails.
fn replace(new: &Path, exe: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(new, fs::Permissions::from_mode(0o755))
            .with_context(|| Message::Path(new.to_owned()))?;
    }

    let context = || Message::ReplacingFile(exe.to_owned());

    if cfg!(windows) {
        let old: PathBuf = exe.with_file_name("kick.old.exe");
        _ = fs::remove_file(&old);
        fs::rename(exe, &old).with_context(context)?;

        if let Err(e) = fs::rename(new, exe) {
            _ = fs::rename(&old, exe);
            return Err(e).with_context(context);
        }

        return Ok(());
    }

    fs::rename(new, exe).with_context(context)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assets(names: &[&str]) -> Vec<Asset> {
        names
            .iter()
            .enumerate()
            .map(|(id, n)| Asset {
                name: n.to_string(),
                id: id as u64,
                browser_download_url: format!("https://example.com/{n}"),
            })
            .collect()
    }

    #[test]
    fn compares_versions_numerically() {
        let newer = |a, b| is_newer(a, b).unwrap();
        assert!(newer("0.1.1", "0.1.0"));
        assert!(newer("0.10.0", "0.9.9"));
        assert!(newer("1.0", "0.9.9"));
        assert!(newer("v0.2.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1", "0.1.0"));
        assert!(!newer("0.0.9", "0.1.0"));
        assert!(newer("0.1.0", "0.0.0"));
        assert!(newer("2026-05-04", "2026-05-03"));
        assert!(newer("2026-05-04", "2026-04-30"));
        assert!(newer("2026-05-04-1", "2026-05-04"));
        assert!(!newer("2026-05-04-nightly", "2026-05-04"));
        assert!(newer("2026-05-04", "0.0.0"));
        assert!(is_newer("nightly", "0.1.0").is_err());
    }

    #[test]
    fn selects_the_platform_asset() {
        let list = assets(&[
            "kick-0.2.0-x86_64-linux.tar.gz",
            "kick-0.2.0-aarch64-macos.tar.gz",
            "kick-0.2.0-x86_64-windows.zip",
            "checksums.txt",
        ]);

        let name = |arch, os| select_asset(&list, arch, os).map(|a| a.name.as_str()).ok();

        assert_eq!(
            name("x86_64", "linux"),
            Some("kick-0.2.0-x86_64-linux.tar.gz")
        );
        assert_eq!(
            name("aarch64", "macos"),
            Some("kick-0.2.0-aarch64-macos.tar.gz")
        );
        assert_eq!(
            name("x86_64", "windows"),
            Some("kick-0.2.0-x86_64-windows.zip")
        );
        assert_eq!(name("aarch64", "linux"), None);
        assert_eq!(name("x86_64", "macos"), None);
    }
}
