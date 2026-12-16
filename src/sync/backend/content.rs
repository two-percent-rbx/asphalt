use super::local::{self, FileKind, MANIFEST_NAME};
use crate::asset::{Asset, ContentFile};
use anyhow::Context;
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

/// Names Studio's content folder, for a machine without Studio and for tests.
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
    pub fn locate(project_dir: &Path) -> Option<Self> {
        let content_path = match env::var_os(CONTENT_PATH_ENV) {
            Some(path) => PathBuf::from(path),
            None => match RobloxStudio::locate() {
                Ok(studio) => studio.content_path().to_path_buf(),
                Err(err) => {
                    warn!(
                        "Studio's content folder wasn't found ({err}), so assets other than instances aren't written for Studio"
                    );
                    return None;
                }
            },
        };
        if !content_path.is_dir() {
            warn!(
                "Studio's content folder {} doesn't exist, so assets other than instances aren't written for Studio",
                content_path.display()
            );
            return None;
        }

        let name = folder_name(project_dir);
        let path = content_path.join(&name);
        info!(
            "Assets other than instances will be written to: {}",
            path.display()
        );
        Some(Self {
            path,
            name,
            claimed: Mutex::new(None),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes the asset under a name made from its hash, so a changed asset is
    /// a new file and an unchanged one isn't written again.
    pub async fn write(&self, asset: &Asset) -> anyhow::Result<ContentFile> {
        let file = RelativePathBuf::from(format!("{}.{}", asset.hash, asset.ext));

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
        .join("-");
    let hash = blake3::hash(project_dir.to_string_lossy().as_bytes()).to_hex();
    format!(".asphalt-{name}-{}", &hash[..8])
}
