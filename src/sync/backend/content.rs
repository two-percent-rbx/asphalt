use super::local::{self, FileKind, MANIFEST_NAME};
use crate::{
    asset::{Asset, ContentFile},
    hash::Hash,
};
use anyhow::{Context, bail};
use fs_err::tokio as fs;
use log::{info, warn};
use relative_path::RelativePathBuf;
use roblox_install::RobloxStudio;
use std::{
    collections::BTreeSet,
    env,
    path::{Path, PathBuf},
};
use tokio::sync::Mutex;

/// Names Studio's content folder, before any lookup, for a machine without Studio and for tests.
pub const CONTENT_PATH_ENV: &str = "ASPHALT_CONTENT_PATH";

/// The project's own folder in Studio's content folder, where `sync local`
/// writes the assets that aren't instances. Studio reads them as `rbxasset://`.
pub struct ContentFolder {
    path: PathBuf,
    /// The folder's name, which `rbxasset://` paths start with
    name: String,
    claimed: Mutex<Option<Claimed>>,
}

struct Claimed {
    canonical_path: PathBuf,
    /// The files the manifest lists, each added before it's written
    listed: BTreeSet<RelativePathBuf>,
}

impl ContentFolder {
    /// The project's folder in Studio's content folder, or `None` with a
    /// warning when that isn't found.
    pub fn locate(project_dir: &Path) -> anyhow::Result<Option<Self>> {
        let override_path = env::var_os(CONTENT_PATH_ENV).map(PathBuf::from);
        if override_path.is_none() && env::var("ASPHALT_TEST").is_ok() {
            bail!("{CONTENT_PATH_ENV} must be set in tests, so they don't write to Studio");
        }

        let content_path = match override_path {
            Some(path) => path,
            None => match studio_content_path() {
                Ok(path) => path,
                Err(err) => {
                    warn!(
                        "Studio's content folder wasn't found ({err:#}), so assets other than instances aren't written for Studio"
                    );
                    return Ok(None);
                }
            },
        };
        if !content_path.is_dir() {
            warn!(
                "Studio's content folder {} doesn't exist, so assets other than instances aren't written for Studio",
                content_path.display()
            );
            return Ok(None);
        }
        info!("Studio's content folder: {}", content_path.display());

        let name = folder_name(project_dir);
        let path = content_path.join(&name);
        info!(
            "Assets other than instances will be written to: {}",
            path.display()
        );
        Ok(Some(Self {
            path,
            name,
            claimed: Mutex::new(None),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes the asset under a name made from its hash, so a changed asset is
    /// a new file and an unchanged one isn't written again.
    pub async fn write(&self, asset: &Asset) -> anyhow::Result<ContentFile> {
        self.write_file(&asset.data, &asset.ext).await
    }

    /// Writes `data` as a file with the extension `ext`, named after its hash
    /// as [`ContentFolder::write`] names an asset's.
    pub async fn write_file(&self, data: &[u8], ext: &str) -> anyhow::Result<ContentFile> {
        let file = RelativePathBuf::from(format!("{}.{ext}", Hash::new_from_bytes(data)));

        let mut claimed = self.claimed.lock().await;
        if claimed.is_none() {
            let listed = local::claim_folder(&self.path, FileKind::Content)
                .await
                .with_context(|| format!("Can't use {}", self.path.display()))?;
            *claimed = Some(Claimed {
                canonical_path: fs::canonicalize(&self.path).await?,
                listed,
            });
        }
        let Some(claimed) = claimed.as_mut() else {
            unreachable!("the folder was just claimed");
        };
        local::write_listed(
            &self.path,
            &claimed.canonical_path,
            &mut claimed.listed,
            &file,
            data,
        )
        .await?;

        Ok(ContentFile {
            uri: format!("{}/{file}", self.name),
            file,
        })
    }
}

/// Deletes the files the manifest lists that aren't in `expected`. A folder
/// without a manifest has nothing of Asphalt's.
pub async fn clean(
    folder: &Path,
    expected: &std::collections::HashSet<RelativePathBuf>,
    should_keep_stale: bool,
) -> anyhow::Result<()> {
    if !folder.join(MANIFEST_NAME).exists() {
        return Ok(());
    }
    local::clean(folder, FileKind::Content, expected, should_keep_stale).await
}

/// The `content` folder of the installed Studio. Where the launcher registered
/// a Studio, that is its `content` folder, and if it has none there is no
/// fallback, as `roblox_install` may name an old version folder Studio never
/// reads. Without a registered Studio, it's the folder `roblox_install` finds.
fn studio_content_path() -> anyhow::Result<PathBuf> {
    select_content_path(registered_client(), || {
        Ok(RobloxStudio::locate()?.content_path().to_path_buf())
    })
}

#[cfg(windows)]
fn registered_client() -> Option<PathBuf> {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};

    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey("Software\\Roblox Corporation\\Environments\\roblox-studio")
        .and_then(|key| key.get_value::<String, _>("clientExe"))
        .ok()
        .map(PathBuf::from)
}

#[cfg(not(windows))]
fn registered_client() -> Option<PathBuf> {
    None
}

/// Where Studio's executable sits, given the folder its `content` folder is in.
fn studio_in(install: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        install.join("../MacOS/RobloxStudio")
    } else {
        install.join("RobloxStudioBeta.exe")
    }
}

fn select_content_path(
    client_exe: Option<PathBuf>,
    find_install: impl FnOnce() -> anyhow::Result<PathBuf>,
) -> anyhow::Result<PathBuf> {
    if let Some(client_exe) = client_exe {
        let content = client_exe
            .parent()
            .map(|install| install.join("content"))
            .filter(|content| content.is_dir());
        return content.with_context(|| {
            format!(
                "the registered Studio {} has no content folder beside it",
                client_exe.display()
            )
        });
    }

    let content = find_install()?;
    let has_studio = content
        .parent()
        .is_some_and(|install| studio_in(install).exists());
    if !has_studio {
        bail!(
            "{} has no Studio beside it, so it's not an installed one",
            content.display()
        );
    }
    Ok(content)
}

/// A name that tells projects apart in the shared content folder: the
/// directory's name, and a hash of its path in case two share a name.
fn folder_name(project_dir: &Path) -> String {
    let project_dir = project_dir
        .canonicalize()
        .unwrap_or_else(|_| project_dir.to_path_buf());
    let name = project_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("project")
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .chars()
        .filter(|char| char.is_ascii_alphanumeric() || matches!(char, '_' | '-'))
        .collect::<String>();
    let hash = blake3::hash(project_dir.to_string_lossy().as_bytes()).to_hex();
    format!(".asphalt-{name}-{}", &hash[..8])
}

#[cfg(test)]
mod tests {
    use super::{folder_name, select_content_path, studio_in};
    use anyhow::bail;
    use std::{fs, path::Path};

    fn install(root: &Path, name: &str, has_content: bool, has_studio: bool) -> std::path::PathBuf {
        let dir = root.join(name).join("Resources");
        fs::create_dir_all(&dir).unwrap();
        if has_content {
            fs::create_dir_all(dir.join("content")).unwrap();
        }
        if has_studio {
            let studio = studio_in(&dir);
            fs::create_dir_all(studio.parent().unwrap()).unwrap();
            fs::write(studio, "").unwrap();
        }
        dir
    }

    #[test]
    fn registered_studio_gives_its_content_folder() {
        let root = assert_fs::TempDir::new().unwrap();
        let dir = install(root.path(), "new", true, true);
        let found = select_content_path(Some(dir.join("RobloxStudioBeta.exe")), || {
            bail!("must not look further")
        })
        .unwrap();
        assert_eq!(found, dir.join("content"));
    }

    #[test]
    fn registered_studio_without_content_does_not_fall_back() {
        let root = assert_fs::TempDir::new().unwrap();
        let dir = install(root.path(), "new", false, true);
        let old = install(root.path(), "old", true, true);
        let result = select_content_path(Some(dir.join("RobloxStudioBeta.exe")), || {
            Ok(old.join("content"))
        });
        assert!(result.is_err());
    }

    #[test]
    fn found_install_needs_studio_beside_its_content() {
        let root = assert_fs::TempDir::new().unwrap();
        let stale = install(root.path(), "stale", true, false);
        let live = install(root.path(), "live", true, true);
        assert!(select_content_path(None, || Ok(stale.join("content"))).is_err());
        assert_eq!(
            select_content_path(None, || Ok(live.join("content"))).unwrap(),
            live.join("content")
        );
        assert!(select_content_path(None, || bail!("not installed")).is_err());
    }

    #[test]
    fn folder_name_keeps_only_path_safe_characters() {
        let name = folder_name(Path::new("/projects/My \"Game\" ünï:v2"));
        let project = name
            .strip_prefix(".asphalt-")
            .unwrap()
            .rsplit_once('-')
            .unwrap()
            .0;
        assert_eq!(project, "my-game-nv2");
    }
}
