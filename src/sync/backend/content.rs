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
    collections::{BTreeSet, HashSet},
    env,
    path::{Path, PathBuf},
};
use tokio::sync::Mutex;

/// Names the content folders to write to, separated as in `PATH`, before any
/// lookup, for a machine without Studio and for tests.
pub const CONTENT_PATH_ENV: &str = "ASPHALT_CONTENT_PATH";

/// The project's own folder in the content folder of each installed Studio,
/// where `sync local` writes the assets that aren't instances. Studio reads
/// them as `rbxasset://`, from the content folder of the version that's open,
/// which isn't always the one the launcher registered.
pub struct ContentFolder {
    /// The folder's name, which `rbxasset://` paths start with
    name: String,
    targets: Mutex<Vec<Target>>,
}

/// The project's folder in one Studio's content folder.
struct Target {
    path: PathBuf,
    claimed: Option<Claimed>,
}

struct Claimed {
    canonical_path: PathBuf,
    /// The files the manifest lists, each added before it's written
    listed: BTreeSet<RelativePathBuf>,
}

impl ContentFolder {
    /// The project's folder in each Studio's content folder, or `None` with a
    /// warning when there's no Studio.
    pub fn locate(project_dir: &Path) -> anyhow::Result<Option<Self>> {
        let content_paths = content_paths()?;
        if content_paths.is_empty() {
            match env::var_os(CONTENT_PATH_ENV) {
                Some(path) => warn!(
                    "Studio's content folder {} doesn't exist, so assets other than instances aren't written for Studio",
                    path.display()
                ),
                None => warn!(
                    "Studio's content folder wasn't found, so assets other than instances aren't written for Studio"
                ),
            }
            return Ok(None);
        }

        let name = folder_name(project_dir);
        let targets = content_paths
            .into_iter()
            .map(|content_path| {
                let path = content_path.join(&name);
                info!(
                    "Assets other than instances will be written to: {}",
                    path.display()
                );
                Target {
                    path,
                    claimed: None,
                }
            })
            .collect();
        Ok(Some(Self {
            name,
            targets: Mutex::new(targets),
        }))
    }

    /// Writes the asset under a name made from its hash, so a changed asset is
    /// a new file and an unchanged one isn't written again.
    pub async fn write(&self, asset: &Asset) -> anyhow::Result<ContentFile> {
        self.write_file(&asset.data, &asset.ext).await
    }

    /// Writes `data` as a file with the extension `ext`, named after its hash
    /// as [`ContentFolder::write`] names an asset's. A Studio that can't be
    /// written to is left out of the rest of the sync, with a warning, unless
    /// it's the only one left.
    pub async fn write_file(&self, data: &[u8], ext: &str) -> anyhow::Result<ContentFile> {
        let file = RelativePathBuf::from(format!("{}.{ext}", Hash::new_from_bytes(data)));

        let mut targets = self.targets.lock().await;
        let mut index = 0;
        while index < targets.len() {
            match targets[index].write(&file, data).await {
                Ok(()) => index += 1,
                Err(err) if targets.len() > 1 => {
                    let target = targets.remove(index);
                    warn!(
                        "Assets won't load in the Studio that reads {}: {err:#}",
                        target.path.display()
                    );
                }
                Err(err) => return Err(err),
            }
        }

        Ok(ContentFile {
            uri: format!("{}/{file}", self.name),
            file,
        })
    }

    /// Deletes the files each manifest lists that aren't in `expected`. A
    /// folder without a manifest has nothing of Asphalt's.
    pub async fn clean(
        &self,
        expected: &HashSet<RelativePathBuf>,
        should_keep_stale: bool,
    ) -> anyhow::Result<()> {
        for target in self.targets.lock().await.iter() {
            if target.path.join(MANIFEST_NAME).exists() {
                local::clean(&target.path, FileKind::Content, expected, should_keep_stale).await?;
            }
        }
        Ok(())
    }
}

impl Target {
    async fn write(&mut self, file: &RelativePathBuf, data: &[u8]) -> anyhow::Result<()> {
        if self.claimed.is_none() {
            let listed = local::claim_folder(&self.path, FileKind::Content)
                .await
                .with_context(|| format!("Can't use {}", self.path.display()))?;
            self.claimed = Some(Claimed {
                canonical_path: fs::canonicalize(&self.path).await?,
                listed,
            });
        }
        let Some(claimed) = self.claimed.as_mut() else {
            unreachable!("the folder was just claimed");
        };
        local::write_listed(
            &self.path,
            &claimed.canonical_path,
            &mut claimed.listed,
            file,
            data,
        )
        .await
    }
}

