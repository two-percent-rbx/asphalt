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
        if override_path.is_none() && env::var_os("ASPHALT_TEST").is_some() {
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
        let file = RelativePathBuf::from(format!(
            "{}.{}",
            Hash::new_from_bytes(&asset.data),
            asset.ext
        ));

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
            &asset.data,
        )
        .await?;

        Ok(ContentFile {
            uri: format!("{}/{file}", self.name),
            file,
            asset_id: None,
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

/// The `content` folder of the installed Studio. On Windows that is the one
/// beside the Studio the launcher registered, as the version folder
/// `roblox_install` reads may be an old one.
fn studio_content_path() -> anyhow::Result<PathBuf> {
    #[cfg(windows)]
    {
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};

        let client = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey("Software\\Roblox Corporation\\Environments\\roblox-studio")
            .and_then(|key| key.get_value::<String, _>("clientExe"));
        if let Ok(client) = client
            && let Some(content) = Path::new(&client)
                .parent()
                .map(|install| install.join("content"))
                .filter(|content| content.is_dir())
        {
            return Ok(content);
        }
    }

    Ok(RobloxStudio::locate()?.content_path().to_path_buf())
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
    use super::folder_name;
    use std::path::Path;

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