/// Which content folders a sync writes to, to tell when Studio has updated
/// since.
pub struct Installs {
    content_paths: Vec<PathBuf>,
    /// The project's folders that the sync left in them
    written: Vec<PathBuf>,
}

impl Installs {
    /// The installs as they are before a sync.
    pub fn find() -> Self {
        Self {
            content_paths: content_paths().unwrap_or_default(),
            written: Vec::new(),
        }
    }

    /// Notes the folders the sync wrote, as an update that replaces Studio in
    /// place deletes them.
    pub fn note_written(&mut self, project_dir: &Path) {
        let name = folder_name(project_dir);
        self.written = self
            .content_paths
            .iter()
            .map(|content_path| content_path.join(&name))
            .filter(|path| path.is_dir())
            .collect();
    }

    /// Whether another sync would write to a folder this one didn't.
    pub fn have_changed(&self) -> bool {
        content_paths().unwrap_or_default() != self.content_paths
            || self.written.iter().any(|path| !path.is_dir())
    }
}

/// The content folders to write to: those the environment names, or else those
/// of every installed Studio.
fn content_paths() -> anyhow::Result<Vec<PathBuf>> {
    if let Some(paths) = env::var_os(CONTENT_PATH_ENV) {
        return Ok(env::split_paths(&paths)
            .filter(|path| path.is_dir())
            .collect());
    }
    if env::var("ASPHALT_TEST").is_ok() {
        bail!("{CONTENT_PATH_ENV} must be set in tests, so they don't write to Studio");
    }

    let registered = registered_client()
        .and_then(|client_exe| client_exe.parent().map(|install| install.join("content")));
    let found = RobloxStudio::locate()
        .ok()
        .map(|studio| studio.content_path().to_path_buf());
    Ok(installed_content_paths(registered.into_iter().chain(found)))
}

/// The `content` folder of each installed Studio: the `known` ones, and those
/// in the version folders beside them. An update installs into a new version
/// folder, and until Studio restarts the old one is still open. A folder
/// without Studio is the player's, or what's left of an old version.
fn installed_content_paths(known: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let known: Vec<PathBuf> = known.into_iter().collect();
    let mut beside: Vec<PathBuf> = known
        .iter()
        .filter_map(|content| content.parent()?.parent())
        .filter_map(|versions| std::fs::read_dir(versions).ok())
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path().join("content")))
        .collect();
    beside.sort();

    let mut seen = HashSet::new();
    known
        .into_iter()
        .chain(beside)
        .filter(|content| {
            content.is_dir()
                && content
                    .parent()
                    .is_some_and(|install| studio_in(install).is_file())
        })
        .filter(|content| {
            // The registry's paths may differ in case or a trailing slash
            seen.insert(
                content
                    .canonicalize()
                    .unwrap_or_else(|_| content.to_path_buf()),
            )
        })
        .collect()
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
    use super::{folder_name, installed_content_paths, studio_in};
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
    fn known_install_needs_content_and_studio() {
        let root = assert_fs::TempDir::new().unwrap();
        let live = install(root.path(), "live", true, true);
        let no_content = install(root.path(), "no-content", false, true);
        let no_studio = install(root.path(), "no-studio", true, false);
        assert_eq!(
            installed_content_paths(
                [&no_content, &no_studio, &live, &live].map(|dir| dir.join("content"))
            ),
            [live.join("content")]
        );
        assert!(installed_content_paths([]).is_empty());
    }

    // On macOS there's one Studio, without version folders.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn installs_in_other_version_folders_are_found() {
        let versions = assert_fs::TempDir::new().unwrap();
        let version = |name: &str, has_content: bool, exe: &str| {
            let dir = versions.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(exe), "").unwrap();
            if has_content {
                fs::create_dir_all(dir.join("content")).unwrap();
            }
            dir.join("content")
        };
        let open = version("version-a", true, "RobloxStudioBeta.exe");
        version("version-b", true, "RobloxPlayerBeta.exe");
        version("version-c", false, "RobloxStudioBeta.exe");
        let registered = version("version-d", true, "RobloxStudioBeta.exe");

        assert_eq!(
            installed_content_paths([registered.clone()]),
            [registered, open.clone()]
        );

        // The registered version may be gone, or not have its content yet
        let gone = versions.path().join("version-e").join("content");
        assert_eq!(
            installed_content_paths([gone]),
            [open, versions.path().join("version-d").join("content")]
        );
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
